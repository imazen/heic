//! Linux VA-API (libva) HEVC decoder backend for `heic`.
//!
//! Exposes the libva `VAEntrypointVLD` HEVC decoder via the
//! [`heic_core::HevcBackend`] trait. Runtime-loads `libva.so.2` +
//! `libva-drm.so.2` through `libloading`, so systems without
//! `libva-dev` build cleanly and the backend gracefully reports
//! [`heic_core::BackendError::Unavailable`].
//!
//! # Availability checks
//!
//! 1. `libva.so.2` and `libva-drm.so.2` are present on the dynamic
//!    linker's path.
//! 2. `/dev/dri/renderD128..D191` opens (the calling user is in the
//!    `render` group).
//! 3. `vaGetDisplayDRM` + `vaInitialize` succeed against that node.
//! 4. The driver exposes a 4:2:0 decode format for HEVC Main or Main10.
//!
//! If any step fails, the parent's allowlist dispatcher falls through
//! to the next backend.
//!
//! # WSL2 setup (no `/dev/dri`)
//!
//! WSL2 doesn't expose `/dev/dri` because the host GPU is reached
//! through Microsoft's `/dev/dxg` paravirtual device, not standard
//! DRM. The probe transparently falls back to an X11-backed
//! `VADisplay` via `XOpenDisplay($DISPLAY)` (works under WSLg).
//!
//! End-to-end setup on Ubuntu 22.04 + WSL2 with an NVIDIA host:
//!
//! ```bash
//! sudo apt-get install -y libdrm-dev libegl1-mesa-dev \
//!     libgstreamer-plugins-bad1.0-dev pkg-config vainfo
//! git clone https://github.com/FFmpeg/nv-codec-headers.git
//! sudo make -C nv-codec-headers install
//! git clone https://github.com/elFarto/nvidia-vaapi-driver.git
//! # apply the heic-crate ~30-LOC patch to src/export-buf.c so the
//! # findGPUIndexFromFd fallback picks the first EGL device when
//! # there's no DRM render-node file (WSL is the canonical case)
//! cd nvidia-vaapi-driver && meson setup build && ninja -C build
//! sudo cp build/nvidia_drv_video.so /usr/lib/x86_64-linux-gnu/dri/
//! export LIBVA_DRIVER_NAME=nvidia NVD_BACKEND=egl
//! ```
//!
//! After that, `cargo run -p heic-backend-vaapi --example
//! vaapi_probe` should print `is_available() = true` and exit 0.
//!
//! # Hardware tests
//!
//! Run `bash scripts/test-vaapi.sh` from the repository root on a Linux
//! host with a HEVC-capable render node. The gate exercises NV12 and P010
//! readback, scaling lists, grid assembly, and streamed output.

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use heic_core::{BackendError, DecodedFrame, HevcBackend, HvccParams};

/// Linux VA-API HEVC decoder backend.
#[derive(Default)]
pub struct VaApiBackend {
    #[cfg(target_os = "linux")]
    cached: Option<decode::Session>,
}

// SAFETY: VADisplay handles are documented thread-safe under per-display
// serialization; the wrapper enforces single-instance ownership.
#[cfg(target_os = "linux")]
unsafe impl Send for VaApiBackend {}

impl VaApiBackend {
    /// Create a new VA-API backend. Probes and decode sessions are constructed lazily.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Maximum number of independent tiles submitted in one batch.
    pub const MAX_TILE_BATCH: usize = 4;

    /// Decode a group of independent HEVC tiles with identical parameters.
    ///
    /// Output follows input order. The batch must fit within
    /// [`Self::MAX_TILE_BATCH`]. An error discards this session.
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
            return Err(BackendError::Decode(
                "VA-API tile batch exceeds its surface pool".into(),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            let session = self.session(config, tiles.len())?;
            let result = decode::decode_tiles(session, config, tiles, stop);
            if result.is_err() {
                self.cached = None;
            }
            result
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, stop);
            Err(BackendError::Unavailable(
                "heic-backend-vaapi: not compiled for this target",
            ))
        }
    }

    #[cfg(target_os = "linux")]
    fn session(
        &mut self,
        config: &HvccParams<'_>,
        surfaces: usize,
    ) -> Result<&decode::Session, BackendError> {
        let sps = config.sps.ok_or_else(|| {
            BackendError::Decode("HvccParams.sps missing — parent parser didn't populate".into())
        })?;
        let coded_w = sps.pic_width_in_luma_samples;
        let coded_h = sps.pic_height_in_luma_samples;
        let bit_depth = config.bit_depth_luma;
        if self
            .cached
            .as_ref()
            .is_none_or(|s| !s.matches(coded_w, coded_h, bit_depth, surfaces))
        {
            self.cached = None;
            self.cached = Some(decode::Session::new(coded_w, coded_h, bit_depth, surfaces)?);
        }
        Ok(self.cached.as_ref().expect("cached set above"))
    }
}

impl HevcBackend for VaApiBackend {
    fn name(&self) -> &'static str {
        "vaapi"
    }

    fn is_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            use ffi::*;
            self.cached.is_some()
                || probe::Display::open(&[
                    (VA_PROFILE_HEVC_MAIN, VA_RT_FORMAT_YUV420),
                    (VA_PROFILE_HEVC_MAIN_10, VA_RT_FORMAT_YUV420_10),
                ])
                .is_some()
        }
        #[cfg(not(target_os = "linux"))]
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
        #[cfg(target_os = "linux")]
        {
            let session = self.session(config, 1)?;
            let result = decode::decode_one_frame(session, config, image_data, stop);
            if result.is_err() {
                self.cached = None;
            }
            result
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, image_data, stop);
            Err(BackendError::Unavailable(
                "heic-backend-vaapi: not compiled for this target",
            ))
        }
    }
}

#[cfg(target_os = "linux")]
mod probe;

#[cfg(target_os = "linux")]
mod ffi;

#[cfg(target_os = "linux")]
mod decode;

#[cfg(target_os = "linux")]
mod slice;

#[cfg(target_os = "linux")]
mod video_parse;

pub mod va_hevc;
mod video;

pub use video::{VaApiVideoDecoder, VaApiVideoFrame};
