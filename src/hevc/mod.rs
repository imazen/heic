//! HEVC/H.265 decoder
//!
//! This module implements the HEVC (High Efficiency Video Coding) decoder
//! for decoding HEIC still images.

pub(crate) mod bitstream;
pub(crate) mod cabac;
pub(crate) mod color_convert;
mod ctu;
mod deblock;
#[cfg(all(
    target_arch = "aarch64",
    any(target_vendor = "apple", target_os = "android")
))]
mod deblock_neon;
#[cfg(target_arch = "wasm32")]
mod deblock_wasm;
#[cfg(all(target_arch = "x86_64", target_os = "android"))]
mod deblock_x86;
pub(crate) mod debug;
pub(crate) mod dpb;
pub(crate) mod inter;
mod intra;
pub(crate) mod mc;
pub mod params;
mod picture;
pub(crate) mod refpic;
mod residual;
mod sao;
mod slice;
mod transform;
mod transform_simd;
#[cfg(target_arch = "aarch64")]
mod transform_simd_neon;
pub(crate) mod transforms;

pub use picture::DecodedFrame;

#[cfg(feature = "std")]
pub use deblock::enable_deblock_trace;

use crate::error::HevcError;
use crate::heif::HevcDecoderConfig;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use whereat::{At, at};

use dpb::{Dpb, DpbEntry};
use inter::RefPicLists;

/// Result of every HEVC decoder entry point: a [`whereat`]-located
/// [`HevcError`].
///
/// Every `HevcError` is born located (`at!`) at the line that detected the
/// problem, so the trace a caller sees starts inside the CABAC / residual /
/// slice / parameter-set code, not at the module boundary (#25). The public
/// entry points (`decode`, `decode_with_config[_stop]`, `get_info[_from_config]`,
/// `params::parse_{vps,sps,pps}`, `VideoDecoder::{decode_nal,decode_annex_b}`)
/// return it unchanged, and `crate::error::hevc_at` carries it into
/// `At<HeicError>` at the container boundary. Inspect the origin with
/// [`At::full_trace`] / [`At::error`]; `At::into_inner` drops the trace.
pub type Result<T> = core::result::Result<T, At<HevcError>>;

/// Decode HEVC bitstream to pixels (Annex B or raw format)
pub fn decode(data: &[u8]) -> Result<DecodedFrame> {
    decode_with_stop(data, &enough::Unstoppable)
}

pub(crate) fn decode_with_stop(data: &[u8], stop: &dyn enough::Stop) -> Result<DecodedFrame> {
    // Parse NAL units
    let nal_units = bitstream::parse_nal_units(data)?;
    decode_nal_units(&nal_units, stop, None, None)
}

/// Decode HEVC from HEIC container (config + image data)
///
/// This is the preferred method for HEIC files where parameter sets
/// are stored separately in the hvcC box.
pub fn decode_with_config(config: &HevcDecoderConfig, image_data: &[u8]) -> Result<DecodedFrame> {
    decode_with_config_stop(config, image_data, &enough::Unstoppable)
}

/// Same as [`decode_with_config`], but checks `stop` for cancellation.
///
/// `stop` is observed both at tile entry (here) and *periodically inside the
/// per-CTU decode loop* (every 256 CTUs, the internal `STOP_CHECK_CTU_INTERVAL`,
/// checked in the slice decode loop). That second check is what lets a single
/// large intra frame (e.g. a 16384×16384 one-tile image) be cancelled
/// mid-frame, instead of only between tiles of a grid.
pub fn decode_with_config_stop(
    config: &HevcDecoderConfig,
    image_data: &[u8],
    stop: &dyn enough::Stop,
) -> Result<DecodedFrame> {
    decode_with_config_reusing(config, image_data, stop, None)
}

/// Reuse an owned still-image frame only when it matches the next coded geometry.
pub(crate) fn decode_with_config_reusing(
    config: &HevcDecoderConfig,
    image_data: &[u8],
    stop: &dyn enough::Stop,
    recycled: Option<DecodedFrame>,
) -> Result<DecodedFrame> {
    decode_configured(config, image_data, stop, recycled, None)
}

#[derive(Clone, Copy)]
pub(crate) struct WavefrontBudget {
    #[cfg(all(
        feature = "backend-rust",
        feature = "parallel",
        any(not(target_family = "wasm"), heic_wasi_threads)
    ))]
    pub(crate) workers: usize,
    #[cfg(all(
        feature = "backend-rust",
        feature = "parallel",
        any(not(target_family = "wasm"), heic_wasi_threads)
    ))]
    pub(crate) memory: Option<u64>,
}

pub(crate) fn decode_configured(
    config: &HevcDecoderConfig,
    image_data: &[u8],
    stop: &dyn enough::Stop,
    recycled: Option<DecodedFrame>,
    wavefront: Option<WavefrontBudget>,
) -> Result<DecodedFrame> {
    stop.check()
        .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
    let mut nal_units = Vec::new();

    // Parse parameter sets from hvcC
    for nal_data in &config.nal_units {
        if let Ok(nal) = bitstream::parse_single_nal(nal_data) {
            nal_units.push(nal);
        }
    }

    // Parse slice data with correct length size
    let length_size = config.length_size_minus_one as usize + 1;
    let mut slice_nals = bitstream::parse_length_prefixed_ext(image_data, length_size)?;
    nal_units.append(&mut slice_nals);

    decode_nal_units(&nal_units, stop, recycled, wavefront)
}

/// Get image info from HEIC config
pub fn get_info_from_config(config: &HevcDecoderConfig) -> Result<ImageInfo> {
    for nal_data in &config.nal_units {
        if let Ok(nal) = bitstream::parse_single_nal(nal_data)
            && nal.nal_type == bitstream::NalType::SpsNut
        {
            let sps = params::parse_sps(&nal.payload)?;
            let (width, height) = get_cropped_dimensions(&sps);
            return Ok(ImageInfo { width, height });
        }
    }
    Err(at!(HevcError::MissingParameterSet("SPS")))
}

/// Internal: decode from parsed NAL units.
///
/// `stop` is forwarded into the per-slice CTU loop so cancellation is observed
/// mid-frame, not only at slice entry. Pass [`enough::Unstoppable`] when
/// cancellation is not needed.
fn decode_nal_units(
    nal_units: &[bitstream::NalUnit<'_>],
    stop: &dyn enough::Stop,
    recycled: Option<DecodedFrame>,
    wavefront: Option<WavefrontBudget>,
) -> Result<DecodedFrame> {
    // Find and parse parameter sets
    let mut _vps = None;
    let mut sps = None;
    let mut pps = None;

    for nal in nal_units {
        match nal.nal_type {
            bitstream::NalType::VpsNut => {
                _vps = Some(params::parse_vps(&nal.payload)?);
            }
            bitstream::NalType::SpsNut => {
                sps = Some(params::parse_sps(&nal.payload)?);
            }
            bitstream::NalType::PpsNut => {
                pps = Some(params::parse_pps(&nal.payload)?);
            }
            _ => {}
        }
    }

    let sps = sps.ok_or_else(|| at!(HevcError::MissingParameterSet("SPS")))?;
    let pps = pps.ok_or_else(|| at!(HevcError::MissingParameterSet("PPS")))?;

    // Sanity-check dimensions before allocating (prevent OOM from malicious SPS)
    let w = sps.pic_width_in_luma_samples;
    let h = sps.pic_height_in_luma_samples;
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!("invalid dimensions {}x{}", w, h),
        }));
    }
    if w.checked_mul(h).is_none() {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!("dimensions {}x{} overflow u32", w, h),
        }));
    }

    // Create frame buffer with actual bit depth and chroma format from SPS
    let bit_depth = sps.bit_depth_y();
    let chroma_format = sps.chroma_format_idc;
    let recycled = recycled.filter(|frame| {
        (
            frame.width,
            frame.height,
            frame.bit_depth,
            frame.chroma_format,
        ) == (w, h, bit_depth, chroma_format)
    });
    let mut frame = match recycled {
        Some(mut frame) => {
            frame.y_plane.fill(picture::UNINIT_SAMPLE);
            frame.cb_plane.fill(picture::UNINIT_SAMPLE);
            frame.cr_plane.fill(picture::UNINIT_SAMPLE);
            frame.deblock_flags.fill(0);
            frame.qp_map.fill(0);
            frame.set_crop(0, 0, 0, 0);
            frame.alpha_plane = None;
            frame.alpha_bit_depth = None;
            frame
        }
        None => DecodedFrame::with_params(w, h, bit_depth, chroma_format)
            .map_err(|e| at!(HevcError::from(e)))?,
    };
    frame.full_range = sps.video_full_range_flag;
    frame.matrix_coeffs = sps.matrix_coeffs;
    frame.color_primaries = sps.color_primaries;
    frame.transfer_characteristics = sps.transfer_characteristics;

    // Set conformance window cropping from SPS
    // Offsets are in units of SubWidthC/SubHeightC, need to convert to luma samples
    if sps.conformance_window_flag {
        let (sub_width_c, sub_height_c) = match sps.chroma_format_idc {
            0 => (1, 1), // Monochrome
            1 => (2, 2), // 4:2:0
            2 => (2, 1), // 4:2:2
            3 => (1, 1), // 4:4:4
            _ => (2, 2), // Default to 4:2:0
        };
        // SPS parser already rejects offsets that would overflow these
        // multiplications or underflow the frame, but use saturating_mul
        // here so the rest of the decoder cannot panic on debug-overflow
        // even if a future caller injects an unvalidated SPS.
        frame.set_crop(
            sps.conf_win_offset.0.saturating_mul(sub_width_c), // left
            sps.conf_win_offset.1.saturating_mul(sub_width_c), // right
            sps.conf_win_offset.2.saturating_mul(sub_height_c), // top
            sps.conf_win_offset.3.saturating_mul(sub_height_c), // bottom
        );
    }

    // Skip enhancement-layer NALs in L-HEVC streams. A wavefront row's
    // neighbor availability assumes the one slice spans the entire picture.
    let slices = nal_units
        .iter()
        .filter(|nal| nal.nal_type.is_slice() && nal.nuh_layer_id == 0);
    let wavefront = wavefront.filter(|_| slices.clone().take(2).count() == 1);
    for nal in slices {
        decode_slice(nal, &sps, &pps, &mut frame, stop, wavefront)?;
    }

    // A complete decode writes every coded luma sample. If any remain at the
    // UNINIT sentinel, the bitstream was truncated/corrupt and the decoder ran
    // out of data mid-frame — the CABAC EOF tolerance lets that "succeed" with
    // undecoded CTBs. Fail loudly rather than return sentinel pixels (u16::MAX,
    // which would otherwise leak into the output clamped to white). The scan
    // short-circuits on the first sentinel; for a complete frame it is a single
    // linear pass, negligible vs decode cost.
    // Decode-completeness guard: a complete decode writes every coded luma
    // sample. If any remain at the UNINIT sentinel, the bitstream was
    // truncated/corrupt and the decoder ran out of data mid-frame (the CABAC
    // EOF tolerance lets that "succeed" with undecoded CTBs) — fail loudly
    // rather than return sentinel pixels (u16::MAX, clamped to white in RGB).
    // Verified safe: the bundled corpus (tests/corpus_decode.rs) and the
    // now-fixed monochrome gain map all decode with zero UNINIT. The scan
    // short-circuits on the first sentinel.
    if frame.y_plane.contains(&picture::UNINIT_SAMPLE) {
        return Err(at!(HevcError::InvalidBitstream(
            "incomplete decode: undecoded luma samples remain (truncated bitstream)",
        )));
    }

    Ok(frame)
}

/// Get image info without full decoding
pub fn get_info(data: &[u8]) -> Result<ImageInfo> {
    let nal_units = bitstream::parse_nal_units(data)?;

    for nal in &nal_units {
        if nal.nal_type == bitstream::NalType::SpsNut {
            let sps = params::parse_sps(&nal.payload)?;
            let (width, height) = get_cropped_dimensions(&sps);
            return Ok(ImageInfo { width, height });
        }
    }

    Err(at!(HevcError::MissingParameterSet("SPS")))
}

/// Given the emulation prevention byte positions of a NAL payload (EBSP
/// offsets relative to the byte after the 2-byte NAL header) and the RBSP
/// offset where `slice_data` starts within that payload, return the EP byte
/// positions in the *slice_data*'s EBSP space.
///
/// EP bytes located inside the slice header are filtered out; the remaining
/// ones are translated so position 0 corresponds to the start of slice_data.
/// This list is what `SliceContext` needs to convert WPP/tile entry point
/// offsets (per H.265 spec 7.4.7.1, expressed in EBSP byte space) into RBSP
/// offsets within `slice_data` before seeking.
fn compute_ep_positions_in_slice_data(
    payload_ep_positions: &[usize],
    data_offset_rbsp: usize,
) -> alloc::vec::Vec<u32> {
    // For each EP byte at EBSP position e_i (0-indexed by i), the RBSP
    // position the byte WOULD have occupied if not stripped is e_i - i. An
    // EP byte belongs to the slice header iff that position is below
    // data_offset_rbsp. The EBSP starting offset of slice_data is then
    // data_offset_rbsp plus the count of header-internal EP bytes; once
    // we've seen a slice_data EP, all later ones are also slice_data (EP
    // positions are strictly increasing, so rbsp_pos_of_ep is monotonic).
    //
    // EP positions are spaced at least 3 bytes apart (the 0x00 0x00 0x03
    // pattern), so ep_pos >= 2 + 3*i > i and the subtraction never wraps.
    let mut result = alloc::vec::Vec::new();
    let mut ep_in_header: usize = 0;
    for (i, &ep_pos) in payload_ep_positions.iter().enumerate() {
        let rbsp_pos_of_ep = ep_pos - i;
        if rbsp_pos_of_ep < data_offset_rbsp {
            ep_in_header += 1;
            continue;
        }
        let slice_data_ebsp_start = data_offset_rbsp + ep_in_header;
        result.push((ep_pos - slice_data_ebsp_start) as u32);
    }
    result
}

/// Calculate cropped dimensions from SPS conformance window
fn get_cropped_dimensions(sps: &params::Sps) -> (u32, u32) {
    if sps.conformance_window_flag {
        let (sub_width_c, sub_height_c) = match sps.chroma_format_idc {
            0 => (1, 1), // Monochrome
            1 => (2, 2), // 4:2:0
            2 => (2, 1), // 4:2:2
            3 => (1, 1), // 4:4:4
            _ => (2, 2), // Default to 4:2:0
        };
        let crop_left = sps.conf_win_offset.0.saturating_mul(sub_width_c);
        let crop_right = sps.conf_win_offset.1.saturating_mul(sub_width_c);
        let crop_top = sps.conf_win_offset.2.saturating_mul(sub_height_c);
        let crop_bottom = sps.conf_win_offset.3.saturating_mul(sub_height_c);
        let w = sps
            .pic_width_in_luma_samples
            .saturating_sub(crop_left)
            .saturating_sub(crop_right)
            .max(1);
        let h = sps
            .pic_height_in_luma_samples
            .saturating_sub(crop_top)
            .saturating_sub(crop_bottom)
            .max(1);
        (w, h)
    } else {
        (
            sps.pic_width_in_luma_samples,
            sps.pic_height_in_luma_samples,
        )
    }
}

/// Image info from SPS
#[derive(Debug, Clone, Copy)]
pub struct ImageInfo {
    /// Width in pixels
    pub width: u32,
    /// Height in pixels
    pub height: u32,
}

/// A decoded video frame emitted in display (POC) order by [`VideoDecoder`].
///
/// The underlying pixel planes are reference-counted via [`Arc`] so frames can
/// remain in the Decoded Picture Buffer as references without cloning planes.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Decoded YCbCr frame (shared with the DPB until evicted).
    pub frame: Arc<DecodedFrame>,
    /// Picture Order Count within the current Coded Video Sequence.
    pub poc: i32,
    /// Caller-supplied opaque tag (e.g., packet PTS or index), preserved
    /// across B-frame reordering.
    pub tag: u64,
}

/// Stateful HEVC video decoder with Decoded Picture Buffer (DPB).
///
/// Supports multi-frame I/P/B streams, B-frame reordering via HEVC DPB bumping,
/// multiple active VPS/SPS/PPS parameter sets, short-term and long-term
/// references, open-GOP CRA and closed-GOP multi-IDR sequences, and cooperative
/// cancellation via [`enough::Stop`].
///
/// # Streaming usage
///
/// 1. Feed parameter sets (either in-band via [`Self::push_nal`] /
///    [`Self::push_access_unit`], or from an `hvcC` record via
///    [`Self::push_hvcc_config`]).
/// 2. Feed each access unit or NAL unit with a caller-defined `tag` (e.g. PTS)
///    and a [`enough::Stop`] token.
/// 3. Drain display-order frames via [`Self::next_frame`].
/// 4. At end-of-stream, call [`Self::flush`] to emit all remaining buffered
///    pictures in display order.
///
/// For single I-frame HEIC still images, use the simpler [`decode`] or
/// [`decode_with_config`] functions.
pub struct VideoDecoder {
    /// Active VPS parameter sets keyed by `vps_id`
    vps: BTreeMap<u8, params::Vps>,
    /// Active SPS parameter sets keyed by `sps_id`
    sps: BTreeMap<u8, params::Sps>,
    /// Active PPS parameter sets keyed by `pps_id`
    pps: BTreeMap<u8, params::Pps>,
    /// Decoded picture buffer
    dpb: Dpb,
    /// Display-order frames ready for consumption by `next_frame()` / `flush()`
    ready_frames: VecDeque<VideoFrame>,
    /// Current Coded Video Sequence ID (incremented on every CVS-starting IRAP)
    cvs_id: u64,
    /// Whether any picture has been decoded in the current stream/after reset
    seen_first_pic: bool,
    /// True after an EOS/EOB NAL unit so a subsequent CRA gets `NoRaslOutputFlag = 1`
    after_eos: bool,
    /// When a CRA/BLA had `NoRaslOutputFlag = 1`, skip associated RASL pictures
    skip_rasl: bool,
    /// Previous TID=0 reference POC LSB (H.265 8.3.1 `prevTid0Pic`)
    prev_poc_lsb: u32,
    /// Previous TID=0 reference POC MSB (H.265 8.3.1 `prevTid0Pic`)
    prev_poc_msb: i32,
    /// Current picture being decoded (for multi-slice pictures)
    current_pic: Option<CurrentPicture>,
    /// Enable MV tracing for the next inter frame (debug/test only)
    mv_trace_next_inter: bool,
    /// Enable MV tracing for a specific POC (-1 = disabled, debug/test only)
    mv_trace_poc: i32,
    /// Disable deblocking and SAO for all frames (debug/test only)
    disable_loop_filters: bool,
}

/// State for a picture being decoded across multiple slices
struct CurrentPicture {
    frame: DecodedFrame,
    cvs_id: u64,
    poc: i32,
    tag: u64,
    pic_output_flag: bool,
    slice_type: slice::SliceType,
    /// Captured SPS parameters for finishing/bumping this picture even if SPS ID is later reused
    min_pu_size: u32,
    pic_width: u32,
    max_num_reorder_pics: usize,
    max_latency_pictures: Option<u32>,
    /// Picture-level maps persisted across slices (ct_depth, intra modes, pred modes, etc.)
    maps: Option<ctu::PictureMaps>,
    /// Reference picture list POCs for this picture's slice (needed for collocated MV derivation)
    ref_poc: [[i32; inter::MAX_NUM_REF_PICS]; 2],
    /// Reference picture long-term flags for this picture's slice
    ref_is_long_term: [[bool; inter::MAX_NUM_REF_PICS]; 2],
    /// Deferred loop filter parameters (applied when picture is complete)
    loop_filter: Option<LoopFilterParams>,
}

/// Parameters needed to apply loop filters after all slices are decoded
struct LoopFilterParams {
    deblocking_disabled: bool,
    beta_offset: i32,
    tc_offset: i32,
    cb_qp_offset: i32,
    cr_qp_offset: i32,
    sao_luma: bool,
    sao_chroma: bool,
    ctb_size: u32,
    is_intra_slice: bool,
    /// Reference POC lists for inter deblocking bS derivation
    ref_poc: [[i32; inter::MAX_NUM_REF_PICS]; 2],
}

impl VideoDecoder {
    /// Create a new video decoder with the given DPB capacity (clamped to `1..=16`).
    pub fn new(max_dpb_size: usize) -> Self {
        Self {
            vps: BTreeMap::new(),
            sps: BTreeMap::new(),
            pps: BTreeMap::new(),
            dpb: Dpb::new(max_dpb_size),
            ready_frames: VecDeque::new(),
            cvs_id: 0,
            seen_first_pic: false,
            after_eos: false,
            skip_rasl: false,
            prev_poc_lsb: 0,
            prev_poc_msb: 0,
            current_pic: None,
            mv_trace_next_inter: false,
            mv_trace_poc: -1,
            disable_loop_filters: false,
        }
    }

    /// Enable or disable loop filters (deblocking + SAO) for diagnostic tests.
    #[doc(hidden)]
    pub fn set_disable_loop_filters(&mut self, disable: bool) {
        self.disable_loop_filters = disable;
    }

    /// Enable MV tracing for the next inter frame (diagnostic tests only).
    #[doc(hidden)]
    pub fn set_mv_trace_next_inter(&mut self, enable: bool) {
        self.mv_trace_next_inter = enable;
    }

    /// Enable MV tracing for a specific POC (`-1` disables; diagnostic tests only).
    #[doc(hidden)]
    pub fn set_mv_trace_poc(&mut self, poc: i32) {
        self.mv_trace_poc = poc;
    }

    /// Feed parameter sets (VPS/SPS/PPS) from an HEIF/MP4 `hvcC` configuration record.
    pub fn push_hvcc_config(
        &mut self,
        config: &HevcDecoderConfig,
        stop: &dyn enough::Stop,
    ) -> Result<()> {
        stop.check()
            .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
        for nal_bytes in &config.nal_units {
            self.push_nal(nal_bytes, 0, stop)?;
        }
        Ok(())
    }

    /// Feed a single raw HEVC NAL unit (starting with the 2-byte NAL header,
    /// without Annex B start code or length prefix).
    ///
    /// `tag` is an opaque caller identifier (such as packet PTS) attached to
    /// any new picture started by this NAL unit and returned verbatim on the
    /// corresponding [`VideoFrame`] after B-frame reordering.
    ///
    /// Call [`Self::next_frame`] to retrieve display-order frames that became
    /// ready, and [`Self::flush`] at end-of-stream.
    pub fn push_nal(&mut self, nal_bytes: &[u8], tag: u64, stop: &dyn enough::Stop) -> Result<()> {
        stop.check()
            .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
        let nal = bitstream::parse_single_nal(nal_bytes)?;
        self.decode_nal_internal(&nal, tag, stop)
    }

    /// Feed an HEVC access unit containing one or more NAL units.
    ///
    /// - When `length_size` is `None`, `au_bytes` is parsed as an Annex B
    ///   start-code delimited bitstream (`00 00 01` / `00 00 00 01`).
    /// - When `length_size` is `Some(n)` (`1..=4`), `au_bytes` is parsed as
    ///   `hvcC` length-prefixed NAL units.
    ///
    /// `tag` is attached to any new picture started within this access unit and
    /// preserved through B-frame reordering.
    pub fn push_access_unit(
        &mut self,
        au_bytes: &[u8],
        length_size: Option<u8>,
        tag: u64,
        stop: &dyn enough::Stop,
    ) -> Result<()> {
        stop.check()
            .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
        let nals = match length_size {
            None => bitstream::parse_nal_units(au_bytes)?,
            Some(ls @ 1..=4) => bitstream::parse_length_prefixed_ext(au_bytes, ls as usize)?,
            Some(_) => {
                return Err(at!(HevcError::InvalidBitstream(
                    "invalid hvcC length_size (expected 1..=4)",
                )));
            }
        };
        for nal in &nals {
            stop.check()
                .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
            self.decode_nal_internal(nal, tag, stop)?;
        }
        Ok(())
    }

    /// Pop the next decoded frame that is ready in display (POC) order.
    pub fn next_frame(&mut self) -> Option<VideoFrame> {
        self.ready_frames.pop_front()
    }

    /// Finish any in-progress picture and drain all remaining buffered frames in
    /// display order, clearing the DPB and POC state for a subsequent stream.
    ///
    /// Parsed VPS/SPS/PPS parameter sets are retained so a caller can continue
    /// feeding packets from the same container after a flush.
    pub fn flush(&mut self) -> Result<Vec<VideoFrame>> {
        self.finish_current_picture()?;
        let bumped = self.dpb.bump_all();
        self.ready_frames.extend(bumped);
        self.dpb.clear();
        self.prev_poc_lsb = 0;
        self.prev_poc_msb = 0;
        self.seen_first_pic = false;
        self.after_eos = false;
        self.skip_rasl = false;
        self.cvs_id = self.cvs_id.saturating_add(1);
        Ok(self.ready_frames.drain(..).collect())
    }

    /// Discard any in-progress picture, buffered DPB frames, and queued output
    /// frames, resetting POC/CVS state (for example on a seek).
    ///
    /// Parsed VPS/SPS/PPS parameter sets are retained.
    pub fn reset(&mut self) {
        self.current_pic = None;
        self.dpb.clear();
        self.ready_frames.clear();
        self.prev_poc_lsb = 0;
        self.prev_poc_msb = 0;
        self.seen_first_pic = false;
        self.after_eos = false;
        self.skip_rasl = false;
        self.cvs_id = self.cvs_id.saturating_add(1);
    }

    /// Decode an entire Annex B bitstream, returning all decoded frames in **display order**.
    ///
    /// Supports multi-IDR and open-GOP CRA streams without losing frames across
    /// POC resets.
    pub fn decode_annex_b(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        self.decode_annex_b_stop(data, &enough::Unstoppable)
    }

    /// Same as [`Self::decode_annex_b`], checking `stop` for cooperative cancellation.
    pub fn decode_annex_b_stop(
        &mut self,
        data: &[u8],
        stop: &dyn enough::Stop,
    ) -> Result<Vec<DecodedFrame>> {
        self.push_access_unit(data, None, 0, stop)?;
        let video_frames = self.flush()?;
        Ok(video_frames
            .into_iter()
            .map(|vf| Arc::try_unwrap(vf.frame).unwrap_or_else(|arc| (*arc).clone()))
            .collect())
    }

    /// Internal NAL dispatcher.
    pub(crate) fn decode_nal_internal(
        &mut self,
        nal: &bitstream::NalUnit<'_>,
        tag: u64,
        stop: &dyn enough::Stop,
    ) -> Result<()> {
        match nal.nal_type {
            bitstream::NalType::VpsNut => {
                let vps = params::parse_vps(&nal.payload)?;
                self.vps.insert(vps.vps_id, vps);
                Ok(())
            }
            bitstream::NalType::SpsNut => {
                let sps = params::parse_sps(&nal.payload)?;
                self.sps.insert(sps.sps_id, sps);
                Ok(())
            }
            bitstream::NalType::PpsNut => {
                let pps = params::parse_pps(&nal.payload)?;
                self.pps.insert(pps.pps_id, pps);
                Ok(())
            }
            bitstream::NalType::EosNut | bitstream::NalType::EobNut => {
                self.finish_current_picture()?;
                let bumped = self.dpb.bump_all();
                self.ready_frames.extend(bumped);
                self.dpb.clear();
                self.after_eos = true;
                self.seen_first_pic = false;
                self.skip_rasl = false;
                self.prev_poc_lsb = 0;
                self.prev_poc_msb = 0;
                self.cvs_id = self.cvs_id.saturating_add(1);
                Ok(())
            }
            nt if nt.is_slice() && nal.nuh_layer_id == 0 => self.decode_slice_nal(nal, tag, stop),
            _ => Ok(()),
        }
    }

    /// Finish the current picture: apply loop filters, insert into DPB, and run
    /// H.265 C.5.2.3 DPB bumping so ready display-order frames move to `ready_frames`.
    fn finish_current_picture(&mut self) -> Result<()> {
        let Some(mut pic) = self.current_pic.take() else {
            return Ok(());
        };

        // Apply deferred loop filters now that all slices are decoded
        if !self.disable_loop_filters
            && let (Some(lf), Some(maps)) = (&pic.loop_filter, &pic.maps)
        {
            if !lf.deblocking_disabled {
                let inter_ctx = if !lf.is_intra_slice {
                    let pu_stride = pic.pic_width.div_ceil(pic.min_pu_size);
                    Some(deblock::InterDeblockCtx {
                        pred_mode: &maps.pred_mode_map,
                        mv_info: &maps.mv_info,
                        pu_stride,
                        min_pu_size: pic.min_pu_size,
                        cbf_map: &maps.cbf_map,
                        cbf_map_stride: maps.cbf_map_stride,
                        ref_poc: lf.ref_poc,
                    })
                } else {
                    None
                };
                deblock::apply_deblocking_filter(
                    &mut pic.frame,
                    lf.beta_offset,
                    lf.tc_offset,
                    lf.cb_qp_offset,
                    lf.cr_qp_offset,
                    inter_ctx.as_ref(),
                    1,
                );
            }
            if lf.sao_luma || lf.sao_chroma {
                sao::apply_sao(&mut pic.frame, &maps.sao_map, lf.ctb_size);
            }
        }

        // Increment PicLatencyCount for all pictures already in DPB awaiting output (H.265 C.5.2.3)
        if pic.pic_output_flag {
            self.dpb.increment_latency_counts();
        }

        let (mv_info, pred_mode_map) = match pic.maps {
            Some(maps) => (Some(maps.mv_info), Some(maps.pred_mode_map)),
            None => (None, None),
        };
        let entry = DpbEntry::new(
            Arc::new(pic.frame),
            pic.cvs_id,
            pic.poc,
            pic.tag,
            pic.pic_output_flag,
            pic.min_pu_size,
            mv_info,
            pred_mode_map,
            pic.ref_poc,
            pic.ref_is_long_term,
        )?;

        let mut bumped = Vec::new();
        self.dpb.insert(entry, &mut bumped);
        self.ready_frames.extend(bumped);

        // H.265 C.5.2.3 DPB bumping after inserting the finished picture:
        // bump only on reorder-count or max-latency limits here. The DPB
        // fullness check (`count >= max_dec_pic_buffering`) runs in
        // `decode_slice_nal` *after* the next picture's RPS marks unused
        // references and evicts them (H.265 C.5.2.2).
        let max_reorder = pic.max_num_reorder_pics;
        let max_latency = pic.max_latency_pictures;

        loop {
            let need_bump = self.dpb.needed_for_output_count() > max_reorder
                || max_latency.is_some_and(|ml| self.dpb.any_latency_reached(ml));
            if !need_bump {
                break;
            }
            match self.dpb.bump_one() {
                Some(vf) => self.ready_frames.push_back(vf),
                None => break,
            }
        }

        Ok(())
    }

    /// Decode a slice NAL unit.
    fn decode_slice_nal(
        &mut self,
        nal: &bitstream::NalUnit<'_>,
        tag: u64,
        stop: &dyn enough::Stop,
    ) -> Result<()> {
        stop.check()
            .map_err(|reason| at!(HevcError::Cancelled(reason)))?;

        // Select active PPS and SPS from ID-keyed maps
        let pps_id = slice::SliceHeader::peek_pps_id(nal)?;
        let pps = self
            .pps
            .get(&pps_id)
            .cloned()
            .ok_or_else(|| at!(HevcError::MissingParameterSet("PPS")))?;
        let sps = self
            .sps
            .get(&pps.sps_id)
            .cloned()
            .ok_or_else(|| at!(HevcError::MissingParameterSet("SPS")))?;

        let parse_result = slice::SliceHeader::parse(nal, &sps, &pps)?;
        let slice_header = parse_result.header;
        let data_offset = parse_result.data_offset;

        let is_irap = nal.nal_type.is_irap();
        let is_idr = nal.nal_type.is_idr();
        let is_bla = nal.nal_type.is_bla();
        let is_cra = nal.nal_type.is_cra();

        let curr_poc;
        if slice_header.first_slice_segment_in_pic_flag {
            // Finish previous picture before handling CVS boundary / RPS for the new picture
            self.finish_current_picture()?;

            // H.265 8.1.3: skip RASL pictures associated with an IRAP that had NoRaslOutputFlag == 1
            if nal.nal_type.is_rasl() && self.skip_rasl {
                return Ok(());
            }
            if !nal.nal_type.is_rasl() && !nal.nal_type.is_radl() && !is_irap {
                self.skip_rasl = false;
            }

            // H.265 7.4.2.4.4 / 8.3.1: NoRaslOutputFlag is 1 for IDR, BLA, or a
            // CRA that is the first picture in the bitstream / first after EOS.
            let no_rasl_output_flag =
                is_idr || is_bla || (is_cra && (!self.seen_first_pic || self.after_eos));

            if is_irap && no_rasl_output_flag {
                // Start a new Coded Video Sequence: flush prior CVS frames in display order
                if !slice_header.no_output_of_prior_pics_flag {
                    let bumped = self.dpb.bump_all();
                    self.ready_frames.extend(bumped);
                }
                self.dpb.clear();
                self.cvs_id = self.cvs_id.saturating_add(1);
                self.prev_poc_lsb = 0;
                self.prev_poc_msb = 0;
                self.skip_rasl = is_bla || is_cra;
            }

            self.seen_first_pic = true;
            self.after_eos = false;

            // Derive POC for new picture (H.265 8.3.1)
            let poc_bits = sps.log2_max_pic_order_cnt_lsb_minus4 + 4;
            let (poc, lsb, msb) = refpic::derive_poc(
                slice_header.slice_pic_order_cnt_lsb,
                poc_bits,
                self.prev_poc_lsb,
                self.prev_poc_msb,
                is_irap,
                no_rasl_output_flag,
            );
            curr_poc = poc;

            // H.265 8.3.1: update prevTid0Pic only when TemporalId == 0 and
            // picture is not RASL, RADL, or SLNR.
            let temporal_id = nal.nuh_temporal_id_plus1.saturating_sub(1);
            if temporal_id == 0
                && !nal.nal_type.is_rasl()
                && !nal.nal_type.is_radl()
                && !nal.nal_type.is_slnr()
            {
                self.prev_poc_lsb = lsb;
                self.prev_poc_msb = msb;
            }

            // Mark reference pictures in DPB per active RPS (H.265 8.3.2)
            if !is_idr && !(is_irap && no_rasl_output_flag) {
                let mut st_ref_pocs = Vec::new();
                if let Some(active_rps) = resolve_active_rps(&sps, &slice_header) {
                    for &delta in active_rps
                        .delta_poc_s0
                        .iter()
                        .take(active_rps.num_negative_pics as usize)
                    {
                        st_ref_pocs.push(curr_poc + delta);
                    }
                    for &delta in active_rps
                        .delta_poc_s1
                        .iter()
                        .take(active_rps.num_positive_pics as usize)
                    {
                        st_ref_pocs.push(curr_poc + delta);
                    }
                }

                // Resolve long-term reference picture slots in the current CVS
                let max_poc_lsb = 1u32 << poc_bits;
                let mut lt_ref_slots = Vec::new();
                for lt in &slice_header.long_term_ref_pics {
                    let slot = if lt.delta_poc_msb_present {
                        let target_poc = msb
                            .wrapping_sub(
                                (lt.delta_poc_msb_cycle_lt.wrapping_mul(max_poc_lsb)) as i32,
                            )
                            .wrapping_add(lt.poc_lsb_lt as i32);
                        self.dpb.find_ref_by_poc(self.cvs_id, target_poc)
                    } else {
                        self.dpb
                            .find_ref_by_poc_lsb(self.cvs_id, lt.poc_lsb_lt, max_poc_lsb)
                    };
                    if let Some(slot_idx) = slot {
                        lt_ref_slots.push(slot_idx);
                    }
                }

                self.dpb
                    .mark_references(self.cvs_id, &st_ref_pocs, &lt_ref_slots);
                self.dpb.evict_unneeded();

                // H.265 C.5.2.2: after RPS eviction, bump while DPB is full so
                // there is room for the picture about to be decoded.
                let max_buffering = sps.max_dec_pic_buffering().min(self.dpb.capacity());
                while self.dpb.count() >= max_buffering && self.dpb.needed_for_output_count() > 0 {
                    match self.dpb.bump_one() {
                        Some(vf) => self.ready_frames.push_back(vf),
                        None => break,
                    }
                }
            }

            // Create new frame
            let frame = create_frame(&sps)?;
            let min_pu_size = ((1u32 << sps.log2_min_cb_size()) / 2).max(1);
            self.current_pic = Some(CurrentPicture {
                frame,
                cvs_id: self.cvs_id,
                poc: curr_poc,
                tag,
                pic_output_flag: slice_header.pic_output_flag,
                slice_type: slice_header.slice_type,
                min_pu_size,
                pic_width: sps.pic_width_in_luma_samples,
                max_num_reorder_pics: sps.max_num_reorder_pics(),
                max_latency_pictures: sps.max_latency_pictures(),
                maps: None, // First slice will initialize maps; subsequent slices inherit them
                ref_poc: [[0i32; inter::MAX_NUM_REF_PICS]; 2],
                ref_is_long_term: [[false; inter::MAX_NUM_REF_PICS]; 2],
                loop_filter: None,
            });
        } else {
            // Continuation slice: use current picture's POC
            curr_poc = self.current_pic.as_ref().map_or(0, |p| p.poc);
        }

        // Build reference picture lists (H.265 8.3.4)
        let ref_pic_lists = if !slice_header.slice_type.is_intra() {
            let active_rps = resolve_active_rps(&sps, &slice_header)
                .ok_or_else(|| at!(HevcError::InvalidBitstream("RPS index out of range")))?;

            let st_dpb_slots = self.dpb.active_short_term_slots_and_pocs(self.cvs_id);

            // Build LtCurr list in slice-header order
            let poc_bits = sps.log2_max_pic_order_cnt_lsb_minus4 + 4;
            let max_poc_lsb = 1u32 << poc_bits;
            let curr_msb = curr_poc - (slice_header.slice_pic_order_cnt_lsb as i32);
            let mut lt_curr = Vec::new();
            for lt in &slice_header.long_term_ref_pics {
                if !lt.used_by_curr_pic_lt {
                    continue;
                }
                let slot = if lt.delta_poc_msb_present {
                    let target_poc = curr_msb
                        .wrapping_sub((lt.delta_poc_msb_cycle_lt.wrapping_mul(max_poc_lsb)) as i32)
                        .wrapping_add(lt.poc_lsb_lt as i32);
                    self.dpb.find_ref_by_poc(self.cvs_id, target_poc)
                } else {
                    self.dpb
                        .find_ref_by_poc_lsb(self.cvs_id, lt.poc_lsb_lt, max_poc_lsb)
                };
                if let Some(slot_idx) = slot
                    && let Some(entry) = self.dpb.get(slot_idx)
                {
                    lt_curr.push((slot_idx, entry.poc));
                }
            }

            refpic::build_ref_pic_lists(
                curr_poc,
                active_rps,
                &st_dpb_slots,
                &lt_curr,
                [
                    slice_header.num_ref_idx_l0_active,
                    slice_header.num_ref_idx_l1_active,
                ],
                slice_header.ref_pic_list_modification.as_ref(),
                slice_header.ref_pic_list_modification_flag,
                slice_header.slice_type == slice::SliceType::B,
            )
        } else {
            RefPicLists::default()
        };

        // Store the ref_poc and ref_is_long_term on the current picture for later DPB insertion
        // (needed for temporal MVP derivation when this picture is the collocated frame)
        if let Some(ref mut pic) = self.current_pic {
            pic.ref_poc = ref_pic_lists.poc;
            pic.ref_is_long_term = ref_pic_lists.is_long_term;
        }

        // Share referenced frames from DPB via Arc::clone (zero plane copies)
        let ref_frames: Vec<Option<Arc<DecodedFrame>>> = if !slice_header.slice_type.is_intra() {
            let max_dpb_slot = self.dpb.capacity();
            let mut needed = [false; dpb::MAX_DPB_SIZE];
            for list in 0..2 {
                for &di in ref_pic_lists.dpb_index[list]
                    .iter()
                    .take(ref_pic_lists.num_ref_idx_active[list] as usize)
                {
                    if di >= 0 && (di as usize) < needed.len() {
                        needed[di as usize] = true;
                    }
                }
            }
            let mut frames = Vec::with_capacity(max_dpb_slot);
            for slot in 0..max_dpb_slot {
                if slot < needed.len() && needed[slot] {
                    frames.push(self.dpb.get(slot).map(|entry| Arc::clone(&entry.frame)));
                } else {
                    frames.push(None);
                }
            }
            frames
        } else {
            Vec::new()
        };

        // Share collocated frame motion maps for temporal MVP via Arc::clone
        let collocated_data = if slice_header.slice_temporal_mvp_enabled_flag
            && !slice_header.slice_type.is_intra()
        {
            let col_list = if slice_header.slice_type == slice::SliceType::B
                && !slice_header.collocated_from_l0_flag
            {
                1usize
            } else {
                0
            };
            let col_ref_idx = slice_header.collocated_ref_idx as usize;
            let col_dpb_idx = ref_pic_lists
                .dpb_index
                .get(col_list)
                .and_then(|l| l.get(col_ref_idx))
                .copied()
                .unwrap_or(-1);

            if col_dpb_idx >= 0 {
                self.dpb.get(col_dpb_idx as usize).map(|entry| {
                    let min_pu = ((1u32 << sps.log2_min_cb_size()) / 2).max(1);
                    ctu::OwnedCollocatedFrame {
                        mv_info: Arc::clone(&entry.mv_info),
                        pred_mode: Arc::clone(&entry.pred_mode_map),
                        pu_stride: entry.mv_stride,
                        min_pu_size: min_pu,
                        poc: entry.poc,
                        // Use the collocated frame's own ref_poc, NOT the current slice's.
                        // This is critical for temporal MVP: colPocDiff = ColPic.POC - ColPic.RefPicList[listCol][refIdxCol]
                        ref_poc: entry.ref_poc,
                        ref_is_long_term: entry.ref_is_long_term,
                    }
                })
            } else {
                None
            }
        } else {
            None
        };

        // Decode slice into current picture's frame
        let pic = self
            .current_pic
            .as_mut()
            .ok_or_else(|| at!(HevcError::DecodingError("no current picture")))?;
        let slice_data = &nal.payload[data_offset..];
        let mut ctx = ctu::SliceContext::new(&sps, &pps, &slice_header, slice_data)?;
        ctx.curr_poc = curr_poc;
        ctx.set_ep_byte_positions(compute_ep_positions_in_slice_data(
            &nal.ep_byte_positions,
            data_offset,
        ));

        // For continuation slices, inject maps from previous slices so that
        // CABAC context derivation (split_cu_flag, intra mode prediction, QP
        // prediction, deblocking) can see data from earlier slices.
        if !slice_header.first_slice_segment_in_pic_flag
            && let Some(maps) = pic.maps.take()
        {
            ctx.inject_picture_maps(maps);
        }

        ctx.ref_pic_lists = ref_pic_lists;
        ctx.ref_frames = ref_frames;
        ctx.collocated_data = collocated_data;

        let trace_this_poc = self.mv_trace_poc >= 0 && curr_poc == self.mv_trace_poc;
        if (self.mv_trace_next_inter || trace_this_poc) && !slice_header.slice_type.is_intra() {
            ctx.mv_trace = true;
            if !trace_this_poc {
                self.mv_trace_next_inter = false;
            }
            ctu::SE_COUNTER.store(0, core::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "std")]
            cabac::BIN_TRACE_COUNTER.store(0, core::sync::atomic::Ordering::Relaxed);
        }

        ctx.decode_slice(&mut pic.frame, stop)?;

        // Store loop filter parameters (deferred until all slices are decoded)
        pic.loop_filter = Some(LoopFilterParams {
            deblocking_disabled: slice_header.slice_deblocking_filter_disabled_flag,
            beta_offset: slice_header.slice_beta_offset_div2 as i32 * 2,
            tc_offset: slice_header.slice_tc_offset_div2 as i32 * 2,
            cb_qp_offset: pps.pps_cb_qp_offset as i32,
            cr_qp_offset: pps.pps_cr_qp_offset as i32,
            sao_luma: slice_header.slice_sao_luma_flag,
            sao_chroma: slice_header.slice_sao_chroma_flag,
            ctb_size: sps.ctb_size(),
            is_intra_slice: slice_header.slice_type.is_intra(),
            ref_poc: ctx.ref_pic_lists.poc,
        });

        // Extract maps from slice context and store on picture for next slice
        pic.maps = Some(ctx.extract_picture_maps());

        if !slice_header.slice_type.is_intra() {
            pic.slice_type = slice_header.slice_type;
        }

        Ok(())
    }
}

/// Resolve the active short-term RPS for a slice (either inline or indexed into SPS).
fn resolve_active_rps<'a>(
    sps: &'a params::Sps,
    slice_header: &'a slice::SliceHeader,
) -> Option<&'a refpic::ShortTermRefPicSet> {
    if let Some(ref inline) = slice_header.inline_short_term_rps {
        Some(inline)
    } else {
        let idx = slice_header.short_term_ref_pic_set_idx as usize;
        sps.short_term_rps.get(idx)
    }
}

/// Create a frame from SPS parameters
fn create_frame(sps: &params::Sps) -> Result<DecodedFrame> {
    let mut frame = DecodedFrame::with_params(
        sps.pic_width_in_luma_samples,
        sps.pic_height_in_luma_samples,
        sps.bit_depth_y(),
        sps.chroma_format_idc,
    )
    .map_err(|e| at!(HevcError::from(e)))?;
    frame.full_range = sps.video_full_range_flag;
    frame.matrix_coeffs = sps.matrix_coeffs;
    frame.color_primaries = sps.color_primaries;
    frame.transfer_characteristics = sps.transfer_characteristics;

    if sps.conformance_window_flag {
        let (sub_width_c, sub_height_c) = match sps.chroma_format_idc {
            0 => (1, 1),
            1 => (2, 2),
            2 => (2, 1),
            3 => (1, 1),
            _ => (2, 2),
        };
        frame.set_crop(
            sps.conf_win_offset.0.saturating_mul(sub_width_c),
            sps.conf_win_offset.1.saturating_mul(sub_width_c),
            sps.conf_win_offset.2.saturating_mul(sub_height_c),
            sps.conf_win_offset.3.saturating_mul(sub_height_c),
        );
    }
    Ok(frame)
}

/// Apply deblocking + SAO loop filters
fn apply_loop_filters(
    slice_header: &slice::SliceHeader,
    sps: &params::Sps,
    pps: &params::Pps,
    sao: &sao::SaoMap,
    frame: &mut DecodedFrame,
    workers: usize,
) {
    if !slice_header.slice_deblocking_filter_disabled_flag {
        let beta_offset = slice_header.slice_beta_offset_div2 as i32 * 2;
        let tc_offset = slice_header.slice_tc_offset_div2 as i32 * 2;
        let cb_qp_offset = pps.pps_cb_qp_offset as i32;
        let cr_qp_offset = pps.pps_cr_qp_offset as i32;
        deblock::apply_deblocking_filter(
            frame,
            beta_offset,
            tc_offset,
            cb_qp_offset,
            cr_qp_offset,
            None,
            workers,
        );
    }
    if slice_header.slice_sao_luma_flag || slice_header.slice_sao_chroma_flag {
        sao::apply_sao(frame, sao, sps.ctb_size());
    }
}

/// Stateless decode of a single slice (for HEIC I-frame images).
/// Rejects P/B slices — use `VideoDecoder` for inter prediction.
///
/// `stop` is checked periodically inside the CTU loop so a large single-tile
/// frame can be cancelled mid-decode.
fn decode_slice(
    nal: &bitstream::NalUnit<'_>,
    sps: &params::Sps,
    pps: &params::Pps,
    frame: &mut DecodedFrame,
    stop: &dyn enough::Stop,
    _wavefront: Option<WavefrontBudget>,
) -> Result<()> {
    let parse_result = slice::SliceHeader::parse(nal, sps, pps)?;
    let slice_header = parse_result.header;
    let data_offset = parse_result.data_offset;

    if !slice_header.slice_type.is_intra() {
        return Err(at!(HevcError::Unsupported(
            "P/B slices require VideoDecoder (use decode_nal())",
        )));
    }

    let slice_data = &nal.payload[data_offset..];
    let ep_positions = compute_ep_positions_in_slice_data(&nal.ep_byte_positions, data_offset);

    #[cfg(all(
        feature = "backend-rust",
        feature = "parallel",
        any(not(target_family = "wasm"), heic_wasi_threads)
    ))]
    if let Some(budget) = _wavefront
        && budget.workers > 1
        && cabac::BIN_TRACE_LIMIT.load(core::sync::atomic::Ordering::Relaxed) == 0
    {
        let request = ctu::wavefront::Request {
            sps,
            pps,
            header: &slice_header,
            slice: slice_data,
            ep_positions: &ep_positions,
            stop,
        };
        match request.try_reconstruct(budget.workers, budget.memory, frame) {
            Ok(Some(sao)) if !frame.y_plane.contains(&picture::UNINIT_SAMPLE) => {
                apply_loop_filters(&slice_header, sps, pps, &sao, frame, budget.workers);
                return Ok(());
            }
            Ok(None) => (),
            Err(error) if matches!(error.error(), HevcError::Cancelled(_)) => return Err(error),
            _ => {
                // A failed parallel decode can leave earlier rows in the frame.
                // The ordered decoder must start with a fresh picture.
                stop.check()
                    .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
                frame.y_plane.fill(picture::UNINIT_SAMPLE);
                frame.cb_plane.fill(picture::UNINIT_SAMPLE);
                frame.cr_plane.fill(picture::UNINIT_SAMPLE);
                frame.deblock_flags.fill(0);
                frame.qp_map.fill(0);
            }
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let mut ctx = ctu::SliceContext::new_still(sps, pps, &slice_header, slice_data)?;
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let mut ctx = ctu::SliceContext::new(sps, pps, &slice_header, slice_data)?;
    ctx.set_ep_byte_positions(ep_positions);
    ctx.decode_slice(frame, stop)?;

    apply_loop_filters(&slice_header, sps, pps, &ctx.sao_map, frame, 1);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_tile_has_fresh_pixels_and_still_rejects_missing_slice() {
        let stop = &enough::Unstoppable;
        let container =
            crate::heif::parse(include_bytes!("../../testdata/features/grid.heic"), stop).unwrap();
        let primary = container.primary_item().unwrap();
        let ids = container.get_item_references(primary.id, crate::heif::FourCC::DIMG);
        let first = container.get_item(ids[0]).unwrap();
        let config = first.hevc_config.as_ref().unwrap();
        let first = container.get_item_data(ids[0]).unwrap();
        let second = container.get_item_data(ids[1]).unwrap();
        let previous = decode_with_config_stop(config, &first, stop).unwrap();
        let luma = previous.y_plane.as_ptr();
        let expected = decode_with_config_stop(config, &second, stop).unwrap();
        let next = decode_with_config_reusing(config, &second, stop, Some(previous)).unwrap();
        assert_eq!(next.y_plane.as_ptr(), luma);
        assert!(next.y_plane == expected.y_plane);
        assert!(next.cb_plane == expected.cb_plane);
        assert!(next.cr_plane == expected.cr_plane);

        let err = decode_with_config_reusing(config, &[], stop, Some(next)).unwrap_err();
        assert!(matches!(err.error(), HevcError::InvalidBitstream(message)
            if *message == "incomplete decode: undecoded luma samples remain (truncated bitstream)"));
    }

    fn origin_file(err: &At<HevcError>) -> alloc::string::String {
        let loc = err
            .frames()
            .next()
            .and_then(|f| f.location())
            .unwrap_or_else(|| panic!("error has no located frame: {err:?}"));
        loc.file().replace('\\', "/")
    }

    /// #25: an error born deep in the decoder carries the line that detected
    /// it, not the module boundary. A truncated SPS payload fails inside the
    /// parameter-set / bitstream reader, so the first frame must be a
    /// `src/hevc/` file other than this one.
    #[test]
    fn truncated_sps_error_is_located_inside_the_parser() {
        // Annex-B start code + SPS NAL header (type 33) + a 1-byte payload.
        let data = [0, 0, 0, 1, 0x42, 0x01, 0x01];
        let err = decode(&data).unwrap_err();
        let file = origin_file(&err);
        assert!(
            file.contains("src/hevc/") && !file.ends_with("src/hevc/mod.rs"),
            "origin should be inside the parameter-set parser, got {file} ({err})"
        );
    }

    /// The boundary-level check ("no SPS at all") is detected here in mod.rs,
    /// and its frame says so.
    #[test]
    fn missing_sps_error_is_located_in_decode_nal_units() {
        // A lone slice NAL (type 1) with no parameter sets.
        let data = [0, 0, 0, 1, 0x02, 0x01, 0x00];
        let err = decode(&data).unwrap_err();
        assert!(
            matches!(err.error(), HevcError::MissingParameterSet("SPS")),
            "{err}"
        );
        let file = origin_file(&err);
        assert!(file.ends_with("src/hevc/mod.rs"), "got {file}");
    }

    /// The public entry point keeps its bare `HevcError` signature and payload.
    #[test]
    fn public_decode_returns_the_same_payload() {
        let data = [0, 0, 0, 1, 0x02, 0x01, 0x00];
        assert!(matches!(
            decode(&data),
            Err(e) if matches!(e.error(), HevcError::MissingParameterSet("SPS"))
        ));
    }

    #[test]
    fn ep_positions_no_ep_bytes() {
        // No emulation prevention bytes at all
        let got = compute_ep_positions_in_slice_data(&[], 28);
        assert!(got.is_empty());
    }

    #[test]
    fn ep_positions_all_after_header() {
        // Slice header occupies RBSP bytes [0, 28); both EP bytes (EBSP pos 100,
        // 5000) sit well past the header, so the result is each EP's EBSP
        // position minus the slice_data EBSP start (= 28 since no EP byte
        // landed in the header).
        let got = compute_ep_positions_in_slice_data(&[100, 5000], 28);
        assert_eq!(got, vec![72, 4972]);
    }

    #[test]
    fn ep_positions_some_in_header() {
        // EP at EBSP pos 10 falls inside the slice header (rbsp_pos = 10 - 0 = 10 < 28).
        // EP at EBSP pos 6000 falls inside slice_data (rbsp_pos = 6000 - 1 = 5999 >= 28).
        // The data_offset in EBSP space becomes 28 + 1 = 29 (one header-internal EP byte).
        // So the second EP's slice-data-EBSP offset = 6000 - 29 = 5971.
        let got = compute_ep_positions_in_slice_data(&[10, 6000], 28);
        assert_eq!(got, vec![5971]);
    }

    #[test]
    fn ep_offset_conversion_round_trip() {
        // With EP at slice-data-EBSP positions [100, 250], an EBSP offset of
        // 17846 falls past both EPs, so the RBSP offset is 17846 - 2 = 17844.
        // (Implemented in SliceContext::ebsp_offset_to_rbsp via the same logic.)
        let positions: Vec<u32> = vec![100, 250];
        let count = positions.iter().filter(|&&p| p < 17846u32).count() as u32;
        assert_eq!(17846 - count, 17844);

        // An offset that lands before both EPs is unchanged.
        let count = positions.iter().filter(|&&p| p < 50u32).count() as u32;
        assert_eq!(50 - count, 50);
    }

    #[test]
    fn video_decoder_retains_multiple_sps_and_pps_by_id() {
        let stop = &enough::Unstoppable;
        let container =
            crate::heif::parse(include_bytes!("../../testdata/features/grid.heic"), stop).unwrap();
        let primary = container.primary_item().unwrap();
        let ids = container.get_item_references(primary.id, crate::heif::FourCC::DIMG);
        let tile = container.get_item(ids[0]).unwrap();
        let config = tile.hevc_config.as_ref().unwrap();
        let tile_data = container.get_item_data(ids[0]).unwrap();

        let mut dec = VideoDecoder::new(4);
        dec.push_hvcc_config(config, stop).unwrap();
        // Insert a second synthetic SPS/PPS under ID 1 to verify ID 0 is not overwritten.
        let mut sps1 = dec.sps.get(&0).expect("SPS 0").clone();
        sps1.sps_id = 1;
        dec.sps.insert(1, sps1);
        let mut pps1 = dec.pps.get(&0).expect("PPS 0").clone();
        pps1.pps_id = 1;
        pps1.sps_id = 1;
        dec.pps.insert(1, pps1);
        assert_eq!(dec.sps.len(), 2);
        assert_eq!(dec.pps.len(), 2);

        // Tile slices reference PPS 0 -> SPS 0 and must still decode cleanly.
        let ls = config.length_size_minus_one + 1;
        dec.push_access_unit(&tile_data, Some(ls), 42, stop)
            .unwrap();
        let frames = dec.flush().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].tag, 42);
        assert_eq!(frames[0].poc, 0);
    }

    #[test]
    fn ref_pic_lists_include_long_term_entries_and_flags() {
        let mut rps = refpic::ShortTermRefPicSet {
            num_negative_pics: 1,
            ..Default::default()
        };
        rps.delta_poc_s0[0] = -1;
        rps.used_by_curr_pic_s0[0] = true;

        let st_slots = [(0usize, 9i32)];
        let lt_curr = [(2usize, 0i32)];
        let lists = refpic::build_ref_pic_lists(
            10,
            &rps,
            &st_slots,
            &lt_curr,
            [2, 2],
            None,
            [false, false],
            true,
        );
        // L0: StCurrBefore (slot 0, POC 9, short-term), then LtCurr (slot 2, POC 0, long-term)
        assert_eq!(lists.dpb_index[0][0], 0);
        assert_eq!(lists.poc[0][0], 9);
        assert!(!lists.is_long_term[0][0]);
        assert_eq!(lists.dpb_index[0][1], 2);
        assert_eq!(lists.poc[0][1], 0);
        assert!(lists.is_long_term[0][1]);
        // L1: StCurrAfter (none), StCurrBefore (slot 0), then LtCurr (slot 2)
        assert_eq!(lists.dpb_index[1][0], 0);
        assert!(!lists.is_long_term[1][0]);
        assert_eq!(lists.dpb_index[1][1], 2);
        assert!(lists.is_long_term[1][1]);
    }
}
