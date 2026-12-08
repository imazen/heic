//! Android NDK MediaCodec HEVC decode pipeline.
//!
//! Compile-gated to `target_os = "android"` by the parent module. Drives
//! `AMediaCodec` synchronously for independent still pictures:
//!
//! 1. Create the Android HEVC decoder with `AMediaCodec_createDecoderByType`.
//! 2. `AMediaFormat` with MIME, coded width/height, and `csd-0` set to
//!    Annex-B VPS+SPS+PPS.
//! 3. `AMediaCodec_configure(format, null surface, null crypto, 0)` —
//!    null surface selects ByteBuffer output. Eligible x86-64 emulator
//!    software tiles use a CPU-readable YUV surface instead.
//! 4. `AMediaCodec_start`.
//! 5. Input: `dequeueInputBuffer` → `getInputBuffer` → memcpy
//!    Annex-B slice payload → `queueInputBuffer` with
//!    an end-of-stream flag when the codec needs to drain. Independent
//!    grid tiles can be queued together while the codec is running.
//! 6. Output: `dequeueOutputBuffer` with timeout; handle
//!    `INFO_OUTPUT_FORMAT_CHANGED` (re-query format) and
//!    `INFO_TRY_AGAIN_LATER` (retry); on success, unpack the byte
//!    buffer using the color-format key from `getOutputFormat`.
//! 7. `AMediaCodec_releaseOutputBuffer(idx, false)` + `stop` + `delete`.
//!
//! Pixel formats handled (chroma byte order resolved per color-format key):
//!
//! - `COLOR_FormatYUV420SemiPlanar` (NV12): Y plane + interleaved UV with
//!   Cb before Cr — the OMX contract for this constant. Most common on
//!   hardware decoders.
//! - Vendor NV21 semi-planar (`OMX_QCOM_COLOR_FormatYVU420SemiPlanar`,
//!   `OMX_SEC_COLOR_FormatNV21Linear`): interleaved UV with Cr before Cb;
//!   unpacked with the chroma byte order swapped relative to NV12.
//! - `COLOR_FormatYUV420Planar` / `…PackedPlanar` (I420): Y plane + U plane
//!   + V plane. Software decoder default.
//! - `COLOR_FormatYUVP010` (P010, 10-bit): u16 samples, MSB-aligned.
//!
//! `COLOR_FormatYUV420Flexible` is **rejected** in this ByteBuffer path:
//! its concrete chroma byte order (NV12 vs NV21 vs planar) is unspecified
//! without the AImage plane API (`AMediaCodec_getOutputImage`), which
//! ndk-sys 0.6 does not expose. Guessing NV12 risks a red/blue swap on
//! devices that back FLEXIBLE with NV21, so we fall through instead.
//!
//! For every other (unrecognized) color format we surface
//! `BackendError::Decode(...)` so the dispatcher can fall through to the
//! pure-Rust backend.

#![cfg(target_os = "android")]

use core::ffi::CStr;
use core::ptr::{self, NonNull};
use std::vec;
use std::vec::Vec;

use heic_core::{BackendError, DecodedFrame, HvccParams};
use ndk_sys as ndk;

// ── Public color-format identifiers (MediaCodec OMX color formats) ────────
//
// These constants are mirrored from
// `android.media.MediaCodecInfo.CodecCapabilities` and OMX_COLOR_FORMATTYPE.
// NDK headers expose them as macros, but ndk-sys 0.6 doesn't re-export them
// — declare locally per the docs.

const COLOR_FORMAT_YUV420_PLANAR: i32 = 19;
const COLOR_FORMAT_YUV420_PACKED_PLANAR: i32 = 20;
const COLOR_FORMAT_YUV420_SEMI_PLANAR: i32 = 21;
const COLOR_FORMAT_YUV420_PACKED_SEMI_PLANAR: i32 = 39;
const COLOR_FORMAT_YUV420_FLEXIBLE: i32 = 0x7F42_0888;
const COLOR_FORMAT_YUV_P010: i32 = 54;

// Vendor NV21 (Cr-before-Cb interleaved) semi-planar formats. Unlike the
// generic OMX `SemiPlanar` constant (which is NV12 / Cb-before-Cr by the
// OMX contract), these report a reversed chroma byte order. Treating them
// as NV12 swaps Cb/Cr → red/blue swap. We map the well-known vendor values
// to an explicit NV21 unpack; anything else semi-planar we cannot prove the
// ordering of from a raw ByteBuffer is rejected below.
//
// `OMX_QCOM_COLOR_FormatYVU420SemiPlanar` (Qualcomm) and
// `OMX_SEC_COLOR_FormatNV21Linear` (Samsung).
const COLOR_FORMAT_QCOM_YVU420_SEMI_PLANAR: i32 = 0x7FA3_0C00u32 as i32;
const COLOR_FORMAT_SEC_NV21_LINEAR: i32 = 0x7F00_0001;

// Buffer flags
const BUFFER_FLAG_END_OF_STREAM: u32 = 4;

// dequeueOutputBuffer special return values
const INFO_TRY_AGAIN_LATER: isize = -1;
const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
const DEQUEUE_POLL_US: i64 = 20_000;

mod async_io;
#[cfg(target_arch = "x86_64")]
mod emulator_mapper;
#[cfg(target_arch = "x86_64")]
mod image_reader;
mod ndk_symbols;
use async_io::{AsyncIo, Output as AsyncOutput};
#[cfg(target_arch = "x86_64")]
use image_reader::ImageReader;

/// Reuse drained software codecs across requests on the emulator.
#[cfg(target_arch = "x86_64")]
static IDLE_GRID_CODECS: std::sync::Mutex<[Option<Cached>; 2]> =
    std::sync::Mutex::new([None, None]);

#[derive(Default)]
pub(super) struct Inner {
    /// Codec, parameter sets, and last reported output layout for one stream.
    cached: Option<Cached>,
    prefer_undrained: bool,
}

struct Cached {
    width: u32,
    height: u32,
    bit_depth: u8,
    codec: NonNull<ndk::AMediaCodec>,
    async_io: Option<AsyncIo>,
    #[cfg(target_arch = "x86_64")]
    reader: Option<ImageReader>,
    codec_config: Vec<u8>,
    color_format: i32,
    stride: i32,
    slice_height: i32,
    requires_eos: bool,
    resend_parameter_sets: bool,
    emulator_software: bool,
    timestamp_us: i64,
    #[cfg(target_arch = "x86_64")]
    reusable: bool,
}

impl Cached {
    fn matches_grid_config(&self, config: &HvccParams<'_>) -> bool {
        self.matches_grid_format(config) && self.has_parameter_sets(config.nal_units)
    }

    fn matches_grid_format(&self, config: &HvccParams<'_>) -> bool {
        self.width == config.coded_width.max(config.width)
            && self.height == config.coded_height.max(config.height)
            && self.bit_depth == config.bit_depth_luma
    }

    /// Restart a drained surface codec with the next picture's parameter sets.
    #[cfg(target_arch = "x86_64")]
    fn reconfigure_grid(&mut self, config: &HvccParams<'_>) -> Result<(), BackendError> {
        let window =
            self.reader
                .as_ref()
                .and_then(ImageReader::window)
                .ok_or(BackendError::Unavailable(
                    "MediaCodec grid window is unavailable",
                ))?;
        let csd0 = heic_core::nal::annexb_parameter_sets(config.nal_units);
        let format = build_format(self.width, self.height, self.bit_depth, &csd0)?;
        // SAFETY: the drained codec and its window are still owned by this cache entry.
        let status = unsafe { ndk::AMediaCodec_stop(self.codec.as_ptr()) };
        if status != ndk::media_status_t::AMEDIA_OK {
            return Err(BackendError::Decode(format!(
                "AMediaCodec_stop failed: {status:?}"
            )));
        }

        configure_existing_codec(self.codec, &format, window.as_ptr())?;
        self.codec_config = csd0;
        self.color_format = COLOR_FORMAT_YUV420_FLEXIBLE;
        self.stride = self.width as i32;
        self.slice_height = self.height as i32;
        self.resend_parameter_sets = false;
        self.reusable = false;
        Ok(())
    }

    fn has_parameter_sets(&self, nal_units: &[&[u8]]) -> bool {
        let mut data = self.codec_config.as_slice();
        for &nal in nal_units {
            let Some(remaining) = data
                .strip_prefix(&[0, 0, 0, 1])
                .and_then(|d| d.strip_prefix(nal))
            else {
                return false;
            };
            data = remaining;
        }
        data.is_empty()
    }
}

// SAFETY: AMediaCodec is documented safe to use across threads when the
// instance is owned exclusively — the wrapper enforces single ownership.
unsafe impl Send for Cached {}

impl Drop for Cached {
    fn drop(&mut self) {
        // SAFETY: the wrapper owns the codec. Stop also accepts a codec
        // that has already stopped. Callback state remains live until delete
        // returns and Rust drops the fields of this struct.
        unsafe {
            ndk::AMediaCodec_stop(self.codec.as_ptr());
            ndk::AMediaCodec_delete(self.codec.as_ptr());
        }
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for Inner {
    fn drop(&mut self) {
        // Keep one drained software session. Two matching small surface
        // sessions can be useful when the next image also decodes in parallel.
        let Some(codec) = self.cached.as_ref().filter(|codec| {
            codec.emulator_software && codec.reusable && codec.width <= 1024 && codec.height <= 1024
        }) else {
            return;
        };
        let mut idle = IDLE_GRID_CODECS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let retain_pair = codec.reader.is_some()
            && codec.width <= 512
            && codec.height <= 512
            && idle.iter().flatten().all(|other| {
                other.reader.is_some()
                    && other.width == codec.width
                    && other.height == codec.height
                    && other.bit_depth == codec.bit_depth
                    && other.codec_config == codec.codec_config
            });
        let evicted = if retain_pair {
            let slot = idle.iter_mut().find(|slot| slot.is_none());
            if let Some(slot) = slot {
                *slot = self.cached.take();
                [None, None]
            } else {
                [std::mem::replace(&mut idle[0], self.cached.take()), None]
            }
        } else {
            std::mem::replace(&mut *idle, [self.cached.take(), None])
        };
        drop(idle);
        drop(evicted);
    }
}

impl Inner {
    pub(super) fn for_grid() -> Self {
        Self {
            cached: None,
            prefer_undrained: true,
        }
    }

    pub(super) fn decode(
        &mut self,
        config: &HvccParams<'_>,
        image_data: &[u8],
        stop: &dyn enough::Stop,
    ) -> Result<DecodedFrame, BackendError> {
        let needs_reconfig = self.prepare(config, stop, false)?;

        let cached = self.cached.as_mut().expect("cached set above");
        let result = decode_one_frame(cached, config, image_data, !needs_reconfig, stop);
        #[cfg(target_arch = "x86_64")]
        let retry = cached.requires_eos
            && cached.reader.is_some()
            && matches!(
                result,
                Err(BackendError::Decode(_) | BackendError::Unavailable(_))
            );
        #[cfg(not(target_arch = "x86_64"))]
        let retry = false;
        let result = if retry || matches!(result, Ok(None)) {
            // Retry an unavailable surface or a decoder that holds until EOS.
            // Release the first codec and its window before starting another.
            self.cached = None;
            if stop.should_stop() {
                return Err(BackendError::Cancelled);
            }
            let mut cached = build_codec(config, true, false, false)?;
            let result = decode_one_frame(&mut cached, config, image_data, false, stop);
            self.cached = Some(cached);
            result
        } else {
            result
        };
        let result = result.and_then(|frame| {
            frame.ok_or_else(|| BackendError::Decode("MediaCodec output timeout".into()))
        });
        if result.is_err() {
            self.cached = None;
        }
        result
    }

    fn prepare(
        &mut self,
        config: &HvccParams<'_>,
        stop: &dyn enough::Stop,
        optimize_stream: bool,
    ) -> Result<bool, BackendError> {
        if stop.should_stop() {
            return Err(BackendError::Cancelled);
        }
        #[cfg(target_arch = "x86_64")]
        let (restored, changed_parameter_sets) =
            if self.prefer_undrained && optimize_stream && self.cached.is_none() {
                let mut idle = IDLE_GRID_CODECS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let matching = idle.iter().position(|slot| {
                    slot.as_ref()
                        .is_some_and(|codec| codec.matches_grid_config(config))
                });
                let slot = matching.or_else(|| {
                    if !can_read_image(config) {
                        return None;
                    }
                    idle.iter().position(|slot| {
                        slot.as_ref().is_some_and(|codec| {
                            codec.reader.is_some() && codec.matches_grid_format(config)
                        })
                    })
                });
                if let Some(index) = slot {
                    self.cached = idle[index].take();
                    (true, matching.is_none())
                } else {
                    let evicted = std::mem::take(&mut *idle);
                    drop(idle);
                    drop(evicted);
                    (false, false)
                }
            } else {
                (false, false)
            };
        #[cfg(not(target_arch = "x86_64"))]
        let restored = false;

        #[cfg(target_arch = "x86_64")]
        if changed_parameter_sets {
            let cached = self.cached.as_mut().expect("restored codec");
            if cached.reconfigure_grid(config).is_ok() {
                return Ok(true);
            }
            // Release the previous session before creating its replacement.
            self.cached = None;
        }

        let needs_reconfig = self.cached.as_ref().is_none_or(|c| {
            #[cfg(target_arch = "x86_64")]
            let reader_mismatch = c.reader.as_ref().is_some_and(|reader| {
                !reader.matches_size(config.width, config.height)
                    || if c.requires_eos {
                        !can_read_still_surface(config)
                    } else {
                        !can_read_image(config)
                    }
            });
            #[cfg(not(target_arch = "x86_64"))]
            let reader_mismatch = false;
            reader_mismatch
                || (c.async_io.is_some() && !optimize_stream)
                || (c.emulator_software && !optimize_stream)
                || !c.matches_grid_config(config)
        });
        if !needs_reconfig {
            if !restored {
                return Ok(false);
            }
            let cached = self.cached.as_mut().expect("matching codec");
            // Keep the codec allocation across images, but discard the
            // earlier image's references and resupply the parameter sets.
            if flush_codec(cached.codec).is_ok() {
                cached.resend_parameter_sets = true;
                return Ok(false);
            }
        }

        self.cached = None; // Release the old codec before creating another.
        let create = || {
            build_codec(
                config,
                !self.prefer_undrained,
                optimize_stream,
                !self.prefer_undrained && !optimize_stream,
            )
        };
        #[cfg(target_arch = "x86_64")]
        let create = || {
            if self.prefer_undrained && optimize_stream && can_read_image(config) {
                emulator_mapper::during_mapper_setup(config.width, config.height, create)
            } else {
                create()
            }
        };
        self.cached = Some(create()?);
        Ok(true)
    }

    pub(super) fn decode_tiles(
        &mut self,
        config: &HvccParams<'_>,
        tiles: &[&[u8]],
        stop: &dyn enough::Stop,
    ) -> Result<Vec<DecodedFrame>, BackendError> {
        let mut frames = Vec::with_capacity(tiles.len());
        self.decode_tile_stream(
            config,
            tiles.iter().copied(),
            tiles.len(),
            stop,
            false,
            || None,
            |frame| {
                frames.push(frame);
                Ok(())
            },
        )?;
        Ok(frames)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn decode_tile_stream<'a>(
        &mut self,
        config: &HvccParams<'_>,
        tiles: impl Iterator<Item = &'a [u8]>,
        in_flight: usize,
        stop: &dyn enough::Stop,
        optimize_stream: bool,
        mut recycle: impl FnMut() -> Option<DecodedFrame>,
        mut consume: impl FnMut(DecodedFrame) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.prepare(config, stop, optimize_stream)?;
        // Only return a drained stream to the backend. If the consumer
        // unwinds while frames are queued, the local codec is dropped.
        let mut cached = self.cached.take().expect("prepared codec");
        let result = (|| {
            let cached = &mut cached;
            if cached.requires_eos {
                return Err(BackendError::Decode(
                    "MediaCodec stream requires undrained output".into(),
                ));
            }
            let mut tiles = tiles.peekable();
            // Refill after every output instead of draining a whole batch.
            // If work is already queued, drain output when input is unavailable.
            let mut queued = std::collections::VecDeque::with_capacity(in_flight);
            while tiles.peek().is_some() || !queued.is_empty() {
                while queued.len() < in_flight {
                    let Some(&tile) = tiles.peek() else { break };
                    let timestamp =
                        try_queue_frame(cached, config, tile, false, queued.is_empty(), stop)?;
                    let Some(timestamp) = timestamp else { break };
                    queued.push_back(timestamp);
                    tiles.next();
                }
                if let Some(timestamp) = queued.pop_front() {
                    let frame = read_frame(cached, config, timestamp, stop, &mut recycle)?
                        .ok_or_else(|| {
                            BackendError::Decode("MediaCodec tile stream timed out".into())
                        })?;
                    consume(frame)?;
                }
            }
            Ok(())
        })();
        if result.is_ok() {
            #[cfg(target_arch = "x86_64")]
            {
                cached.reusable = true;
            }
            self.cached = Some(cached);
        }
        result
    }
}

fn build_codec(
    config: &HvccParams<'_>,
    requires_eos: bool,
    optimize_stream: bool,
    allow_still_surface: bool,
) -> Result<Cached, BackendError> {
    let coded_w = config.coded_width.max(config.width);
    let coded_h = config.coded_height.max(config.height);
    let bit_depth = config.bit_depth_luma;
    // Build the Annex-B CSD-0 (VPS+SPS+PPS).
    let csd0 = heic_core::nal::annexb_parameter_sets(config.nal_units);
    let format = build_format(coded_w, coded_h, bit_depth, &csd0)?;

    #[cfg(target_arch = "x86_64")]
    let (codec, async_io, reader, emulator_software) = {
        let still_surface =
            allow_still_surface && can_read_still_surface(config) && emulator_mapper::is_emulator();
        if let Some((codec, reader)) = still_surface
            .then(|| start_emulator_surface(config, &format))
            .flatten()
        {
            (codec, None, Some(reader), false)
        } else {
            let codec = create_default_codec()?;
            // Android's software decoder runs in the guest and avoids the
            // emulator-host round trip for grids of independent pictures.
            let (software, reader) =
                if optimize_stream && !requires_eos && is_goldfish_decoder(codec) {
                    start_emulator_decoder(config, &format)
                } else {
                    (None, None)
                };
            if let Some(software) = software {
                // SAFETY: the original unconfigured handle is owned here.
                unsafe { ndk::AMediaCodec_delete(codec.as_ptr()) };
                (software, None, reader, true)
            } else {
                let (codec, async_io) = start_default_codec(codec, &format, false)?;
                (codec, async_io, None, false)
            }
        }
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (codec, async_io, emulator_software) = {
        let _ = allow_still_surface;
        let use_callbacks = cfg!(target_arch = "aarch64") && optimize_stream && !requires_eos;
        let (codec, async_io) =
            start_default_codec(create_default_codec()?, &format, use_callbacks)?;
        (codec, async_io, false)
    };

    Ok(Cached {
        width: coded_w,
        height: coded_h,
        bit_depth,
        codec,
        async_io,
        #[cfg(target_arch = "x86_64")]
        reader,
        codec_config: csd0,
        color_format: COLOR_FORMAT_YUV420_FLEXIBLE,
        stride: coded_w as i32,
        slice_height: coded_h as i32,
        requires_eos,
        resend_parameter_sets: false,
        emulator_software,
        timestamp_us: 0,
        #[cfg(target_arch = "x86_64")]
        reusable: false,
    })
}

fn create_default_codec() -> Result<NonNull<ndk::AMediaCodec>, BackendError> {
    // SAFETY: the MIME type is a static, NUL-terminated string.
    NonNull::new(unsafe { ndk::AMediaCodec_createDecoderByType(c"video/hevc".as_ptr()) }).ok_or(
        BackendError::Unavailable("AMediaCodec_createDecoderByType(\"video/hevc\") returned null"),
    )
}

fn start_default_codec(
    mut codec: NonNull<ndk::AMediaCodec>,
    format: &FormatHandle,
    use_callbacks: bool,
) -> Result<(NonNull<ndk::AMediaCodec>, Option<AsyncIo>), BackendError> {
    if use_callbacks && let Some(register) = async_io::registration() {
        let io = AsyncIo::new();
        // SAFETY: `io` remains live until deletion in this scope or in Cached::drop.
        if unsafe { io.register(codec, register) } {
            // configure_and_start deletes the handle on failure.
            if configure_and_start(codec, format).is_ok() {
                return Ok((codec, Some(io)));
            }
        } else {
            // SAFETY: the initial, unconfigured handle is owned here.
            unsafe { ndk::AMediaCodec_delete(codec.as_ptr()) };
        }
        codec = create_default_codec()?;
    }
    configure_and_start(codec, format)?;
    Ok((codec, None))
}

#[cfg(target_arch = "x86_64")]
fn is_goldfish_decoder(codec: NonNull<ndk::AMediaCodec>) -> bool {
    let mut name = ptr::null_mut();
    // SAFETY: codec is live and name is an out-pointer to local storage.
    let status = unsafe { ndk::AMediaCodec_getName(codec.as_ptr(), &mut name) };
    if status != ndk::media_status_t::AMEDIA_OK || name.is_null() {
        return false;
    }
    // SAFETY: a successful getName returns a NUL-terminated string owned by
    // the codec until releaseName. The comparison borrows it only here.
    unsafe {
        let is_goldfish = core::ffi::CStr::from_ptr(name) == c"c2.goldfish.hevc.decoder";
        ndk::AMediaCodec_releaseName(codec.as_ptr(), name);
        is_goldfish
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) fn supports_parallel_grid(config: &HvccParams<'_>) -> bool {
    can_read_image(config) && emulator_mapper::is_emulator()
}

#[cfg(target_arch = "x86_64")]
fn can_read_image(config: &HvccParams<'_>) -> bool {
    config.bit_depth_luma == 8
        && config.chroma_format_idc == 1
        && config.crop_left == 0
        && config.crop_top == 0
        && config.width == config.coded_width
        && config.height == config.coded_height
}

#[cfg(target_arch = "x86_64")]
fn can_read_still_surface(config: &HvccParams<'_>) -> bool {
    // Keep surface allocations bounded. Smaller pictures save little by
    // avoiding the ByteBuffer copy.
    const MIN_PIXELS: u64 = 512 * 512;
    const MAX_PIXELS: u64 = 1920 * 1088;
    let pixels = u64::from(config.coded_width) * u64::from(config.coded_height);
    config.bit_depth_luma == 8
        && config.chroma_format_idc == 1
        && config.crop_left == 0
        && config.crop_top == 0
        && config.width <= config.coded_width
        && config.height <= config.coded_height
        && (MIN_PIXELS..=MAX_PIXELS).contains(&pixels)
}

#[cfg(target_arch = "x86_64")]
fn create_emulator_decoder() -> Option<NonNull<ndk::AMediaCodec>> {
    // SAFETY: the name is a valid NUL-terminated string.
    NonNull::new(unsafe { ndk::AMediaCodec_createCodecByName(c"c2.android.hevc.decoder".as_ptr()) })
}

#[cfg(target_arch = "x86_64")]
fn start_emulator_surface(
    config: &HvccParams<'_>,
    format: &FormatHandle,
) -> Option<(NonNull<ndk::AMediaCodec>, ImageReader)> {
    let reader = ImageReader::new(config.width, config.height)?;
    let window = reader.window()?;
    let codec = create_emulator_decoder()?;
    // The configure helper deletes the codec on failure, before the reader
    // releases the window.
    configure_and_start_with_window(codec, format, window.as_ptr()).ok()?;
    Some((codec, reader))
}

#[cfg(target_arch = "x86_64")]
fn start_emulator_decoder(
    config: &HvccParams<'_>,
    format: &FormatHandle,
) -> (Option<NonNull<ndk::AMediaCodec>>, Option<ImageReader>) {
    // The emulator software decoder exposes its 8-bit 4:2:0 surface
    // directly. Synchronous ByteBuffer readback uses the NDK's buffer array,
    // which copies each surface before the caller can access it.
    if can_read_image(config)
        && let Some((codec, reader)) = start_emulator_surface(config, format)
    {
        return (Some(codec), Some(reader));
    }

    let software =
        create_emulator_decoder().filter(|&codec| configure_and_start(codec, format).is_ok());
    (software, None)
}

/// Delete the codec on failure. The caller owns a successful codec.
fn configure_and_start(
    codec: NonNull<ndk::AMediaCodec>,
    format: &FormatHandle,
) -> Result<(), BackendError> {
    configure_and_start_with_window(codec, format, ptr::null_mut())
}

/// Delete the codec on failure. The caller keeps any window alive until
/// after the codec is released.
fn configure_and_start_with_window(
    codec: NonNull<ndk::AMediaCodec>,
    format: &FormatHandle,
    window: *mut ndk::ANativeWindow,
) -> Result<(), BackendError> {
    let result = configure_existing_codec(codec, format, window);
    if result.is_err() {
        // SAFETY: callers transfer ownership of the fresh codec on error.
        unsafe { ndk::AMediaCodec_delete(codec.as_ptr()) };
    }
    result
}

/// Configure and start an unconfigured codec, keeping ownership with the caller.
fn configure_existing_codec(
    codec: NonNull<ndk::AMediaCodec>,
    format: &FormatHandle,
    window: *mut ndk::ANativeWindow,
) -> Result<(), BackendError> {
    // SAFETY: codec and format are live. Configure copies the format
    // contents before returning.
    let status = unsafe {
        ndk::AMediaCodec_configure(
            codec.as_ptr(),
            format.as_ptr(),
            window,
            ptr::null_mut(), // AMediaCrypto — none
            0,               // flags
        )
    };
    if status != ndk::media_status_t::AMEDIA_OK {
        return Err(BackendError::Decode(format!(
            "AMediaCodec_configure failed: media_status {status:?}"
        )));
    }

    // SAFETY: codec is valid + configured.
    let status = unsafe { ndk::AMediaCodec_start(codec.as_ptr()) };
    if status != ndk::media_status_t::AMEDIA_OK {
        return Err(BackendError::Decode(format!(
            "AMediaCodec_start failed: media_status {status:?}"
        )));
    }

    Ok(())
}

/// RAII wrapper around `AMediaFormat`.
struct FormatHandle(NonNull<ndk::AMediaFormat>);

impl FormatHandle {
    fn as_ptr(&self) -> *mut ndk::AMediaFormat {
        self.0.as_ptr()
    }
}

impl Drop for FormatHandle {
    fn drop(&mut self) {
        // SAFETY: format was created by AMediaFormat_new.
        unsafe {
            ndk::AMediaFormat_delete(self.0.as_ptr());
        }
    }
}

fn build_format(
    coded_w: u32,
    coded_h: u32,
    bit_depth: u8,
    csd0: &[u8],
) -> Result<FormatHandle, BackendError> {
    // SAFETY: AMediaFormat_new always returns a valid pointer or null on OOM.
    let format = NonNull::new(unsafe { ndk::AMediaFormat_new() }).ok_or(BackendError::Decode(
        "AMediaFormat_new returned null".into(),
    ))?;
    let handle = FormatHandle(format);

    let mime = c"video/hevc";

    // SAFETY: All AMediaFormat_set* take valid C strings + the format
    // pointer; KEY_* statics are initialized by the NDK loader.
    unsafe {
        ndk::AMediaFormat_setString(handle.as_ptr(), ndk::AMEDIAFORMAT_KEY_MIME, mime.as_ptr());
        ndk::AMediaFormat_setInt32(handle.as_ptr(), ndk::AMEDIAFORMAT_KEY_WIDTH, coded_w as i32);
        ndk::AMediaFormat_setInt32(
            handle.as_ptr(),
            ndk::AMEDIAFORMAT_KEY_HEIGHT,
            coded_h as i32,
        );
        // This key predates the NDK constant introduced in API 28.
        ndk::AMediaFormat_setBuffer(
            handle.as_ptr(),
            c"csd-0".as_ptr(),
            csd0.as_ptr().cast(),
            csd0.len(),
        );
    }
    let _ = bit_depth; // KEY_COLOR_FORMAT is informational on input; output format from codec
    Ok(handle)
}

#[allow(clippy::too_many_arguments)]
fn decode_one_frame(
    cached: &mut Cached,
    config: &HvccParams<'_>,
    image_data: &[u8],
    reuse: bool,
    stop: &dyn enough::Stop,
) -> Result<Option<DecodedFrame>, BackendError> {
    let timestamp = queue_frame(cached, config, image_data, reuse, stop)?;
    read_frame(cached, config, timestamp, stop, || None)
}

fn queue_frame(
    cached: &mut Cached,
    config: &HvccParams<'_>,
    image_data: &[u8],
    reuse: bool,
    stop: &dyn enough::Stop,
) -> Result<i64, BackendError> {
    try_queue_frame(cached, config, image_data, reuse, true, stop)?
        .ok_or_else(|| BackendError::Decode("MediaCodec input timed out".into()))
}

fn flush_codec(codec: NonNull<ndk::AMediaCodec>) -> Result<(), BackendError> {
    // SAFETY: The caller owns a started, synchronous codec.
    let status = unsafe { ndk::AMediaCodec_flush(codec.as_ptr()) };
    if status == ndk::media_status_t::AMEDIA_OK {
        Ok(())
    } else {
        Err(BackendError::Decode(format!(
            "AMediaCodec_flush: {status:?}"
        )))
    }
}

fn try_queue_frame(
    cached: &mut Cached,
    config: &HvccParams<'_>,
    image_data: &[u8],
    reuse: bool,
    wait_for_input: bool,
    stop: &dyn enough::Stop,
) -> Result<Option<i64>, BackendError> {
    let codec = cached.codec;

    // The MediaCodec ByteBuffer output is ALWAYS 4:2:0 (NV12 / I420 / P010)
    // — there is no 4:2:2 / 4:4:4 ByteBuffer layout in this path, and the
    // unpack code below produces a half-width/half-height chroma plane
    // unconditionally. Tagging the returned frame with the source
    // `chroma_format_idc` for a non-4:2:0 source would mislabel a 4:2:0
    // buffer as 4:2:2/4:4:4 and corrupt the chroma upsampling. Reject
    // non-4:2:0 sources here so the dispatcher falls through to the
    // pure-Rust backend, which decodes 4:2:2/4:4:4 correctly.
    if config.chroma_format_idc != 1 {
        return Err(BackendError::Decode(format!(
            "MediaCodec ByteBuffer output is 4:2:0 only; source chroma_format_idc={} \
             needs the pure-Rust backend",
            config.chroma_format_idc
        )));
    }

    // Honour cancellation before submitting a picture.
    if stop.should_stop() {
        return Err(BackendError::Cancelled);
    }

    // A complete, four-byte-length NAL fits in the same amount of space
    // after Annex B framing. Copy it as-is and replace the length in the
    // codec's input buffer to avoid staging an extra allocation.
    #[cfg(target_arch = "x86_64")]
    let single_nal = cached.reader.is_some() && is_single_nal(image_data, config.length_size);
    #[cfg(not(target_arch = "x86_64"))]
    let single_nal = false;
    let staged;
    let slices = if single_nal {
        image_data
    } else {
        staged = heic_core::nal::hvcc_to_annexb(image_data, config.length_size).ok_or(
            BackendError::Decode("malformed hvcC length-prefixed slice data".into()),
        )?;
        staged.as_slice()
    };

    if reuse && cached.requires_eos {
        flush_codec(codec)?;
        cached.resend_parameter_sets = true;
    }
    let parameter_sets = if cached.resend_parameter_sets {
        cached.codec_config.as_slice()
    } else {
        &[]
    };
    let input_size = parameter_sets
        .len()
        .checked_add(slices.len())
        .ok_or_else(|| BackendError::Decode("MediaCodec input size overflow".into()))?;

    // ── Input ──────────────────────────────────────────────────────────
    let mut in_idx = INFO_TRY_AGAIN_LATER;
    let attempts = if wait_for_input { 5 } else { 1 };
    let timeout = if wait_for_input { DEQUEUE_POLL_US } else { 0 };
    for _ in 0..attempts {
        if stop.should_stop() {
            return Err(BackendError::Cancelled);
        }
        in_idx = if let Some(io) = &cached.async_io {
            io.input(timeout)?
                .map_or(INFO_TRY_AGAIN_LATER, |index| index as isize)
        } else {
            // SAFETY: codec is a live AMediaCodec handle.
            unsafe { ndk::AMediaCodec_dequeueInputBuffer(codec.as_ptr(), timeout) }
        };
        if in_idx != INFO_TRY_AGAIN_LATER {
            break;
        }
    }
    if !wait_for_input && in_idx == INFO_TRY_AGAIN_LATER {
        return Ok(None);
    }
    if in_idx < 0 {
        return Err(BackendError::Decode(format!(
            "AMediaCodec_dequeueInputBuffer failed: idx={in_idx}"
        )));
    }
    let mut buf_size: usize = 0;
    // SAFETY: in_idx is a valid input buffer index returned above.
    let buf_ptr =
        unsafe { ndk::AMediaCodec_getInputBuffer(codec.as_ptr(), in_idx as usize, &mut buf_size) };
    if buf_ptr.is_null() || input_size > buf_size {
        return Err(BackendError::Decode(format!(
            "AMediaCodec_getInputBuffer null or undersized: ptr={buf_ptr:?} size={buf_size} need={input_size}"
        )));
    }
    // SAFETY: buf_ptr is valid for buf_size bytes per the API contract.
    unsafe {
        ptr::copy_nonoverlapping(parameter_sets.as_ptr(), buf_ptr, parameter_sets.len());
        let destination = buf_ptr.add(parameter_sets.len());
        ptr::copy_nonoverlapping(slices.as_ptr(), destination, slices.len());
        if single_nal {
            ptr::copy_nonoverlapping([0, 0, 0, 1].as_ptr(), destination, 4);
        }
    }
    // Keep independent pictures in one stream when the codec can output
    // them as they arrive. Associate output with the tile just submitted.
    let timestamp_us = cached.timestamp_us;
    cached.timestamp_us = timestamp_us.saturating_add(1);
    let flags = if cached.requires_eos {
        BUFFER_FLAG_END_OF_STREAM
    } else {
        0
    };
    // SAFETY: in_idx is the input buffer acquired above.
    let status = unsafe {
        ndk::AMediaCodec_queueInputBuffer(
            codec.as_ptr(),
            in_idx as usize,
            0,
            input_size,
            timestamp_us as u64,
            flags,
        )
    };
    if status != ndk::media_status_t::AMEDIA_OK {
        return Err(BackendError::Decode(format!(
            "AMediaCodec_queueInputBuffer failed: {status:?}"
        )));
    }

    cached.resend_parameter_sets = false;
    Ok(Some(timestamp_us))
}

#[cfg(target_arch = "x86_64")]
fn is_single_nal(data: &[u8], length_size: u8) -> bool {
    length_size == 4
        && data
            .split_first_chunk::<4>()
            .is_some_and(|(length, payload)| {
                u32::try_from(payload.len()) == Ok(u32::from_be_bytes(*length))
            })
}

#[cfg(all(test, target_arch = "x86_64"))]
#[test]
fn single_nal_requires_an_exact_four_byte_length() {
    let nal = [0, 0, 0, 3, 0x26, 0x01, 0xAB];
    assert!(is_single_nal(&nal, 4));
    assert!(!is_single_nal(&nal, 2));
    assert!(!is_single_nal(&nal[..6], 4));
    assert!(!is_single_nal(&nal[..3], 4));

    let mut two_nals = nal.to_vec();
    two_nals.extend_from_slice(&nal);
    assert!(!is_single_nal(&two_nals, 4));
    assert!(is_single_nal(&[0, 0, 0, 0], 4));
}

fn read_frame(
    cached: &mut Cached,
    config: &HvccParams<'_>,
    timestamp_us: i64,
    stop: &dyn enough::Stop,
    recycle: impl FnOnce() -> Option<DecodedFrame>,
) -> Result<Option<DecodedFrame>, BackendError> {
    let codec = cached.codec;
    let bit_depth = cached.bit_depth;
    // ── Output ─────────────────────────────────────────────────────────
    // Loop on dequeueOutputBuffer handling INFO_OUTPUT_FORMAT_CHANGED and
    // INFO_TRY_AGAIN_LATER. We honor the Stop token between attempts.
    let mut attempts = 0u32;
    let max_attempts = if cached.requires_eos { 1000 } else { 25 };
    loop {
        if stop.should_stop() {
            return Err(BackendError::Cancelled);
        }
        if attempts >= max_attempts {
            return Ok(None);
        }
        attempts += 1;

        let mut info: ndk::AMediaCodecBufferInfo = ndk::AMediaCodecBufferInfo {
            offset: 0,
            size: 0,
            presentationTimeUs: 0,
            flags: 0,
        };
        let idx = if let Some(io) = &cached.async_io {
            match io.output(DEQUEUE_POLL_US)? {
                Some(AsyncOutput::Buffer(index, output_info)) => {
                    info = output_info;
                    index as isize
                }
                Some(AsyncOutput::Format {
                    color_format,
                    stride,
                    slice_height,
                }) => {
                    cached.color_format = color_format.unwrap_or(cached.color_format);
                    cached.stride = stride.unwrap_or(cached.stride);
                    cached.slice_height = slice_height.unwrap_or(cached.slice_height);
                    continue;
                }
                None => INFO_TRY_AGAIN_LATER,
            }
        } else {
            // SAFETY: codec is alive; info is a writable local.
            unsafe {
                ndk::AMediaCodec_dequeueOutputBuffer(codec.as_ptr(), &mut info, DEQUEUE_POLL_US)
            }
        };
        match idx {
            INFO_TRY_AGAIN_LATER => continue,
            INFO_OUTPUT_BUFFERS_CHANGED => continue,
            INFO_OUTPUT_FORMAT_CHANGED => {
                // SAFETY: codec is alive.
                let fmt = unsafe { ndk::AMediaCodec_getOutputFormat(codec.as_ptr()) };
                if !fmt.is_null() {
                    let format = FormatHandle(NonNull::new(fmt).unwrap());
                    cached.color_format =
                        read_int(format.as_ptr(), b"color-format\0").unwrap_or(cached.color_format);
                    cached.stride = read_int(format.as_ptr(), b"stride\0").unwrap_or(cached.stride);
                    cached.slice_height =
                        read_int(format.as_ptr(), b"slice-height\0").unwrap_or(cached.slice_height);
                }
                continue;
            }
            i if i < 0 => {
                return Err(BackendError::Decode(format!(
                    "dequeueOutputBuffer error idx={i}"
                )));
            }
            i => {
                let out_idx = i as usize;
                if info.presentationTimeUs != timestamp_us {
                    // SAFETY: out_idx was acquired from this codec.
                    unsafe { ndk::AMediaCodec_releaseOutputBuffer(codec.as_ptr(), out_idx, false) };
                    return Err(BackendError::Decode(
                        "MediaCodec returned an unexpected presentation timestamp".into(),
                    ));
                }
                let planes = readback_planes(cached, config, out_idx, stop, recycle())?;
                return Ok(Some(DecodedFrame {
                    width: config.width,
                    height: config.height,
                    y_plane: planes.y,
                    cb_plane: planes.cb,
                    cr_plane: planes.cr,
                    bit_depth,
                    // Always 4:2:0: the ByteBuffer unpack produces a
                    // half-width/half-height chroma plane, and non-4:2:0
                    // sources were rejected above. Tag literally as 1 so the
                    // frame's chroma_format matches the actual plane layout.
                    chroma_format: 1,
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
                }));
            }
        }
    }
}

fn readback_planes(
    cached: &Cached,
    config: &HvccParams<'_>,
    out_idx: usize,
    _stop: &dyn enough::Stop,
    recycled: Option<DecodedFrame>,
) -> Result<OutputPlanes, BackendError> {
    let codec = cached.codec;
    #[cfg(target_arch = "x86_64")]
    if let Some(reader) = &cached.reader {
        // SAFETY: the output index was acquired from this codec and the
        // reader remains live. Only one output is rendered at a time.
        let status = unsafe { ndk::AMediaCodec_releaseOutputBuffer(codec.as_ptr(), out_idx, true) };
        if status != ndk::media_status_t::AMEDIA_OK {
            return Err(BackendError::Decode(format!(
                "MediaCodec could not render the tile: {status:?}"
            )));
        }
        return reader.read((config.width, config.height), _stop, recycled);
    }
    let bit_depth = cached.bit_depth;
    let mut size: usize = 0;
    // SAFETY: out_idx is a valid output buffer index.
    let out_ptr = unsafe { ndk::AMediaCodec_getOutputBuffer(codec.as_ptr(), out_idx, &mut size) };
    if out_ptr.is_null() {
        return Err(BackendError::Decode("getOutputBuffer returned null".into()));
    }
    // SAFETY: out_ptr is valid for `size` bytes per the NDK
    // contract. unpack_planes validates every plane read against
    // `bytes.len()` (== size), so a vendor driver that returns a
    // short buffer surfaces as BackendError::Decode, not an OOB —
    // no separate (and previously WRONG) size pre-check needed.
    let bytes = unsafe { core::slice::from_raw_parts(out_ptr, size) };
    // Pass the decoder's REPORTED buffer geometry (stride /
    // slice_height) — NOT max()'d up to the SPS coded size. When the
    // decoder crops to the visible region it reports
    // slice_height < coded_h (example.heic: coded 856 -> emitted
    // 854 rows); demanding coded_h wrongly rejected that legitimate
    // buffer as "undersized". unpack_planes handles the
    // already-cropped-vs-coded distinction.
    let planes = unpack_planes(
        bytes,
        cached.color_format,
        cached.stride.max(1) as u32,
        cached.slice_height.max(1) as u32,
        config.width,
        config.height,
        config.crop_left,
        config.crop_top,
        bit_depth,
        recycled,
    );
    // SAFETY: out_idx is the buffer we just read.
    unsafe { ndk::AMediaCodec_releaseOutputBuffer(codec.as_ptr(), out_idx, false) };

    planes
}

fn read_int(format: *mut ndk::AMediaFormat, key: &[u8]) -> Option<i32> {
    let cstr = CStr::from_bytes_with_nul(key).ok()?;
    let mut out: i32 = 0;
    // SAFETY: format + cstr.as_ptr() + &mut out are all valid pointers
    // per the API contract; the function fills `out` only on success.
    let found = unsafe { ndk::AMediaFormat_getInt32(format, cstr.as_ptr(), &mut out) };
    if found { Some(out) } else { None }
}

struct OutputPlanes {
    y: Vec<u16>,
    cb: Vec<u16>,
    cr: Vec<u16>,
}

fn widen_plane(source: &[u8], start: usize, stride: usize, plane: &mut [u16], width: usize) {
    for (row, destination) in plane.chunks_exact_mut(width).enumerate() {
        let offset = start + row * stride;
        for (sample, &byte) in destination.iter_mut().zip(&source[offset..offset + width]) {
            *sample = u16::from(byte);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn unpack_planes(
    bytes: &[u8],
    color_format: i32,
    stride: u32,
    slice_height: u32,
    visible_w: u32,
    visible_h: u32,
    crop_x: u32,
    crop_y: u32,
    bit_depth: u8,
    recycled: Option<DecodedFrame>,
) -> Result<OutputPlanes, BackendError> {
    let s = stride as usize;
    let sh = slice_height as usize;
    let w = visible_w as usize;
    let h = visible_h as usize;
    let luma_sample_bytes = if color_format == COLOR_FORMAT_YUV_P010 {
        2
    } else {
        1
    };
    let luma_columns = s / luma_sample_bytes;

    if w == 0 || h == 0 {
        return Err(BackendError::Decode(
            "MediaCodec: zero visible dimension".into(),
        ));
    }

    // Prefer the SPS crop offset when it fits the reported buffer. A codec
    // that already applied the crop can report only the visible rectangle.
    let cx = if (crop_x as usize)
        .checked_add(w)
        .is_some_and(|right| right <= luma_columns)
    {
        crop_x as usize
    } else {
        0
    };
    let cy = if (crop_y as usize)
        .checked_add(h)
        .is_some_and(|bottom| bottom <= sh)
    {
        crop_y as usize
    } else {
        0
    };
    if cx + w > luma_columns || cy + h > sh {
        return Err(BackendError::Decode(format!(
            "MediaCodec: visible region {w}x{h} at ({cx},{cy}) exceeds output buffer {luma_columns}x{sh}"
        )));
    }

    // A chroma sample still covers the last pixel or row of an odd crop.
    let chroma_width = w.div_ceil(2);
    let chroma_height = h.div_ceil(2);
    let chroma_cx = cx / 2;
    let chroma_cy = cy / 2;

    let buf_len = bytes.len();
    let oob = |what: &str| {
        BackendError::Decode(format!(
            "MediaCodec: {what} read would exceed output buffer (len={buf_len})"
        ))
    };
    let y_end = (cy + h - 1)
        .checked_mul(s)
        .and_then(|row| row.checked_add((cx + w) * luma_sample_bytes))
        .ok_or_else(|| oob("luma"))?;
    let chroma_end = |chroma_stride: usize, sample_bytes: usize| -> Option<usize> {
        let column_end = (chroma_cx + chroma_width).checked_mul(sample_bytes)?;
        if column_end > chroma_stride {
            return None;
        }
        (chroma_cy + chroma_height - 1)
            .checked_mul(chroma_stride)?
            .checked_add(column_end)
    };
    let uv_base = s.checked_mul(sh).ok_or_else(|| oob("luma"))?;
    let semi_planar_end = |sample_bytes: usize| uv_base.checked_add(chroma_end(s, sample_bytes)?);
    let luma_len = w.checked_mul(h).ok_or_else(|| oob("luma"))?;
    let chroma_len = chroma_width
        .checked_mul(chroma_height)
        .ok_or_else(|| oob("chroma"))?;
    let (mut y_plane, mut cb_plane, mut cr_plane) = match recycled {
        Some(mut frame) => {
            frame.y_plane.resize(luma_len, 0);
            frame.cb_plane.resize(chroma_len, 0);
            frame.cr_plane.resize(chroma_len, 0);
            (frame.y_plane, frame.cb_plane, frame.cr_plane)
        }
        None => (vec![0; luma_len], vec![0; chroma_len], vec![0; chroma_len]),
    };

    match color_format {
        COLOR_FORMAT_YUV420_PLANAR | COLOR_FORMAT_YUV420_PACKED_PLANAR => {
            // I420 has separate U and V planes at half the luma resolution.
            let chroma_stride = s.div_ceil(2);
            let v_base = chroma_stride
                .checked_mul(sh.div_ceil(2))
                .and_then(|plane_bytes| uv_base.checked_add(plane_bytes))
                .ok_or_else(|| oob("planar U"))?;
            let v_end = chroma_end(chroma_stride, 1)
                .and_then(|end| v_base.checked_add(end))
                .ok_or_else(|| oob("planar V"))?;
            if y_end > buf_len || v_end > buf_len {
                return Err(oob("planar"));
            }
            widen_plane(bytes, cy * s + cx, s, &mut y_plane, w);
            let start = chroma_cy * chroma_stride + chroma_cx;
            widen_plane(
                bytes,
                uv_base + start,
                chroma_stride,
                &mut cb_plane,
                chroma_width,
            );
            widen_plane(
                bytes,
                v_base + start,
                chroma_stride,
                &mut cr_plane,
                chroma_width,
            );
        }
        COLOR_FORMAT_YUV420_SEMI_PLANAR
        | COLOR_FORMAT_YUV420_PACKED_SEMI_PLANAR
        | COLOR_FORMAT_QCOM_YVU420_SEMI_PLANAR
        | COLOR_FORMAT_SEC_NV21_LINEAR => {
            let uv_end = semi_planar_end(2).ok_or_else(|| oob("8-bit interleaved chroma"))?;
            if y_end > buf_len || uv_end > buf_len {
                return Err(oob("8-bit semiplanar"));
            }
            widen_plane(bytes, cy * s + cx, s, &mut y_plane, w);
            let (first, second) = if matches!(
                color_format,
                COLOR_FORMAT_QCOM_YVU420_SEMI_PLANAR | COLOR_FORMAT_SEC_NV21_LINEAR
            ) {
                (&mut cr_plane, &mut cb_plane)
            } else {
                (&mut cb_plane, &mut cr_plane)
            };
            let start = uv_base + chroma_cy * s + chroma_cx * 2;
            for (row, (first, second)) in first
                .chunks_exact_mut(chroma_width)
                .zip(second.chunks_exact_mut(chroma_width))
                .enumerate()
            {
                let offset = start + row * s;
                let interleaved = &bytes[offset..offset + chroma_width * 2];
                for ((first, second), [a, b]) in first
                    .iter_mut()
                    .zip(second)
                    .zip(interleaved.as_chunks::<2>().0)
                {
                    *first = u16::from(*a);
                    *second = u16::from(*b);
                }
            }
        }
        COLOR_FORMAT_YUV_P010 => {
            // P010: u16 LE, 10-bit value MSB-aligned within the u16
            // (bits 15..6 carry the sample; bits 5..0 are zero).
            // Earlier code masked with `& 0x3FF` which extracted the
            // ZERO low bits — producing garbled output instead of the
            // intended 10-bit sample. `>> 6` is the correct extraction,
            // matching the Windows MF / D3D11VA / VT P010 paths.
            let uv_end = semi_planar_end(4).ok_or_else(|| oob("P010 UV"))?;
            if y_end > buf_len || uv_end > buf_len {
                return Err(oob("P010"));
            }
            for (row, destination) in y_plane.chunks_exact_mut(w).enumerate() {
                let start = (cy + row) * s + cx * 2;
                for (sample, input) in destination
                    .iter_mut()
                    .zip(bytes[start..start + w * 2].as_chunks::<2>().0)
                {
                    *sample = u16::from_le_bytes(*input) >> 6;
                }
            }
            let start = uv_base + chroma_cy * s + chroma_cx * 4;
            for (row, (cb, cr)) in cb_plane
                .chunks_exact_mut(chroma_width)
                .zip(cr_plane.chunks_exact_mut(chroma_width))
                .enumerate()
            {
                let offset = start + row * s;
                let input = &bytes[offset..offset + chroma_width * 4];
                for ((cb, cr), &[cb_lo, cb_hi, cr_lo, cr_hi]) in
                    cb.iter_mut().zip(cr).zip(input.as_chunks::<4>().0)
                {
                    *cb = u16::from_le_bytes([cb_lo, cb_hi]) >> 6;
                    *cr = u16::from_le_bytes([cr_lo, cr_hi]) >> 6;
                }
            }
        }
        COLOR_FORMAT_YUV420_FLEXIBLE => {
            // FLEXIBLE's concrete chroma byte order (NV12 / NV21 / planar) is
            // unspecified in this ByteBuffer path and can only be resolved via
            // the AImage plane API (`AMediaCodec_getOutputImage`), which
            // ndk-sys 0.6 does not expose. Guessing NV12 risks a red/blue swap
            // on devices that back FLEXIBLE with NV21, so fall through to the
            // pure-Rust backend instead of producing wrong pixels.
            return Err(BackendError::Decode(
                "MediaCodec returned COLOR_FormatYUV420Flexible; chroma byte order \
                 is undeterminable from a raw ByteBuffer"
                    .into(),
            ));
        }
        other => {
            return Err(BackendError::Decode(format!(
                "MediaCodec returned unsupported color format: {other:#x}"
            )));
        }
    }
    let _ = bit_depth; // bit_depth informs callers; per-format path above already uses it
    Ok(OutputPlanes {
        y: y_plane,
        cb: cb_plane,
        cr: cr_plane,
    })
}

#[cfg(test)]
#[test]
fn unpack_cropped_planar_and_interleaved_rows() {
    let bytes: Vec<u8> = (0..48).collect();
    for (format, cb, cr) in [
        (COLOR_FORMAT_YUV420_PLANAR, [37, 38], [45, 46]),
        (COLOR_FORMAT_YUV420_SEMI_PLANAR, [42, 44], [43, 45]),
        (COLOR_FORMAT_QCOM_YVU420_SEMI_PLANAR, [43, 45], [42, 44]),
    ] {
        let recycled = DecodedFrame::with_params(8, 8, 8, 1).unwrap();
        let y_storage = recycled.y_plane.as_ptr();
        let cb_storage = recycled.cb_plane.as_ptr();
        let cr_storage = recycled.cr_plane.as_ptr();
        let frame = unpack_planes(&bytes, format, 8, 4, 4, 2, 2, 2, 8, Some(recycled)).unwrap();
        assert_eq!(frame.y, [18, 19, 20, 21, 26, 27, 28, 29]);
        assert_eq!(frame.cb, cb);
        assert_eq!(frame.cr, cr);
        assert_eq!(frame.y.as_ptr(), y_storage);
        assert_eq!(frame.cb.as_ptr(), cb_storage);
        assert_eq!(frame.cr.as_ptr(), cr_storage);
    }

    let bytes: Vec<u8> = (300u16..348)
        .flat_map(|value| (value << 6).to_le_bytes())
        .collect();
    let frame = unpack_planes(&bytes, COLOR_FORMAT_YUV_P010, 16, 4, 4, 2, 2, 2, 10, None).unwrap();
    assert_eq!(frame.y, [318, 319, 320, 321, 326, 327, 328, 329]);
    assert_eq!(frame.cb, [342, 344]);
    assert_eq!(frame.cr, [343, 345]);
}

#[cfg(test)]
#[test]
fn unpack_odd_visible_dimensions_preserves_edge_chroma() {
    let bytes: Vec<u8> = (0..72).collect();
    for (format, cb, cr) in [
        (
            COLOR_FORMAT_YUV420_PLANAR,
            [53, 54, 57, 58],
            [65, 66, 69, 70],
        ),
        (
            COLOR_FORMAT_YUV420_SEMI_PLANAR,
            [58, 60, 66, 68],
            [59, 61, 67, 69],
        ),
        (
            COLOR_FORMAT_QCOM_YVU420_SEMI_PLANAR,
            [59, 61, 67, 69],
            [58, 60, 66, 68],
        ),
    ] {
        let frame = unpack_planes(&bytes, format, 8, 6, 3, 3, 2, 2, 8, None).unwrap();
        assert_eq!(frame.y, [18, 19, 20, 26, 27, 28, 34, 35, 36]);
        assert_eq!(frame.cb, cb, "Cb for format {format:#x}");
        assert_eq!(frame.cr, cr, "Cr for format {format:#x}");
    }

    let bytes: Vec<u8> = (300u16..372)
        .flat_map(|value| (value << 6).to_le_bytes())
        .collect();
    let frame = unpack_planes(&bytes, COLOR_FORMAT_YUV_P010, 16, 6, 3, 3, 2, 2, 10, None).unwrap();
    assert_eq!(frame.y, [318, 319, 320, 326, 327, 328, 334, 335, 336]);
    assert_eq!(frame.cb, [358, 360, 366, 368]);
    assert_eq!(frame.cr, [359, 361, 367, 369]);

    let bytes: Vec<u8> = (0..17).collect();
    let frame = unpack_planes(
        &bytes,
        COLOR_FORMAT_YUV420_PLANAR,
        3,
        3,
        3,
        3,
        0,
        0,
        8,
        None,
    )
    .unwrap();
    assert_eq!(frame.cb, [9, 10, 11, 12]);
    assert_eq!(frame.cr, [13, 14, 15, 16]);
}
