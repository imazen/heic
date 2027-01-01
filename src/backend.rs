//! HEVC backend selection.
//!
//! The parent `heic` crate parses the HEIF container and dispatches actual
//! HEVC bitstream decoding to a pluggable backend. Users choose backends with
//! an **ordered allowlist** via
//! [`DecoderConfig::with_backends`](crate::DecoderConfig::with_backends);
//! decoding falls through to the next entry in the list when a backend reports
//! unavailable or fails on the bitstream.
//!
//! ## Allowlist semantics
//!
//! ```ignore
//! use heic::{Backend, DecoderConfig};
//!
//! // Try VideoToolbox first; fall through to the pure-Rust decoder if
//! // the platform decoder reports unavailable or rejects the bitstream.
//! let config = DecoderConfig::new()
//!     .with_backends(&[Backend::VideoToolbox, Backend::Rust]);
//! ```
//!
//! - Empty allowlist → decode returns
//!   [`HeicError::NoBackendSelected`](crate::HeicError::NoBackendSelected).
//! - Recoverable errors (`Unavailable`, `Decode`) fall through to the next
//!   entry for native backends. Limits, cancellation, and Rust decoder
//!   errors propagate to the caller.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::OnceCell;

use enough::Stop;
use heic_core::{BackendError, DecodedFrame, HevcBackend, HvccParams};
#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use whereat::ResultAtExt;
use whereat::at;

use crate::Result;
use crate::error::HeicError;
use crate::heif::HevcDecoderConfig;

/// A HEVC backend the parent `heic` crate can dispatch decode requests to.
///
/// Available variants depend on the enabled Cargo features and target OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Backend {
    /// An application-provided HEVC decoder, configured with
    /// [`crate::DecoderConfig::with_external_backend`].
    #[cfg(feature = "backend-external")]
    External,
    /// The pure-Rust HEVC decoder bundled with this crate.
    #[cfg(feature = "backend-rust")]
    Rust,
    /// Windows Media Foundation HEVC decoder MFT.
    ///
    /// Requires the Microsoft "HEVC Video Extensions" Store package on
    /// the host (free "Device Manufacturer" variant 9N4WGH0Z6VHQ). Not
    /// available on Windows Server SKUs.
    #[cfg(all(feature = "backend-mediafoundation", target_os = "windows"))]
    MediaFoundation,
    /// Apple VideoToolbox HEVC decoder.
    ///
    /// Built into every shipping macOS 10.13+, iOS 11+, tvOS 11+, and
    /// visionOS 1+ release; no extra install needed.
    #[cfg(all(
        feature = "backend-videotoolbox",
        any(
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "visionos"
        )
    ))]
    VideoToolbox,
    /// Android MediaCodec HEVC decoder (NDK C API).
    ///
    /// Available since API 21; software fallback (`c2.android.hevc.decoder`)
    /// ships on every modern device.
    #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
    MediaCodec,
    /// Linux VA-API HEVC decoder (`libva`).
    ///
    /// Requires a libva-capable GPU driver (iHD / radeonsi /
    /// nvidia-vaapi-driver).
    #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
    Vaapi,
    /// Windows Direct3D 11 Video Acceleration HEVC decoder.
    ///
    /// Covers Intel + NVIDIA + AMD on Windows via a single API; ships in
    /// every Windows install since 8.1, no Store extension required.
    /// Requires hardware GPU (the WARP software D3D11 device does not
    /// support video decode).
    #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
    D3d11va,
}

impl Backend {
    /// Stable identifier for the backend, used in logs and error messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "backend-external")]
            Self::External => "external",
            #[cfg(feature = "backend-rust")]
            Self::Rust => "rust",
            #[cfg(all(feature = "backend-mediafoundation", target_os = "windows"))]
            Self::MediaFoundation => "mediafoundation",
            #[cfg(all(
                feature = "backend-videotoolbox",
                any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "tvos",
                    target_os = "visionos"
                )
            ))]
            Self::VideoToolbox => "videotoolbox",
            #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
            Self::MediaCodec => "mediacodec",
            #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
            Self::Vaapi => "vaapi",
            #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
            Self::D3d11va => "d3d11va",
        }
    }
}

/// Build a sensible default allowlist for the current build & target.
///
/// Order: native backends matching the host `target_os` first (when their
/// feature is enabled), followed by the Rust backend when enabled.
///
/// Use this if you don't want to enumerate backends explicitly:
///
/// ```ignore
/// let config = DecoderConfig::new()
///     .with_backends(&heic::recommended_backends());
/// ```
#[must_use]
pub fn recommended_backends() -> Vec<Backend> {
    Vec::from([
        // Native backends first (when feature + target_os both match), then
        // backend-rust as a last-resort fallback.
        #[cfg(all(feature = "backend-mediafoundation", target_os = "windows"))]
        Backend::MediaFoundation,
        #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
        Backend::D3d11va,
        #[cfg(all(
            feature = "backend-videotoolbox",
            any(
                target_os = "macos",
                target_os = "ios",
                target_os = "tvos",
                target_os = "visionos"
            )
        ))]
        Backend::VideoToolbox,
        #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
        Backend::MediaCodec,
        #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
        Backend::Vaapi,
        #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
        Backend::Rust,
    ])
}

impl Backend {
    fn needs_parsed_pps(self) -> bool {
        #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
        {
            self == Self::Vaapi
        }
        #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
        {
            self == Self::D3d11va
        }
        #[cfg(not(any(
            all(feature = "backend-vaapi", target_os = "linux"),
            all(feature = "backend-d3d11va", target_os = "windows")
        )))]
        false
    }

    /// Construct a boxed [`HevcBackend`] trait object for this variant.
    ///
    /// Each call allocates a fresh backend instance — backends with
    /// expensive per-instance state (cached MFTransform / VTSession /
    /// AMediaCodec) trade off setup cost across decode invocations on
    /// the same `&mut self`, so callers that decode many tiles should
    /// cache the result rather than re-instantiating per tile.
    fn instance(self, multi_tile: bool) -> Box<dyn HevcBackend> {
        let _ = multi_tile;
        match self {
            #[cfg(feature = "backend-rust")]
            Self::Rust => Box::new(RustBackend),
            #[cfg(feature = "backend-external")]
            Self::External => unreachable!("external backends are supplied by DecoderConfig"),
            #[cfg(all(feature = "backend-mediafoundation", target_os = "windows"))]
            Self::MediaFoundation => {
                Box::new(heic_backend_mediafoundation::MediaFoundationBackend::new())
            }
            #[cfg(all(
                feature = "backend-videotoolbox",
                any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "tvos",
                    target_os = "visionos"
                )
            ))]
            Self::VideoToolbox => Box::new(heic_backend_videotoolbox::VideoToolboxBackend::new()),
            #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
            Self::MediaCodec => Box::new(if multi_tile {
                heic_backend_mediacodec::MediaCodecBackend::for_grid()
            } else {
                heic_backend_mediacodec::MediaCodecBackend::new()
            }),
            #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
            Self::Vaapi => Box::new(heic_backend_vaapi::VaApiBackend::new()),
            #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
            Self::D3d11va => Box::new(heic_backend_d3d11va::D3d11VaBackend::new()),
        }
    }

    fn needs_availability_probe(self) -> bool {
        match self {
            #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
            Self::Vaapi => false,
            #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
            Self::D3d11va => false,
            #[allow(unreachable_patterns)]
            _ => true,
        }
    }
}

/// Pure-Rust `HevcBackend` wrapper around the in-crate `crate::hevc::decode_with_config`.
#[cfg(feature = "backend-rust")]
struct RustBackend;

#[cfg(feature = "backend-rust")]
impl HevcBackend for RustBackend {
    fn name(&self) -> &'static str {
        "rust"
    }

    fn is_available(&self) -> bool {
        cfg!(not(feature = "forbid-software-backend"))
    }

    fn decode_hevc(
        &mut self,
        config: &HvccParams<'_>,
        image_data: &[u8],
        _stop: &dyn Stop,
    ) -> core::result::Result<DecodedFrame, BackendError> {
        let _ = (config, image_data);
        #[cfg(feature = "forbid-software-backend")]
        {
            Err(BackendError::Unavailable(
                "software HEVC backend forbidden by forbid-software-backend feature",
            ))
        }
        #[cfg(not(feature = "forbid-software-backend"))]
        {
            // Reconstruct the parent's HevcDecoderConfig view from HvccParams.
            // For PR2 we have only one consumer of decode_one_tile (the rust
            // path), so we can call directly without going through the
            // HvccParams round-trip.
            unreachable!(
                "RustBackend::decode_hevc is only reachable when decode_one_tile \
                 is called through the trait — the parent crate currently calls \
                 crate::hevc::decode_with_config directly via the fast-path \
                 shortcut in `decode_one_tile`."
            )
        }
    }
}

/// Dispatch a single HEVC tile decode through the user-provided allowlist.
///
/// Iterates `backends` in order; for each entry, constructs the backend,
/// probes [`HevcBackend::is_available`], and on success calls
/// [`HevcBackend::decode_hevc`]. Recoverable errors
/// ([`BackendError::Unavailable`] / [`BackendError::Decode`]) fall through
/// to the next backend; terminal errors
/// ([`BackendError::LimitsExceeded`] / [`BackendError::Cancelled`])
/// short-circuit.
///
/// Fast path: when `backends == [Backend::Rust]` and `backend-rust` is
/// compiled in, calls `crate::hevc::decode_with_config_stop` directly without
/// constructing a trait object — avoids the Box allocation on the hot
/// per-tile path in the common case.
pub(crate) fn decode_one_tile(
    backends: BackendSet<'_>,
    config: &HevcDecoderConfig,
    image_data: &[u8],
    width: u32,
    height: u32,
    stop: &dyn Stop,
) -> Result<DecodedFrame> {
    TileDecoder::new(backends, false).decode(config, image_data, width, height, stop)
}

#[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
use heic_backend_mediacodec::MediaCodecBackend as NativeTileBatch;
#[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
use heic_backend_vaapi::VaApiBackend as NativeTileBatch;

#[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
use heic_backend_d3d11va::D3d11VaBackend as NativeTileBatch;

/// An application-provided HEVC decoder. The host can use a browser,
/// operating system, or another implementation for the HEVC access unit.
/// HEIF parsing, tile placement and color conversion stay in this crate.
#[cfg(feature = "backend-external")]
pub trait ExternalHevcBackend: core::fmt::Debug + core::panic::RefUnwindSafe + Send + Sync {
    /// Check whether this HEVC configuration can be used for a grid. An
    /// unavailable configuration can select the next backend before tile
    /// scheduling. Keep the check bounded and observe `stop` while waiting.
    ///
    /// # Errors
    ///
    /// Cancellation and limit errors end the request.
    /// `BackendError::Unavailable` has the same effect as returning `Ok(false)`.
    /// A decode error leaves the backend eligible for individual tile attempts.
    fn supports_config(
        &self,
        _config: &HevcDecoderConfig,
        _params: &HvccParams<'_>,
        _stop: &dyn Stop,
    ) -> core::result::Result<bool, BackendError> {
        Ok(true)
    }

    /// Decode one length-prefixed HEVC access unit using the supplied hvcC.
    /// Return the original component samples with their source bit depth,
    /// chroma sampling and visible geometry. HEIF alpha is decoded separately.
    ///
    /// # Errors
    ///
    /// Decoding and availability errors let the dispatcher try the next backend.
    /// Cancellation and resource-limit errors end the request.
    fn decode_hevc(
        &self,
        config: &HevcDecoderConfig,
        params: &HvccParams<'_>,
        data: &[u8],
        stop: &dyn Stop,
    ) -> core::result::Result<DecodedFrame, BackendError>;
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BackendSet<'a> {
    pub(crate) order: &'a [Backend],
    #[cfg(feature = "backend-external")]
    pub(crate) external: Option<&'a dyn ExternalHevcBackend>,
}

impl core::ops::Deref for BackendSet<'_> {
    type Target = [Backend];

    fn deref(&self) -> &Self::Target {
        self.order
    }
}

impl<'a> BackendSet<'a> {
    pub(crate) const fn new(order: &'a [Backend]) -> Self {
        Self {
            order,
            #[cfg(feature = "backend-external")]
            external: None,
        }
    }

    pub(crate) fn for_grid(
        mut self,
        config: &HevcDecoderConfig,
        (width, height): (u32, u32),
        stop: &dyn Stop,
    ) -> Result<Self> {
        #[cfg(feature = "backend-external")]
        {
            if self.order.first() == Some(&Backend::External) && self.order.len() > 1 {
                if let Some(host) = self.external {
                    crate::error::check_stop(stop)?;
                    let units: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
                    let metadata = extract_sps_metadata(config);
                    let params = native_tile_params(config, &units, &metadata, width, height);
                    let support = host.supports_config(config, &params, stop);
                    crate::error::check_stop(stop)?;
                    match support {
                        Ok(false) | Err(BackendError::Unavailable(_)) => {
                            self.order = &self.order[1..];
                        }
                        Err(BackendError::Cancelled) => {
                            return Err(at!(HeicError::Cancelled(enough::StopReason::Cancelled)));
                        }
                        Err(BackendError::LimitsExceeded(message)) => {
                            return Err(at!(HeicError::LimitExceeded(message)));
                        }
                        _ => {}
                    }
                } else {
                    self.order = &self.order[1..];
                }
            }
        }
        #[cfg(not(feature = "backend-external"))]
        let _ = (&mut self, config, width, height, stop);
        Ok(self)
    }
}

#[cfg(feature = "backend-external")]
fn validate_external_frame(
    frame: &DecodedFrame,
    params: &HvccParams<'_>,
) -> core::result::Result<(), BackendError> {
    let visible_width = frame
        .width
        .checked_sub(frame.crop_left)
        .and_then(|width| width.checked_sub(frame.crop_right));
    let visible_height = frame
        .height
        .checked_sub(frame.crop_top)
        .and_then(|height| height.checked_sub(frame.crop_bottom));
    let width = u64::from(frame.width);
    let height = u64::from(frame.height);
    let chroma = match frame.chroma_format {
        0 => 0,
        1 => width.div_ceil(2) * height.div_ceil(2),
        2 => width.div_ceil(2) * height,
        3 => width * height,
        _ => {
            return Err(BackendError::Decode(
                "invalid external chroma format".into(),
            ));
        }
    };
    if !visible_width
        .is_some_and(|width| width != 0 && (params.width == 0 || width == params.width))
        || !visible_height
            .is_some_and(|height| height != 0 && (params.height == 0 || height == params.height))
        || frame.bit_depth != params.bit_depth_luma
        || frame.chroma_format != params.chroma_format_idc
        || frame.y_plane.len() as u64 != width * height
        || frame.cb_plane.len() as u64 != chroma
        || frame.cr_plane.len() as u64 != chroma
        || frame.alpha_plane.is_some()
    {
        return Err(BackendError::Decode(
            "external HEVC frame does not match the configuration".into(),
        ));
    }
    Ok(())
}

/// Retain native decode sessions across the tiles of one grid.
pub(crate) struct TileDecoder<'a> {
    backends: BackendSet<'a>,
    instances: Vec<Option<Box<dyn HevcBackend>>>,
    multi_tile: bool,
    #[cfg(any(
        all(feature = "backend-vaapi", target_os = "linux"),
        all(feature = "backend-mediacodec", target_os = "android"),
        all(feature = "backend-d3d11va", target_os = "windows")
    ))]
    native_batch: Option<NativeTileBatch>,
    #[cfg(any(
        all(feature = "backend-vaapi", target_os = "linux"),
        all(feature = "backend-mediacodec", target_os = "android"),
        all(feature = "backend-d3d11va", target_os = "windows")
    ))]
    native_batch_rejected: bool,
    #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
    recycled_frames: Option<std::sync::mpsc::Receiver<DecodedFrame>>,
}

impl<'a> TileDecoder<'a> {
    pub(crate) fn new(backends: BackendSet<'a>, multi_tile: bool) -> Self {
        Self {
            backends,
            instances: Vec::new(),
            multi_tile,
            #[cfg(any(
                all(feature = "backend-vaapi", target_os = "linux"),
                all(feature = "backend-mediacodec", target_os = "android"),
                all(feature = "backend-d3d11va", target_os = "windows")
            ))]
            native_batch: None,
            #[cfg(any(
                all(feature = "backend-vaapi", target_os = "linux"),
                all(feature = "backend-mediacodec", target_os = "android"),
                all(feature = "backend-d3d11va", target_os = "windows")
            ))]
            native_batch_rejected: false,
            #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
            recycled_frames: None,
        }
    }

    #[cfg(all(
        feature = "backend-mediacodec",
        feature = "fast-transpose",
        feature = "parallel",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        target_os = "android"
    ))]
    pub(crate) fn with_recycled_frames(
        mut self,
        frames: std::sync::mpsc::Receiver<DecodedFrame>,
    ) -> Self {
        self.recycled_frames = Some(frames);
        self
    }

    #[cfg(all(
        feature = "parallel",
        feature = "backend-rust",
        not(feature = "forbid-software-backend")
    ))]
    pub(crate) fn uses_rust(&self) -> bool {
        self.backends.first() == Some(&Backend::Rust)
    }

    /// Decode grid tiles in raster order with bounded hardware readback.
    pub(crate) fn for_each_tile(
        &mut self,
        config: &HevcDecoderConfig,
        tiles: &[Cow<'_, [u8]>],
        (width, height): (u32, u32),
        scratch_budget: u64,
        stop: &dyn Stop,
        mut consume: impl FnMut(usize, DecodedFrame) -> Result<()>,
    ) -> Result<()> {
        #[cfg(any(
            all(feature = "backend-vaapi", target_os = "linux"),
            all(feature = "backend-mediacodec", target_os = "android"),
            all(feature = "backend-d3d11va", target_os = "windows")
        ))]
        let mut next = 0;
        #[cfg(not(any(
            all(feature = "backend-vaapi", target_os = "linux"),
            all(feature = "backend-mediacodec", target_os = "android"),
            all(feature = "backend-d3d11va", target_os = "windows")
        )))]
        let next = 0;
        #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
        let (batch_backend, new_batch) = (Backend::Vaapi, NativeTileBatch::new);
        #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
        let (batch_backend, new_batch) = (Backend::MediaCodec, NativeTileBatch::for_grid);
        #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
        let (batch_backend, new_batch) = (Backend::D3d11va, NativeTileBatch::new);
        #[cfg(any(
            all(feature = "backend-vaapi", target_os = "linux"),
            all(feature = "backend-mediacodec", target_os = "android"),
            all(feature = "backend-d3d11va", target_os = "windows")
        ))]
        if self.backends.first() == Some(&batch_backend)
            && !self.native_batch_rejected
            && tiles.len() > 1
        {
            let nal_refs: Vec<&[u8]> = config.nal_units.iter().map(|n| n.as_slice()).collect();
            let metadata = extract_sps_metadata(config);
            let params = native_tile_params(config, &nal_refs, &metadata, width, height);
            // Reserve headroom for both mapped surfaces and host planes.
            let surface_bytes = native_surface_bytes(params.coded_width, params.coded_height);
            #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
            let queue_limit = NativeTileBatch::MAX_IN_FLIGHT_TILES as u64;
            #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
            let queue_limit = NativeTileBatch::MAX_TILE_BATCH as u64;
            #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
            let queue_limit = 2;
            let batch_size = scratch_budget
                .checked_div(surface_bytes)
                .unwrap_or(0)
                .min(queue_limit) as usize;
            if batch_size > 1 {
                #[cfg(any(
                    all(feature = "backend-vaapi", target_os = "linux"),
                    all(feature = "backend-d3d11va", target_os = "windows")
                ))]
                let pps = extract_pps(config);
                #[cfg(any(
                    all(feature = "backend-vaapi", target_os = "linux"),
                    all(feature = "backend-d3d11va", target_os = "windows")
                ))]
                let params = HvccParams {
                    pps: pps.as_ref(),
                    ..params
                };
                let backend = self.native_batch.get_or_insert_with(new_batch);
                let mut consumer_error = None;
                let consume_frame = |frame| match consume(next, frame) {
                    Ok(()) => {
                        next += 1;
                        Ok(())
                    }
                    Err(error) => {
                        consumer_error = Some(error);
                        Err(BackendError::Decode("tile consumer stopped".into()))
                    }
                };
                #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
                let result = backend.decode_tile_stream_reusing(
                    &params,
                    tiles.iter().map(Cow::as_ref),
                    batch_size,
                    stop,
                    || {
                        self.recycled_frames
                            .as_ref()
                            .and_then(|frames| frames.try_recv().ok())
                    },
                    consume_frame,
                );
                #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
                let result = (|| {
                    let mut consume_frame = consume_frame;
                    let mut payloads = [&[][..]; NativeTileBatch::MAX_TILE_BATCH];
                    for tiles in tiles.chunks(batch_size) {
                        for (payload, tile) in payloads.iter_mut().zip(tiles) {
                            *payload = tile.as_ref();
                        }
                        for frame in
                            backend.decode_tiles(&params, &payloads[..tiles.len()], stop)?
                        {
                            consume_frame(frame)?;
                        }
                    }
                    Ok(())
                })();
                #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
                let result = backend.decode_tile_stream(
                    &params,
                    tiles.iter().map(Cow::as_ref),
                    stop,
                    consume_frame,
                );
                if let Some(error) = consumer_error {
                    return Err(error);
                }
                match result {
                    Ok(()) => return Ok(()),
                    Err(BackendError::Cancelled) => {
                        crate::error::check_stop(stop)?;
                        return Err(at!(HeicError::Cancelled(enough::StopReason::Cancelled)));
                    }
                    Err(BackendError::LimitsExceeded(message)) => {
                        return Err(at!(HeicError::LimitExceeded(message)));
                    }
                    Err(_) => {
                        // Retry the unconsumed tiles through the usual allowlist.
                        self.native_batch = None;
                        self.native_batch_rejected = true;
                    }
                }
            }
        }
        let _ = scratch_budget;
        for (index, tile) in tiles.iter().enumerate().skip(next) {
            crate::error::check_stop(stop)?;
            let frame = self.decode(config, tile, width, height, stop)?;
            consume(index, frame)?;
        }
        Ok(())
    }

    pub(crate) fn decode(
        &mut self,
        config: &HevcDecoderConfig,
        image_data: &[u8],
        width: u32,
        height: u32,
        stop: &dyn Stop,
    ) -> Result<DecodedFrame> {
        self.decode_with_wavefront(config, image_data, width, height, stop, None)
    }

    pub(crate) fn decode_with_wavefront(
        &mut self,
        config: &HevcDecoderConfig,
        image_data: &[u8],
        width: u32,
        height: u32,
        stop: &dyn Stop,
        _wavefront: Option<crate::hevc::WavefrontBudget>,
    ) -> Result<DecodedFrame> {
        let backends = self.backends;
        if backends.is_empty() {
            return Err(at!(HeicError::NoBackendSelected));
        }

        // Fast path: single-Rust-backend selection skips the trait dispatch +
        // HvccParams construction entirely.
        #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
        if backends.len() == 1 && backends[0] == Backend::Rust {
            // Convert the located decoder error to `At<HeicError>` at this
            // boundary, appending this frame (`.at()`) so the trace reads
            // decoder-origin → here → caller (#25).
            let _ = (width, height);
            return crate::hevc::decode_configured(config, image_data, stop, None, _wavefront)
                .map_err(crate::error::hevc_at)
                .at();
        }

        let nal_refs: Vec<&[u8]> = config.nal_units.iter().map(|n| n.as_slice()).collect();
        let sps_meta = extract_sps_metadata(config);
        let pps = OnceCell::new();
        let mut params = native_tile_params(config, &nal_refs, &sps_meta, width, height);

        let mut last_err: Option<String> = None;
        // Set only when a backend was available and its `decode_hevc` call
        // itself rejected the bitstream (`BackendError::Decode`) — as opposed to
        // reporting itself unavailable (`is_available() == false`, or
        // `BackendError::Unavailable` returned from `decode_hevc` — a runtime-
        // only unavailability discoverable only at call time, e.g. "no HEVC
        // decoder registered for this profile on this install", distinct from
        // the coarse compile-time `is_available()` check). This is the
        // structured signal `HeicError::AllBackendsFailed::rejected_bitstream`
        // carries: "no backend could even be tried" (env/deployment gap) vs
        // "every available backend rejected this specific input" (image fault).
        let mut rejected_bitstream = false;
        if self.instances.is_empty() {
            self.instances.resize_with(backends.len(), || None);
        }
        for (&b, instance) in backends.iter().zip(&mut self.instances) {
            #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
            if b == Backend::Rust {
                // Fast path even when Rust is mid-allowlist — bypass trait.
                return crate::hevc::decode_configured(config, image_data, stop, None, _wavefront)
                    .map_err(crate::error::hevc_at)
                    .at();
            }
            #[cfg(all(feature = "backend-rust", feature = "forbid-software-backend"))]
            if b == Backend::Rust {
                last_err = Some(truncate_backend_msg(
                    "rust: software HEVC backend forbidden by forbid-software-backend feature",
                ));
                continue;
            }
            #[cfg(feature = "backend-external")]
            let external_result = if b == Backend::External {
                let result = if let Some(host) = backends.external {
                    crate::error::check_stop(stop)?;
                    let result = host.decode_hevc(config, &params, image_data, stop);
                    crate::error::check_stop(stop)?;
                    result.and_then(|frame| {
                        validate_external_frame(&frame, &params)?;
                        Ok(frame)
                    })
                } else {
                    Err(BackendError::Unavailable(
                        "no external HEVC decoder was configured",
                    ))
                };
                Some(result)
            } else {
                None
            };
            #[cfg(not(feature = "backend-external"))]
            let external_result = None;
            let result = if let Some(result) = external_result {
                result
            } else {
                let should_probe = instance.is_none() && b.needs_availability_probe();
                let inst = instance.get_or_insert_with(|| b.instance(self.multi_tile));
                if should_probe && !inst.is_available() {
                    *instance = None;
                    last_err = Some(truncate_backend_msg(&format!(
                        "{}: backend reported unavailable",
                        b.name()
                    )));
                    continue;
                }
                params.pps = if b.needs_parsed_pps() {
                    pps.get_or_init(|| extract_pps(config)).as_ref()
                } else {
                    None
                };
                let result = inst.decode_hevc(&params, image_data, stop);
                if result.is_err() {
                    // A failed native submission can invalidate its session.
                    *instance = None;
                }
                result
            };
            match result {
                Ok(frame) => return Ok(frame),
                Err(BackendError::LimitsExceeded(m)) => {
                    return Err(at!(HeicError::LimitExceeded(m)));
                }
                Err(BackendError::Cancelled) => {
                    return Err(at!(HeicError::Cancelled(enough::StopReason::Cancelled)));
                }
                Err(BackendError::Unavailable(m)) => {
                    last_err = Some(truncate_backend_msg(&format!("{}: {m}", b.name())));
                }
                Err(BackendError::Decode(m)) => {
                    last_err = Some(truncate_backend_msg(&format!("{}: {m}", b.name())));
                    rejected_bitstream = true;
                }
                // BackendError is #[non_exhaustive]; new variants without a
                // specific mapping fall through to the "try next backend" path.
                // Unclear whether an unrecognized future variant reflects an
                // attempted-and-rejected decode or an unavailability — leave
                // `rejected_bitstream` unset (conservative: don't confidently
                // claim an image-bytes fault without evidence).
                Err(other) => {
                    last_err = Some(truncate_backend_msg(&format!("{}: {other}", b.name())));
                }
            }
        }
        Err(at!(HeicError::AllBackendsFailed {
            detail: last_err.unwrap_or_else(|| "no backends were available".into()),
            rejected_bitstream,
        }))
    }
}

#[cfg(any(
    all(feature = "backend-vaapi", target_os = "linux"),
    all(feature = "backend-mediacodec", target_os = "android"),
    all(feature = "backend-d3d11va", target_os = "windows")
))]
fn native_surface_bytes(coded_width: u32, coded_height: u32) -> u64 {
    u64::from(coded_width)
        .div_ceil(64)
        .saturating_mul(u64::from(coded_height).div_ceil(64))
        .saturating_mul(64 * 64 * 16)
}

/// Number of emulator codec sessions that can each queue two tiles.
#[cfg(all(
    feature = "backend-mediacodec",
    feature = "fast-transpose",
    feature = "parallel",
    target_os = "android",
    target_arch = "x86_64"
))]
pub(crate) fn mediacodec_grid_session_capacity(
    config: &HevcDecoderConfig,
    (width, height): (u32, u32),
    scratch_budget: u64,
) -> u64 {
    let metadata = extract_sps_metadata(config);
    let nal_refs: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
    let params = native_tile_params(config, &nal_refs, &metadata, width, height);
    if !NativeTileBatch::supports_parallel_grid(&params) {
        return 0;
    }
    let per_session =
        native_surface_bytes(params.coded_width, params.coded_height).saturating_mul(2);
    scratch_budget.checked_div(per_session).unwrap_or(0)
}

fn native_tile_params<'a>(
    config: &HevcDecoderConfig,
    nal_refs: &'a [&'a [u8]],
    sps_meta: &'a SpsMetadata,
    width: u32,
    height: u32,
) -> HvccParams<'a> {
    // Default `coded_*` to the visible size when there's no SPS info —
    // backends that don't know any better will produce output at the
    // visible size (which is correct for already-cropped bitstreams).
    let coded_width = sps_meta.coded_width.max(width);
    let coded_height = sps_meta.coded_height.max(height);
    HvccParams {
        width,
        height,
        coded_width,
        coded_height,
        crop_left: sps_meta.crop_left,
        crop_right: sps_meta.crop_right,
        crop_top: sps_meta.crop_top,
        crop_bottom: sps_meta.crop_bottom,
        nal_units: nal_refs,
        length_size: config.length_size_minus_one + 1,
        bit_depth_luma: config.bit_depth_luma_minus8 + 8,
        bit_depth_chroma: config.bit_depth_chroma_minus8 + 8,
        chroma_format_idc: config.chroma_format,
        full_range: sps_meta.full_range,
        matrix_coeffs: sps_meta.matrix_coeffs,
        color_primaries: sps_meta.color_primaries,
        transfer_characteristics: sps_meta.transfer_characteristics,
        sps: sps_meta.parsed.as_ref(),
        pps: None,
    }
}

/// Decode an item carrying in-band Annex B parameter sets without an hvcC record.
pub(crate) fn decode_without_config(
    backends: BackendSet<'_>,
    image_data: &[u8],
    stop: &dyn Stop,
) -> Result<DecodedFrame> {
    if backends.is_empty() {
        return Err(at!(HeicError::NoBackendSelected));
    }
    crate::error::check_stop(stop)?;
    #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
    if backends.contains(&Backend::Rust) {
        return crate::hevc::decode_with_stop(image_data, stop)
            .map_err(crate::error::hevc_at)
            .at();
    }
    let _ = image_data;
    Err(at!(HeicError::AllBackendsFailed {
        detail: "No selected backend accepts HEVC items without hvcC".into(),
        rejected_bitstream: false,
    }))
}

/// Cap per-backend error message length so a misbehaving FFI string
/// (or a hostile bitstream that drove a backend to dump file paths /
/// credentials into the `Decode(String)` payload) can't bloat the
/// final `AllBackendsFailed` allocation.
///
/// 256 bytes is enough room for `"backend-name: " + a few words`;
/// truncation appends `…` so callers reading the log know there's
/// more.
fn truncate_backend_msg(s: &str) -> alloc::string::String {
    const MAX: usize = 256;
    if s.len() <= MAX {
        return s.into();
    }
    // Find a UTF-8 codepoint boundary at or before MAX so the
    // truncation never splits a multibyte char.
    let mut cut = MAX;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = alloc::string::String::with_capacity(cut + 3);
    out.push_str(&s[..cut]);
    out.push('…');
    out
}

/// SPS metadata extracted by [`extract_sps_metadata`].
///
/// All fields default to "unspecified / no crop" when no SPS is found
/// or it fails to parse; callers replace `coded_*` with the visible
/// dimensions when zero.
#[derive(Default)]
struct SpsMetadata {
    coded_width: u32,
    coded_height: u32,
    crop_left: u32,
    crop_right: u32,
    crop_top: u32,
    crop_bottom: u32,
    full_range: bool,
    matrix_coeffs: u8,
    color_primaries: u8,
    transfer_characteristics: u8,
    /// Fully-parsed SPS field set for native backends to populate
    /// VAPictureParameterBufferHEVC / DXVA_PicParams_HEVC. `None` when
    /// the SPS NAL couldn't be parsed (corrupt hvcC, no SPS).
    parsed: Option<heic_core::sps::ParsedSps>,
}

/// Parse the first SPS NAL we find in `config.nal_units` and return its
/// coded dimensions, conformance-window crop offsets, and VUI color
/// metadata.
///
/// Falls back to `Default::default()` ("unspecified, no crop") when no
/// SPS is present or the SPS parser rejects the payload.
fn extract_sps_metadata(config: &HevcDecoderConfig) -> SpsMetadata {
    let mut out = SpsMetadata {
        matrix_coeffs: 2,
        color_primaries: 2,
        transfer_characteristics: 2,
        ..Default::default()
    };
    for nal_blob in &config.nal_units {
        if nal_blob.len() < 3 {
            continue;
        }
        let nal_type = (nal_blob[0] >> 1) & 0x3F;
        if nal_type != 33 {
            // not SPS_NUT
            continue;
        }
        // Parse through the NAL helper so emulation prevention bytes
        // (`00 00 03` → `00 00`) are stripped before the bitstream
        // reader runs. Calling parse_sps directly on `&nal[2..]` works
        // for some files but breaks on any payload that hits a
        // 0x000003 sequence — the example.heic SPS does.
        let Ok(nal) = crate::hevc::bitstream::parse_single_nal(nal_blob) else {
            continue;
        };
        if let Ok(sps) = crate::hevc::params::parse_sps(&nal.payload) {
            out.coded_width = sps.pic_width_in_luma_samples;
            out.coded_height = sps.pic_height_in_luma_samples;
            if sps.conformance_window_flag {
                // SPS conf_win_offset is in chroma-subsampling units
                // (SubWidthC / SubHeightC). Convert to luma samples
                // matching the rust decoder's set_crop semantics.
                let (sub_w, sub_h) = match sps.chroma_format_idc {
                    1 => (2u32, 2u32), // 4:2:0
                    2 => (2, 1),       // 4:2:2
                    3 => (1, 1),       // 4:4:4
                    _ => (2, 2),
                };
                out.crop_left = sps.conf_win_offset.0.saturating_mul(sub_w);
                out.crop_right = sps.conf_win_offset.1.saturating_mul(sub_w);
                out.crop_top = sps.conf_win_offset.2.saturating_mul(sub_h);
                out.crop_bottom = sps.conf_win_offset.3.saturating_mul(sub_h);
            }
            out.full_range = sps.video_full_range_flag;
            out.matrix_coeffs = sps.matrix_coeffs;
            out.color_primaries = sps.color_primaries;
            out.transfer_characteristics = sps.transfer_characteristics;
            out.parsed = Some(populate_parsed_sps(&sps));
            return out;
        }
    }
    out
}

/// Parse the first usable PPS for backends that build driver picture parameters.
fn extract_pps(config: &HevcDecoderConfig) -> Option<heic_core::sps::ParsedPps> {
    for nal_blob in &config.nal_units {
        if nal_blob.len() < 3 || (nal_blob[0] >> 1) & 0x3F != 34 {
            continue;
        }
        let Ok(nal) = crate::hevc::bitstream::parse_single_nal(nal_blob) else {
            continue;
        };
        if let Ok(pps) = crate::hevc::params::parse_pps(&nal.payload) {
            return Some(populate_parsed_pps(&pps));
        }
    }
    None
}

/// Build a [`heic_core::sps::ParsedSps`] from the parent crate's fully
/// parsed `Sps` so native backends (D3D11VA / VA-API) don't have to
/// re-parse the bitstream to populate their picture parameter buffers.
/// Build a [`heic_core::sps::ParsedPps`] from the parent crate's fully
/// parsed `Pps` so native backends consume the PPS-derived fields
/// (init_qp_minus26, tile layout, deblocking offsets, weighted
/// prediction) without re-parsing the bitstream.
fn populate_parsed_pps(pps: &crate::hevc::params::Pps) -> heic_core::sps::ParsedPps {
    use heic_core::sps::ParsedPps;
    let (
        num_tile_columns_minus1,
        num_tile_rows_minus1,
        uniform_spacing_flag,
        column_widths,
        row_heights,
        loop_filter_across_tiles_enabled_flag,
    ) = if let Some(t) = &pps.tile_info {
        (
            // The parent's TileInfo holds these as u16; DXVA / libva
            // both want u8 (range is [0, 18] / [0, 20] per spec).
            u8::try_from(t.num_tile_columns_minus1).unwrap_or(u8::MAX),
            u8::try_from(t.num_tile_rows_minus1).unwrap_or(u8::MAX),
            t.uniform_spacing_flag,
            t.column_widths.clone(),
            t.row_heights.clone(),
            t.loop_filter_across_tiles_enabled_flag,
        )
    } else {
        (
            0,
            0,
            true,
            alloc::vec::Vec::new(),
            alloc::vec::Vec::new(),
            true,
        )
    };
    ParsedPps {
        dependent_slice_segments_enabled_flag: pps.dependent_slice_segments_enabled_flag,
        output_flag_present_flag: pps.output_flag_present_flag,
        num_extra_slice_header_bits: pps.num_extra_slice_header_bits,
        sign_data_hiding_enabled_flag: pps.sign_data_hiding_enabled_flag,
        cabac_init_present_flag: pps.cabac_init_present_flag,
        num_ref_idx_l0_default_active_minus1: pps.num_ref_idx_l0_default_active_minus1,
        num_ref_idx_l1_default_active_minus1: pps.num_ref_idx_l1_default_active_minus1,
        init_qp_minus26: pps.init_qp_minus26,
        constrained_intra_pred_flag: pps.constrained_intra_pred_flag,
        transform_skip_enabled_flag: pps.transform_skip_enabled_flag,
        cu_qp_delta_enabled_flag: pps.cu_qp_delta_enabled_flag,
        diff_cu_qp_delta_depth: pps.diff_cu_qp_delta_depth,
        pps_cb_qp_offset: pps.pps_cb_qp_offset,
        pps_cr_qp_offset: pps.pps_cr_qp_offset,
        pps_slice_chroma_qp_offsets_present_flag: pps.pps_slice_chroma_qp_offsets_present_flag,
        weighted_pred_flag: pps.weighted_pred_flag,
        weighted_bipred_flag: pps.weighted_bipred_flag,
        transquant_bypass_enabled_flag: pps.transquant_bypass_enabled_flag,
        tiles_enabled_flag: pps.tiles_enabled_flag,
        entropy_coding_sync_enabled_flag: pps.entropy_coding_sync_enabled_flag,
        num_tile_columns_minus1,
        num_tile_rows_minus1,
        uniform_spacing_flag,
        column_widths,
        row_heights,
        pps_loop_filter_across_slices_enabled_flag: pps.pps_loop_filter_across_slices_enabled_flag,
        deblocking_filter_control_present_flag: pps.deblocking_filter_control_present_flag,
        deblocking_filter_override_enabled_flag: pps.deblocking_filter_override_enabled_flag,
        pps_deblocking_filter_disabled_flag: pps.pps_deblocking_filter_disabled_flag,
        pps_beta_offset_div2: pps.pps_beta_offset_div2,
        pps_tc_offset_div2: pps.pps_tc_offset_div2,
        pps_scaling_list_data_present_flag: pps.pps_scaling_list_data_present_flag,
        lists_modification_present_flag: pps.lists_modification_present_flag,
        log2_parallel_merge_level_minus2: pps.log2_parallel_merge_level_minus2,
        slice_segment_header_extension_present_flag: pps
            .slice_segment_header_extension_present_flag,
        loop_filter_across_tiles_enabled_flag,
        pps_scaling_list: pps.pps_scaling_list.as_ref().map(convert_scaling_list),
    }
}

/// Convert the rust-backend's internal `ScalingListData` to the
/// shared `heic_core::sps::HevcScalingListData`. Layout is identical
/// (same `[[[u8; 64]; 6]; 4]` + `[[u8; 6]; 2]` shape), so this is a
/// per-field copy.
fn convert_scaling_list(
    s: &crate::hevc::params::ScalingListData,
) -> heic_core::sps::HevcScalingListData {
    heic_core::sps::HevcScalingListData {
        lists: s.lists,
        dc_coef: s.dc_coef,
    }
}

fn populate_parsed_sps(sps: &crate::hevc::params::Sps) -> heic_core::sps::ParsedSps {
    use heic_core::sps::{ParsedSps, SpsRangeExtension};

    // PcmParams is an Option<PcmParams> on the parser side — defaults to
    // 0 when pcm_enabled_flag is false (or the SPS didn't carry the
    // optional block).
    let (
        pcm_sample_bit_depth_luma_minus1,
        pcm_sample_bit_depth_chroma_minus1,
        log2_min_pcm_luma_coding_block_size_minus3,
        log2_diff_max_min_pcm_luma_coding_block_size,
        pcm_loop_filter_disabled_flag,
    ) = if let Some(pcm) = &sps.pcm_params {
        (
            pcm.pcm_sample_bit_depth_luma_minus1,
            pcm.pcm_sample_bit_depth_chroma_minus1,
            pcm.log2_min_pcm_luma_coding_block_size_minus3,
            pcm.log2_diff_max_min_pcm_luma_coding_block_size,
            pcm.pcm_loop_filter_disabled_flag,
        )
    } else {
        (0, 0, 0, 0, false)
    };
    // The parent crate's parser models LongTermRefPicSps as the
    // populated list of POC LSBs; HEVC's `num_long_term_ref_pics_sps`
    // is the length of that list.
    let num_long_term_ref_pics_sps = sps.long_term_ref_pics_sps.lt_ref_pic_poc_lsb.len();
    let num_long_term_ref_pics_sps = u8::try_from(num_long_term_ref_pics_sps).unwrap_or(u8::MAX);

    ParsedSps {
        chroma_format_idc: sps.chroma_format_idc,
        separate_colour_plane_flag: sps.separate_colour_plane_flag,
        pic_width_in_luma_samples: sps.pic_width_in_luma_samples,
        pic_height_in_luma_samples: sps.pic_height_in_luma_samples,
        bit_depth_luma_minus8: sps.bit_depth_luma_minus8,
        bit_depth_chroma_minus8: sps.bit_depth_chroma_minus8,
        log2_max_pic_order_cnt_lsb_minus4: sps.log2_max_pic_order_cnt_lsb_minus4,
        sps_max_sub_layers_minus1: sps.max_sub_layers_minus1,
        sps_max_dec_pic_buffering_minus1: alloc::vec::Vec::new(),
        log2_min_luma_coding_block_size_minus3: sps.log2_min_luma_coding_block_size_minus3,
        log2_diff_max_min_luma_coding_block_size: sps.log2_diff_max_min_luma_coding_block_size,
        log2_min_luma_transform_block_size_minus2: sps.log2_min_luma_transform_block_size_minus2,
        log2_diff_max_min_luma_transform_block_size: sps
            .log2_diff_max_min_luma_transform_block_size,
        max_transform_hierarchy_depth_inter: sps.max_transform_hierarchy_depth_inter,
        max_transform_hierarchy_depth_intra: sps.max_transform_hierarchy_depth_intra,
        scaling_list_enabled_flag: sps.scaling_list_enabled_flag,
        amp_enabled_flag: sps.amp_enabled_flag,
        sample_adaptive_offset_enabled_flag: sps.sample_adaptive_offset_enabled_flag,
        pcm_enabled_flag: sps.pcm_enabled_flag,
        pcm_sample_bit_depth_luma_minus1,
        pcm_sample_bit_depth_chroma_minus1,
        log2_min_pcm_luma_coding_block_size_minus3,
        log2_diff_max_min_pcm_luma_coding_block_size,
        pcm_loop_filter_disabled_flag,
        num_short_term_ref_pic_sets: sps.num_short_term_ref_pic_sets,
        num_long_term_ref_pics_sps,
        long_term_ref_pics_present_flag: sps.long_term_ref_pics_present_flag,
        sps_temporal_mvp_enabled_flag: sps.sps_temporal_mvp_enabled_flag,
        strong_intra_smoothing_enabled_flag: sps.strong_intra_smoothing_enabled_flag,
        conformance_window_flag: sps.conformance_window_flag,
        conf_win_offset: sps.conf_win_offset,
        sps_range_extension_flag: false,
        range_extension: SpsRangeExtension::default(),
        scaling_list: sps.scaling_list.as_ref().map(convert_scaling_list),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
    #[test]
    fn d3d11va_tile_stream_preserves_order_and_recovers_after_consumer_stops() {
        if std::env::var_os("HEIC_D3D11VA_HW").is_none() {
            return;
        }
        assert!(std::env::var_os("HEIC_D3D11VA_DEBUG").is_none());
        let stop = &enough::Unstoppable;
        let data = include_bytes!("../testdata/apple-hdr/hdr-sample.heic");
        let container = crate::heif::parse(data, stop).unwrap();
        let grid = container.primary_item().unwrap();
        let ids = container.get_item_references(grid.id, crate::heif::FourCC::DIMG);
        let tile = container.get_item(ids[0]).unwrap();
        let config = tile.hevc_config.as_ref().unwrap();
        let (width, height) = tile.dimensions.unwrap();
        let payloads: Vec<_> = ids
            .iter()
            .map(|&id| container.get_item_data(id).unwrap())
            .collect();
        let nals: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
        let metadata = extract_sps_metadata(config);
        let pps = extract_pps(config);
        let params = HvccParams {
            pps: pps.as_ref(),
            ..native_tile_params(config, &nals, &metadata, width, height)
        };

        let mut serial = NativeTileBatch::new();
        let expected: Vec<_> = payloads
            .iter()
            .map(|payload| serial.decode_hevc(&params, payload, stop).unwrap())
            .collect();
        assert!(
            expected
                .iter()
                .skip(1)
                .any(|f| f.plane(0) != expected[0].plane(0))
        );

        let mut stream = NativeTileBatch::new();
        let mut received = 0;
        let error = stream
            .decode_tile_stream(&params, payloads.iter().map(Cow::as_ref), stop, |_| {
                received += 1;
                Err(BackendError::Cancelled)
            })
            .unwrap_err();
        assert!(matches!(error, BackendError::Cancelled));
        assert_eq!(received, 1);

        // Change the first tile after cancelling with a copy still queued.
        let count = payloads.len() + 3;
        let mut received = 0;
        stream
            .decode_tile_stream(
                &params,
                payloads.iter().map(Cow::as_ref).cycle().skip(1).take(count),
                stop,
                |frame| {
                    let expected = &expected[(1 + received) % expected.len()];
                    assert_eq!((frame.width, frame.height), (width, height));
                    assert_eq!(frame.bit_depth, expected.bit_depth);
                    for component in 0..3 {
                        assert_eq!(frame.plane(component), expected.plane(component));
                    }
                    received += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(received, count);
    }

    #[cfg(all(
        feature = "backend-mediacodec",
        target_os = "android",
        target_arch = "x86_64"
    ))]
    #[test]
    fn mediacodec_reuses_stills_with_a_changed_visible_width() {
        let stop = &enough::Unstoppable;
        let container = crate::heif::parse(
            include_bytes!("../testdata/libheif-examples/example.heic"),
            stop,
        )
        .unwrap();
        let item = container.primary_item().unwrap();
        let config = item.hevc_config.as_ref().unwrap();
        let (width, height) = item.dimensions.unwrap();
        let payload = container.get_item_data(item.id).unwrap();
        let nals: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
        let metadata = extract_sps_metadata(config);
        let params = native_tile_params(config, &nals, &metadata, width, height);

        let mut backend = NativeTileBatch::new();
        let first = backend.decode_hevc(&params, &payload, stop).unwrap();
        let repeated = backend.decode_hevc(&params, &payload, stop).unwrap();
        for component in 0..3 {
            assert_eq!(repeated.plane(component), first.plane(component));
        }

        let clipped = backend
            .decode_hevc(
                &HvccParams {
                    width: width - 1,
                    ..params
                },
                &payload,
                stop,
            )
            .unwrap();
        assert_eq!((clipped.width, clipped.height), (width - 1, height));
        assert_eq!(clipped.y_plane.len(), ((width - 1) * height) as usize);
        assert_eq!(clipped.plane(1), first.plane(1));
        assert_eq!(clipped.plane(2), first.plane(2));
        for (row, first_row) in clipped
            .y_plane
            .chunks_exact((width - 1) as usize)
            .zip(first.y_plane.chunks_exact(width as usize))
        {
            assert_eq!(row, &first_row[..(width - 1) as usize]);
        }
    }

    #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
    #[test]
    fn mediacodec_keeps_chroma_at_odd_visible_edges() {
        let stop = &enough::Unstoppable;
        let container = crate::heif::parse(
            include_bytes!("../testdata/apple-hdr/hdr-sample.heic"),
            stop,
        )
        .unwrap();
        let grid = container.primary_item().unwrap();
        let tile_id = container
            .get_item_references(grid.id, crate::heif::FourCC::DIMG)
            .into_iter()
            .next()
            .unwrap();
        let tile = container.get_item(tile_id).unwrap();
        let config = tile.hevc_config.as_ref().unwrap();
        let (width, height) = tile.dimensions.unwrap();
        assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
        let payload = container.get_item_data(tile_id).unwrap();
        let nals: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
        let metadata = extract_sps_metadata(config);
        let params = native_tile_params(config, &nals, &metadata, width, height);

        let full = NativeTileBatch::new()
            .decode_hevc(&params, &payload, stop)
            .unwrap();
        let clipped = NativeTileBatch::new()
            .decode_hevc(
                &HvccParams {
                    width: width - 1,
                    height: height - 1,
                    ..params
                },
                &payload,
                stop,
            )
            .unwrap();
        assert_eq!((clipped.width, clipped.height), (width - 1, height - 1));
        assert_eq!(clipped.y_plane.len(), ((width - 1) * (height - 1)) as usize);
        assert_eq!(clipped.plane(1), full.plane(1));
        assert_eq!(clipped.plane(2), full.plane(2));
        for (row, full_row) in clipped
            .y_plane
            .chunks_exact((width - 1) as usize)
            .zip(full.y_plane.chunks_exact(width as usize))
        {
            assert_eq!(row, &full_row[..(width - 1) as usize]);
        }
    }

    #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
    #[test]
    fn mediacodec_tile_stream_recovers_after_consumer_stops() {
        let stop = &enough::Unstoppable;
        let container = crate::heif::parse(
            include_bytes!("../testdata/apple-hdr/hdr-sample.heic"),
            stop,
        )
        .unwrap();
        let grid = container.primary_item().unwrap();
        let ids = container.get_item_references(grid.id, crate::heif::FourCC::DIMG);
        let tile = container.get_item(ids[0]).unwrap();
        let config = tile.hevc_config.as_ref().unwrap();
        let (width, height) = tile.dimensions.unwrap();
        let payloads: Vec<_> = ids
            .iter()
            .map(|&id| container.get_item_data(id).unwrap())
            .collect();
        let nals: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
        let metadata = extract_sps_metadata(config);
        let params = native_tile_params(config, &nals, &metadata, width, height);

        let frames: Vec<_> = payloads
            .iter()
            .map(|payload| {
                NativeTileBatch::new()
                    .decode_hevc(&params, payload, stop)
                    .expect("fresh MediaCodec session decodes the tile")
            })
            .collect();
        // Submit more tiles than fit in the queue so the codec has to refill.
        let count = NativeTileBatch::MAX_IN_FLIGHT_TILES + payloads.len();
        let stream = || payloads.iter().map(Cow::as_ref).cycle().take(count);
        let mut backend = NativeTileBatch::for_grid();
        let mut received = 0;
        let error = backend
            .decode_tile_stream(
                &params,
                stream(),
                NativeTileBatch::MAX_IN_FLIGHT_TILES,
                stop,
                |_| {
                    received += 1;
                    Err(BackendError::Cancelled)
                },
            )
            .unwrap_err();
        assert!(matches!(error, BackendError::Cancelled));
        assert_eq!(received, 1);

        let check_stream = |backend: &mut NativeTileBatch, first| {
            let mut received = 0;
            backend
                .decode_tile_stream(
                    &params,
                    payloads
                        .iter()
                        .map(Cow::as_ref)
                        .cycle()
                        .skip(first)
                        .take(count),
                    NativeTileBatch::MAX_IN_FLIGHT_TILES,
                    stop,
                    |frame| {
                        let expected = &frames[(first + received) % frames.len()];
                        assert_eq!(
                            (frame.width, frame.height),
                            (expected.width, expected.height)
                        );
                        for component in 0..3 {
                            assert_eq!(frame.plane(component), expected.plane(component));
                        }
                        received += 1;
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(received, count);
        };
        check_stream(&mut backend, 0);
        drop(backend);
        let mut next_backend = NativeTileBatch::for_grid();
        check_stream(&mut next_backend, 1);
        // Reuse a drained stream with any input notifications still pending.
        check_stream(&mut next_backend, 2);

        #[cfg(panic = "unwind")]
        {
            let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = next_backend.decode_tile_stream(
                    &params,
                    stream(),
                    NativeTileBatch::MAX_IN_FLIGHT_TILES,
                    stop,
                    |_| panic!("test consumer unwinds before the queue drains"),
                );
            }));
            assert!(stopped.is_err());
            check_stream(&mut next_backend, 0);
        }
    }

    #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
    #[test]
    fn in_band_parameter_sets_respect_backend_selection() {
        let data = include_bytes!("../testdata/features/bt709.heic");
        let stop = &enough::Unstoppable;
        let container = crate::heif::parse(data, stop).unwrap();
        let item = container.primary_item().unwrap();
        let config = item.hevc_config.as_ref().unwrap();
        let item_data = container.get_item_data(item.id).unwrap();
        let nal_refs: Vec<_> = config.nal_units.iter().map(Vec::as_slice).collect();
        let mut annex_b = heic_core::nal::annexb_parameter_sets(&nal_refs);
        annex_b.extend(
            heic_core::nal::hvcc_to_annexb(&item_data, config.length_size_minus_one + 1).unwrap(),
        );

        let err = decode_without_config(BackendSet::new(&[]), &annex_b, stop).unwrap_err();
        assert!(matches!(err.error(), HeicError::NoBackendSelected));

        let actual =
            decode_without_config(BackendSet::new(&[Backend::Rust]), &annex_b, stop).unwrap();
        let expected = crate::hevc::decode_with_config(config, &item_data).unwrap();
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
        for component in 0..3 {
            assert_eq!(actual.plane(component), expected.plane(component));
        }
    }

    #[cfg(feature = "backend-rust")]
    #[test]
    fn rust_backend_name() {
        assert_eq!(Backend::Rust.name(), "rust");
    }

    #[test]
    fn recommended_backends_match_enabled_platform_order() {
        let expected = [
            #[cfg(all(feature = "backend-mediafoundation", target_os = "windows"))]
            Backend::MediaFoundation,
            #[cfg(all(feature = "backend-d3d11va", target_os = "windows"))]
            Backend::D3d11va,
            #[cfg(all(
                feature = "backend-videotoolbox",
                any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "tvos",
                    target_os = "visionos"
                )
            ))]
            Backend::VideoToolbox,
            #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
            Backend::MediaCodec,
            #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
            Backend::Vaapi,
            #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
            Backend::Rust,
        ];
        assert_eq!(recommended_backends(), expected);
    }

    #[cfg(feature = "forbid-software-backend")]
    #[test]
    fn forbid_software_backend_excludes_rust_and_rejects_in_band_decode() {
        #[cfg(feature = "backend-rust")]
        {
            assert!(!recommended_backends().contains(&Backend::Rust));
            let err = decode_without_config(
                BackendSet::new(&[Backend::Rust]),
                &[0, 0, 0, 1, 0x02, 0x01, 0x00],
                &enough::Unstoppable,
            )
            .unwrap_err();
            assert!(matches!(
                err.error(),
                HeicError::AllBackendsFailed {
                    rejected_bitstream: false,
                    ..
                }
            ));
        }
    }

    /// `extract_sps_metadata` falls through to defaults when given a config
    /// with no SPS NALs at all (e.g. a corrupt hvcC).
    #[cfg(feature = "backend-rust")]
    #[test]
    fn extract_sps_metadata_no_nals_returns_default() {
        let config = HevcDecoderConfig {
            config_version: 1,
            general_profile_space: 0,
            general_tier_flag: false,
            general_profile_idc: 1,
            general_profile_compatibility_flags: 0,
            general_constraint_indicator_flags: 0,
            general_level_idc: 0,
            chroma_format: 1,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            length_size_minus_one: 3,
            nal_units: alloc::vec::Vec::new(),
        };
        let meta = extract_sps_metadata(&config);
        assert_eq!(meta.coded_width, 0);
        assert_eq!(meta.coded_height, 0);
        assert_eq!(meta.matrix_coeffs, 2);
        assert_eq!(meta.color_primaries, 2);
        assert_eq!(meta.transfer_characteristics, 2);
        assert!(!meta.full_range);
        assert_eq!(meta.crop_left, 0);
    }

    /// `extract_sps_metadata` ignores non-SPS NAL types (VPS/PPS) and
    /// returns defaults when only those are present.
    #[cfg(feature = "backend-rust")]
    #[test]
    fn extract_sps_metadata_ignores_non_sps() {
        // VPS NAL type = 32 → header byte (32 << 1) = 64; PPS = 34 → header = 68.
        let vps = vec![64, 1, 0]; // type 32, dummy payload
        let pps = vec![68, 1, 0]; // type 34, dummy payload
        let config = HevcDecoderConfig {
            config_version: 1,
            general_profile_space: 0,
            general_tier_flag: false,
            general_profile_idc: 1,
            general_profile_compatibility_flags: 0,
            general_constraint_indicator_flags: 0,
            general_level_idc: 0,
            chroma_format: 1,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            length_size_minus_one: 3,
            nal_units: alloc::vec![vps, pps],
        };
        let meta = extract_sps_metadata(&config);
        assert_eq!(meta.coded_width, 0); // no SPS found
        assert_eq!(meta.matrix_coeffs, 2); // unspecified default
    }
}
