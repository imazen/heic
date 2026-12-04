//! VA-API runtime HEVC decode path.
//!
//! Owns the per-stream libva resources (`VADisplay`, `VAConfig`,
//! `VAContext`, output `VASurface`) and drives the per-frame
//! `vaBeginPicture` → `vaRenderPicture` × N → `vaEndPicture` →
//! `vaSyncSurface` → `vaDeriveImage` → `vaMapBuffer` → unpack
//! sequence.
//!
//! Display backend selection mirrors `probe.rs`: DRM render nodes
//! first (bare-metal Linux + VMs with `/dev/dri`), X11 fallback
//! second (WSL2 via WSLg). The libva driver behind the display
//! does the actual hardware decode through CUDA NVDEC,
//! D3D12 VideoDecode, Intel iHD, AMD VCN, etc. — this module
//! doesn't care which.
//!
//! Per-tile teardown reuses the cached session when the next
//! tile shares dimensions + bit-depth. For HEIC grids that means
//! ONE `vaCreateConfig`/`vaCreateContext`/`vaCreateSurfaces` per
//! image; subsequent tiles are just buffer-create + submit.

#![cfg(target_os = "linux")]
// libloading + libva FFI: each call site has the same shape of
// "valid display + valid handle returned by libva; call its
// documented teardown". Per-block SAFETY comments would balloon
// the file to ~1.5x its size; the module-level rationale here
// applies to every `unsafe` block below.
#![allow(clippy::undocumented_unsafe_blocks)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::field_reassign_with_default)] // VASliceParameter has 25+ fields
#![allow(clippy::type_complexity)] // libva fn types are intrinsically big

use std::ffi::{c_int, c_uint, c_void};
use std::vec;
use std::vec::Vec;

use heic_core::{BackendError, DecodedFrame, HvccParams};

use crate::ffi::*;
use crate::probe::Display;
use crate::slice;
use crate::va_hevc::from_sps_pps;

/// Cached per-stream libva resources.
pub(crate) struct Session {
    va: Display,
    pub(crate) config: VaConfigId,
    pub(crate) context: VaContextId,
    pub(crate) surface: VaSurfaceId,
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    pub(crate) bit_depth: u8,
}

// SAFETY: VADisplay + libva resources are documented thread-safe
// under per-display serialization. The struct holds no Rust-side
// shared mutability beyond what the FFI symbols carry.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: each handle is one we got from libva (or null/
        // INVALID), and the corresponding destroy / terminate
        // function is the documented teardown.
        unsafe {
            if self.context != VA_INVALID_ID {
                let _ = (self.va.sym.va_destroy_context)(self.va.handle, self.context);
            }
            if self.surface != VA_INVALID_SURFACE {
                let mut s = self.surface;
                let _ = (self.va.sym.va_destroy_surfaces)(self.va.handle, &mut s, 1);
            }
            if self.config != VA_INVALID_ID {
                let _ = (self.va.sym.va_destroy_config)(self.va.handle, self.config);
            }
        }
    }
}

impl Session {
    /// Build a session for the given coded dimensions + bit depth.
    /// Returns `Unavailable` if no usable VADisplay backend is found
    /// (no DRM + no X11), or `Decode` for libva errors.
    pub(crate) fn new(coded_w: u32, coded_h: u32, bit_depth: u8) -> Result<Self, BackendError> {
        let (profile, rt_format) = if bit_depth >= 10 {
            (VA_PROFILE_HEVC_MAIN_10, VA_RT_FORMAT_YUV420_10)
        } else {
            (VA_PROFILE_HEVC_MAIN, VA_RT_FORMAT_YUV420)
        };
        let va = Display::open(&[(profile, rt_format)]).ok_or(BackendError::Unavailable(
            "no VA-API display supports the requested HEVC decode profile",
        ))?;

        // Construct the Session struct UP-FRONT with sentinel handles
        // (`VA_INVALID_ID` / `VA_INVALID_SURFACE`). Each subsequent
        // libva call writes its handle into the corresponding field.
        // If any step fails, `?` returns and `session` goes out of
        // scope → Drop runs → every successfully-created handle gets
        // destroyed in the right order. Previously, half-built state
        // (e.g., a successful `vaCreateConfig` followed by a failed
        // `vaCreateSurfaces`) leaked because the local variables
        // weren't yet captured in a struct with a Drop impl.
        let mut session = Session {
            va,
            config: VA_INVALID_ID,
            context: VA_INVALID_ID,
            surface: VA_INVALID_SURFACE,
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

        // vaCreateSurfaces — single surface sized to the coded dims.
        // SAFETY: standard vaCreateSurfaces signature.
        let status = unsafe {
            (session.va.sym.va_create_surfaces)(
                session.va.handle,
                rt_format,
                coded_w,
                coded_h,
                &mut session.surface,
                1,
                core::ptr::null_mut(),
                0,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(BackendError::Decode(format!(
                "vaCreateSurfaces: status {status}"
            )));
        }

        // vaCreateContext — bound to the surface as the render target.
        // SAFETY: standard vaCreateContext signature.
        let status = unsafe {
            (session.va.sym.va_create_context)(
                session.va.handle,
                session.config,
                coded_w as c_int,
                coded_h as c_int,
                VA_PROGRESSIVE,
                &mut session.surface,
                1,
                &mut session.context,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(BackendError::Decode(format!(
                "vaCreateContext: status {status}"
            )));
        }

        Ok(session)
    }

    pub(crate) fn matches(&self, w: u32, h: u32, bd: u8) -> bool {
        self.coded_width == w && self.coded_height == h && self.bit_depth == bd
    }
}

/// Per-frame decode. Builds and submits the picture / IQ-matrix /
/// slice-parameter / slice-data buffers, syncs the surface, and
/// reads back planar `u16` YCbCr planes.
pub(crate) fn decode_one_frame(
    session: &Session,
    config: &HvccParams<'_>,
    image_data: &[u8],
) -> Result<DecodedFrame, BackendError> {
    let sps = config
        .sps
        .ok_or_else(|| BackendError::Decode("HvccParams.sps is None — parser didn't run".into()))?;

    // 1. Extract the VCL slice NAL from the hvcC payload and parse its
    //    header for the data byte offset libva needs.
    let slice_nal = first_vcl_nal(image_data, config.length_size)?;
    let slice_info = slice::parse_slice(slice_nal, sps, config.pps.unwrap_or(&Default::default()))
        .map_err(|e| BackendError::Decode(format!("slice header parse: {e:?}")))?;

    // 2. Build the picture / iq / slice / data buffers, render them.
    // SAFETY: every call below uses sym pointers loaded from libva and
    // session handles created by Session::new (validated to be
    // non-INVALID).
    let s = &session.va.sym;
    let display = session.va.handle;
    let ctx = session.context;
    let surface = session.surface;

    let mut buffers = PictureBuffers::new(s, display, ctx);
    let mut picture = from_sps_pps(sps, config.pps);
    picture.CurrPic.picture_id = surface;
    picture.CurrPic.pic_order_cnt = 0;
    buffers.push(VaBufferType::PictureParameterBufferType, &picture)?;

    if sps.scaling_list_enabled_flag {
        let iq = build_iq_matrix(sps, config.pps);
        buffers.push(VaBufferType::IQMatrixBufferType, &iq)?;
    }

    let slice_nal_len = u32::try_from(slice_nal.len())
        .map_err(|_| BackendError::Decode("VA-API slice exceeds 32-bit size".into()))?;
    let slice_param = build_slice_param(sps, &slice_info, slice_nal_len);
    buffers.push(VaBufferType::SliceParameterBufferType, &slice_param)?;
    buffers.push(VaBufferType::SliceDataBufferType, slice_nal)?;

    let status = unsafe { (s.va_begin_picture)(display, ctx, surface) };
    if status != VA_STATUS_SUCCESS {
        return Err(BackendError::Decode(format!("vaBeginPicture: {status}")));
    }
    let render_status = unsafe {
        (s.va_render_picture)(display, ctx, buffers.ids.as_mut_ptr(), buffers.len as c_int)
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
    drop(buffers);

    // 3. Wait for the surface to finish.
    // SAFETY: surface is valid; vaSyncSurface blocks until decode done.
    let status = unsafe { (s.va_sync_surface)(display, surface) };
    if status != VA_STATUS_SUCCESS {
        return Err(BackendError::Decode(format!("vaSyncSurface: {status}")));
    }

    // 4. vaDeriveImage + vaMapBuffer to read back the pixels.
    let mut image: VaImage = VaImage::default();
    // SAFETY: standard vaDeriveImage signature.
    let status = unsafe { (s.va_derive_image)(display, surface, &mut image) };
    if status != VA_STATUS_SUCCESS {
        return Err(BackendError::Decode(format!("vaDeriveImage: {status}")));
    }

    let mut mapped: *mut c_void = core::ptr::null_mut();
    // SAFETY: image.buf is valid after derive.
    let status = unsafe { (s.va_map_buffer)(display, image.buf, &mut mapped) };
    if status != VA_STATUS_SUCCESS {
        let _ = unsafe { (s.va_destroy_image)(display, image.image_id) };
        return Err(BackendError::Decode(format!("vaMapBuffer: {status}")));
    }

    let planes = unpack_planes(&image, mapped.cast(), config);

    // SAFETY: paired unmap + destroy.
    let _ = unsafe { (s.va_unmap_buffer)(display, image.buf) };
    let _ = unsafe { (s.va_destroy_image)(display, image.image_id) };

    let (y_plane, cb_plane, cr_plane) = planes?;
    Ok(DecodedFrame {
        width: config.width,
        height: config.height,
        y_plane,
        cb_plane,
        cr_plane,
        bit_depth: session.bit_depth,
        chroma_format: config.chroma_format_idc,
        crop_left: 0,
        crop_right: 0,
        crop_top: 0,
        crop_bottom: 0,
        alpha_plane: None,
        alpha_bit_depth: None,
        full_range: config.full_range,
        matrix_coeffs: config.matrix_coeffs,
        color_primaries: config.color_primaries,
        transfer_characteristics: config.transfer_characteristics,
        deblock_flags: Vec::new(),
        deblock_stride: 0,
        qp_map: Vec::new(),
    })
}

fn first_vcl_nal(data: &[u8], length_size: u8) -> Result<&[u8], BackendError> {
    let ls = length_size as usize;
    let mut i = 0;
    while i + ls <= data.len() {
        let mut nal_len = 0usize;
        for &b in &data[i..i + ls] {
            nal_len = (nal_len << 8) | b as usize;
        }
        i += ls;
        if i + nal_len > data.len() {
            return Err(BackendError::Decode("hvcC slice payload truncated".into()));
        }
        if nal_len > 0 {
            let nal_type = (data[i] >> 1) & 0x3F;
            if matches!(nal_type, 0..=9 | 16..=21) {
                return Ok(&data[i..i + nal_len]);
            }
        }
        i += nal_len;
    }
    Err(BackendError::Decode("no VCL NAL in hvcC payload".into()))
}

fn build_iq_matrix(
    sps: &heic_core::sps::ParsedSps,
    pps: Option<&heic_core::sps::ParsedPps>,
) -> VaIqMatrixBufferHevc {
    let custom = pps
        .and_then(|p| p.pps_scaling_list.as_ref())
        .or(sps.scaling_list.as_ref());
    let Some(s) = custom else {
        return VaIqMatrixBufferHevc::default();
    };
    let mut iq = VaIqMatrixBufferHevc::default();
    for m in 0..6 {
        iq.ScalingList4x4[m] = raster_scaling_list(&s.lists[0][m], &SCAN_4X4);
        iq.ScalingList8x8[m] = raster_scaling_list(&s.lists[1][m], &SCAN_8X8);
        iq.ScalingList16x16[m] = raster_scaling_list(&s.lists[2][m], &SCAN_8X8);
    }
    iq.ScalingList32x32[0] = raster_scaling_list(&s.lists[3][0], &SCAN_8X8);
    iq.ScalingList32x32[1] = raster_scaling_list(&s.lists[3][3], &SCAN_8X8);
    iq.ScalingListDC16x16 = s.dc_coef[0];
    iq.ScalingListDC32x32[0] = s.dc_coef[1][0];
    iq.ScalingListDC32x32[1] = s.dc_coef[1][3];
    iq
}

// The HEVC parser keeps the diagonal bitstream order. VA-API's matrix
// buffer takes raster order, as in the FFmpeg VA-API hardware backend.
const SCAN_4X4: [usize; 16] = diagonal_scan(4);
const SCAN_8X8: [usize; 64] = diagonal_scan(8);

const fn diagonal_scan<const N: usize>(side: usize) -> [usize; N] {
    let mut scan = [0; N];
    let mut coefficient = 0;
    let mut diagonal = 0usize;
    while diagonal < 2 * side - 1 {
        let mut column = diagonal.saturating_sub(side - 1);
        while column < side && column <= diagonal {
            let row = diagonal - column;
            scan[coefficient] = row * side + column;
            coefficient += 1;
            column += 1;
        }
        diagonal += 1;
    }
    scan
}

fn raster_scaling_list<const N: usize>(list: &[u8; 64], scan: &[usize; N]) -> [u8; N] {
    let mut raster = [0; N];
    for (coefficient, &index) in scan.iter().enumerate() {
        raster[index] = list[coefficient];
    }
    raster
}

fn build_slice_param(
    sps: &heic_core::sps::ParsedSps,
    si: &slice::SliceInfo,
    slice_nal_len: u32,
) -> VaSliceParameterBufferHevc {
    let mut p = VaSliceParameterBufferHevc::default();
    p.slice_data_size = slice_nal_len;
    p.slice_data_offset = 0;
    p.slice_data_flag = 0; // VA_SLICE_DATA_FLAG_ALL
    p.slice_data_byte_offset = si.data_byte_offset;
    p.slice_segment_address = si.slice_segment_address;
    // RefPicList: all 0xFF (no refs for IDR).
    p.RefPicList = [[0xFF; 15]; 2];
    // LongSliceFlags bitfield
    use crate::ffi::slice_flags::*;
    let mut flags = 0u32;
    flags |= LAST_SLICE_OF_PIC; // single slice covers whole pic
    flags |= (u32::from(si.slice_type) & SLICE_TYPE_MASK) << SLICE_TYPE_SHIFT;
    if si.slice_sao_luma_flag {
        flags |= SLICE_SAO_LUMA_FLAG;
    }
    if si.slice_sao_chroma_flag {
        flags |= SLICE_SAO_CHROMA_FLAG;
    }
    // mvd_l1_zero_flag = 0, cabac_init_flag = 0, temporal_mvp = 0,
    // deblocking_filter_disabled per pps.
    flags |= SLICE_LOOP_FILTER_ACROSS_SLICES_ENABLED_FLAG;
    p.LongSliceFlags = flags;
    p.collocated_ref_idx = 0xFF;
    p.num_ref_idx_l0_active_minus1 = 0;
    p.num_ref_idx_l1_active_minus1 = 0;
    p.slice_qp_delta = si.slice_qp_delta;
    p.slice_cb_qp_offset = si.slice_cb_qp_offset;
    p.slice_cr_qp_offset = si.slice_cr_qp_offset;
    p.five_minus_max_num_merge_cand = 5;
    let _ = sps; // sps consumed for future fields (e.g., wraparound).
    p
}

/// libva 2 leaves ownership with the client after the picture is submitted.
struct PictureBuffers<'a> {
    sym: &'a LibvaSymbols,
    display: VaDisplay,
    context: VaContextId,
    ids: [VaBufferId; 4],
    len: usize,
}

impl<'a> PictureBuffers<'a> {
    fn new(sym: &'a LibvaSymbols, display: VaDisplay, context: VaContextId) -> Self {
        Self {
            sym,
            display,
            context,
            ids: [VA_INVALID_ID; 4],
            len: 0,
        }
    }

    fn push<T: ?Sized>(&mut self, kind: VaBufferType, data: &T) -> Result<(), BackendError> {
        let size = c_uint::try_from(core::mem::size_of_val(data))
            .map_err(|_| BackendError::Decode("VA-API input buffer exceeds 32-bit size".into()))?;
        let status = unsafe {
            (self.sym.va_create_buffer)(
                self.display,
                self.context,
                kind as c_int,
                size,
                1,
                core::ptr::from_ref(data).cast(),
                &mut self.ids[self.len],
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(BackendError::Decode(format!(
                "vaCreateBuffer({}): status {status}",
                kind as c_int
            )));
        }
        self.len += 1;
        Ok(())
    }
}

impl Drop for PictureBuffers<'_> {
    fn drop(&mut self) {
        for &id in &self.ids[..self.len] {
            unsafe { (self.sym.va_destroy_buffer)(self.display, id) };
        }
    }
}

/// Unpack NV12 / P010 from the mapped VAImage into planar `u16`
/// Y/Cb/Cr planes sized to the visible region of `config`.
fn unpack_planes(
    image: &VaImage,
    base: *const u8,
    config: &HvccParams<'_>,
) -> Result<(Vec<u16>, Vec<u16>, Vec<u16>), BackendError> {
    let w = config.width as usize;
    let h = config.height as usize;
    let cx = config.crop_left as usize;
    let cy = config.crop_top as usize;
    let half_w = w.div_ceil(2);
    let half_h = h.div_ceil(2);
    let chroma_cx = cx / 2;
    let chroma_cy = cy / 2;
    let bit_depth = config.bit_depth_luma;

    let expected_fourcc = if bit_depth <= 8 { *b"NV12" } else { *b"P010" };
    if image.format.fourcc != u32::from_le_bytes(expected_fourcc) {
        return Err(BackendError::Decode(format!(
            "unexpected VAImage format 0x{:08x}",
            image.format.fourcc
        )));
    }
    if base.is_null() || image.num_planes != 2 {
        return Err(BackendError::Decode(format!(
            "VAImage has no mapping or has {} planes; expected 2 (NV12/P010)",
            image.num_planes
        )));
    }
    let y_pitch = image.pitches[0] as usize;
    let y_offset = image.offsets[0] as usize;
    let uv_pitch = image.pitches[1] as usize;
    let uv_offset = image.offsets[1] as usize;

    // libva maps padded rows based on the coded surface. Bound both
    // visible planes against those pitches and the actual mapping size.
    let bytes_per_sample = if bit_depth <= 8 { 1 } else { 2 };
    let extent = |offset: usize, row: usize, pitch: usize, cols: usize| {
        if cols > pitch {
            return None;
        }
        row.checked_mul(pitch)?
            .checked_add(offset)?
            .checked_add(cols)
    };
    let luma_end_x = cx.checked_add(w);
    let luma_end_y = cy.checked_add(h);
    let data_size = image.data_size as usize;
    let data_end = |offset, rows: usize, pitch, cols| {
        extent(offset, rows - 1, pitch, cols).is_some_and(|end| end <= data_size)
    };
    if w == 0
        || h == 0
        || luma_end_x.is_none_or(|end| end > image.width as usize)
        || luma_end_y.is_none_or(|end| end > image.height as usize)
        || data_size > isize::MAX as usize
        || !data_end(y_offset, cy + h, y_pitch, (cx + w) * bytes_per_sample)
        || !data_end(
            uv_offset,
            chroma_cy + half_h,
            uv_pitch,
            (chroma_cx + half_w) * 2 * bytes_per_sample,
        )
    {
        return Err(BackendError::Decode(format!(
            "VAImage geometry {}x{} (data_size {data_size}) too small for visible \
             region {w}x{h} +crop({cx},{cy})",
            image.width, image.height
        )));
    }

    // SAFETY: vaMapBuffer returned a non-null mapping of image.data_size bytes.
    // The caller keeps it mapped until we return.
    let bytes = unsafe { core::slice::from_raw_parts(base, data_size) };
    let mut y = vec![0u16; w * h];
    let mut cb = vec![0u16; half_w * half_h];
    let mut cr = vec![0u16; half_w * half_h];

    for (row, dst) in y.chunks_exact_mut(w).enumerate() {
        let start = y_offset + (cy + row) * y_pitch + cx * bytes_per_sample;
        let src = &bytes[start..start + w * bytes_per_sample];
        if bit_depth <= 8 {
            for (sample, &byte) in dst.iter_mut().zip(src) {
                *sample = u16::from(byte);
            }
        } else {
            for (sample, word) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
                *sample = p010_word(word[0], word[1]);
            }
        }
    }

    let bytes_per_pair = 2 * bytes_per_sample;
    for (row, (cb_row, cr_row)) in cb
        .chunks_exact_mut(half_w)
        .zip(cr.chunks_exact_mut(half_w))
        .enumerate()
    {
        let start = uv_offset + (chroma_cy + row) * uv_pitch + chroma_cx * bytes_per_pair;
        let src = &bytes[start..start + half_w * bytes_per_pair];
        if bit_depth <= 8 {
            for ((u, v), pair) in cb_row.iter_mut().zip(cr_row).zip(src.as_chunks::<2>().0) {
                *u = u16::from(pair[0]);
                *v = u16::from(pair[1]);
            }
        } else {
            for ((u, v), pair) in cb_row.iter_mut().zip(cr_row).zip(src.as_chunks::<4>().0) {
                *u = p010_word(pair[0], pair[1]);
                *v = p010_word(pair[2], pair[3]);
            }
        }
    }

    Ok((y, cb, cr))
}

fn p010_word(low: u8, high: u8) -> u16 {
    u16::from_le_bytes([low, high]) >> 6
}
