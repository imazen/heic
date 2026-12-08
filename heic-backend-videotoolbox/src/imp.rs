//! Apple-only VideoToolbox HEVC decoder implementation.
//!
//! Compile-gated by the apple `target_os` set from the parent module.
//! Uses `objc2-video-toolbox` and `objc2-core-media` bindings to drive
//! `VTDecompressionSession`; every `unsafe` block carries a `SAFETY:`
//! comment justifying the underlying Core Foundation / Core Media
//! contract being upheld.
//!
//! Pipeline (per `decode_hevc` call):
//!
//! 1. `CMVideoFormatDescriptionCreateFromHEVCParameterSets` from the
//!    VPS / SPS / PPS NAL payloads in `HvccParams.nal_units`. Decodes
//!    with the same format reuse the session on `Inner`. On Apple Silicon
//!    macOS, a small pool can also reuse drained still-image sessions across
//!    requests.
//! 2. `VTDecompressionSessionCreate` with a synchronous output callback
//!    that captures the produced `CVPixelBuffer` into a thread-local
//!    slot (we drive decode synchronously per the
//!    `VTDecompressionSession::create` contract — passing
//!    `kVTDecodeFrame_EnableAsynchronousDecompression = 0` makes the
//!    callback fire before `DecodeFrame` returns).
//! 3. Wrap `image_data` (already hvcC length-prefixed slice NALs) in a
//!    `CMBlockBuffer` via `CMBlockBufferCreateWithMemoryBlock`, then a
//!    `CMSampleBuffer` via `CMSampleBufferCreate`.
//! 4. `VTDecompressionSessionDecodeFrame` → callback fires →
//!    `VTDecompressionSessionWaitForAsynchronousFrames` as a defensive
//!    fence per the validation pass (some sessions queue work even in
//!    sync mode).
//! 5. Lock the captured `CVPixelBuffer`, copy NV12 / P010 planes into
//!    `Vec<u16>` planes, build the [`DecodedFrame`].

#![cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "visionos"
))]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};
use std::vec;
use std::vec::Vec;

use heic_core::{BackendError, DecodedFrame, HvccParams};

use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFRetained, kCFAllocatorNull};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeFlags,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetPixelFormatType, CVPixelBufferLockFlags,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession,
};

/// Output state captured by the VT decode callback.
///
/// Lives on the calling thread's stack across one `decode_one_frame`
/// invocation; the callback receives a `*mut FrameOutput` via VT's
/// per-frame `source_frame_refcon`, writes to it, and the caller
/// reads the populated state once `decode_frame` returns and the
/// `wait_for_asynchronous_frames` fence drains any queued work.
///
/// Routing through `source_frame_refcon` rather than a `thread_local!`
/// avoids the case where VT schedules the callback on a different
/// thread than the one calling `decode_frame` — the earlier
/// thread-local approach lost the captured pixel buffer in that case.
///
/// # Memory ordering
///
/// The callback may fire on a VT worker thread, so the caller's
/// read of `frame_output.pixel_buf` after `decode_frame` returns
/// is — in theory — racing with the callback's write. Apple's VT
/// documentation establishes the happens-before relationship for
/// us:
///
/// 1. With `VTDecodeFrameFlags::empty()` (no
///    `kVTDecodeFrame_EnableAsynchronousDecompression`),
///    `VTDecompressionSessionDecodeFrame` *blocks the caller until
///    the callback returns* per the docs — the function's return
///    is the synchronization edge.
/// 2. `VTDecompressionSessionWaitForAsynchronousFrames` is a hard
///    fence even for sessions that schedule async work; it doesn't
///    return until every queued callback has completed.
///
/// Together those two guarantees give us a sync edge ordering the
/// callback's writes vs. the caller's reads — same semantics as
/// `pthread_barrier_wait` for a 2-thread barrier. We therefore use
/// plain (non-atomic) loads on the caller side; any acquire fence
/// the platform requires is already issued by VT's blocking call.
struct FrameOutput {
    status: i32,
    pixel_buf: Option<CFRetained<CVPixelBuffer>>,
}

#[derive(Default)]
pub(super) struct Inner {
    /// Cached `VTDecompressionSession` + the format description it was
    /// built from. Rebuilt when the next HvccParams has different
    /// dimensions, pixel format or parameter sets than the cached one.
    cached: Option<Cached>,
}

struct Cached {
    width: u32,
    height: u32,
    pixel_format: u32,
    session: CFRetained<VTDecompressionSession>,
    format_desc: CFRetained<CMFormatDescription>,
    length_size: u8,
    parameter_sets: Vec<Vec<u8>>,
    poolable: bool,
}

// SAFETY: see VideoToolboxBackend's unsafe impl Send — CF types here are
// reference-counted and the underlying VT session is thread-safe.
unsafe impl Send for Cached {}
// SAFETY: same as Cached above — Inner holds only Send-safe components.
unsafe impl Send for Inner {}

const MAX_IDLE_SESSIONS: usize = 2;
// Bound the size of decoded surfaces kept alive by each idle session.
const MAX_IDLE_CODED_PIXELS: u64 = 1920 * 1088;
static IDLE_SESSIONS: Mutex<VecDeque<Cached>> = Mutex::new(VecDeque::new());

impl Cached {
    fn matches(&self, config: &HvccParams<'_>, pixel_format: u32) -> bool {
        self.width == config.width
            && self.height == config.height
            && self.pixel_format == pixel_format
            && self.length_size == config.length_size
            && self
                .parameter_sets
                .iter()
                .map(Vec::as_slice)
                .eq(config.nal_units.iter().copied())
    }
}

fn retain_idle(cached: Option<Cached>) {
    let Some(cached) = cached.filter(|cached| cached.poolable) else {
        return;
    };
    let evicted = {
        let mut idle = IDLE_SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let evicted = if idle.len() == MAX_IDLE_SESSIONS {
            idle.pop_front()
        } else {
            None
        };
        idle.push_back(cached);
        evicted
    };
    drop(evicted);
}

impl Drop for Inner {
    fn drop(&mut self) {
        retain_idle(self.cached.take());
    }
}

// Idle sessions must not depend on reference pictures, carry a new
// parameter set, or contain an additional picture. The scan follows
// the hvcC lengths without touching slice payloads beyond their headers.
fn is_independent_still(mut data: &[u8], length_size: u8) -> bool {
    if !(1..=4).contains(&length_size) {
        return false;
    }
    let mut picture_kind = None;
    for _ in 0..16 {
        if data.is_empty() {
            break;
        }
        let Some((prefix, rest)) = data.split_at_checked(length_size as usize) else {
            return false;
        };
        let length = prefix
            .iter()
            .fold(0usize, |size, &byte| size << 8 | usize::from(byte));
        let Some((nal, rest)) = rest.split_at_checked(length) else {
            return false;
        };
        let [first, second, payload @ ..] = nal else {
            return false;
        };
        if first & 0x81 != 0 || second >> 3 != 0 || second & 7 == 0 {
            return false;
        }
        match (first >> 1) & 0x3f {
            kind @ (19 | 20) => {
                let Some(&header) = payload.first() else {
                    return false;
                };
                let starts_picture = header & 0x80 != 0;
                if picture_kind.map_or(!starts_picture, |previous| {
                    starts_picture || previous != kind
                }) {
                    return false;
                }
                picture_kind = Some(kind);
            }
            35 | 38..=40 => {} // AUD, filler data, and prefix/suffix SEI.
            _ => return false,
        }
        data = rest;
    }
    data.is_empty() && picture_kind.is_some()
}

impl Inner {
    pub(super) fn decode(
        &mut self,
        config: &HvccParams<'_>,
        image_data: &[u8],
        stop: &dyn enough::Stop,
    ) -> Result<DecodedFrame, BackendError> {
        if stop.should_stop() {
            return Err(BackendError::Cancelled);
        }
        if config.chroma_format_idc != 1
            || !matches!(config.bit_depth_luma, 8 | 10)
            || config.bit_depth_chroma != config.bit_depth_luma
        {
            return Err(BackendError::Decode(format!(
                "VideoToolbox requires matching 8- or 10-bit 4:2:0 components, got luma depth {}, chroma depth {} and format {}",
                config.bit_depth_luma, config.bit_depth_chroma, config.chroma_format_idc
            )));
        }
        let pixel_format = pixel_format(config);
        let poolable = cfg!(all(target_os = "macos", target_arch = "aarch64"))
            && u64::from(config.coded_width) * u64::from(config.coded_height)
                <= MAX_IDLE_CODED_PIXELS
            && is_independent_still(image_data, config.length_size);
        let mut reused = false;
        if self
            .cached
            .as_ref()
            .is_none_or(|cached| !cached.matches(config, pixel_format))
        {
            let previous = self.cached.take();
            if poolable {
                let mut idle = IDLE_SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(index) = idle
                    .iter()
                    .position(|cached| cached.matches(config, pixel_format))
                {
                    self.cached = idle.remove(index);
                    reused = true;
                }
            }
            retain_idle(previous);
            if self.cached.is_none() {
                self.cached = Some(build_cached(config, pixel_format)?);
            }
        }
        let cached = self.cached.as_mut().expect("cached set above");
        cached.poolable &= poolable;
        let mut result = decode_one_frame(cached, config, image_data);
        if reused && result.is_err() {
            // Drop the failed session before asking VideoToolbox for a new one.
            self.cached = None;
            if stop.should_stop() {
                return Err(BackendError::Cancelled);
            }
            let mut fresh = build_cached(config, pixel_format)?;
            fresh.poolable = poolable;
            result = decode_one_frame(&fresh, config, image_data);
            self.cached = Some(fresh);
        }
        if result.is_err() {
            self.cached = None;
        }
        result
    }
}

#[cfg(test)]
mod idle_tests {
    use super::is_independent_still;

    #[test]
    fn idle_session_requires_one_self_contained_idr() {
        // Two-byte length prefixes, layer 0, temporal_id_plus1 = 1.
        let prefix_sei = [0, 3, 39 << 1, 1, 0x80];
        let first_slice = [0, 3, 19 << 1, 1, 0x80];
        let next_slice = [0, 3, 19 << 1, 1, 0];
        let inter_slice = [0, 3, 1 << 1, 1, 0x80];
        let inline_sps = [0, 3, 33 << 1, 1, 0x80];
        let valid = [prefix_sei, first_slice, next_slice].concat();
        assert!(is_independent_still(&valid, 2));
        assert!(!is_independent_still(&valid[..valid.len() - 1], 2));
        assert!(!is_independent_still(&next_slice, 2));
        assert!(!is_independent_still(&inter_slice, 2));
        assert!(!is_independent_still(
            &[inline_sps, first_slice].concat(),
            2
        ));
        assert!(!is_independent_still(
            &[first_slice, first_slice].concat(),
            2
        ));
        assert!(!is_independent_still(
            &[first_slice, inter_slice].concat(),
            2
        ));
    }
}

/// Probe VideoToolbox HEVC decode availability. Returns true on every
/// shipping macOS 10.13+ / iOS 11+ / tvOS 11+ / visionOS 1+ — VT is
/// always present on apple targets; the function exists so future
/// hardware-only checks have a place to live.
pub(super) fn is_available() -> bool {
    // VT is always available on apple targets we compile for. Returning
    // true blindly is fine — the dispatcher's fallthrough catches the
    // (extremely rare) case where DecodeFrame fails on an unsupported
    // bitstream.
    true
}

fn build_cached(config: &HvccParams<'_>, pixel_format: u32) -> Result<Cached, BackendError> {
    let format_desc = build_format_description(config)?;
    let session = build_session(&format_desc, pixel_format)?;
    Ok(Cached {
        width: config.width,
        height: config.height,
        pixel_format,
        session,
        format_desc,
        length_size: config.length_size,
        parameter_sets: config.nal_units.iter().map(|nal| nal.to_vec()).collect(),
        poolable: true,
    })
}

fn build_format_description(
    config: &HvccParams<'_>,
) -> Result<CFRetained<CMFormatDescription>, BackendError> {
    if config.nal_units.is_empty() {
        return Err(BackendError::Decode(
            "no parameter set NALs in HvccParams".into(),
        ));
    }
    // CMVideoFormatDescriptionCreateFromHEVCParameterSets takes a parallel
    // array of pointers + sizes; build them on the stack.
    let mut pointers: Vec<NonNull<u8>> = Vec::with_capacity(config.nal_units.len());
    let mut sizes: Vec<usize> = Vec::with_capacity(config.nal_units.len());
    for nal in config.nal_units {
        if nal.is_empty() {
            continue;
        }
        // SAFETY: nal is a non-empty slice; `as_ptr` is non-null and we
        // immediately use a NonNull wrapper. The pointer is read-only
        // for VT but the CM API signature uses *mut u8 — cast is sound
        // because VT promises not to write through it.
        pointers.push(unsafe { NonNull::new_unchecked(nal.as_ptr() as *mut u8) });
        sizes.push(nal.len());
    }
    if pointers.is_empty() {
        return Err(BackendError::Decode("all parameter set NALs empty".into()));
    }

    let mut format_desc: *const CMFormatDescription = ptr::null();
    // SAFETY: pointers / sizes both have the same length; nal_unit_header_length=4
    // matches hvcC standard. We pass valid non-null out-pointer for
    // format_description_out. extensions=None is documented as accepted.
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            None,
            pointers.len(),
            NonNull::new_unchecked(pointers.as_mut_ptr()),
            NonNull::new_unchecked(sizes.as_mut_ptr()),
            i32::from(config.length_size),
            None,
            NonNull::new_unchecked(&raw mut format_desc),
        )
    };
    if status != 0 {
        return Err(BackendError::Decode(format!(
            "CMVideoFormatDescriptionCreateFromHEVCParameterSets failed: OSStatus {status}"
        )));
    }
    let format_desc = NonNull::new(format_desc.cast_mut()).ok_or_else(|| {
        BackendError::Decode(
            "CMVideoFormatDescriptionCreateFromHEVCParameterSets returned null".into(),
        )
    })?;
    // SAFETY: status == 0 and pointer is non-null per the API contract;
    // CFRetained takes ownership of the +1 refcount returned by the
    // *Create* function (Create Rule).
    Ok(unsafe { CFRetained::from_raw(format_desc) })
}

fn pixel_format(config: &HvccParams<'_>) -> u32 {
    match (config.bit_depth_luma == 10, config.full_range) {
        (true, true) => kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
        (true, false) => kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
        (false, true) => kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        (false, false) => kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    }
}

fn build_session(
    format_desc: &CMFormatDescription,
    pixel_format: u32,
) -> Result<CFRetained<VTDecompressionSession>, BackendError> {
    // Ask VT for biplanar output in the bitstream's native depth and range.
    let dest_attrs = build_destination_attrs(pixel_format)?;

    let callback_record = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(decode_callback),
        decompressionOutputRefCon: ptr::null_mut(),
    };

    let mut session: *mut VTDecompressionSession = ptr::null_mut();
    // SAFETY: VTDecompressionSession::create is the documented session
    // constructor; format_desc is a live CFRetained; dest_attrs is a
    // CFDictionary we hold; callback_record points to a valid struct
    // for the lifetime of this call (VT copies it).
    // Up-cast from CFRetained<CFDictionary<CFString, CFType>> to &CFDictionary
    // (the generic-erased form VT expects). CFDictionary<K, V> impls
    // AsRef<CFDictionary> via the cf_type! macro.
    let dest_attrs_base: &objc2_core_foundation::CFDictionary =
        <objc2_core_foundation::CFDictionary<
            objc2_core_foundation::CFString,
            objc2_core_foundation::CFType,
        > as AsRef<objc2_core_foundation::CFDictionary>>::as_ref(&dest_attrs);
    // SAFETY: VTDecompressionSession::create is the documented session
    // constructor; format_desc + dest_attrs_base are live CF handles;
    // callback_record points to a valid struct that VT copies; the out
    // pointer is non-null per `NonNull::new_unchecked` of a `&raw mut`.
    let status = unsafe {
        VTDecompressionSession::create(
            None,
            format_desc,
            None,
            Some(dest_attrs_base),
            &callback_record,
            NonNull::new_unchecked(&raw mut session),
        )
    };
    if status != 0 {
        return Err(BackendError::Decode(format!(
            "VTDecompressionSessionCreate failed: OSStatus {status}"
        )));
    }
    let session = NonNull::new(session)
        .ok_or_else(|| BackendError::Decode("VTDecompressionSessionCreate returned null".into()))?;
    // SAFETY: Create Rule transfer of the +1 refcount.
    Ok(unsafe { CFRetained::from_raw(session) })
}

/// Build the destination pixel buffer attributes dictionary requesting
/// the given `pixel_fmt` plus an empty IOSurface properties dict.
///
/// Without `kCVPixelBufferIOSurfacePropertiesKey` the decoder still works
/// on most paths but some hardware variants require it to share buffers
/// across processes. Including an empty dict is the documented "use
/// defaults" form.
fn build_destination_attrs(
    pixel_fmt: u32,
) -> Result<
    CFRetained<CFDictionary<objc2_core_foundation::CFString, objc2_core_foundation::CFType>>,
    BackendError,
> {
    let pixel_fmt_i32: i32 = pixel_fmt as i32;
    // SAFETY: CFNumber::new is the documented constructor; value_ptr
    // points to a live local of the matching CFNumberType.
    let pixel_fmt_num: CFRetained<CFNumber> = unsafe {
        CFNumber::new(
            None,
            CFNumberType::SInt32Type,
            (&raw const pixel_fmt_i32).cast(),
        )
    }
    .ok_or_else(|| BackendError::Decode("CFNumber::new(SInt32) returned null".into()))?;
    let empty_iosurface = empty_dict();

    // SAFETY: extern statics are unsafe by default; both are read-only
    // CFStringRef constants exported by CoreVideo.
    let keys: [&objc2_core_foundation::CFString; 2] = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferIOSurfacePropertiesKey,
        ]
    };
    // Each CF concrete type impls AsRef<CFType>; deref the CFRetained
    // wrapper down to the concrete type and call `.as_ref()` to upcast.
    let pixel_fmt_ref: &objc2_core_foundation::CFType =
        <CFNumber as AsRef<objc2_core_foundation::CFType>>::as_ref(&pixel_fmt_num);
    let empty_ref: &objc2_core_foundation::CFType =
        <CFDictionary<objc2_core_foundation::CFType, objc2_core_foundation::CFType> as AsRef<
            objc2_core_foundation::CFType,
        >>::as_ref(&empty_iosurface);
    let values: [&objc2_core_foundation::CFType; 2] = [pixel_fmt_ref, empty_ref];
    Ok(CFDictionary::<
        objc2_core_foundation::CFString,
        objc2_core_foundation::CFType,
    >::from_slices(&keys[..], &values[..]))
}

fn empty_dict()
-> CFRetained<CFDictionary<objc2_core_foundation::CFType, objc2_core_foundation::CFType>> {
    CFDictionary::<objc2_core_foundation::CFType, objc2_core_foundation::CFType>::empty()
}

/// VT output callback. VT hands us:
///   * `source_frame_ref_con` — the per-frame refcon we passed to
///     `decode_frame`; we point this at a stack-allocated
///     [`FrameOutput`] in `decode_one_frame`. Writing to it directly
///     (rather than a `thread_local!`) avoids data loss when VT
///     schedules the callback on a worker thread.
///   * `status` — `OSStatus` 0 on success, error code otherwise.
///   * `image_buffer` — the decoded `CVPixelBuffer` (typedef'd as
///     `CVImageBuffer` in CM headers). May be null on failure.
///
/// SAFETY: the caller (`decode_one_frame`) keeps `*source_frame_ref_con`
/// live across the entire `decode_frame` + `wait_for_asynchronous_frames`
/// sequence; image_buffer is borrowed from VT so we CFRetain it.
unsafe extern "C-unwind" fn decode_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: VTDecodeInfoFlags,
    image_buffer: *mut CVImageBuffer,
    _presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: the caller passes a `&mut FrameOutput` cast to `*mut c_void`
    // via `source_frame_refcon` in `decode_frame`; this is the same
    // pointer coming back to us, valid for the duration of the call.
    let out = unsafe { &mut *source_frame_ref_con.cast::<FrameOutput>() };
    out.status = status;
    if status != 0 || image_buffer.is_null() {
        return;
    }
    // SAFETY: image_buffer is a CVImageBufferRef borrowed by VT.
    // CVImageBuffer / CVPixelBuffer are documented aliases in
    // CVImageBuffer.h; the cast is the standard VT pattern.
    // CFRetained::retain bumps the refcount so it outlives the
    // callback.
    let pixel_buf =
        unsafe { CFRetained::retain(NonNull::new_unchecked(image_buffer.cast::<CVPixelBuffer>())) };
    out.pixel_buf = Some(pixel_buf);
}

fn decode_one_frame(
    cached: &Cached,
    config: &HvccParams<'_>,
    image_data: &[u8],
) -> Result<DecodedFrame, BackendError> {
    // Build a CMBlockBuffer wrapping the slice NAL bytes. VT will keep
    // a reference to this buffer for the duration of the decode; we keep
    // the source bytes alive via the &[u8] borrow which outlives this
    // function.
    let block_buffer = build_block_buffer(image_data)?;
    let sample_buffer = build_sample_buffer(&block_buffer, &cached.format_desc, image_data.len())?;

    // Per-call output state; the callback writes into it via the
    // source_frame_refcon we pass to decode_frame. Pinned across the
    // decode + wait fence so the callback (which may fire on a VT
    // worker thread) can safely write through the pointer.
    let mut frame_output = FrameOutput {
        status: 0,
        pixel_buf: None,
    };

    // Decode synchronously. Passing 0 for flags (no
    // EnableAsynchronousDecompression) makes VT call the callback before
    // returning per the documented contract; the
    // WaitForAsynchronousFrames below is a defensive fence for the rare
    // session that queues anyway.
    let mut info_flags = VTDecodeInfoFlags::empty();
    // SAFETY: session and sample_buffer are valid CFRetained handles;
    // source_frame_refcon points at `frame_output` which lives through
    // the wait fence below.
    let status = unsafe {
        VTDecompressionSession::decode_frame(
            &cached.session,
            &sample_buffer,
            VTDecodeFrameFlags::empty(),
            (&raw mut frame_output).cast::<c_void>(),
            &raw mut info_flags,
        )
    };
    if status != 0 {
        return Err(BackendError::Decode(format!(
            "VTDecompressionSessionDecodeFrame failed: OSStatus {status}"
        )));
    }

    // Fence on any queued async work.
    // SAFETY: standard VT API; session is alive.
    let wait_status =
        unsafe { VTDecompressionSession::wait_for_asynchronous_frames(&cached.session) };
    if wait_status != 0 {
        return Err(BackendError::Decode(format!(
            "VTDecompressionSessionWaitForAsynchronousFrames failed: OSStatus {wait_status}"
        )));
    }

    if frame_output.status != 0 {
        return Err(BackendError::Decode(format!(
            "VT decode callback reported OSStatus {}",
            frame_output.status
        )));
    }
    let pixel_buf = frame_output
        .pixel_buf
        .take()
        .ok_or_else(|| BackendError::Decode("VT decode produced no pixel buffer".into()))?;

    read_pixel_buffer(&pixel_buf, config)
}

fn build_block_buffer(data: &[u8]) -> Result<CFRetained<CMBlockBuffer>, BackendError> {
    let mut bb: *mut CMBlockBuffer = ptr::null_mut();
    // SAFETY: `block_allocator = kCFAllocatorNull` is the documented
    // "borrowed memory" allocator — CMBlockBuffer wraps the pointer
    // and calls the null allocator's `deallocate` (a no-op) on
    // release. With `None` (which Rust maps to nullptr →
    // kCFAllocatorDefault), the system tries to `free()` our `&[u8]`
    // backing memory on drop → SIGABRT "Non-aligned pointer being
    // freed" because the slice data was never malloc'd.
    //
    // The CM docs explicitly call this out under
    // `CMBlockBufferCreateWithMemoryBlock`:
    //   > "If blockAllocator is kCFAllocatorNull, the memory block
    //   >  will not be deallocated when the buffer is released."
    // SAFETY: kCFAllocatorNull is a statically-exported global Core
    // Foundation symbol; reading it through the objc2 binding is the
    // documented way to access the singleton.
    let null_allocator =
        unsafe { kCFAllocatorNull }.expect("kCFAllocatorNull is statically present");
    // SAFETY: data pointer + length describe a live borrow that
    // outlives this function (see the lifetime argument in the doc
    // comment); CMBlockBufferCreateWithMemoryBlock with a non-null
    // blockAllocator + null_allocator gives the borrowed-memory
    // contract — the buffer wraps but never frees the bytes. bb is
    // a valid out-pointer; NonNull::new_unchecked is safe because
    // `&raw mut bb` is never null.
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            data.as_ptr() as *mut c_void,
            data.len(),
            Some(null_allocator),
            ptr::null(),
            0,
            data.len(),
            0,
            NonNull::new_unchecked(&raw mut bb),
        )
    };
    if status != 0 {
        return Err(BackendError::Decode(format!(
            "CMBlockBuffer::create_with_memory_block failed: OSStatus {status}"
        )));
    }
    let bb = NonNull::new(bb)
        .ok_or_else(|| BackendError::Decode("CMBlockBuffer::create returned null".into()))?;
    // SAFETY: Create Rule transfer.
    Ok(unsafe { CFRetained::from_raw(bb) })
}

fn build_sample_buffer(
    block_buffer: &CMBlockBuffer,
    format_desc: &CMFormatDescription,
    data_len: usize,
) -> Result<CFRetained<CMSampleBuffer>, BackendError> {
    // Single-sample, single-size buffer with placeholder timing.
    let sizes = [data_len];
    let timing = [CMSampleTimingInfo {
        duration: CMTime {
            value: 1,
            timescale: 60,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        },
        presentationTimeStamp: CMTime {
            value: 0,
            timescale: 60,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        },
        decodeTimeStamp: CMTime {
            value: 0,
            timescale: 60,
            flags: CMTimeFlags::empty(),
            epoch: 0,
        },
    }];

    let mut sb: *mut CMSampleBuffer = ptr::null_mut();
    // SAFETY: data_buffer is already-ready (data_ready=true), no
    // make_data_ready_callback needed; single timing + single size entries
    // both length 1 matching num_samples.
    let status = unsafe {
        CMSampleBuffer::create(
            None,
            Some(block_buffer),
            true,
            None,
            ptr::null_mut(),
            Some(format_desc),
            1,
            1,
            timing.as_ptr(),
            1,
            sizes.as_ptr(),
            NonNull::new_unchecked(&raw mut sb),
        )
    };
    if status != 0 {
        return Err(BackendError::Decode(format!(
            "CMSampleBufferCreate failed: OSStatus {status}"
        )));
    }
    let sb = NonNull::new(sb)
        .ok_or_else(|| BackendError::Decode("CMSampleBufferCreate returned null".into()))?;
    // SAFETY: Create Rule transfer.
    Ok(unsafe { CFRetained::from_raw(sb) })
}

fn read_pixel_buffer(
    pixel_buf: &CVPixelBuffer,
    config: &HvccParams<'_>,
) -> Result<DecodedFrame, BackendError> {
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
        CVPixelBufferUnlockBaseAddress,
    };

    let actual_format = CVPixelBufferGetPixelFormatType(pixel_buf);
    let expected_format = pixel_format(config);
    if actual_format != expected_format {
        return Err(BackendError::Decode(format!(
            "VideoToolbox returned pixel format {actual_format:#010x}, expected {expected_format:#010x}"
        )));
    }

    // SAFETY: locking with read-only flag is the documented way to access
    // pixel data; the Unlock pairs at the end of this function.
    let lock_status =
        unsafe { CVPixelBufferLockBaseAddress(pixel_buf, CVPixelBufferLockFlags::ReadOnly) };
    if lock_status != 0 {
        return Err(BackendError::Decode(format!(
            "CVPixelBufferLockBaseAddress failed: CVReturn {lock_status}"
        )));
    }

    // objc2-core-video marks these getters as safe; only the pointer
    // arithmetic reads inside the unpack loops below need `unsafe`.
    let pb_w = CVPixelBufferGetWidth(pixel_buf);
    let pb_h = CVPixelBufferGetHeight(pixel_buf);
    // VT decodes at the bitstream-coded picture size; the visible region is
    // the SPS conformance window `[crop_left, ..)` × `[crop_top, ..)`. The
    // output planes are sized for the VISIBLE region (config.width/height)
    // and copied starting at coded coordinate (crop_left, crop_top), mirroring
    // the MediaFoundation backend's pixels.rs. Without applying the crop, a
    // bitstream with a top/left conformance offset yields spatially shifted
    // pixels.
    let w = config.width as usize;
    let h = config.height as usize;
    let crop_x = config.crop_left as usize;
    let crop_y = config.crop_top as usize;
    // The visible window must fit inside the decoded buffer: the last visible
    // luma sample is at coded (crop_x + w - 1, crop_y + h - 1).
    let need_w = crop_x.saturating_add(w);
    let need_h = crop_y.saturating_add(h);
    if pb_w < need_w || pb_h < need_h {
        // SAFETY: must pair the Lock above.
        unsafe { CVPixelBufferUnlockBaseAddress(pixel_buf, CVPixelBufferLockFlags::ReadOnly) };
        return Err(BackendError::Decode(format!(
            "CVPixelBuffer too small: {pb_w}x{pb_h} < visible {w}x{h} at crop ({crop_x},{crop_y})"
        )));
    }
    let half_w = w / 2;
    let half_h = h / 2;
    // Chroma crop in 4:2:0: every-other luma sample → halve the offsets.
    let chroma_cx = crop_x / 2;
    let chroma_cy = crop_y / 2;
    let mut y_plane = vec![0u16; w * h];
    let mut cb_plane = vec![0u16; half_w * half_h];
    let mut cr_plane = vec![0u16; half_w * half_h];

    let y_base = CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 0);
    let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 0);
    let uv_base = CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 1);
    let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 1);

    // CVPixelBufferGetBaseAddressOfPlane can return NULL for a non-planar
    // buffer (or if the plane index is out of range). Reading through a null
    // base would be undefined behavior, so bail to BackendError::Decode and
    // let the dispatcher fall through.
    if y_base.is_null() || uv_base.is_null() {
        // SAFETY: must pair the Lock above.
        unsafe { CVPixelBufferUnlockBaseAddress(pixel_buf, CVPixelBufferLockFlags::ReadOnly) };
        return Err(BackendError::Decode(
            "CVPixelBufferGetBaseAddressOfPlane returned null (non-planar buffer?)".into(),
        ));
    }

    if config.bit_depth_luma == 10 {
        // Core Video stores each 10-bit code in the high bits of a LE word.
        for row in 0..h {
            // SAFETY: visible row (crop_y + row) is within the pb_h-row Y
            // plane per the bounds check above; y_stride is the per-row byte
            // count.
            let row_ptr = unsafe { (y_base as *const u8).add((crop_y + row) * y_stride) };
            // SAFETY: row covers at least 2*(crop_x + w) bytes (u16 per pixel),
            // and the bounds check guarantees crop_x + w <= pb_w <=
            // y_stride/2.
            let row_slice = unsafe { std::slice::from_raw_parts(row_ptr, 2 * (crop_x + w)) };
            for x in 0..w {
                let off = 2 * (crop_x + x);
                let v = (u16::from(row_slice[off + 1]) << 8) | u16::from(row_slice[off]);
                y_plane[row * w + x] = v >> 6;
            }
        }
        for row in 0..half_h {
            // SAFETY: visible chroma row (chroma_cy + row) is within the UV
            // plane; uv_stride is the per-row byte count.
            let row_ptr = unsafe { (uv_base as *const u8).add((chroma_cy + row) * uv_stride) };
            // SAFETY: 4 bytes per UV pair (u16 Cb + u16 Cr) covering up to
            // (chroma_cx + half_w) pairs.
            let row_slice =
                unsafe { std::slice::from_raw_parts(row_ptr, 4 * (chroma_cx + half_w)) };
            for x in 0..half_w {
                let off = 4 * (chroma_cx + x);
                let cb = (u16::from(row_slice[off + 1]) << 8) | u16::from(row_slice[off]);
                let cr = (u16::from(row_slice[off + 3]) << 8) | u16::from(row_slice[off + 2]);
                cb_plane[row * half_w + x] = cb >> 6;
                cr_plane[row * half_w + x] = cr >> 6;
            }
        }
    } else {
        // NV12 8-bit: zero-extend u8 → u16 in [0, 255] range.
        for row in 0..h {
            // SAFETY: visible row (crop_y + row) inside the Y plane.
            let row_ptr = unsafe { (y_base as *const u8).add((crop_y + row) * y_stride) };
            // SAFETY: row covers at least (crop_x + w) bytes.
            let row_slice = unsafe { std::slice::from_raw_parts(row_ptr, crop_x + w) };
            for x in 0..w {
                y_plane[row * w + x] = u16::from(row_slice[crop_x + x]);
            }
        }
        for row in 0..half_h {
            // SAFETY: visible chroma row (chroma_cy + row) inside the UV plane.
            let row_ptr = unsafe { (uv_base as *const u8).add((chroma_cy + row) * uv_stride) };
            // SAFETY: 2 bytes per UV pair covering up to (chroma_cx + half_w)
            // pairs.
            let row_slice =
                unsafe { std::slice::from_raw_parts(row_ptr, 2 * (chroma_cx + half_w)) };
            for x in 0..half_w {
                let off = 2 * (chroma_cx + x);
                cb_plane[row * half_w + x] = u16::from(row_slice[off]);
                cr_plane[row * half_w + x] = u16::from(row_slice[off + 1]);
            }
        }
    }

    // SAFETY: pairs the Lock above.
    unsafe { CVPixelBufferUnlockBaseAddress(pixel_buf, CVPixelBufferLockFlags::ReadOnly) };

    Ok(DecodedFrame {
        width: config.width,
        height: config.height,
        y_plane,
        cb_plane,
        cr_plane,
        bit_depth: config.bit_depth_luma,
        // The buffer above was unpacked as 4:2:0 and we already rejected any
        // other source format, so tag it 4:2:0 (1) rather than echoing back
        // config.chroma_format_idc (which is guaranteed == 1 here, but being
        // explicit prevents a future edit from re-introducing a mislabel).
        chroma_format: 1,
        // The crop was applied above (planes hold only the visible region), so
        // the returned frame carries no further crop.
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
