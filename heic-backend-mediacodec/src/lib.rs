//! Android MediaCodec HEVC decoder backend for `heic`.
//!
//! Wraps the NDK `AMediaCodec` C API and exposes it through the
//! [`heic_core::HevcBackend`] trait, so the parent `heic` crate can route
//! HEIC tile decoding through Android's built-in HEVC decoders. The
//! platform selects the decoder by MIME type. On x86-64 Android, grid
//! streams can use Android's software decoder when the default is Goldfish.
//!
//! # NAL format
//!
//! MediaCodec expects **Annex B** start-code-prefixed NAL units, both for
//! `csd-0` (VPS+SPS+PPS concatenated) and for each input access unit. The
//! parent crate's hvcC length-prefixed slices are converted on the fly
//! via [`heic_core::nal::hvcc_to_annexb`].
//!
//! # Threading
//!
//! `AMediaCodec` is documented thread-safe across instances but not
//! within one — single-threaded-per-instance, like the Windows MF
//! transform. Callers that decode tile-grids in parallel construct one
//! [`MediaCodecBackend`] per worker thread.

#![cfg_attr(not(target_os = "android"), allow(dead_code, unused_imports))]

use heic_core::{BackendError, DecodedFrame, HevcBackend, HvccParams};

/// Android MediaCodec HEVC decoder backend.
///
/// Caches the codec and reported output layout across pictures with
/// matching coded dimensions, bit depth, and parameter sets.
#[derive(Default)]
pub struct MediaCodecBackend {
    #[cfg(target_os = "android")]
    inner: imp::Inner,
}

// SAFETY: `AMediaCodec` is single-instance-single-thread per the NDK docs.
// The wrapper owns the codec exclusively, so it's safe to send the wrapper
// across threads as long as each thread serializes its own calls.
#[cfg(target_os = "android")]
unsafe impl Send for MediaCodecBackend {}

impl MediaCodecBackend {
    /// Create a new MediaCodec backend. The `AMediaCodec` is allocated
    /// lazily on the first decode.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a backend for a sequence of independent HEIC grid tiles.
    ///
    /// It keeps the codec running when it can output each tile as it
    /// arrives, and retries with an explicit end-of-stream for codecs
    /// that buffer output.
    #[must_use]
    pub fn for_grid() -> Self {
        Self {
            #[cfg(target_os = "android")]
            inner: imp::Inner::for_grid(),
        }
    }
    /// Whether this grid can use independent software sessions on the x86-64 emulator.
    #[cfg(all(target_os = "android", target_arch = "x86_64"))]
    #[doc(hidden)]
    pub fn supports_parallel_grid(config: &HvccParams<'_>) -> bool {
        imp::supports_parallel_grid(config)
    }

    /// Maximum number of picture buffers queued by `decode_tiles`.
    pub const MAX_TILE_BATCH: usize = 4;

    /// Maximum outstanding pictures in a tile stream.
    #[doc(hidden)]
    pub const MAX_IN_FLIGHT_TILES: usize = 8;

    /// Queue a bounded batch of independent grid tiles with matching
    /// parameter sets and return the frames in input order.
    /// Use a backend created with [`Self::for_grid`].
    ///
    /// # Errors
    /// Returns an error for an oversized batch, a codec that requires
    /// draining between pictures, cancellation, or a failed tile decode.
    pub fn decode_tiles(
        &mut self,
        config: &HvccParams<'_>,
        tiles: &[&[u8]],
        stop: &dyn enough::Stop,
    ) -> Result<Vec<DecodedFrame>, BackendError> {
        if tiles.is_empty() {
            return Ok(Vec::new());
        }
        if tiles.len() > Self::MAX_TILE_BATCH {
            return Err(BackendError::LimitsExceeded(
                "too many MediaCodec tiles in one batch",
            ));
        }
        #[cfg(target_os = "android")]
        {
            self.inner.decode_tiles(config, tiles, stop)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (config, stop);
            Err(BackendError::Unavailable(
                "heic-backend-mediacodec: not compiled for this target",
            ))
        }
    }

    /// Deliver frames in their input order and keep the codec queue bounded.
    ///
    /// The backend must be created with `for_grid`. Cancellation, decode
    /// errors and consumer errors discard the incomplete codec session.
    #[doc(hidden)]
    pub fn decode_tile_stream<'a>(
        &mut self,
        config: &HvccParams<'_>,
        tiles: impl Iterator<Item = &'a [u8]>,
        in_flight: usize,
        stop: &dyn enough::Stop,
        consume: impl FnMut(DecodedFrame) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.decode_tile_stream_reusing(config, tiles, in_flight, stop, || None, consume)
    }

    /// Deliver tiles in input order, optionally reusing planes from a consumed tile.
    ///
    /// The recycle callback is called on successful readback, before copying
    /// the codec's output into the returned plane vectors.
    #[doc(hidden)]
    pub fn decode_tile_stream_reusing<'a>(
        &mut self,
        config: &HvccParams<'_>,
        tiles: impl Iterator<Item = &'a [u8]>,
        in_flight: usize,
        stop: &dyn enough::Stop,
        recycle: impl FnMut() -> Option<DecodedFrame>,
        consume: impl FnMut(DecodedFrame) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        if !(1..=Self::MAX_IN_FLIGHT_TILES).contains(&in_flight) {
            return Err(BackendError::LimitsExceeded(
                "invalid MediaCodec window size",
            ));
        }
        #[cfg(target_os = "android")]
        {
            self.inner
                .decode_tile_stream(config, tiles, in_flight, stop, true, recycle, consume)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (config, tiles, stop, recycle, consume);
            Err(BackendError::Unavailable(
                "MediaCodec is only available on Android",
            ))
        }
    }
}

impl HevcBackend for MediaCodecBackend {
    fn name(&self) -> &'static str {
        "mediacodec"
    }

    fn is_available(&self) -> bool {
        #[cfg(target_os = "android")]
        {
            // Lazy probe: the actual `AMediaCodec_createDecoderByType` call
            // happens on decode. Returning true here is fine — the
            // dispatcher catches a real-world unavailable case via the
            // fallthrough path.
            true
        }
        #[cfg(not(target_os = "android"))]
        {
            false
        }
    }

    fn decode_hevc(
        &mut self,
        config: &HvccParams<'_>,
        image_data: &[u8],
        stop: &dyn enough::Stop,
    ) -> Result<DecodedFrame, BackendError> {
        #[cfg(target_os = "android")]
        {
            self.inner.decode(config, image_data, stop)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (config, image_data, stop);
            Err(BackendError::Unavailable(
                "heic-backend-mediacodec: not compiled for this target",
            ))
        }
    }
}

#[cfg(target_os = "android")]
mod imp;
