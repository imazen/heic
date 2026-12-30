//! Multi-frame Linux VA-API HEVC video decoder (`VaApiVideoDecoder`).
//!
//! Supports I, P, and B slices (including B-frame pyramid reordering, short-term
//! and long-term references, explicit weighted prediction, multi-slice pictures,
//! open-GOP CRA and closed-GOP multi-IDR sequences), NV12 (8-bit Main) and P010
//! (10-bit Main10) readback, `reset()`, and cooperative cancellation via
//! [`enough::Stop`] with bounded surface-status polling.

use heic_core::DecodedFrame;

/// A decoded video frame emitted in display (POC) order by [`VaApiVideoDecoder`].
#[derive(Debug, Clone)]
pub struct VaApiVideoFrame {
    /// Decoded YCbCr frame (conformance-window cropped, planar `u16` at source bit depth).
    pub frame: DecodedFrame,
    /// Picture Order Count within the current Coded Video Sequence.
    pub poc: i32,
    /// Caller-supplied opaque tag (e.g., packet PTS), preserved through B-frame reordering.
    pub tag: u64,
}

#[cfg(target_os = "linux")]
mod imp {
    #![allow(clippy::undocumented_unsafe_blocks)]
    #![allow(clippy::field_reassign_with_default)]
    #![allow(clippy::too_many_lines)]

    use std::collections::{BTreeMap, VecDeque};
    use std::ffi::{c_int, c_uint, c_void};
    use std::time::{Duration, Instant};
    use std::vec::Vec;

    use heic_core::{BackendError, DecodedFrame};

    use super::VaApiVideoFrame;
    use crate::decode::{build_iq_matrix, unpack_va_planes};
    use crate::ffi::*;
    use crate::probe::Display;
    use crate::va_hevc::{
        VaPictureHevc, VaPictureParameterBufferHevc, from_sps_pps, pic_hevc_flags,
        slice_parsing_fields,
    };
    use crate::video_parse::*;

    /// Number of hardware VA surfaces allocated in the decoder's DPB pool.
    /// HEVC allows up to 16 DPB entries plus 1 active decode target; 20 gives headroom.
    const VIDEO_SURFACE_POOL: usize = 20;

    /// Maximum time to wait for a single surface before timing out.
    const SURFACE_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

    /// Polling interval between `vaQuerySurfaceStatus` checks for `enough::Stop`.
    const SURFACE_POLL_INTERVAL: Duration = Duration::from_micros(250);

    struct VideoSession {
        va: Display,
        config: VaConfigId,
        context: VaContextId,
        surfaces: [VaSurfaceId; VIDEO_SURFACE_POOL],
        free_surfaces: Vec<VaSurfaceId>,
        coded_width: u32,
        coded_height: u32,
        bit_depth: u8,
    }

    // SAFETY: VADisplay and its child handles are owned exclusively by this
    // struct and serialized through `&mut self`.
    unsafe impl Send for VideoSession {}

    impl Drop for VideoSession {
        fn drop(&mut self) {
            unsafe {
                if self.context != VA_INVALID_ID {
                    let _ = (self.va.sym.va_destroy_context)(self.va.handle, self.context);
                }
                for s in &mut self.surfaces {
                    if *s != VA_INVALID_SURFACE {
                        let _ = (self.va.sym.va_destroy_surfaces)(self.va.handle, s, 1);
                    }
                }
                if self.config != VA_INVALID_ID {
                    let _ = (self.va.sym.va_destroy_config)(self.va.handle, self.config);
                }
            }
        }
    }

    impl VideoSession {
        fn new(coded_w: u32, coded_h: u32, bit_depth: u8) -> Result<Self, BackendError> {
            let (profile, rt_format) = if bit_depth >= 10 {
                (VA_PROFILE_HEVC_MAIN_10, VA_RT_FORMAT_YUV420_10)
            } else {
                (VA_PROFILE_HEVC_MAIN, VA_RT_FORMAT_YUV420)
            };
            let va = Display::open(&[(profile, rt_format)]).ok_or(BackendError::Unavailable(
                "no VA-API display supports the requested HEVC video profile",
            ))?;

            let mut session = Self {
                va,
                config: VA_INVALID_ID,
                context: VA_INVALID_ID,
                surfaces: [VA_INVALID_SURFACE; VIDEO_SURFACE_POOL],
                free_surfaces: Vec::with_capacity(VIDEO_SURFACE_POOL),
                coded_width: coded_w,
                coded_height: coded_h,
                bit_depth,
            };

            let mut format = VaConfigAttrib::rt_format(rt_format);
            let status = unsafe {
                (session.va.sym.va_create_config)(
                    session.va.handle,
                    profile,
                    VA_ENTRYPOINT_VLD,
                    &mut format,
                    1,
                    &mut session.config,
                )
            };
            if status != VA_STATUS_SUCCESS {
                return Err(BackendError::Decode(format!(
                    "vaCreateConfig: status {status}"
                )));
            }

            let status = unsafe {
                (session.va.sym.va_create_surfaces)(
                    session.va.handle,
                    rt_format,
                    coded_w,
                    coded_h,
                    session.surfaces.as_mut_ptr(),
                    VIDEO_SURFACE_POOL as c_uint,
                    core::ptr::null_mut(),
                    0,
                )
            };
            if status != VA_STATUS_SUCCESS {
                return Err(BackendError::Decode(format!(
                    "vaCreateSurfaces: status {status}"
                )));
            }

            let status = unsafe {
                (session.va.sym.va_create_context)(
                    session.va.handle,
                    session.config,
                    coded_w as c_int,
                    coded_h as c_int,
                    VA_PROGRESSIVE,
                    session.surfaces.as_mut_ptr(),
                    VIDEO_SURFACE_POOL as c_int,
                    &mut session.context,
                )
            };
            if status != VA_STATUS_SUCCESS {
                return Err(BackendError::Decode(format!(
                    "vaCreateContext: status {status}"
                )));
            }

            session.free_surfaces.extend_from_slice(&session.surfaces);
            Ok(session)
        }

        fn matches(&self, w: u32, h: u32, bd: u8) -> bool {
            self.coded_width == w && self.coded_height == h && self.bit_depth == bd
        }

        fn sync_surface_stop(
            &self,
            surface: VaSurfaceId,
            stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            let start = Instant::now();
            loop {
                if stop.should_stop() {
                    return Err(BackendError::Cancelled);
                }
                let mut status_out: c_int = 0;
                let st = unsafe {
                    (self.va.sym.va_query_surface_status)(self.va.handle, surface, &mut status_out)
                };
                if st != VA_STATUS_SUCCESS {
                    // Driver doesn't support query: fall back to blocking sync.
                    let s2 = unsafe { (self.va.sym.va_sync_surface)(self.va.handle, surface) };
                    if s2 != VA_STATUS_SUCCESS {
                        return Err(BackendError::Decode(format!("vaSyncSurface: {s2}")));
                    }
                    return Ok(());
                }
                if status_out == VA_SURFACE_READY {
                    let s2 = unsafe { (self.va.sym.va_sync_surface)(self.va.handle, surface) };
                    if s2 != VA_STATUS_SUCCESS {
                        return Err(BackendError::Decode(format!("vaSyncSurface: {s2}")));
                    }
                    return Ok(());
                }
                if start.elapsed() >= SURFACE_SYNC_TIMEOUT {
                    return Err(BackendError::Decode("VA-API surface sync timed out".into()));
                }
                std::thread::sleep(SURFACE_POLL_INTERVAL);
            }
        }

        fn readback_surface(
            &self,
            slot: &DpbSlot,
            stop: &dyn enough::Stop,
        ) -> Result<DecodedFrame, BackendError> {
            self.sync_surface_stop(slot.surface, stop)?;
            let s = &self.va.sym;
            let display = self.va.handle;

            let mut image = VaImage::default();
            let status = unsafe { (s.va_derive_image)(display, slot.surface, &mut image) };
            if status != VA_STATUS_SUCCESS {
                return Err(BackendError::Decode(format!("vaDeriveImage: {status}")));
            }

            let mut mapped: *mut c_void = core::ptr::null_mut();
            let status = unsafe { (s.va_map_buffer)(display, image.buf, &mut mapped) };
            if status != VA_STATUS_SUCCESS {
                let _ = unsafe { (s.va_destroy_image)(display, image.image_id) };
                return Err(BackendError::Decode(format!("vaMapBuffer: {status}")));
            }

            let planes = unpack_va_planes(
                &image,
                mapped.cast(),
                slot.visible_w,
                slot.visible_h,
                slot.crop_left,
                slot.crop_top,
                self.bit_depth,
            );

            let _ = unsafe { (s.va_unmap_buffer)(display, image.buf) };
            let _ = unsafe { (s.va_destroy_image)(display, image.image_id) };

            let (y_plane, cb_plane, cr_plane) = planes?;
            Ok(DecodedFrame {
                width: slot.visible_w,
                height: slot.visible_h,
                y_plane,
                cb_plane,
                cr_plane,
                bit_depth: self.bit_depth,
                chroma_format: slot.chroma_format_idc,
                crop_left: 0,
                crop_right: 0,
                crop_top: 0,
                crop_bottom: 0,
                alpha_plane: None,
                alpha_bit_depth: None,
                full_range: slot.full_range,
                matrix_coeffs: slot.matrix_coeffs,
                color_primaries: slot.color_primaries,
                transfer_characteristics: slot.transfer_characteristics,
                deblock_flags: Vec::new(),
                deblock_stride: 0,
                qp_map: Vec::new(),
            })
        }

        fn create_buffer<T: ?Sized>(
            &self,
            kind: VaBufferType,
            data: &T,
        ) -> Result<VaBufferId, BackendError> {
            let size = c_uint::try_from(core::mem::size_of_val(data)).map_err(|_| {
                BackendError::Decode("VA-API input buffer exceeds 32-bit size".into())
            })?;
            let mut id = VA_INVALID_ID;
            let status = unsafe {
                (self.va.sym.va_create_buffer)(
                    self.va.handle,
                    self.context,
                    kind as c_int,
                    size,
                    1,
                    core::ptr::from_ref(data).cast(),
                    &mut id,
                )
            };
            if status != VA_STATUS_SUCCESS {
                return Err(BackendError::Decode(format!(
                    "vaCreateBuffer({}): status {status}",
                    kind as c_int
                )));
            }
            Ok(id)
        }
    }

    struct BufferGuard<'a> {
        session: &'a VideoSession,
        ids: Vec<VaBufferId>,
    }

    impl<'a> BufferGuard<'a> {
        fn new(session: &'a VideoSession) -> Self {
            Self {
                session,
                ids: Vec::with_capacity(8),
            }
        }

        fn push<T: ?Sized>(&mut self, kind: VaBufferType, data: &T) -> Result<(), BackendError> {
            let id = self.session.create_buffer(kind, data)?;
            self.ids.push(id);
            Ok(())
        }
    }

    impl Drop for BufferGuard<'_> {
        fn drop(&mut self) {
            for &id in &self.ids {
                unsafe { (self.session.va.sym.va_destroy_buffer)(self.session.va.handle, id) };
            }
        }
    }

    struct DpbSlot {
        surface: VaSurfaceId,
        cvs_id: u64,
        poc: i32,
        tag: u64,
        is_reference: bool,
        is_long_term: bool,
        needed_for_output: bool,
        pic_latency_count: u32,
        visible_w: u32,
        visible_h: u32,
        crop_left: u32,
        crop_top: u32,
        chroma_format_idc: u8,
        full_range: bool,
        matrix_coeffs: u8,
        color_primaries: u8,
        transfer_characteristics: u8,
    }

    struct PendingSlice {
        nal_bytes: Vec<u8>,
        header: VideoSliceHeader,
        /// Per-slice reference lists mapped to indices in `PendingPicture::va_refs` (0..14, 0xFF=unused).
        ref_pic_list: [[u8; 15]; 2],
    }

    struct PendingPicture {
        surface: VaSurfaceId,
        cvs_id: u64,
        poc: i32,
        tag: u64,
        nal_type: u8,
        pic_output_flag: bool,
        sps: VaSps,
        pps: VaPps,
        va_refs: [VaPictureHevc; 15],
        st_rps_bits: u32,
        slices: Vec<PendingSlice>,
    }

    /// Stateful Linux VA-API multi-frame HEVC video decoder.
    ///
    /// Decodes Main (8-bit, NV12) and Main10 (10-bit, P010) HEVC video streams
    /// containing I, P, and B slices on Linux VA-API hardware (e.g., AMD radeonsi
    /// `/dev/dri/renderD129`, Intel iHD).
    #[derive(Default)]
    pub struct VaApiVideoDecoder {
        session: Option<VideoSession>,
        sps_map: BTreeMap<u8, VaSps>,
        pps_map: BTreeMap<u8, VaPps>,
        dpb: Vec<DpbSlot>,
        ready_frames: VecDeque<VaApiVideoFrame>,
        pending_pic: Option<PendingPicture>,
        cvs_id: u64,
        seen_first_pic: bool,
        after_eos: bool,
        skip_rasl: bool,
        prev_poc_lsb: u32,
        prev_poc_msb: i32,
    }

    impl VaApiVideoDecoder {
        /// Create a new VA-API video decoder. Hardware resources are opened
        /// lazily when the first slice arrives.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        /// Returns `true` if a Linux VA-API device on this host supports HEVC
        /// Main or Main10 hardware decode (`VAEntrypointVLD`).
        #[must_use]
        pub fn is_available() -> bool {
            Display::open(&[
                (VA_PROFILE_HEVC_MAIN, VA_RT_FORMAT_YUV420),
                (VA_PROFILE_HEVC_MAIN_10, VA_RT_FORMAT_YUV420_10),
            ])
            .is_some()
        }

        /// Feed a single raw HEVC NAL unit (starting at the 2-byte NAL header,
        /// without start code or length prefix).
        pub fn push_nal(
            &mut self,
            nal_bytes: &[u8],
            tag: u64,
            stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            check_stop(stop)?;
            if nal_bytes.len() < 2 {
                return Ok(());
            }
            let nal_type = (nal_bytes[0] >> 1) & 0x3F;
            let nuh_layer_id = ((nal_bytes[0] & 0x01) << 5) | ((nal_bytes[1] >> 3) & 0x1F);
            match nal_type {
                32 => Ok(()), // VPS
                33 => {
                    let sps = parse_sps_nal(nal_bytes)?;
                    self.sps_map.insert(sps.sps_id, sps);
                    Ok(())
                }
                34 => {
                    let pps = parse_pps_nal(nal_bytes)?;
                    self.pps_map.insert(pps.pps_id, pps);
                    Ok(())
                }
                36 | 37 => {
                    // EOS / EOB
                    self.submit_pending_picture(stop)?;
                    self.bump_all_to_ready(stop)?;
                    self.clear_dpb_surfaces();
                    self.after_eos = true;
                    self.seen_first_pic = false;
                    self.skip_rasl = false;
                    self.prev_poc_lsb = 0;
                    self.prev_poc_msb = 0;
                    self.cvs_id = self.cvs_id.saturating_add(1);
                    Ok(())
                }
                nt if is_vcl(nt) && nuh_layer_id == 0 => self.push_slice_nal(nal_bytes, tag, stop),
                _ => Ok(()),
            }
        }

        /// Feed an HEVC access unit (Annex B when `length_size` is `None`, or
        /// `hvcC` length-prefixed when `length_size` is `Some(1..=4)`).
        pub fn push_access_unit(
            &mut self,
            au_bytes: &[u8],
            length_size: Option<u8>,
            tag: u64,
            stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            check_stop(stop)?;
            let nals = match length_size {
                None => split_annex_b(au_bytes),
                Some(ls) => split_hvcc(au_bytes, ls)?,
            };
            for nal in nals {
                check_stop(stop)?;
                self.push_nal(nal, tag, stop)?;
            }
            Ok(())
        }

        /// Pop the next decoded frame ready in display (POC) order.
        pub fn next_frame(&mut self) -> Option<VaApiVideoFrame> {
            self.ready_frames.pop_front()
        }

        /// Submit any pending picture, read back all remaining buffered frames
        /// in display order, and clear the DPB.
        ///
        /// Parsed SPS/PPS parameter sets and the VA session are retained.
        pub fn flush(
            &mut self,
            stop: &dyn enough::Stop,
        ) -> Result<Vec<VaApiVideoFrame>, BackendError> {
            self.submit_pending_picture(stop)?;
            self.bump_all_to_ready(stop)?;
            self.clear_dpb_surfaces();
            self.prev_poc_lsb = 0;
            self.prev_poc_msb = 0;
            self.seen_first_pic = false;
            self.after_eos = false;
            self.skip_rasl = false;
            self.cvs_id = self.cvs_id.saturating_add(1);
            Ok(self.ready_frames.drain(..).collect())
        }

        /// Discard any in-progress picture, buffered DPB frames, and queued
        /// output frames (for example on a seek).
        ///
        /// Parsed SPS/PPS parameter sets and the VA session are retained.
        pub fn reset(&mut self) {
            if let Some(pending) = self.pending_pic.take()
                && let Some(ref mut sess) = self.session
            {
                sess.free_surfaces.push(pending.surface);
            }
            self.clear_dpb_surfaces();
            self.ready_frames.clear();
            self.prev_poc_lsb = 0;
            self.prev_poc_msb = 0;
            self.seen_first_pic = false;
            self.after_eos = false;
            self.skip_rasl = false;
            self.cvs_id = self.cvs_id.saturating_add(1);
        }

        /// Convenience helper: decode an entire Annex B bitstream into
        /// display-order frames.
        pub fn decode_annex_b(
            &mut self,
            data: &[u8],
            stop: &dyn enough::Stop,
        ) -> Result<Vec<VaApiVideoFrame>, BackendError> {
            self.push_access_unit(data, None, 0, stop)?;
            self.flush(stop)
        }

        fn clear_dpb_surfaces(&mut self) {
            if let Some(ref mut sess) = self.session {
                for slot in self.dpb.drain(..) {
                    unsafe {
                        let _ = (sess.va.sym.va_sync_surface)(sess.va.handle, slot.surface);
                    }
                    sess.free_surfaces.push(slot.surface);
                }
            } else {
                self.dpb.clear();
            }
        }

        fn evict_unneeded_dpb(&mut self) {
            let Some(ref mut sess) = self.session else {
                self.dpb.retain(|s| s.is_reference || s.needed_for_output);
                return;
            };
            let mut i = 0;
            while i < self.dpb.len() {
                if !self.dpb[i].is_reference && !self.dpb[i].needed_for_output {
                    let removed = self.dpb.swap_remove(i);
                    sess.free_surfaces.push(removed.surface);
                } else {
                    i += 1;
                }
            }
        }

        fn bump_one(&mut self, stop: &dyn enough::Stop) -> Result<bool, BackendError> {
            let Some((best_idx, _)) = self
                .dpb
                .iter()
                .enumerate()
                .filter(|(_, s)| s.needed_for_output)
                .min_by_key(|(_, s)| (s.cvs_id, s.poc))
            else {
                return Ok(false);
            };

            let frame = {
                let sess = self.session.as_ref().ok_or_else(|| {
                    BackendError::Decode("VA-API session missing at readback".into())
                })?;
                sess.readback_surface(&self.dpb[best_idx], stop)?
            };
            let poc = self.dpb[best_idx].poc;
            let tag = self.dpb[best_idx].tag;
            self.dpb[best_idx].needed_for_output = false;
            if !self.dpb[best_idx].is_reference {
                let removed = self.dpb.swap_remove(best_idx);
                if let Some(ref mut sess) = self.session {
                    sess.free_surfaces.push(removed.surface);
                }
            }
            self.ready_frames
                .push_back(VaApiVideoFrame { frame, poc, tag });
            Ok(true)
        }

        fn bump_all_to_ready(&mut self, stop: &dyn enough::Stop) -> Result<(), BackendError> {
            while self.bump_one(stop)? {}
            Ok(())
        }

        fn ensure_session(
            &mut self,
            sps: &VaSps,
            stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            let w = sps.parsed.pic_width_in_luma_samples;
            let h = sps.parsed.pic_height_in_luma_samples;
            let bd = sps.bit_depth_y();
            if self.session.as_ref().is_some_and(|s| s.matches(w, h, bd)) {
                return Ok(());
            }
            // Geometry or bit depth changed: flush existing session first.
            if self.session.is_some() {
                self.bump_all_to_ready(stop)?;
                self.clear_dpb_surfaces();
                self.session = None;
            }
            self.session = Some(VideoSession::new(w, h, bd)?);
            Ok(())
        }

        fn alloc_surface(&mut self, stop: &dyn enough::Stop) -> Result<VaSurfaceId, BackendError> {
            self.evict_unneeded_dpb();
            if let Some(surface) = self.session.as_mut().and_then(|s| s.free_surfaces.pop()) {
                return Ok(surface);
            }
            // Try bumping output frames to free non-reference surfaces.
            while self.bump_one(stop)? {
                if let Some(surface) = self.session.as_mut().and_then(|s| s.free_surfaces.pop()) {
                    return Ok(surface);
                }
            }
            Err(BackendError::Decode(
                "VA-API DPB surface pool exhausted".into(),
            ))
        }

        fn push_slice_nal(
            &mut self,
            nal_bytes: &[u8],
            tag: u64,
            stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            let pps_id = peek_slice_pps_id(nal_bytes)?;
            let pps = self
                .pps_map
                .get(&pps_id)
                .cloned()
                .ok_or_else(|| BackendError::Decode(format!("missing PPS {pps_id}")))?;
            let sps = self
                .sps_map
                .get(&pps.sps_id)
                .cloned()
                .ok_or_else(|| BackendError::Decode(format!("missing SPS {}", pps.sps_id)))?;

            let mut header = parse_video_slice(nal_bytes, &sps, &pps)?;

            if header.first_slice_segment_in_pic {
                // Submit the previous picture before advancing DPB/POC state.
                self.submit_pending_picture(stop)?;

                let nal_type = header.nal_type;
                if is_rasl(nal_type) && self.skip_rasl {
                    return Ok(());
                }
                if !is_rasl(nal_type) && !is_radl(nal_type) && !is_irap(nal_type) {
                    self.skip_rasl = false;
                }

                let no_rasl_output = is_idr(nal_type)
                    || is_bla(nal_type)
                    || (is_cra(nal_type) && (!self.seen_first_pic || self.after_eos));

                if is_irap(nal_type) && no_rasl_output {
                    if !header.no_output_of_prior_pics {
                        self.bump_all_to_ready(stop)?;
                    }
                    self.clear_dpb_surfaces();
                    self.cvs_id = self.cvs_id.saturating_add(1);
                    self.prev_poc_lsb = 0;
                    self.prev_poc_msb = 0;
                    self.skip_rasl = is_bla(nal_type) || is_cra(nal_type);
                }

                self.ensure_session(&sps, stop)?;
                self.seen_first_pic = true;
                self.after_eos = false;

                // Derive POC (H.265 8.3.1)
                let poc_bits = u32::from(sps.parsed.log2_max_pic_order_cnt_lsb_minus4) + 4;
                let max_poc_lsb = 1u32 << poc_bits;
                let poc_lsb = header.pic_order_cnt_lsb;
                let poc_msb = if is_irap(nal_type) && no_rasl_output {
                    0i32
                } else if poc_lsb < self.prev_poc_lsb
                    && (self.prev_poc_lsb - poc_lsb) >= (max_poc_lsb / 2)
                {
                    self.prev_poc_msb + max_poc_lsb as i32
                } else if poc_lsb > self.prev_poc_lsb
                    && (poc_lsb - self.prev_poc_lsb) > (max_poc_lsb / 2)
                {
                    self.prev_poc_msb - max_poc_lsb as i32
                } else {
                    self.prev_poc_msb
                };
                let curr_poc = poc_msb + poc_lsb as i32;

                if header.temporal_id == 0
                    && !is_rasl(nal_type)
                    && !is_radl(nal_type)
                    && !is_slnr(nal_type)
                {
                    self.prev_poc_lsb = poc_lsb;
                    self.prev_poc_msb = poc_msb;
                }

                // Build RPS classification & update DPB reference flags (H.265 8.3.2)
                let (va_refs, st_before_va, st_after_va, lt_curr_va) = if !is_idr(nal_type)
                    && !(is_irap(nal_type) && no_rasl_output)
                {
                    self.apply_rps_and_build_va_refs(&sps, &header, curr_poc, poc_msb, max_poc_lsb)
                } else {
                    (
                        [VaPictureHevc::INVALID; 15],
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )
                };

                self.evict_unneeded_dpb();

                // H.265 C.5.2.2: bump while DPB is full after RPS eviction
                let max_buffering = sps.max_dec_pic_buffering();
                while self.dpb.len() >= max_buffering
                    && self.dpb.iter().any(|s| s.needed_for_output)
                {
                    if !self.bump_one(stop)? {
                        break;
                    }
                }

                let surface = self.alloc_surface(stop)?;
                let ref_pic_list =
                    build_va_ref_pic_lists(&header, &st_before_va, &st_after_va, &lt_curr_va);

                let pending = PendingPicture {
                    surface,
                    cvs_id: self.cvs_id,
                    poc: curr_poc,
                    tag,
                    nal_type,
                    pic_output_flag: header.pic_output_flag,
                    sps,
                    pps,
                    va_refs,
                    st_rps_bits: header.st_rps_bits,
                    slices: vec![PendingSlice {
                        nal_bytes: nal_bytes.to_vec(),
                        header,
                        ref_pic_list,
                    }],
                };
                self.pending_pic = Some(pending);
            } else {
                // Continuation slice in the same picture.
                let Some(ref mut pic) = self.pending_pic else {
                    return Err(BackendError::Decode(
                        "continuation slice arrived with no active picture".into(),
                    ));
                };
                let ref_pic_list = if header.dependent_slice_segment {
                    // Inherit slice header parameters from preceding independent slice
                    if let Some(prev) = pic.slices.last() {
                        let data_byte_offset = header.data_byte_offset;
                        let header_ep_bytes = header.header_ep_bytes;
                        let addr = header.slice_segment_address;
                        let num_ep = header.num_entry_point_offsets;
                        header = prev.header.clone();
                        header.first_slice_segment_in_pic = false;
                        header.dependent_slice_segment = true;
                        header.slice_segment_address = addr;
                        header.data_byte_offset = data_byte_offset;
                        header.header_ep_bytes = header_ep_bytes;
                        header.num_entry_point_offsets = num_ep;
                        prev.ref_pic_list
                    } else {
                        [[0xFF; 15]; 2]
                    }
                } else {
                    // Independent continuation slice: build its RefPicList against pic.va_refs
                    build_va_ref_pic_lists_from_va_refs(&pic.sps, &header, pic.poc, &pic.va_refs)
                };
                pic.slices.push(PendingSlice {
                    nal_bytes: nal_bytes.to_vec(),
                    header,
                    ref_pic_list,
                });
            }

            Ok(())
        }

        /// Update DPB reference flags per H.265 8.3.2 and populate the 15-entry
        /// `VAPictureHEVC` array along with ordered `(va_ref_idx)` vectors for
        /// `StCurrBefore`, `StCurrAfter`, and `LtCurr`.
        fn apply_rps_and_build_va_refs(
            &mut self,
            sps: &VaSps,
            header: &VideoSliceHeader,
            curr_poc: i32,
            poc_msb: i32,
            max_poc_lsb: u32,
        ) -> ([VaPictureHevc; 15], Vec<u8>, Vec<u8>, Vec<u8>) {
            let mut st_curr_before_pocs = Vec::new();
            let mut st_curr_after_pocs = Vec::new();
            let mut st_foll_pocs = Vec::new();

            let active_rps = header
                .inline_short_term_rps
                .as_ref()
                .or_else(|| sps.short_term_rps.get(header.short_term_rps_idx as usize));

            if let Some(rps) = active_rps {
                for i in 0..rps.num_negative as usize {
                    let ref_poc = curr_poc + rps.delta_poc_s0[i];
                    if rps.used_s0[i] {
                        st_curr_before_pocs.push(ref_poc);
                    } else {
                        st_foll_pocs.push(ref_poc);
                    }
                }
                for i in 0..rps.num_positive as usize {
                    let ref_poc = curr_poc + rps.delta_poc_s1[i];
                    if rps.used_s1[i] {
                        st_curr_after_pocs.push(ref_poc);
                    } else {
                        st_foll_pocs.push(ref_poc);
                    }
                }
            }

            let find_dpb_poc = |dpb: &[DpbSlot], cvs_id: u64, poc: i32| -> Option<usize> {
                dpb.iter()
                    .position(|s| s.cvs_id == cvs_id && s.is_reference && s.poc == poc)
            };
            let find_dpb_lsb =
                |dpb: &[DpbSlot], cvs_id: u64, lsb: u32, max_lsb: u32| -> Option<usize> {
                    let mask = max_lsb.wrapping_sub(1);
                    dpb.iter().position(|s| {
                        s.cvs_id == cvs_id
                            && s.is_reference
                            && ((s.poc as u32) & mask) == (lsb & mask)
                    })
                };

            let mut lt_curr_slots = Vec::new();
            let mut lt_foll_slots = Vec::new();
            for lt in &header.long_term_refs {
                let slot = if lt.delta_poc_msb_present {
                    let target_poc = poc_msb
                        .wrapping_sub((lt.delta_poc_msb_cycle_lt.wrapping_mul(max_poc_lsb)) as i32)
                        .wrapping_add(lt.poc_lsb_lt as i32);
                    find_dpb_poc(&self.dpb, self.cvs_id, target_poc)
                } else {
                    find_dpb_lsb(&self.dpb, self.cvs_id, lt.poc_lsb_lt, max_poc_lsb)
                };
                if let Some(idx) = slot {
                    if lt.used_by_curr_pic_lt {
                        lt_curr_slots.push(idx);
                    } else {
                        lt_foll_slots.push(idx);
                    }
                }
            }

            let st_before_slots: Vec<usize> = st_curr_before_pocs
                .iter()
                .filter_map(|&p| find_dpb_poc(&self.dpb, self.cvs_id, p))
                .collect();
            let st_after_slots: Vec<usize> = st_curr_after_pocs
                .iter()
                .filter_map(|&p| find_dpb_poc(&self.dpb, self.cvs_id, p))
                .collect();
            let st_foll_slots: Vec<usize> = st_foll_pocs
                .iter()
                .filter_map(|&p| find_dpb_poc(&self.dpb, self.cvs_id, p))
                .collect();

            // Mark reference status on all DPB entries
            for (i, slot) in self.dpb.iter_mut().enumerate() {
                if lt_curr_slots.contains(&i) || lt_foll_slots.contains(&i) {
                    slot.is_reference = true;
                    slot.is_long_term = true;
                } else if st_before_slots.contains(&i)
                    || st_after_slots.contains(&i)
                    || st_foll_slots.contains(&i)
                {
                    slot.is_reference = true;
                    slot.is_long_term = false;
                } else {
                    slot.is_reference = false;
                    slot.is_long_term = false;
                }
            }

            // Populate VAPictureParameterBufferHEVC::ReferenceFrames[0..15]
            let mut va_refs = [VaPictureHevc::INVALID; 15];
            let mut va_count = 0usize;
            let mut add_va_ref = |slot_idx: usize, flags: u32| -> Option<u8> {
                if va_count >= 15 {
                    return None;
                }
                let slot = &self.dpb[slot_idx];
                let idx = va_count;
                va_refs[idx] = VaPictureHevc {
                    picture_id: slot.surface,
                    pic_order_cnt: slot.poc,
                    flags,
                    reserved: [0; 4],
                };
                va_count += 1;
                Some(idx as u8)
            };

            let mut st_before_va = Vec::with_capacity(st_before_slots.len());
            for s in st_before_slots {
                if let Some(vi) = add_va_ref(s, pic_hevc_flags::RPS_ST_CURR_BEFORE) {
                    st_before_va.push(vi);
                }
            }
            let mut st_after_va = Vec::with_capacity(st_after_slots.len());
            for s in st_after_slots {
                if let Some(vi) = add_va_ref(s, pic_hevc_flags::RPS_ST_CURR_AFTER) {
                    st_after_va.push(vi);
                }
            }
            let mut lt_curr_va = Vec::with_capacity(lt_curr_slots.len());
            for s in lt_curr_slots {
                if let Some(vi) = add_va_ref(
                    s,
                    pic_hevc_flags::LONG_TERM_REFERENCE | pic_hevc_flags::RPS_LT_CURR,
                ) {
                    lt_curr_va.push(vi);
                }
            }
            for s in st_foll_slots {
                let _ = add_va_ref(s, 0);
            }
            for s in lt_foll_slots {
                let _ = add_va_ref(s, pic_hevc_flags::LONG_TERM_REFERENCE);
            }

            (va_refs, st_before_va, st_after_va, lt_curr_va)
        }

        fn submit_pending_picture(&mut self, stop: &dyn enough::Stop) -> Result<(), BackendError> {
            let Some(pic) = self.pending_pic.take() else {
                return Ok(());
            };
            check_stop(stop)?;

            let submit_res = {
                let sess = self.session.as_ref().ok_or_else(|| {
                    BackendError::Decode("VA-API session missing at submit".into())
                })?;
                submit_picture_to_va(sess, &pic)
            };
            if let Err(e) = submit_res {
                if let Some(ref mut sess) = self.session {
                    sess.free_surfaces.push(pic.surface);
                }
                return Err(e);
            }

            // Insert submitted picture into DPB and run H.265 C.5.2.3 bumping
            if pic.pic_output_flag {
                for slot in &mut self.dpb {
                    if slot.needed_for_output {
                        slot.pic_latency_count = slot.pic_latency_count.saturating_add(1);
                    }
                }
            }

            let (visible_w, visible_h, crop_left, crop_top) = pic.sps.visible_geometry();
            self.dpb.push(DpbSlot {
                surface: pic.surface,
                cvs_id: pic.cvs_id,
                poc: pic.poc,
                tag: pic.tag,
                is_reference: true,
                is_long_term: false,
                needed_for_output: pic.pic_output_flag,
                pic_latency_count: 0,
                visible_w,
                visible_h,
                crop_left,
                crop_top,
                chroma_format_idc: pic.sps.parsed.chroma_format_idc,
                full_range: pic.sps.full_range,
                matrix_coeffs: pic.sps.matrix_coeffs,
                color_primaries: pic.sps.color_primaries,
                transfer_characteristics: pic.sps.transfer_characteristics,
            });

            let max_reorder = pic.sps.max_num_reorder_pics();
            let max_latency = pic.sps.max_latency_pictures();
            loop {
                let needed_count = self.dpb.iter().filter(|s| s.needed_for_output).count();
                let latency_hit = max_latency.is_some_and(|ml| {
                    self.dpb
                        .iter()
                        .any(|s| s.needed_for_output && s.pic_latency_count >= ml)
                });
                if needed_count <= max_reorder && !latency_hit {
                    break;
                }
                if !self.bump_one(stop)? {
                    break;
                }
            }

            Ok(())
        }
    }

    fn check_stop(stop: &dyn enough::Stop) -> Result<(), BackendError> {
        if stop.should_stop() {
            return Err(BackendError::Cancelled);
        }
        Ok(())
    }

    fn build_va_ref_pic_lists(
        header: &VideoSliceHeader,
        st_before: &[u8],
        st_after: &[u8],
        lt_curr: &[u8],
    ) -> [[u8; 15]; 2] {
        let mut out = [[0xFFu8; 15]; 2];
        if header.slice_type == 2 {
            return out;
        }

        // L0 temp: StCurrBefore, StCurrAfter, LtCurr
        let mut temp_l0 = Vec::with_capacity(16);
        temp_l0.extend_from_slice(st_before);
        temp_l0.extend_from_slice(st_after);
        temp_l0.extend_from_slice(lt_curr);
        apply_va_list(
            &mut out[0],
            &temp_l0,
            header.num_ref_idx_l0_active as usize,
            header.ref_pic_list_mod_flag[0],
            &header.ref_pic_list_mod[0],
        );

        // L1 temp (B-slices): StCurrAfter, StCurrBefore, LtCurr
        if header.slice_type == 0 {
            let mut temp_l1 = Vec::with_capacity(16);
            temp_l1.extend_from_slice(st_after);
            temp_l1.extend_from_slice(st_before);
            temp_l1.extend_from_slice(lt_curr);
            apply_va_list(
                &mut out[1],
                &temp_l1,
                header.num_ref_idx_l1_active as usize,
                header.ref_pic_list_mod_flag[1],
                &header.ref_pic_list_mod[1],
            );
        }
        out
    }

    fn build_va_ref_pic_lists_from_va_refs(
        sps: &VaSps,
        header: &VideoSliceHeader,
        curr_poc: i32,
        va_refs: &[VaPictureHevc; 15],
    ) -> [[u8; 15]; 2] {
        let mut st_before = Vec::new();
        let mut st_after = Vec::new();
        let mut lt_curr = Vec::new();

        let find_va = |poc: i32, lt: bool| -> Option<u8> {
            va_refs.iter().enumerate().find_map(|(i, r)| {
                let valid = (r.flags & pic_hevc_flags::INVALID) == 0;
                let is_lt = (r.flags & pic_hevc_flags::LONG_TERM_REFERENCE) != 0;
                (valid && is_lt == lt && r.pic_order_cnt == poc).then_some(i as u8)
            })
        };

        let active_rps = header
            .inline_short_term_rps
            .as_ref()
            .or_else(|| sps.short_term_rps.get(header.short_term_rps_idx as usize));
        if let Some(rps) = active_rps {
            for i in 0..rps.num_negative as usize {
                if rps.used_s0[i]
                    && let Some(vi) = find_va(curr_poc + rps.delta_poc_s0[i], false)
                {
                    st_before.push(vi);
                }
            }
            for i in 0..rps.num_positive as usize {
                if rps.used_s1[i]
                    && let Some(vi) = find_va(curr_poc + rps.delta_poc_s1[i], false)
                {
                    st_after.push(vi);
                }
            }
        }
        for (i, r) in va_refs.iter().enumerate() {
            if (r.flags & pic_hevc_flags::INVALID) == 0
                && (r.flags & pic_hevc_flags::RPS_LT_CURR) != 0
            {
                lt_curr.push(i as u8);
            }
        }
        build_va_ref_pic_lists(header, &st_before, &st_after, &lt_curr)
    }

    fn apply_va_list(
        dst: &mut [u8; 15],
        temp: &[u8],
        active: usize,
        mod_flag: bool,
        mod_table: &[u8; 15],
    ) {
        if temp.is_empty() {
            return;
        }
        let n = active.min(15);
        if mod_flag {
            for i in 0..n {
                let idx = mod_table[i] as usize;
                if idx < temp.len() {
                    dst[i] = temp[idx];
                }
            }
        } else {
            for (i, slot) in dst.iter_mut().enumerate().take(n) {
                *slot = temp[i % temp.len()];
            }
        }
    }

    fn populate_uniform_tiles(pic: &mut VaPictureParameterBufferHevc, sps: &VaSps, pps: &VaPps) {
        if !pps.parsed.tiles_enabled_flag || !pps.parsed.uniform_spacing_flag {
            return;
        }
        let ctb_log2 = u32::from(sps.parsed.log2_min_luma_coding_block_size_minus3)
            + 3
            + u32::from(sps.parsed.log2_diff_max_min_luma_coding_block_size);
        let ctb_size = 1u32 << ctb_log2;
        let pic_w_ctbs = sps.parsed.pic_width_in_luma_samples.div_ceil(ctb_size);
        let pic_h_ctbs = sps.parsed.pic_height_in_luma_samples.div_ceil(ctb_size);

        let cols = usize::from(pps.parsed.num_tile_columns_minus1) + 1;
        for i in 0..cols.min(pic.column_width_minus1.len()) {
            let start = (i as u32 * pic_w_ctbs) / cols as u32;
            let end = ((i as u32 + 1) * pic_w_ctbs) / cols as u32;
            pic.column_width_minus1[i] = end.saturating_sub(start).saturating_sub(1) as u16;
        }
        let rows = usize::from(pps.parsed.num_tile_rows_minus1) + 1;
        for i in 0..rows.min(pic.row_height_minus1.len()) {
            let start = (i as u32 * pic_h_ctbs) / rows as u32;
            let end = ((i as u32 + 1) * pic_h_ctbs) / rows as u32;
            pic.row_height_minus1[i] = end.saturating_sub(start).saturating_sub(1) as u16;
        }
    }

    fn submit_picture_to_va(sess: &VideoSession, pic: &PendingPicture) -> Result<(), BackendError> {
        let mut buffers = BufferGuard::new(sess);

        let mut pp = from_sps_pps(&pic.sps.parsed, Some(&pic.pps.parsed));
        populate_uniform_tiles(&mut pp, &pic.sps, &pic.pps);
        pp.CurrPic = VaPictureHevc {
            picture_id: pic.surface,
            pic_order_cnt: pic.poc,
            flags: 0,
            reserved: [0; 4],
        };
        pp.ReferenceFrames = pic.va_refs;
        pp.st_rps_bits = pic.st_rps_bits;

        if is_irap(pic.nal_type) {
            pp.slice_parsing_fields |= slice_parsing_fields::RAP_PIC_FLAG;
        }
        if is_idr(pic.nal_type) {
            pp.slice_parsing_fields |= slice_parsing_fields::IDR_PIC_FLAG;
        }
        if pic.slices.iter().all(|s| s.header.slice_type == 2) {
            pp.slice_parsing_fields |= slice_parsing_fields::INTRA_PIC_FLAG;
        }

        buffers.push(VaBufferType::PictureParameterBufferType, &pp)?;

        if pic.sps.parsed.scaling_list_enabled_flag {
            let iq = build_iq_matrix(&pic.sps.parsed, Some(&pic.pps.parsed));
            buffers.push(VaBufferType::IQMatrixBufferType, &iq)?;
        }

        let last_idx = pic.slices.len().saturating_sub(1);
        for (idx, sl) in pic.slices.iter().enumerate() {
            let slice_len = u32::try_from(sl.nal_bytes.len())
                .map_err(|_| BackendError::Decode("VA-API slice exceeds 32-bit size".into()))?;
            let sp = build_video_slice_param(sl, slice_len, idx == last_idx);
            buffers.push(VaBufferType::SliceParameterBufferType, &sp)?;
            buffers.push(VaBufferType::SliceDataBufferType, sl.nal_bytes.as_slice())?;
        }

        let s = &sess.va.sym;
        let display = sess.va.handle;
        let ctx = sess.context;

        let status = unsafe { (s.va_begin_picture)(display, ctx, pic.surface) };
        if status != VA_STATUS_SUCCESS {
            return Err(BackendError::Decode(format!("vaBeginPicture: {status}")));
        }
        let render_status = unsafe {
            (s.va_render_picture)(
                display,
                ctx,
                buffers.ids.as_mut_ptr(),
                buffers.ids.len() as c_int,
            )
        };
        let end_status = unsafe { (s.va_end_picture)(display, ctx) };
        if render_status != VA_STATUS_SUCCESS {
            return Err(BackendError::Decode(format!(
                "vaRenderPicture: {render_status}"
            )));
        }
        if end_status != VA_STATUS_SUCCESS {
            return Err(BackendError::Decode(format!("vaEndPicture: {end_status}")));
        }
        Ok(())
    }

    fn build_video_slice_param(
        sl: &PendingSlice,
        slice_nal_len: u32,
        is_last: bool,
    ) -> VaSliceParameterBufferHevc {
        let h = &sl.header;
        let mut p = VaSliceParameterBufferHevc::default();
        p.slice_data_size = slice_nal_len;
        p.slice_data_offset = 0;
        p.slice_data_flag = 0; // VA_SLICE_DATA_FLAG_ALL
        p.slice_data_byte_offset = h.data_byte_offset;
        p.slice_segment_address = h.slice_segment_address;
        p.RefPicList = sl.ref_pic_list;

        use crate::ffi::slice_flags::*;
        let mut flags = 0u32;
        if is_last {
            flags |= LAST_SLICE_OF_PIC;
        }
        if h.dependent_slice_segment {
            flags |= DEPENDENT_SLICE_SEGMENT_FLAG;
        }
        flags |= (u32::from(h.slice_type) & SLICE_TYPE_MASK) << SLICE_TYPE_SHIFT;
        flags |= (u32::from(h.colour_plane_id) & COLOR_PLANE_ID_MASK) << COLOR_PLANE_ID_SHIFT;
        if h.sao_luma {
            flags |= SLICE_SAO_LUMA_FLAG;
        }
        if h.sao_chroma {
            flags |= SLICE_SAO_CHROMA_FLAG;
        }
        if h.mvd_l1_zero {
            flags |= MVD_L1_ZERO_FLAG;
        }
        if h.cabac_init {
            flags |= CABAC_INIT_FLAG;
        }
        if h.temporal_mvp_enabled {
            flags |= SLICE_TEMPORAL_MVP_ENABLED_FLAG;
        }
        if h.deblocking_disabled {
            flags |= SLICE_DEBLOCKING_FILTER_DISABLED_FLAG;
        }
        if h.collocated_from_l0 {
            flags |= COLLOCATED_FROM_L0_FLAG;
        }
        if h.loop_filter_across_slices {
            flags |= SLICE_LOOP_FILTER_ACROSS_SLICES_ENABLED_FLAG;
        }
        p.LongSliceFlags = flags;

        p.collocated_ref_idx = if h.temporal_mvp_enabled && h.slice_type != 2 {
            h.collocated_ref_idx
        } else {
            0xFF
        };
        p.num_ref_idx_l0_active_minus1 = if h.slice_type != 2 {
            h.num_ref_idx_l0_active.saturating_sub(1)
        } else {
            0
        };
        p.num_ref_idx_l1_active_minus1 = if h.slice_type == 0 {
            h.num_ref_idx_l1_active.saturating_sub(1)
        } else {
            0
        };
        p.slice_qp_delta = h.slice_qp_delta;
        p.slice_cb_qp_offset = h.slice_cb_qp_offset;
        p.slice_cr_qp_offset = h.slice_cr_qp_offset;
        p.slice_beta_offset_div2 = h.beta_offset_div2;
        p.slice_tc_offset_div2 = h.tc_offset_div2;

        if let Some(ref wt) = h.pred_weight_table {
            p.luma_log2_weight_denom = wt.luma_log2_weight_denom;
            p.delta_chroma_log2_weight_denom = wt.delta_chroma_log2_weight_denom;
            p.delta_luma_weight_l0 = wt.delta_luma_weight_l0;
            p.luma_offset_l0 = wt.luma_offset_l0;
            p.delta_chroma_weight_l0 = wt.delta_chroma_weight_l0;
            p.ChromaOffsetL0 = wt.chroma_offset_l0;
            p.delta_luma_weight_l1 = wt.delta_luma_weight_l1;
            p.luma_offset_l1 = wt.luma_offset_l1;
            p.delta_chroma_weight_l1 = wt.delta_chroma_weight_l1;
            p.ChromaOffsetL1 = wt.chroma_offset_l1;
        }

        p.five_minus_max_num_merge_cand = h.five_minus_max_num_merge_cand;
        p.num_entry_point_offsets = h.num_entry_point_offsets;
        p.slice_data_num_emu_prevn_bytes = h.header_ep_bytes;
        p
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use heic_core::BackendError;

    use super::VaApiVideoFrame;

    /// Stub VA-API multi-frame HEVC video decoder on non-Linux targets.
    #[derive(Default)]
    pub struct VaApiVideoDecoder;

    impl VaApiVideoDecoder {
        /// Create a new VA-API video decoder stub.
        #[must_use]
        pub fn new() -> Self {
            Self
        }

        /// Always `false` on non-Linux targets.
        #[must_use]
        pub fn is_available() -> bool {
            false
        }

        /// Returns [`BackendError::Unavailable`] on non-Linux targets.
        pub fn push_nal(
            &mut self,
            _nal_bytes: &[u8],
            _tag: u64,
            _stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            Err(BackendError::Unavailable(
                "heic-backend-vaapi: not compiled for this target",
            ))
        }

        /// Returns [`BackendError::Unavailable`] on non-Linux targets.
        pub fn push_access_unit(
            &mut self,
            _au_bytes: &[u8],
            _length_size: Option<u8>,
            _tag: u64,
            _stop: &dyn enough::Stop,
        ) -> Result<(), BackendError> {
            Err(BackendError::Unavailable(
                "heic-backend-vaapi: not compiled for this target",
            ))
        }

        /// Always returns `None` on non-Linux targets.
        pub fn next_frame(&mut self) -> Option<VaApiVideoFrame> {
            None
        }

        /// Returns [`BackendError::Unavailable`] on non-Linux targets.
        pub fn flush(
            &mut self,
            _stop: &dyn enough::Stop,
        ) -> Result<Vec<VaApiVideoFrame>, BackendError> {
            Err(BackendError::Unavailable(
                "heic-backend-vaapi: not compiled for this target",
            ))
        }

        /// No-op on non-Linux targets.
        pub fn reset(&mut self) {}

        /// Returns [`BackendError::Unavailable`] on non-Linux targets.
        pub fn decode_annex_b(
            &mut self,
            _data: &[u8],
            _stop: &dyn enough::Stop,
        ) -> Result<Vec<VaApiVideoFrame>, BackendError> {
            Err(BackendError::Unavailable(
                "heic-backend-vaapi: not compiled for this target",
            ))
        }
    }
}

pub use imp::VaApiVideoDecoder;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use heic_core::BackendError;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CancelFlag(AtomicBool);
    impl enough::Stop for CancelFlag {
        fn check(&self) -> Result<(), enough::StopReason> {
            if self.0.load(Ordering::Relaxed) {
                Err(enough::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }

    fn has_ffmpeg_x265() -> bool {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libx265")
            })
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .expect("HOME env var");
            let dir = home
                .join("tmp")
                .join(format!("{prefix}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create ~/tmp test dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Generate an Annex B HEVC bitstream + ffmpeg raw YUV reference in `dir`.
    fn gen_clip(
        dir: &std::path::Path,
        name: &str,
        size: &str,
        duration_sec: u32,
        x265_params: &str,
        pix_fmt: &str,
        vf: Option<&str>,
    ) -> (Vec<u8>, Vec<u8>) {
        let bit_path = dir.join(format!("{name}.265"));
        let yuv_path = dir.join(format!("{name}.yuv"));

        let mut src = format!("testsrc2=size={size}:rate=24:duration={duration_sec}");
        if let Some(filter) = vf {
            src.push(',');
            src.push_str(filter);
        }

        let st1 = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &src,
                "-c:v",
                "libx265",
                "-x265-params",
                x265_params,
                "-pix_fmt",
                pix_fmt,
            ])
            .arg(&bit_path)
            .status()
            .expect("run ffmpeg encode");
        assert!(st1.success(), "ffmpeg encode failed for {name}");

        let st2 = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&bit_path)
            .args(["-f", "rawvideo", "-pix_fmt", pix_fmt])
            .arg(&yuv_path)
            .status()
            .expect("run ffmpeg decode");
        assert!(st2.success(), "ffmpeg decode failed for {name}");

        let bit = std::fs::read(&bit_path).expect("read bit");
        let yuv = std::fs::read(&yuv_path).expect("read yuv");
        (bit, yuv)
    }

    fn verify_frames_byte_exact(
        label: &str,
        frames: &[VaApiVideoFrame],
        ref_yuv: &[u8],
        expected_frames: usize,
        w: usize,
        h: usize,
        bit_depth: u8,
    ) {
        assert_eq!(
            frames.len(),
            expected_frames,
            "{label}: frame count mismatch"
        );
        let bytes_per = if bit_depth > 8 { 2 } else { 1 };
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let y_bytes = w * h * bytes_per;
        let c_bytes = cw * ch * bytes_per;
        let frame_bytes = y_bytes + 2 * c_bytes;
        assert_eq!(
            ref_yuv.len(),
            expected_frames * frame_bytes,
            "{label}: reference YUV byte length mismatch"
        );

        for (fi, vf) in frames.iter().enumerate() {
            let f = &vf.frame;
            assert_eq!(f.width as usize, w, "{label} frame {fi} width");
            assert_eq!(f.height as usize, h, "{label} frame {fi} height");
            assert_eq!(f.bit_depth, bit_depth, "{label} frame {fi} bit_depth");

            let base = fi * frame_bytes;
            let planes: [(&str, &[u16], &[u8]); 3] = [
                ("Y", &f.y_plane, &ref_yuv[base..base + y_bytes]),
                (
                    "Cb",
                    &f.cb_plane,
                    &ref_yuv[base + y_bytes..base + y_bytes + c_bytes],
                ),
                (
                    "Cr",
                    &f.cr_plane,
                    &ref_yuv[base + y_bytes + c_bytes..base + frame_bytes],
                ),
            ];
            for (pname, ours, refp) in planes {
                let mut diffs = 0usize;
                let mut max_diff = 0i32;
                let mut first = None;
                for (i, &o) in ours.iter().enumerate() {
                    let e = if bytes_per == 2 {
                        u16::from_le_bytes([refp[2 * i], refp[2 * i + 1]])
                    } else {
                        u16::from(refp[i])
                    };
                    if o != e {
                        diffs += 1;
                        max_diff = max_diff.max((i32::from(o) - i32::from(e)).abs());
                        if first.is_none() {
                            first = Some((i, o, e));
                        }
                    }
                }
                assert_eq!(
                    diffs,
                    0,
                    "{label} frame {fi} (poc={}) {pname}: {diffs}/{} samples differ, max |diff|={max_diff}, first={first:?}",
                    vf.poc,
                    ours.len()
                );
            }
        }
    }

    #[test]
    fn vaapi_video_live_decode_8bit_and_10bit() {
        if std::env::var_os("HEIC_VAAPI_HW").is_none() {
            eprintln!("HEIC_VAAPI_HW not set: skipping live VA-API video test");
            return;
        }
        assert!(
            VaApiVideoDecoder::is_available(),
            "HEIC_VAAPI_HW is set, expected live VA-API HEVC device"
        );
        if !has_ffmpeg_x265() {
            panic!("ffmpeg with libx265 required for live VA-API video test");
        }

        let tmp = TempDir::new("heic-vaapi-video-tests");
        let mut dec = VaApiVideoDecoder::new();

        // 1. 8-bit Main: All-Intra, P ref=1/2/3, B-frames (x265 default), 3-IDR closed, open-GOP CRA, weighted pred
        let cases_8bit = [
            (
                "va_all_intra",
                "640x360",
                1,
                "keyint=1:log-level=none",
                None,
                24,
            ),
            (
                "va_p_ref1",
                "640x360",
                1,
                "bframes=0:ref=1:log-level=none",
                None,
                24,
            ),
            (
                "va_p_ref2",
                "640x360",
                1,
                "bframes=0:ref=2:log-level=none",
                None,
                24,
            ),
            (
                "va_p_ref3",
                "640x360",
                1,
                "bframes=0:ref=3:log-level=none",
                None,
                24,
            ),
            ("va_b_default", "640x360", 1, "log-level=none", None, 24),
            (
                "va_multi_idr_closed",
                "640x360",
                2,
                "keyint=16:min-keyint=16:scenecut=0:open-gop=0:log-level=none",
                None,
                48,
            ),
            (
                "va_open_gop_cra",
                "640x360",
                2,
                "keyint=16:min-keyint=16:scenecut=0:log-level=none",
                None,
                48,
            ),
            (
                "va_fade_wb",
                "320x180",
                2,
                "bframes=4:ref=3:weightp=1:weightb=1:log-level=none",
                Some("fade=t=in:st=0:d=1,fade=t=out:st=1:d=1"),
                48,
            ),
        ];

        for (name, size, dur, params, vf, expected) in cases_8bit {
            let (w_str, h_str) = size.split_once('x').unwrap();
            let w: usize = w_str.parse().unwrap();
            let h: usize = h_str.parse().unwrap();
            let (bit, yuv) = gen_clip(&tmp.0, name, size, dur, params, "yuv420p", vf);
            let frames = dec
                .decode_annex_b(&bit, &enough::Unstoppable)
                .unwrap_or_else(|e| panic!("VA-API decode failed for {name}: {e}"));
            verify_frames_byte_exact(name, &frames, &yuv, expected, w, h, 8);
            eprintln!("VA-API LIVE EXACT: {name} ({expected} frames {w}x{h} 8-bit)");
        }

        // 2. 10-bit Main10 (P010 readback) with B-frames
        let (bit10, yuv10) = gen_clip(
            &tmp.0,
            "va_main10_b",
            "640x360",
            1,
            "log-level=none",
            "yuv420p10le",
            None,
        );
        let frames10 = dec
            .decode_annex_b(&bit10, &enough::Unstoppable)
            .expect("VA-API 10-bit Main10 decode");
        verify_frames_byte_exact("va_main10_b", &frames10, &yuv10, 24, 640, 360, 10);
        eprintln!("VA-API LIVE EXACT: va_main10_b (24 frames 640x360 10-bit Main10 P010)");

        // 3. Streaming push_nal with PTS tag preservation, reset(), and cancellation
        let (bit_b, yuv_b) = gen_clip(
            &tmp.0,
            "va_stream_b",
            "320x180",
            1,
            "bframes=4:ref=3:log-level=none",
            "yuv420p",
            None,
        );
        let nals = crate::video_parse::split_annex_b(&bit_b);

        // First push half the stream, then reset() and decode the full stream cleanly.
        for nal in nals.iter().take(nals.len() / 2) {
            dec.push_nal(nal, 999, &enough::Unstoppable).unwrap();
        }
        dec.reset();
        assert!(dec.next_frame().is_none());

        // Decode full stream via hvcC 4-byte length-prefixed push_access_unit with per-NAL tags
        let mut collected = Vec::new();
        let mut pic_idx = 0u64;
        for nal in &nals {
            let nal_type = (nal[0] >> 1) & 0x3F;
            let is_vcl = crate::video_parse::is_vcl(nal_type);
            let tag = if is_vcl {
                pic_idx += 1;
                1000 + pic_idx
            } else {
                0
            };
            let mut hvcc = Vec::with_capacity(4 + nal.len());
            hvcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            hvcc.extend_from_slice(nal);
            dec.push_access_unit(&hvcc, Some(4), tag, &enough::Unstoppable)
                .unwrap();
            while let Some(f) = dec.next_frame() {
                collected.push(f);
            }
        }
        collected.extend(dec.flush(&enough::Unstoppable).unwrap());
        verify_frames_byte_exact("va_stream_b", &collected, &yuv_b, 24, 320, 180, 8);
        // Every frame must have a distinct non-zero tag in 1001..=1024 and monotonic POC 0..24
        let pocs: Vec<i32> = collected.iter().map(|f| f.poc).collect();
        let expected_pocs: Vec<i32> = (0..24).collect();
        assert_eq!(pocs, expected_pocs);
        let mut tags: Vec<u64> = collected.iter().map(|f| f.tag).collect();
        tags.sort_unstable();
        let expected_tags: Vec<u64> = (1001..=1024).collect();
        assert_eq!(tags, expected_tags);

        // Cancellation check
        let cancel = CancelFlag(AtomicBool::new(true));
        let err = dec
            .decode_annex_b(&bit_b, &cancel)
            .expect_err("pre-cancelled Stop must fail");
        assert!(matches!(err, BackendError::Cancelled), "got {err:?}");
    }
}
