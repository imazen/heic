//! Android MediaCodec HEVC decoder backend for `heic`.
//!
//! Wraps the NDK `AMediaCodec` C API and exposes it through the
//! [`heic_core::HevcBackend`] trait, so the parent `heic` crate can route
//! HEIC tile decoding through Android's built-in HEVC decoder. Every
//! shipping Android (API 21+) carries `c2.android.hevc.decoder` as a
//! software fallback at minimum; modern devices surface a hardware
//! decoder via the same API.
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
    /// Maximum number of picture buffers queued by `decode_tiles`.
    pub const MAX_TILE_BATCH: usize = 4;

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
