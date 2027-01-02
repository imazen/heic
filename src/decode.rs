//! Internal decode pipeline: grid assembly, overlay compositing,
//! alpha plane extraction, metadata extraction, and gain map decoding.

use alloc::borrow::Cow;
use alloc::vec::Vec;
use core::cell::Cell;

use enough::{Stop, Unstoppable};

use whereat::{ResultAtExt, at};

use crate::backend::BackendSet;
use crate::error::check_stop;
use crate::heif::{self, CleanAperture, ColorInfo, FourCC, ItemType, Transform};
use crate::hevc::transforms::DecodedFrameTransformExt;
use crate::{
    DecodeOutput, DecoderConfig, GainMapOrigin, HdrGainMap, HeicError, Limits, PixelLayout, Result,
    floor_f64, round_f64,
};

#[cfg(all(feature = "parallel", feature = "fast-transpose"))]
mod packed_grid;
#[cfg(feature = "parallel")]
mod parallel;
#[cfg(all(feature = "parallel", feature = "fast-transpose"))]
mod rotated_grid;
#[cfg(all(
    feature = "parallel",
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
use parallel::{assemble_rust_grid, for_each_rust_tile_in_order, grid_tile_workers};
#[cfg(feature = "parallel")]
pub(crate) use parallel::{in_decode_pool, to_pixels_parallel};

/// Maximum derived-image (iden/grid/iovl) recursion depth.
///
/// HEIF's derived-item graph is shallow in practice — primary→grid→tiles
/// is depth 2 — so a tight cap is appropriate. This kills the
/// `(tiles_per_level)^N` blow-up an attacker can otherwise drive through
/// crafted dimg references.
pub(crate) const MAX_DERIVED_DEPTH: u32 = 3;

/// Maximum total number of `decode_item` calls within a single decode
/// request, summed across all recursion paths. Even with a tight depth
/// cap, a flat fan-out of thousands of grid tiles each with their own
/// derived-image chain can still consume excessive CPU on the linear
/// `get_item`/`get_item_data` scans inside the parser. This counter
/// caps the total work irrespective of graph shape.
const MAX_DERIVED_INVOCATIONS: u32 = 32_768;

/// Shared total-invocation counter. Lives at the top-level entry and
/// is borrowed by every `decode_item` frame on the call stack so the
/// total is an honest sum across siblings, not a per-frame copy.
type DerivedCounter = Cell<u32>;

/// Per-decode-request budget tracking recursion depth and a borrowed
/// total-invocation counter. Single-threaded interior mutability via
/// `Cell` is fine — the budget is consumed sequentially from a single
/// decoder thread, and per-tile rayon parallelism in `decode_grid`
/// only fans out *after* `decode_item` has accepted the grid item
/// (the per-tile decode does not recurse through `decode_item`).
#[derive(Debug, Clone, Copy)]
struct DecodeBudget<'a> {
    /// Current recursion depth (0 at the top-level entry).
    depth: u32,
    /// Shared counter of total `decode_item` calls in this request.
    invocations: &'a DerivedCounter,
    /// Ordered allowlist of HEVC backends to try per tile. Set at the
    /// top-level entry from `DecoderConfig::backends()`; all recursion
    /// (derived items, grid tiles, alpha, gain map) inherits the same
    /// list so a single allowlist governs the whole decode request.
    backends: BackendSet<'a>,
    /// Let the primary request register alpha before applying item transforms.
    defer_transforms: bool,
}

impl<'a> DecodeBudget<'a> {
    fn root(invocations: &'a DerivedCounter, backends: BackendSet<'a>) -> Self {
        Self {
            depth: 0,
            invocations,
            backends,
            defer_transforms: false,
        }
    }

    fn deeper(&self) -> Self {
        Self {
            depth: self.depth + 1,
            invocations: self.invocations,
            backends: self.backends,
            defer_transforms: false,
        }
    }

    /// Account for one `decode_item` invocation, returning Err when the
    /// per-request budget is exhausted.
    fn charge(&self) -> Result<()> {
        let n = self.invocations.get().saturating_add(1);
        if n > MAX_DERIVED_INVOCATIONS {
            return Err(at!(HeicError::InvalidData(
                "Derived-image graph exceeds maximum invocation budget"
            )));
        }
        self.invocations.set(n);
        Ok(())
    }
}

/// Default safety caps applied when a caller does not supply explicit
/// `Limits`. These numbers are intentionally generous — well above any
/// real-world HEIC image — but they put a hard ceiling on the
/// allocations a crafted file can trigger through SPS-driven
/// dimension and memory estimates.
///
/// `max_width` / `max_height` are above HEVC Level 6.2 (8192×4320) so
/// any conforming HEIC decodes; `max_pixels` is the same 256 Mpx ceiling
/// some other zen codecs use; `max_memory_bytes` is 1 GiB, generous for
/// 8K/16K stills but well below the multi-GiB OOM an all-`None`
/// (uncapped) configuration would permit.
///
/// Named `DEFAULT_LIMITS` because it is exactly that — the limits applied by
/// default. (It is *not* "no limits"; see [`crate::Limits::server_defaults`],
/// whose values it mirrors.)
pub(crate) static DEFAULT_LIMITS: Limits = Limits {
    max_width: Some(16_384),
    max_height: Some(16_384),
    max_pixels: Some(256 * 1024 * 1024),
    max_memory_bytes: Some(1024 * 1024 * 1024),
    alloc_pref: crate::alloc_util::AllocPreference::CodecDefault,
};

/// Core decode-to-frame implementation shared by all entry points.
pub(crate) fn decode_to_frame(
    data: &[u8],
    limits: Option<&Limits>,
    stop: &dyn Stop,
    max_threads: Option<usize>,
    backends: BackendSet<'_>,
    apply_orientation: bool,
) -> Result<crate::hevc::DecodedFrame> {
    decode_to_frame_pulse(
        data,
        limits,
        &how_far::StopOnly::borrowed(stop),
        max_threads,
        backends,
        apply_orientation,
    )
}

/// Full observation on real native boundaries; legacy Stop entry points above
/// adapt only their own cancellation-only input.
pub(crate) fn decode_to_frame_pulse(
    data: &[u8],
    limits: Option<&Limits>,
    pulse: &dyn how_far::Pulse,
    max_threads: Option<usize>,
    backends: BackendSet<'_>,
    apply_orientation: bool,
) -> Result<crate::hevc::DecodedFrame> {
    decode_primary_pulse(
        data,
        limits,
        pulse,
        max_threads,
        backends,
        apply_orientation,
        None,
    )
    .map(DecodedPrimary::into_frame)
}

pub(crate) enum DecodedPrimary {
    Frame(crate::hevc::DecodedFrame),
    #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
    Packed(DecodeOutput),
}

impl DecodedPrimary {
    pub(crate) fn into_frame(self) -> crate::hevc::DecodedFrame {
        match self {
            Self::Frame(frame) => frame,
            #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
            Self::Packed(_) => unreachable!("packed output is enabled only for packed requests"),
        }
    }
}

fn supports_serial_rust_rotation(backends: crate::backend::BackendSet<'_>) -> bool {
    #[cfg(all(
        feature = "backend-rust",
        not(feature = "forbid-software-backend"),
        target_arch = "x86_64",
        target_os = "linux"
    ))]
    {
        backends.first() == Some(&crate::Backend::Rust)
    }
    #[cfg(not(all(
        feature = "backend-rust",
        not(feature = "forbid-software-backend"),
        target_arch = "x86_64",
        target_os = "linux"
    )))]
    {
        let _ = backends;
        false
    }
}

pub(crate) fn decode_primary_pulse(
    data: &[u8],
    limits: Option<&Limits>,
    pulse: &dyn how_far::Pulse,
    max_threads: Option<usize>,
    backends: BackendSet<'_>,
    apply_orientation: bool,
    layout: Option<PixelLayout>,
) -> Result<DecodedPrimary> {
    #[cfg(not(all(feature = "parallel", feature = "fast-transpose")))]
    let _ = layout;
    let mut progress =
        crate::progress::Sequence::new(pulse, &["Parse HEIF", "Primary image", "Alpha image"]);
    let result = (|| {
        let limits = limits.unwrap_or(&DEFAULT_LIMITS);

        check_stop(pulse)?;

        let container = progress.run(|pulse| {
            crate::progress::total(pulse, 1);
            let container = heif::parse(data, pulse)?;
            pulse.advance(1);
            Ok(container)
        })?;
        let primary_item = container
            .base_rendition_item()
            .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

        // Check limits on primary item dimensions if available from ispe
        if let Some((w, h)) = primary_item.dimensions {
            limits.check_dimensions(w, h)?;
            // Estimate memory before allocating frames
            let estimated = DecoderConfig::estimate_memory(w, h, PixelLayout::Rgba8);
            limits.check_memory(estimated)?;
        }

        check_stop(pulse)?;

        let counter = DerivedCounter::new(0);
        let budget = DecodeBudget {
            defer_transforms: true,
            ..DecodeBudget::root(&counter, backends)
        };
        // Try to decode alpha plane from auxiliary image.
        let alpha_id = alpha_item_id(&container, primary_item.id);
        let rotate_during_assembly = !backends.is_empty();
        // For MediaCodec frame output, rotate after the native readback.
        #[cfg(all(feature = "backend-mediacodec", target_os = "android"))]
        let rotate_during_assembly =
            rotate_during_assembly && backends.first() != Some(&crate::Backend::MediaCodec);
        let grid_rotation = if cfg!(all(feature = "parallel", feature = "fast-transpose"))
            && apply_orientation
            && rotate_during_assembly
            && (cfg!(target_arch = "wasm32")
                || max_threads != Some(1)
                || supports_serial_rust_rotation(backends))
            && alpha_id.is_none()
            && primary_item.item_type == ItemType::Grid
            && let [Transform::Rotation(rotation)] = primary_item.transforms.as_slice()
            && matches!(rotation.angle, 90 | 270)
        {
            Some(rotation.angle)
        } else {
            None
        };
        let (decoded, rotated) = progress.run(|pulse| {
            let av1_primary = cfg!(feature = "av1") && primary_item.item_type == ItemType::Av01;
            if !av1_primary {
                crate::progress::total(pulse, 1);
            }
            let decoded = if primary_item.item_type == ItemType::Grid {
                budget.charge()?;
                check_stop(pulse)?;
                let options = GridDecodeOptions {
                    rotation: grid_rotation,
                    #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
                    packed_orientation: if layout == Some(PixelLayout::Rgba8) && alpha_id.is_none()
                    {
                        packed_grid::orientation(&primary_item.transforms, apply_orientation)
                            .filter(|&orientation| {
                                max_threads != Some(1)
                                    || packed_grid::supports_serial_grid(orientation)
                                    || packed_grid::supports_serial_native_rotation(
                                        orientation,
                                        backends.first(),
                                    )
                            })
                    } else {
                        None
                    },
                };
                let (mut decoded, rotated) = decode_grid(
                    &container,
                    &primary_item,
                    budget,
                    limits,
                    pulse,
                    max_threads,
                    options,
                )?;
                match &mut decoded {
                    DecodedPrimary::Frame(frame) => {
                        apply_rendition_color(&container, &primary_item, frame);
                    }
                    #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
                    DecodedPrimary::Packed(_) => {}
                }
                (decoded, rotated)
            } else {
                (
                    DecodedPrimary::Frame(decode_item_pulse(
                        &container,
                        &primary_item,
                        budget,
                        limits,
                        pulse,
                        max_threads,
                        av1_primary,
                    )?),
                    false,
                )
            };
            if !av1_primary {
                pulse.advance(1);
            }
            Ok(decoded)
        })?;

        check_stop(pulse)?;
        #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
        if matches!(decoded, DecodedPrimary::Packed(_)) {
            progress.skip();
            return Ok(decoded);
        }
        let mut frame = decoded.into_frame();
        if let Some(alpha_id) = alpha_id {
            progress.run(|pulse| {
                crate::progress::total(pulse, 1);
                if let Some((alpha_plane, bit_depth)) =
                    decode_alpha_plane(&container, alpha_id, &frame, limits, pulse, backends)?
                {
                    frame.alpha_plane = Some(alpha_plane);
                    frame.alpha_bit_depth = Some(bit_depth);
                }
                check_stop(pulse)?;
                pulse.advance(1);
                Ok(())
            })?;
        } else {
            progress.skip();
        }

        if rotated {
            return Ok(DecodedPrimary::Frame(frame));
        }

        apply_item_transforms(
            frame,
            &primary_item.transforms,
            apply_orientation,
            max_threads,
        )
        .map(DecodedPrimary::Frame)
    })();
    progress.complete(result)
}

fn alpha_item_id(container: &heif::HeifContainer<'_>, image: u32) -> Option<u32> {
    [
        "urn:mpeg:hevc:2015:auxid:1",
        "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
    ]
    .into_iter()
    .find_map(|urn| container.find_auxiliary_items(image, urn).first().copied())
}

#[cfg(feature = "zencodec")]
pub(crate) fn decode_collection_item(
    container: &heif::HeifContainer<'_>,
    item: &heif::Item,
    backends: BackendSet<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    max_threads: Option<usize>,
) -> Result<crate::hevc::DecodedFrame> {
    if let Some((w, h)) = item.dimensions {
        limits.check_dimensions(w, h)?;
        limits.check_memory(DecoderConfig::estimate_memory(w, h, PixelLayout::Rgba8))?;
    }
    let counter = DerivedCounter::new(0);
    let budget = DecodeBudget {
        defer_transforms: true,
        ..DecodeBudget::root(&counter, backends)
    };
    let mut frame = decode_item(container, item, budget, limits, stop, max_threads)?;
    if let Some(alpha) = alpha_item_id(container, item.id)
        && let Some((plane, depth)) =
            decode_alpha_plane(container, alpha, &frame, limits, stop, backends)?
    {
        frame.alpha_plane = Some(plane);
        frame.alpha_bit_depth = Some(depth);
    }
    apply_item_transforms(frame, &item.transforms, false, max_threads)
}

/// Decode an item, handling derived image types (iden, grid, iovl).
/// Applies the item's own transforms (clap, irot, imir) after decoding.
fn decode_item(
    container: &heif::HeifContainer<'_>,
    item: &heif::Item,
    budget: DecodeBudget<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    max_threads: Option<usize>,
) -> Result<crate::hevc::DecodedFrame> {
    decode_item_pulse(
        container,
        item,
        budget,
        limits,
        &how_far::StopOnly::borrowed(stop),
        max_threads,
        false,
    )
}

fn decode_item_pulse(
    container: &heif::HeifContainer<'_>,
    item: &heif::Item,
    budget: DecodeBudget<'_>,
    limits: &Limits,
    pulse: &dyn how_far::Pulse,
    max_threads: Option<usize>,
    share_av1_progress: bool,
) -> Result<crate::hevc::DecodedFrame> {
    #[cfg(not(feature = "av1"))]
    let _ = share_av1_progress;
    let stop: &dyn Stop = pulse;
    if budget.depth > MAX_DERIVED_DEPTH {
        return Err(at!(HeicError::InvalidData(
            "Derived image reference chain too deep"
        )));
    }
    budget.charge()?;

    check_stop(stop)?;

    let mut frame = match item.item_type {
        ItemType::Grid => decode_grid(
            container,
            item,
            budget,
            limits,
            stop,
            max_threads,
            GridDecodeOptions::default(),
        )?
        .0
        .into_frame(),
        ItemType::Iden => decode_iden(container, item, budget, limits, stop, max_threads)?,
        ItemType::Iovl => decode_iovl(container, item, budget, limits, stop, max_threads)?,
        ItemType::Tmap => decode_tmap(container, item, budget, limits, stop, max_threads)?,
        ItemType::Hvc1 | ItemType::Unknown(_) => {
            // HEVC path — Unknown falls through to HEVC for backwards compat
            // Check limits before HEVC decode to avoid OOM from crafted SPS
            // OR from extracting an oversized item out of the container.
            // Both checks fire BEFORE `get_item_data` allocates, so a
            // hostile grid with many large tiles can't exhaust memory by
            // sneaking past the dimension gate while the byte budget is
            // still untouched.
            if let Some((w, h)) = item.dimensions {
                limits.check_dimensions(w, h)?;
                // Conservative byte estimate: a 4K×4K Main10 frame is
                // ~320 MB. The estimate uses saturating arithmetic so a
                // hostile SPS (`pic_width = u32::MAX`) can't wrap.
                let est = crate::DecoderConfig::estimate_memory(w, h, crate::PixelLayout::Rgba8);
                limits.check_memory(est)?;
            }
            let image_data = container.get_item_data(item.id)?;
            if let Some(ref config) = item.hevc_config {
                #[cfg(all(
                    feature = "backend-rust",
                    not(feature = "forbid-software-backend"),
                    feature = "parallel",
                    any(not(target_family = "wasm"), heic_wasi_threads),
                ))]
                let wavefront = if item.item_type == ItemType::Hvc1
                    && budget.depth == 0
                    && budget.defer_transforms
                    && budget.backends.contains(&crate::Backend::Rust)
                {
                    let workers = parallel::tile_worker_limit(max_threads);
                    (workers > 1).then_some(crate::hevc::WavefrontBudget {
                        workers,
                        memory: limits.max_memory_bytes,
                    })
                } else {
                    None
                };
                #[cfg(not(all(
                    feature = "backend-rust",
                    not(feature = "forbid-software-backend"),
                    feature = "parallel",
                    any(not(target_family = "wasm"), heic_wasi_threads),
                )))]
                let wavefront = None;

                let (w, h) = item.dimensions.unwrap_or((0, 0));
                crate::backend::TileDecoder::new(budget.backends, false).decode_with_wavefront(
                    config,
                    &image_data,
                    w,
                    h,
                    stop,
                    wavefront,
                )?
            } else if item.item_type == ItemType::Hvc1 {
                crate::backend::decode_without_config(budget.backends, &image_data, stop)?
            } else {
                return Err(at!(HeicError::UnsupportedCodec(
                    "unknown item type with no decoder config"
                )));
            }
        }
        ItemType::Av01 => {
            #[cfg(feature = "av1")]
            {
                let image_data = container.get_item_data(item.id)?;
                decode_av1_item(
                    item,
                    &image_data,
                    limits,
                    pulse,
                    max_threads,
                    share_av1_progress,
                )?
            }
            #[cfg(not(feature = "av1"))]
            {
                return Err(at!(HeicError::UnsupportedCodec(
                    "AV1 codec requires the 'av1' feature"
                )));
            }
        }
        ItemType::Unci => {
            #[cfg(feature = "unci")]
            {
                let image_data = container.get_item_data(item.id)?;
                let cmpd = container.item_cmpd(item.id);
                decode_unci_item(item, cmpd, &image_data, limits, stop)?
            }
            #[cfg(not(feature = "unci"))]
            {
                return Err(at!(HeicError::UnsupportedCodec(
                    "uncompressed HEIF requires the 'unci' feature"
                )));
            }
        }
        ItemType::Avc1 => {
            return Err(at!(HeicError::UnsupportedCodec(
                "H.264/AVC codec not supported"
            )));
        }
        ItemType::Jpeg => {
            return Err(at!(HeicError::UnsupportedCodec("JPEG codec not supported")));
        }
        ItemType::Exif | ItemType::Mime => {
            return Err(at!(HeicError::InvalidData(
                "metadata item type cannot be decoded as image"
            )));
        }
    };

    apply_rendition_color(container, item, &mut frame);

    if budget.defer_transforms {
        Ok(frame)
    } else {
        apply_item_transforms(frame, &item.transforms, true, max_threads)
    }
}

fn apply_rendition_color(
    container: &heif::HeifContainer<'_>,
    item: &heif::Item,
    frame: &mut crate::hevc::DecodedFrame,
) {
    // Set color conversion parameters from colr nclx box if present.
    // For uncompressed RGB (`unci` items with direct GBR planes and matrix_coeffs == 0),
    // preserve the identity matrix and full range while still propagating primaries/transfer.
    if item.item_type != ItemType::Tmap
        && let Some(ColorInfo::Nclx {
            full_range,
            matrix_coefficients,
            color_primaries,
            transfer_characteristics,
        }) = container.rendition_nclx(item)
    {
        if !(item.item_type == ItemType::Unci && frame.matrix_coeffs == 0) {
            frame.full_range = *full_range;
            frame.matrix_coeffs = *matrix_coefficients as u8;
        }
        frame.color_primaries = *color_primaries as u8;
        frame.transfer_characteristics = *transfer_characteristics as u8;
    }
}

/// Apply transformative properties in ipma order to the registered image.
fn apply_item_transforms(
    mut frame: crate::hevc::DecodedFrame,
    transforms: &[Transform],
    apply_orientation: bool,
    max_threads: Option<usize>,
) -> Result<crate::hevc::DecodedFrame> {
    for transform in transforms {
        match transform {
            Transform::CleanAperture(clap) => {
                apply_clean_aperture(&mut frame, clap);
            }
            Transform::Mirror(mirror) if apply_orientation => {
                frame = match mirror.axis {
                    0 => frame
                        .mirror_vertical()
                        .map_err(crate::error::hevc_at)
                        .at()?,
                    1 => frame
                        .mirror_horizontal()
                        .map_err(crate::error::hevc_at)
                        .at()?,
                    _ => frame,
                };
            }
            Transform::Rotation(rotation) if apply_orientation => {
                #[cfg(all(
                    feature = "parallel",
                    feature = "fast-transpose",
                    not(target_arch = "wasm32")
                ))]
                let workers = if matches!(rotation.angle, 90 | 270)
                    && u64::from(frame.width) * u64::from(frame.height) >= 1024 * 1024
                {
                    parallel::tile_worker_limit(max_threads)
                } else {
                    1
                };
                #[cfg(not(all(
                    feature = "parallel",
                    feature = "fast-transpose",
                    not(target_arch = "wasm32")
                )))]
                let workers = {
                    let _ = max_threads;
                    1
                };
                frame = match rotation.angle {
                    90 => frame
                        .rotate_90_cw(workers)
                        .map_err(crate::error::hevc_at)
                        .at()?,
                    180 => frame.rotate_180().map_err(crate::error::hevc_at).at()?,
                    270 => frame
                        .rotate_270_cw(workers)
                        .map_err(crate::error::hevc_at)
                        .at()?,
                    _ => frame,
                };
            }
            // Orientation skipped (apply_orientation == false at the primary item).
            Transform::Mirror(_) | Transform::Rotation(_) => {}
        }
    }

    Ok(frame)
}

/// Decode an identity-derived image by following dimg references.
fn decode_iden(
    container: &heif::HeifContainer<'_>,
    iden_item: &heif::Item,
    budget: DecodeBudget<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    max_threads: Option<usize>,
) -> Result<crate::hevc::DecodedFrame> {
    let source_ids = container.get_item_references(iden_item.id, FourCC::DIMG);
    let source_id = source_ids
        .first()
        .ok_or_else(|| at!(HeicError::InvalidData("iden item has no dimg reference")))?;

    let source_item = container
        .get_item(*source_id)
        .ok_or_else(|| at!(HeicError::InvalidData("iden dimg target item not found")))?;

    decode_item(
        container,
        &source_item,
        budget.deeper(),
        limits,
        stop,
        max_threads,
    )
}

/// Decode a `tmap` derived image item (HEIF Amendment 1 / ISO 23008-12:2025).
///
/// The displayed result of a `tmap` item is its **base** image (first `dimg`
/// reference). The other reference is the gain map image, reached via
/// [`DecoderConfig::decode_gain_map`]. The `tmap` payload itself is the
/// ISO 21496-1 binary metadata blob — also surfaced via `decode_gain_map`.
fn decode_tmap(
    container: &heif::HeifContainer<'_>,
    tmap_item: &heif::Item,
    budget: DecodeBudget<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    max_threads: Option<usize>,
) -> Result<crate::hevc::DecodedFrame> {
    let source_ids = container.get_item_references(tmap_item.id, FourCC::DIMG);
    let &base_id = source_ids
        .first()
        .ok_or_else(|| at!(HeicError::InvalidData("tmap item has no dimg reference")))?;

    let base_item = container
        .get_item(base_id)
        .ok_or_else(|| at!(HeicError::InvalidData("tmap base image not found")))?;

    decode_item(
        container,
        &base_item,
        budget.deeper(),
        limits,
        stop,
        max_threads,
    )
}

/// Decode an image overlay (iovl) by compositing referenced tiles onto a canvas.
fn decode_iovl(
    container: &heif::HeifContainer<'_>,
    iovl_item: &heif::Item,
    budget: DecodeBudget<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    max_threads: Option<usize>,
) -> Result<crate::hevc::DecodedFrame> {
    let iovl_data = container.get_item_data(iovl_item.id)?;

    // ISO/IEC 23008-12 ImageOverlay layout (sample-style descriptor, not a
    // FullBox — the version/flags pair is 2 bytes, not 4):
    //   u8 version (=0); u8 flags;
    //   u16 canvas_fill_value[4];           // R/G/B/A or Y/Cb/Cr/A
    //   uN  output_width;  uN  output_height;        // N = (flags&1)? 32 : 16
    //   for tile in dimg: sN horizontal_off; sN vertical_off;
    // libheif always emits four canvas_fill_values; readers must do the same.
    if iovl_data.len() < 2 + 4 * 2 + 4 {
        return Err(at!(HeicError::InvalidData("Overlay descriptor too short")));
    }

    let version = iovl_data[0];
    if version != 0 {
        return Err(at!(HeicError::Unsupported(
            "Overlay descriptor version != 0",
        )));
    }
    let flags = iovl_data[1];
    let large = (flags & 1) != 0;

    let tile_ids = container.get_item_references(iovl_item.id, FourCC::DIMG);
    if tile_ids.is_empty() {
        return Err(at!(HeicError::InvalidData(
            "Overlay has no tile references"
        )));
    }

    let off_size = if large { 4usize } else { 2 };
    let per_tile = 2 * off_size;
    let expected_len = 2 + 8 + 2 * off_size + tile_ids.len() * per_tile;
    if iovl_data.len() < expected_len {
        return Err(at!(HeicError::InvalidData(
            "Overlay descriptor too short for tiles",
        )));
    }

    // Canvas fill values: always 4 u16 entries.
    let mut fill_values = [0u16; 4];
    for (i, v) in fill_values.iter_mut().enumerate() {
        let off = 2 + i * 2;
        *v = u16::from_be_bytes([iovl_data[off], iovl_data[off + 1]]);
    }

    let mut pos = 2 + 8;

    let (canvas_width, canvas_height) = if large {
        let w = u32::from_be_bytes([
            iovl_data[pos],
            iovl_data[pos + 1],
            iovl_data[pos + 2],
            iovl_data[pos + 3],
        ]);
        let h = u32::from_be_bytes([
            iovl_data[pos + 4],
            iovl_data[pos + 5],
            iovl_data[pos + 6],
            iovl_data[pos + 7],
        ]);
        pos += 8;
        (w, h)
    } else {
        let w = u16::from_be_bytes([iovl_data[pos], iovl_data[pos + 1]]) as u32;
        let h = u16::from_be_bytes([iovl_data[pos + 2], iovl_data[pos + 3]]) as u32;
        pos += 4;
        (w, h)
    };

    // Check canvas dimensions against limits
    limits.check_dimensions(canvas_width, canvas_height)?;

    // Read per-tile offsets. Small bounded scratch (one entry per dimg tile,
    // and the tile count is bounded by the resource limits), so the per-site
    // default is infallible; an explicit `Fallible` still forces try_reserve.
    let mut offsets: Vec<(i32, i32)> =
        crate::alloc_util::vec_with_capacity(limits.alloc_pref, false, tile_ids.len())?;
    for _ in 0..tile_ids.len() {
        let (x, y) = if large {
            if pos + 8 > iovl_data.len() {
                return Err(at!(HeicError::InvalidData("Overlay offset data truncated")));
            }
            let x = i32::from_be_bytes([
                iovl_data[pos],
                iovl_data[pos + 1],
                iovl_data[pos + 2],
                iovl_data[pos + 3],
            ]);
            let y = i32::from_be_bytes([
                iovl_data[pos + 4],
                iovl_data[pos + 5],
                iovl_data[pos + 6],
                iovl_data[pos + 7],
            ]);
            pos += 8;
            (x, y)
        } else {
            if pos + 4 > iovl_data.len() {
                return Err(at!(HeicError::InvalidData("Overlay offset data truncated")));
            }
            let x = i16::from_be_bytes([iovl_data[pos], iovl_data[pos + 1]]) as i32;
            let y = i16::from_be_bytes([iovl_data[pos + 2], iovl_data[pos + 3]]) as i32;
            pos += 4;
            (x, y)
        };
        offsets.push((x, y));
    }

    // Decode first tile to get format info
    let first_tile_item = container
        .get_item(tile_ids[0])
        .ok_or_else(|| at!(HeicError::InvalidData("Missing overlay tile item")))?;

    let (bit_depth, chroma_format) = if let Some(ref config) = first_tile_item.hevc_config {
        (config.bit_depth_luma_minus8 + 8, config.chroma_format)
    } else if let Some(ref config) = first_tile_item.av1_config {
        (config.bit_depth(), config.chroma_format())
    } else {
        // Default to 8-bit 4:2:0 for unknown codecs
        (8u8, 1u8)
    };

    let mut output = crate::hevc::DecodedFrame::with_params(
        canvas_width,
        canvas_height,
        bit_depth,
        chroma_format,
    )
    .map_err(crate::error::at_core)?;

    // Per ISO/IEC 23008-12 the four u16 entries are R/G/B/A in the
    // canvas's *RGB* color space; libheif composites in 4:4:4 RGB and only
    // converts at the end. Since we composite in YCbCr, convert the fill
    // RGB → YCbCr first so background pixels round-trip correctly.
    // libheif uses the high 8 bits of each u16 fill value; we do the same.
    let fill_r = (fill_values[0] >> 8) as u8;
    let fill_g = (fill_values[1] >> 8) as u8;
    let fill_b = (fill_values[2] >> 8) as u8;

    // We need the color-conversion matrix and range to map RGB→YCbCr. They
    // come from the first decoded tile, so decode tile 0 up front, then
    // fill, then blit tile 0 plus the remaining tiles.
    let first_tile = decode_item(
        container,
        &first_tile_item,
        budget.deeper(),
        limits,
        stop,
        max_threads,
    )?;
    output.full_range = first_tile.full_range;
    output.matrix_coeffs = first_tile.matrix_coeffs;
    let (fill_y, fill_cb, fill_cr) = crate::hevc::color_convert::rgb_to_ycbcr8(
        fill_r,
        fill_g,
        fill_b,
        output.full_range,
        output.matrix_coeffs,
    );
    // Scale 8-bit fill up to the canvas bit depth (no-op for 8-bit canvases).
    let bd_shift = (bit_depth as u32).saturating_sub(8);
    output.y_plane.fill((fill_y as u16) << bd_shift);
    output.cb_plane.fill((fill_cb as u16) << bd_shift);
    output.cr_plane.fill((fill_cr as u16) << bd_shift);

    // Composite tiles, treating tile 0 specially so we don't decode it twice.
    let mut decoded_first: Option<crate::hevc::DecodedFrame> = Some(first_tile);
    for (idx, &tile_id) in tile_ids.iter().enumerate() {
        check_stop(stop)?;

        let tile_frame = if idx == 0 {
            decoded_first.take().expect("first tile present")
        } else {
            let tile_item = container
                .get_item(tile_id)
                .ok_or_else(|| at!(HeicError::InvalidData("Missing overlay tile")))?;
            decode_item(
                container,
                &tile_item,
                budget.deeper(),
                limits,
                stop,
                max_threads,
            )?
        };

        let (off_x, off_y) = offsets[idx];
        // A negative offset places the tile partially off the top/left of the
        // canvas: the on-canvas portion begins `-off_x`/`-off_y` pixels INTO the
        // tile and is drawn at dst (0,0). Clamping dst to 0 WITHOUT advancing
        // the source origin (the old behaviour) drew the tile's own left/top
        // edge at the canvas origin, shifting the whole tile right/down by the
        // offset magnitude — wrong pixels.
        let dst_x = off_x.max(0) as u32;
        let dst_y = off_y.max(0) as u32;
        let src_skip_x = off_x.min(0).unsigned_abs(); // tile cols hidden off the left
        let src_skip_y = off_y.min(0).unsigned_abs(); // tile rows hidden off the top
        let tile_w = tile_frame.cropped_width().saturating_sub(src_skip_x);
        let tile_h = tile_frame.cropped_height().saturating_sub(src_skip_y);

        // Copy luma
        let copy_w = tile_w.min(canvas_width.saturating_sub(dst_x));
        let copy_h = tile_h.min(canvas_height.saturating_sub(dst_y));

        for row in 0..copy_h {
            let src_row = (tile_frame.crop_top + src_skip_y + row) as usize;
            let dst_row = (dst_y + row) as usize;
            for col in 0..copy_w {
                let src_col = (tile_frame.crop_left + src_skip_x + col) as usize;
                let dst_col = (dst_x + col) as usize;
                let src_idx = src_row * tile_frame.y_stride() + src_col;
                let dst_idx = dst_row * output.y_stride() + dst_col;
                if src_idx < tile_frame.y_plane.len() && dst_idx < output.y_plane.len() {
                    output.y_plane[dst_idx] = tile_frame.y_plane[src_idx];
                }
            }
        }

        // Copy chroma
        if chroma_format > 0 {
            let (sub_x, sub_y) = match chroma_format {
                1 => (2u32, 2u32),
                2 => (2, 1),
                3 => (1, 1),
                _ => (2, 2),
            };
            let c_copy_w = copy_w.div_ceil(sub_x);
            let c_copy_h = copy_h.div_ceil(sub_y);
            let c_dst_x = dst_x / sub_x;
            let c_dst_y = dst_y / sub_y;
            let c_src_x = (tile_frame.crop_left + src_skip_x) / sub_x;
            let c_src_y = (tile_frame.crop_top + src_skip_y) / sub_y;

            let src_c_stride = tile_frame.c_stride();
            let dst_c_stride = output.c_stride();

            for row in 0..c_copy_h {
                let src_row = (c_src_y + row) as usize;
                let dst_row = (c_dst_y + row) as usize;
                for col in 0..c_copy_w {
                    let src_col = (c_src_x + col) as usize;
                    let dst_col = (c_dst_x + col) as usize;
                    let src_idx = src_row * src_c_stride + src_col;
                    let dst_idx = dst_row * dst_c_stride + dst_col;
                    if src_idx < tile_frame.cb_plane.len() && dst_idx < output.cb_plane.len() {
                        output.cb_plane[dst_idx] = tile_frame.cb_plane[src_idx];
                        output.cr_plane[dst_idx] = tile_frame.cr_plane[src_idx];
                    }
                }
            }
        }
    }

    Ok(output)
}

pub(crate) fn optional_unless_stopped<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if matches!(error.error(), HeicError::Cancelled(_)) => Err(error),
        Err(_) => Ok(None),
    }
}

/// AV1 arm of the alpha-plane codec dispatch in [`decode_alpha_plane`].
///
/// `None` when the item carries no av1C config (it isn't an AV1 item) or the
/// decode fails — the same graceful give-up as every other `.ok()?` site in
/// the alpha path.
#[cfg(feature = "av1")]
fn decode_av1_alpha(
    item: &heif::Item,
    image_data: &[u8],
    limits: &Limits,
    stop: &dyn Stop,
) -> Result<Option<crate::hevc::DecodedFrame>> {
    if item.av1_config.is_some() {
        optional_unless_stopped(decode_av1_item(
            item,
            image_data,
            limits,
            &how_far::StopOnly::borrowed(stop),
            Some(1),
            false,
        ))
    } else {
        Ok(None)
    }
}

/// AV1 arm of the alpha-plane codec dispatch in [`decode_alpha_plane`].
///
/// Without the `av1` feature a non-HEVC alpha item simply yields no alpha
/// plane, so this is always `None`.
#[cfg(not(feature = "av1"))]
fn decode_av1_alpha(
    _item: &heif::Item,
    _image_data: &[u8],
    _limits: &Limits,
    _stop: &dyn Stop,
) -> Result<Option<crate::hevc::DecodedFrame>> {
    Ok(None)
}

/// Decode an AV1-coded image item using rav1d-safe.
///
/// Prepends the av1C configOBUs to the image data, feeds the combined OBU
/// stream to the rav1d decoder, and converts the resulting frame to a
/// `DecodedFrame` with Y/Cb/Cr planes.
#[cfg(feature = "av1")]
fn decode_av1_item(
    item: &heif::Item,
    image_data: &[u8],
    limits: &Limits,
    pulse: &dyn how_far::Pulse,
    max_threads: Option<usize>,
    share_progress: bool,
) -> Result<crate::hevc::DecodedFrame> {
    use rav1d_safe::{Decoder, Planes, Settings};
    let stop: &dyn Stop = pulse;

    let config = item
        .av1_config
        .as_ref()
        .ok_or_else(|| at!(HeicError::InvalidData("AV1 item has no av1C config")))?;

    // Build combined OBU data: config_obus + image_data
    let total_len = config
        .config_obus
        .len()
        .checked_add(image_data.len())
        .ok_or_else(|| at!(HeicError::LimitExceeded("AV1 OBU data size overflow")))?;
    if total_len > 256 * 1024 * 1024 {
        return Err(at!(HeicError::LimitExceeded(
            "AV1 OBU data exceeds 256 MiB"
        )));
    }

    // Concatenated AV1 payload (config OBUs + image data). Attacker-influenced
    // size (capped at 256 MiB above), so the per-site default is fallible.
    let mut obu_data: Vec<u8> =
        crate::alloc_util::vec_with_capacity(limits.alloc_pref, true, total_len)?;
    obu_data.extend_from_slice(&config.config_obus);
    obu_data.extend_from_slice(image_data);

    // Pre-decode limits check: use ispe dimensions if available, and feed
    // max_pixels to rav1d's frame_size_limit so it rejects oversized frames
    // during OBU parsing — before allocating the decoded frame.
    if let Some((w, h)) = item.dimensions {
        limits.check_dimensions(w, h)?;
        let estimated = DecoderConfig::estimate_memory(w, h, PixelLayout::Rgba8);
        limits.check_memory(estimated)?;
    }

    check_stop(stop)?;

    // Configure rav1d-safe for still-image decoding:
    // - `max_frame_delay = 1`: synchronous still decode (no 2-frame pipeline buffer)
    // - `threads`: strictly 1 without `parallel`, otherwise honors `max_threads`
    // - `frame_size_limit`: mirrors `limits.max_pixels` (`0` = unlimited on 64-bit)
    // - `max_picture_bytes`: mirrors `limits.max_memory_bytes` before plane allocation
    let mut settings = Settings::default();
    settings.max_frame_delay = 1;
    #[cfg(feature = "parallel")]
    {
        settings.threads = max_threads
            .map_or_else(|| parallel::tile_worker_limit(None), |n| n.max(1))
            .clamp(1, 256) as u32;
    }
    #[cfg(not(feature = "parallel"))]
    {
        let _ = max_threads;
        settings.threads = 1;
    }
    settings.frame_size_limit = limits
        .max_pixels
        .map_or(0, |max_pixels| max_pixels.min(u32::MAX as u64) as u32);
    settings.max_picture_bytes = limits
        .max_memory_bytes
        .and_then(|max_mem| usize::try_from(max_mem).ok());
    let map_av1_err = |e: whereat::At<rav1d_safe::Error>, fallback: &'static str| match e.error() {
        rav1d_safe::Error::OutOfMemory => at!(HeicError::OutOfMemory),
        rav1d_safe::Error::Cancelled(reason) => at!(HeicError::Cancelled(*reason)),
        rav1d_safe::Error::Other(msg) if msg.contains("picture storage limit") => {
            at!(HeicError::LimitExceeded(
                "AV1 picture memory limit exceeded"
            ))
        }
        rav1d_safe::Error::Other(msg) if msg.contains("ERANGE") => {
            at!(HeicError::LimitExceeded("AV1 frame size limit exceeded"))
        }
        _ => at!(HeicError::InvalidData(fallback)),
    };
    let mut decoder = Decoder::with_settings(settings)
        .map_err(|e| map_av1_err(e, "AV1 decoder initialization failed"))?;

    // Forward shareable `how-far` pulses directly into rav1d-safe for sbrow-level
    // progress and mid-frame cooperative cancellation. When the caller passed a
    // non-shareable pulse/stop (e.g. `StopOnly::borrowed`), fall back to the
    // outer 1-unit phase accounting.
    let pulse_shared = share_progress && decoder.share_pulse(pulse).is_ok();
    if share_progress && !pulse_shared {
        crate::progress::total(pulse, 1);
    }

    // Feed the OBU data
    let frame_opt = decoder
        .decode(&obu_data)
        .map_err(|e| map_av1_err(e, "AV1 decode failed"))?;

    // Get the frame — it may come from decode() or flush()
    let frame = if let Some(f) = frame_opt {
        f
    } else {
        // Try flushing to get buffered frames
        let flushed = decoder
            .flush()
            .map_err(|e| map_av1_err(e, "AV1 flush failed"))?;
        flushed
            .into_iter()
            .next()
            .ok_or_else(|| at!(HeicError::InvalidData("AV1 decoder produced no frames")))?
    };

    if share_progress && !pulse_shared {
        pulse.advance(1);
    }

    let width = frame.width();
    let height = frame.height();
    let bit_depth = frame.bit_depth();

    check_stop(stop)?;

    // Map rav1d PixelLayout to our chroma_format
    let chroma_format = match frame.pixel_layout() {
        rav1d_safe::PixelLayout::I400 => 0u8,
        rav1d_safe::PixelLayout::I420 => 1,
        rav1d_safe::PixelLayout::I422 => 2,
        rav1d_safe::PixelLayout::I444 => 3,
    };

    let mut output =
        crate::hevc::DecodedFrame::with_params(width, height, bit_depth, chroma_format)
            .map_err(crate::error::at_core)?;

    // Copy planes from rav1d frame to our DecodedFrame
    match frame.planes() {
        Planes::Depth8(planes) => {
            // Copy Y plane
            let y_view = planes.y();
            for y in 0..height as usize {
                let src_row = y_view.row(y);
                let dst_start = y * output.y_stride();
                for (i, &val) in src_row.iter().take(width as usize).enumerate() {
                    output.y_plane[dst_start + i] = val as u16;
                }
            }

            // Copy Cb/Cr planes if not monochrome
            if chroma_format > 0
                && let (Some(cb_view), Some(cr_view)) = (planes.u(), planes.v())
            {
                let c_height = cb_view.height();
                let c_width = cb_view.width();
                for y in 0..c_height {
                    let cb_row = cb_view.row(y);
                    let cr_row = cr_view.row(y);
                    let dst_start = y * output.c_stride();
                    for (i, (&cb, &cr)) in cb_row
                        .iter()
                        .take(c_width)
                        .zip(cr_row.iter().take(c_width))
                        .enumerate()
                    {
                        output.cb_plane[dst_start + i] = cb as u16;
                        output.cr_plane[dst_start + i] = cr as u16;
                    }
                }
            }
        }
        Planes::Depth16(planes) => {
            // Copy Y plane (16-bit)
            let y_view = planes.y();
            for y in 0..height as usize {
                let src_row = y_view.row(y);
                let dst_start = y * output.y_stride();
                for (i, &val) in src_row.iter().take(width as usize).enumerate() {
                    output.y_plane[dst_start + i] = val;
                }
            }

            // Copy Cb/Cr planes if not monochrome
            if chroma_format > 0
                && let (Some(cb_view), Some(cr_view)) = (planes.u(), planes.v())
            {
                let c_height = cb_view.height();
                let c_width = cb_view.width();
                for y in 0..c_height {
                    let cb_row = cb_view.row(y);
                    let cr_row = cr_view.row(y);
                    let dst_start = y * output.c_stride();
                    for (i, (&cb, &cr)) in cb_row
                        .iter()
                        .take(c_width)
                        .zip(cr_row.iter().take(c_width))
                        .enumerate()
                    {
                        output.cb_plane[dst_start + i] = cb;
                        output.cr_plane[dst_start + i] = cr;
                    }
                }
            }
        }
    }

    // Set color info from the AV1 frame (raw CICP codes without enum clamping)
    let color_info = frame.raw_color_info();
    output.full_range = color_info.full_range;
    output.matrix_coeffs = color_info.matrix_coefficients;
    output.color_primaries = color_info.primaries;
    output.transfer_characteristics = color_info.transfer_characteristics;

    Ok(output)
}

/// Decode an uncompressed HEIF (unci) image item.
///
/// Handles both compressed (deflate/zlib via zenflate) and raw uncompressed
/// Decode an ISO/IEC 23001-17 uncompressed (`unci`) image item.
///
/// Resolves `uncC` component indices through `cmpd` (or `uncC` v1 shorthand
/// profiles), supports byte-aligned 8-bit and 9–16-bit unsigned integer
/// components (big- and little-endian), RGB/RGBA/ABGR/Mono/YCbCr (4:4:4,
/// 4:2:2, 4:2:0) with inline alpha and padding, interleave modes 0–4
/// (component, pixel, mixed, row, tile-component), tiling with row/tile
/// alignment, and generic `defl`/`zlib` compression via `zenflate`.
#[cfg(feature = "unci")]
fn decode_unci_item(
    item: &heif::Item,
    cmpd: Option<&[u16]>,
    image_data: &[u8],
    limits: &Limits,
    stop: &dyn Stop,
) -> Result<crate::hevc::DecodedFrame> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum UnciPlane {
        Y,     // Y, Monochrome, or Green (when matrix_coeffs == 0 GBR)
        Cb,    // Cb or Blue (when matrix_coeffs == 0 GBR)
        Cr,    // Cr or Red (when matrix_coeffs == 0 GBR)
        Alpha, // Inline alpha plane
        Skip,  // Padding or unused component
    }

    #[derive(Clone, Copy)]
    struct ResolvedComp {
        plane: UnciPlane,
        subsampled: bool,
        bit_depth: u8,
        bytes_per_sample: usize,
    }

    #[inline]
    fn align_up(val: usize, align: u32) -> Result<usize> {
        if align <= 1 {
            return Ok(val);
        }
        let a = usize::try_from(align)
            .map_err(|_| at!(HeicError::LimitExceeded("unci alignment overflow")))?;
        val.checked_add(a - 1)
            .map(|v| (v / a) * a)
            .ok_or_else(|| at!(HeicError::LimitExceeded("unci aligned size overflow")))
    }

    #[inline]
    fn read_sample(data: &[u8], off: usize, bps: usize, bit_depth: u8, little_endian: bool) -> u16 {
        if bps == 1 {
            data[off] as u16
        } else {
            let raw = if little_endian {
                u16::from_le_bytes([data[off], data[off + 1]])
            } else {
                u16::from_be_bytes([data[off], data[off + 1]])
            };
            if bit_depth < 16 {
                raw & ((1u16 << bit_depth) - 1)
            } else {
                raw
            }
        }
    }

    let unc_config = item
        .uncompressed_config
        .as_ref()
        .ok_or_else(|| at!(HeicError::InvalidData("unci item has no uncC config")))?;

    let (width, height) = item
        .dimensions
        .ok_or_else(|| at!(HeicError::InvalidData("unci item has no dimensions")))?;

    if width == 0 || height == 0 {
        return Err(at!(HeicError::InvalidData("unci item has zero dimensions")));
    }

    // Check limits on unci dimensions before allocating
    limits.check_dimensions(width, height)?;
    let estimated = DecoderConfig::estimate_memory(width, height, PixelLayout::Rgba8);
    limits.check_memory(estimated)?;

    if unc_config.components.is_empty() {
        return if unc_config.profile != 0 {
            Err(at!(HeicError::Unsupported("unci v1 profile not supported")))
        } else {
            Err(at!(HeicError::InvalidData("unci item has no components")))
        };
    }

    if unc_config.block_size != 0 {
        return Err(at!(HeicError::Unsupported(
            "unci block packing not supported"
        )));
    }

    // Validate byte-aligned 8-bit or 9..=16-bit unsigned integer components.
    for c in &unc_config.components {
        if c.component_format != 0 || c.component_align_size != 0 {
            return Err(at!(HeicError::Unsupported(
                "unci: only byte-aligned unsigned integer components supported"
            )));
        }
        let bd = c.component_bit_depth_minus_one + 1;
        if bd != 8 && !(9..=16).contains(&bd) {
            return Err(at!(HeicError::Unsupported(
                "unci: only 8-bit and 9-16-bit unsigned integer components supported"
            )));
        }
    }

    // Resolve each component's ISO 23001-17 component_type through cmpd.
    let mut has_rgb = false;
    let mut has_yuv = false;
    let mut has_mono = false;
    let mut has_alpha = false;
    let mut color_bit_depth: Option<u8> = None;
    let mut alpha_bit_depth: Option<u8> = None;

    let mut comp_types = Vec::new();
    comp_types
        .try_reserve(unc_config.components.len())
        .map_err(|_| at!(HeicError::OutOfMemory))?;
    for c in &unc_config.components {
        let ct = if let Some(defs) = cmpd {
            *defs
                .get(c.component_index as usize)
                .ok_or_else(|| at!(HeicError::InvalidData("unci component_index out of bounds")))?
        } else {
            c.component_index
        };
        let bd = c.component_bit_depth_minus_one + 1;
        match ct {
            0 => {
                has_mono = true;
                if let Some(prev) = color_bit_depth
                    && prev != bd
                {
                    return Err(at!(HeicError::Unsupported(
                        "unci mixed component bit depths not supported"
                    )));
                }
                color_bit_depth = Some(bd);
            }
            1..=3 => {
                has_yuv = true;
                if let Some(prev) = color_bit_depth
                    && prev != bd
                {
                    return Err(at!(HeicError::Unsupported(
                        "unci mixed component bit depths not supported"
                    )));
                }
                color_bit_depth = Some(bd);
            }
            4..=6 => {
                has_rgb = true;
                if let Some(prev) = color_bit_depth
                    && prev != bd
                {
                    return Err(at!(HeicError::Unsupported(
                        "unci mixed component bit depths not supported"
                    )));
                }
                color_bit_depth = Some(bd);
            }
            7 => {
                has_alpha = true;
                alpha_bit_depth = Some(bd);
            }
            12 => {} // Pad
            _ => {}
        }
        comp_types.push(ct);
    }

    let bit_depth = color_bit_depth.ok_or_else(|| {
        at!(HeicError::Unsupported(
            "unci: no supported color or monochrome component"
        ))
    })?;

    let (sub_x, sub_y, chroma_format, matrix_coeffs) = if has_rgb {
        if unc_config.sampling_type != 0 {
            return Err(at!(HeicError::Unsupported(
                "unci subsampled RGB not supported"
            )));
        }
        (1usize, 1usize, 3u8, 0u8)
    } else if has_yuv {
        match unc_config.sampling_type {
            0 => (1usize, 1usize, 3u8, 2u8),
            1 => (2usize, 1usize, 2u8, 2u8),
            2 => (2usize, 2usize, 1u8, 2u8),
            _ => {
                return Err(at!(HeicError::Unsupported(
                    "unci sampling type not supported"
                )));
            }
        }
    } else if has_mono {
        if unc_config.sampling_type != 0 {
            return Err(at!(HeicError::Unsupported(
                "unci subsampled monochrome not supported"
            )));
        }
        (1usize, 1usize, 0u8, 2u8)
    } else {
        return Err(at!(HeicError::Unsupported(
            "unci: no supported color or monochrome component"
        )));
    };

    // Map each component to its DecodedFrame plane.
    // Note: for RGB (matrix_coeffs == 0, H.273 Identity / GBR):
    //   y_plane = Green (5), cb_plane = Blue (6), cr_plane = Red (4).
    let mut comps = Vec::new();
    comps
        .try_reserve(unc_config.components.len())
        .map_err(|_| at!(HeicError::OutOfMemory))?;
    for (c, &ct) in unc_config.components.iter().zip(comp_types.iter()) {
        let bd = c.component_bit_depth_minus_one + 1;
        let bps = if bd == 8 { 1usize } else { 2usize };
        let (plane, subsampled) = match ct {
            0 | 1 => (UnciPlane::Y, false),
            2 => (UnciPlane::Cb, has_yuv && unc_config.sampling_type != 0),
            3 => (UnciPlane::Cr, has_yuv && unc_config.sampling_type != 0),
            4 => (UnciPlane::Cr, false), // Red -> Cr in H.273 GBR
            5 => (UnciPlane::Y, false),  // Green -> Y in H.273 GBR
            6 => (UnciPlane::Cb, false), // Blue -> Cb in H.273 GBR
            7 => (UnciPlane::Alpha, false),
            _ => (UnciPlane::Skip, false),
        };
        comps.push(ResolvedComp {
            plane,
            subsampled,
            bit_depth: bd,
            bytes_per_sample: bps,
        });
    }

    let interleave = unc_config.interleave_type;
    if !matches!(interleave, 0..=4) {
        return Err(at!(HeicError::Unsupported(
            "unci interleave type not supported"
        )));
    }
    if matches!(interleave, 1 | 3) && unc_config.sampling_type != 0 {
        return Err(at!(HeicError::Unsupported(
            "unci subsampled pixel/row interleave not supported"
        )));
    }
    if interleave == 2 && unc_config.sampling_type == 0 {
        return Err(at!(HeicError::Unsupported(
            "unci mixed interleave requires chroma subsampling"
        )));
    }

    // Tile grid geometry.
    let tile_cols = unc_config
        .num_tile_cols_minus_one
        .checked_add(1)
        .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile_cols overflow")))?;
    let tile_rows = unc_config
        .num_tile_rows_minus_one
        .checked_add(1)
        .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile_rows overflow")))?;
    let num_tiles = u64::from(tile_cols)
        .checked_mul(u64::from(tile_rows))
        .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile count overflow")))?;
    if tile_cols > width || tile_rows > height || num_tiles > 65_536 {
        return Err(at!(HeicError::LimitExceeded(
            "unci tile grid exceeds image dimensions or limit"
        )));
    }
    let tile_w = width.div_ceil(tile_cols) as usize;
    let tile_h = height.div_ceil(tile_rows) as usize;
    if sub_x > 1 && !tile_w.is_multiple_of(sub_x) {
        return Err(at!(HeicError::Unsupported(
            "unci odd subsampled tile width not supported"
        )));
    }
    if sub_y > 1 && !tile_h.is_multiple_of(sub_y) {
        return Err(at!(HeicError::Unsupported(
            "unci odd subsampled tile height not supported"
        )));
    }

    let row_align = unc_config.row_align_size;
    let tile_align = unc_config.tile_align_size;
    let num_tiles_usize = num_tiles as usize;

    // Exact expected decompressed byte count for the active interleave + alignment + tile grid.
    let expected_size: usize = match interleave {
        0 => {
            let mut per_tile = 0usize;
            for c in &comps {
                let cw = if c.subsampled { tile_w / sub_x } else { tile_w };
                let ch = if c.subsampled { tile_h / sub_y } else { tile_h };
                let rb = align_up(
                    cw.checked_mul(c.bytes_per_sample)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci row size overflow")))?,
                    row_align,
                )?;
                let pb = rb
                    .checked_mul(ch)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci plane size overflow")))?;
                per_tile = per_tile
                    .checked_add(pb)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile size overflow")))?;
            }
            let aligned_tile = align_up(per_tile, tile_align)?;
            aligned_tile
                .checked_mul(num_tiles_usize)
                .ok_or_else(|| at!(HeicError::LimitExceeded("unci decompressed size overflow")))?
        }
        1 => {
            let raw_px: usize = comps.iter().try_fold(0usize, |acc, c| {
                acc.checked_add(c.bytes_per_sample)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci pixel size overflow")))
            })?;
            let px_stride = raw_px.max(unc_config.pixel_size as usize);
            let rb = align_up(
                tile_w
                    .checked_mul(px_stride)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci row size overflow")))?,
                row_align,
            )?;
            let per_tile = align_up(
                rb.checked_mul(tile_h)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile size overflow")))?,
                tile_align,
            )?;
            per_tile
                .checked_mul(num_tiles_usize)
                .ok_or_else(|| at!(HeicError::LimitExceeded("unci decompressed size overflow")))?
        }
        2 => {
            let mut per_tile = 0usize;
            let mut chroma_px_bytes = 0usize;
            for c in &comps {
                if c.subsampled {
                    chroma_px_bytes =
                        chroma_px_bytes
                            .checked_add(c.bytes_per_sample)
                            .ok_or_else(|| {
                                at!(HeicError::LimitExceeded("unci chroma size overflow"))
                            })?;
                } else {
                    let rb = align_up(
                        tile_w.checked_mul(c.bytes_per_sample).ok_or_else(|| {
                            at!(HeicError::LimitExceeded("unci row size overflow"))
                        })?,
                        row_align,
                    )?;
                    let pb = rb
                        .checked_mul(tile_h)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci plane size overflow")))?;
                    per_tile = per_tile
                        .checked_add(pb)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile size overflow")))?;
                }
            }
            if chroma_px_bytes > 0 {
                let cw = tile_w / sub_x;
                let ch = tile_h / sub_y;
                let crb = align_up(
                    cw.checked_mul(chroma_px_bytes)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci row size overflow")))?,
                    row_align,
                )?;
                let cpb = crb
                    .checked_mul(ch)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci plane size overflow")))?;
                per_tile = per_tile
                    .checked_add(cpb)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile size overflow")))?;
            }
            let aligned_tile = align_up(per_tile, tile_align)?;
            aligned_tile
                .checked_mul(num_tiles_usize)
                .ok_or_else(|| at!(HeicError::LimitExceeded("unci decompressed size overflow")))?
        }
        3 => {
            let mut per_row = 0usize;
            for c in &comps {
                let rb = align_up(
                    tile_w
                        .checked_mul(c.bytes_per_sample)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci row size overflow")))?,
                    row_align,
                )?;
                per_row = per_row
                    .checked_add(rb)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci row size overflow")))?;
            }
            let per_tile = align_up(
                per_row
                    .checked_mul(tile_h)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile size overflow")))?,
                tile_align,
            )?;
            per_tile
                .checked_mul(num_tiles_usize)
                .ok_or_else(|| at!(HeicError::LimitExceeded("unci decompressed size overflow")))?
        }
        4 => {
            let mut total = 0usize;
            for c in &comps {
                let cw = if c.subsampled { tile_w / sub_x } else { tile_w };
                let ch = if c.subsampled { tile_h / sub_y } else { tile_h };
                let rb = align_up(
                    cw.checked_mul(c.bytes_per_sample)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci row size overflow")))?,
                    row_align,
                )?;
                let tile_bytes = align_up(
                    rb.checked_mul(ch)
                        .ok_or_else(|| at!(HeicError::LimitExceeded("unci tile size overflow")))?,
                    tile_align,
                )?;
                let comp_total = tile_bytes
                    .checked_mul(num_tiles_usize)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci comp size overflow")))?;
                total = total
                    .checked_add(comp_total)
                    .ok_or_else(|| at!(HeicError::LimitExceeded("unci total size overflow")))?;
            }
            total
        }
        _ => unreachable!(),
    };

    // Security: limit decompressed size to min(512 MiB, limits.max_memory_bytes)
    let decompress_cap = limits
        .max_memory_bytes
        .map_or(512 * 1024 * 1024, |m| m.min(512 * 1024 * 1024));
    if (expected_size as u64) > decompress_cap {
        return Err(at!(HeicError::LimitExceeded(
            "unci decompressed size exceeds limit"
        )));
    }

    check_stop(stop)?;

    // Decompress if compression config is present
    let pixel_data: alloc::borrow::Cow<'_, [u8]> =
        if let Some(ref cmp_config) = item.compression_config {
            let mut decompressed: Vec<u8> =
                crate::alloc_util::alloc_zeroed(limits.alloc_pref, true, expected_size)?;

            let mut decompressor = zenflate::Decompressor::new();
            let result = match &cmp_config.compression_type.0 {
                b"defl" => decompressor
                    .deflate_decompress(image_data, &mut decompressed, stop)
                    .map_err(|_| at!(HeicError::InvalidData("unci deflate decompression failed"))),
                b"zlib" => decompressor
                    .zlib_decompress(image_data, &mut decompressed, stop)
                    .map_err(|_| at!(HeicError::InvalidData("unci zlib decompression failed"))),
                _ => {
                    return Err(at!(HeicError::UnsupportedCodec(
                        "unci compression type not supported (only deflate and zlib)"
                    )));
                }
            }?;

            decompressed.truncate(result.output_written);
            alloc::borrow::Cow::Owned(decompressed)
        } else {
            alloc::borrow::Cow::Borrowed(image_data)
        };

    if pixel_data.len() < expected_size {
        return Err(at!(HeicError::InvalidData(
            "unci decompressed data smaller than expected"
        )));
    }

    let mut output =
        crate::hevc::DecodedFrame::with_params(width, height, bit_depth, chroma_format)
            .map_err(crate::error::at_core)?;
    output.matrix_coeffs = matrix_coeffs;
    output.full_range = true;

    let mut alpha_plane: Option<Vec<u16>> = if has_alpha {
        let total_px = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| at!(HeicError::LimitExceeded("unci alpha size overflow")))?;
        let mut buf: Vec<u16> =
            crate::alloc_util::vec_with_capacity(limits.alloc_pref, true, total_px)?;
        buf.resize(total_px, 0);
        Some(buf)
    } else {
        None
    };

    let w_usize = width as usize;
    let h_usize = height as usize;
    let y_stride = output.y_stride();
    let c_stride = output.c_stride();
    let c_w_total = w_usize.div_ceil(sub_x);
    let c_h_total = h_usize.div_ceil(sub_y);
    let le = unc_config.components_little_endian;

    let write_sample = |output: &mut crate::hevc::DecodedFrame,
                        alpha_plane: &mut Option<Vec<u16>>,
                        plane: UnciPlane,
                        dx: usize,
                        dy: usize,
                        val: u16| {
        match plane {
            UnciPlane::Y => {
                if dx < w_usize && dy < h_usize {
                    let idx = dy * y_stride + dx;
                    if idx < output.y_plane.len() {
                        output.y_plane[idx] = val;
                    }
                }
            }
            UnciPlane::Cb => {
                if dx < c_w_total && dy < c_h_total {
                    let idx = dy * c_stride + dx;
                    if idx < output.cb_plane.len() {
                        output.cb_plane[idx] = val;
                    }
                }
            }
            UnciPlane::Cr => {
                if dx < c_w_total && dy < c_h_total {
                    let idx = dy * c_stride + dx;
                    if idx < output.cr_plane.len() {
                        output.cr_plane[idx] = val;
                    }
                }
            }
            UnciPlane::Alpha => {
                if dx < w_usize
                    && dy < h_usize
                    && let Some(ref mut ap) = *alpha_plane
                {
                    let idx = dy * w_usize + dx;
                    if idx < ap.len() {
                        ap[idx] = val;
                    }
                }
            }
            UnciPlane::Skip => {}
        }
    };

    let mut pos = 0usize;
    match interleave {
        0 => {
            // Component interleave: tile-outer -> component-inner -> row -> col
            for ty in 0..tile_rows as usize {
                for tx in 0..tile_cols as usize {
                    check_stop(stop)?;
                    let tile_start = pos;
                    for c in &comps {
                        let cw = if c.subsampled { tile_w / sub_x } else { tile_w };
                        let ch = if c.subsampled { tile_h / sub_y } else { tile_h };
                        let base_x = tx * cw;
                        let base_y = ty * ch;
                        let rb = align_up(cw * c.bytes_per_sample, row_align)?;
                        for y in 0..ch {
                            let row_start = pos;
                            if c.plane != UnciPlane::Skip {
                                for x in 0..cw {
                                    let val = read_sample(
                                        &pixel_data,
                                        row_start + x * c.bytes_per_sample,
                                        c.bytes_per_sample,
                                        c.bit_depth,
                                        le,
                                    );
                                    write_sample(
                                        &mut output,
                                        &mut alpha_plane,
                                        c.plane,
                                        base_x + x,
                                        base_y + y,
                                        val,
                                    );
                                }
                            }
                            pos += rb;
                        }
                    }
                    pos = tile_start + align_up(pos - tile_start, tile_align)?;
                }
            }
        }
        1 => {
            // Pixel interleave: tile-outer -> row -> pixel -> component
            let raw_px: usize = comps.iter().map(|c| c.bytes_per_sample).sum();
            let px_stride = raw_px.max(unc_config.pixel_size as usize);
            let rb = align_up(tile_w * px_stride, row_align)?;
            for ty in 0..tile_rows as usize {
                for tx in 0..tile_cols as usize {
                    check_stop(stop)?;
                    let tile_start = pos;
                    let base_x = tx * tile_w;
                    let base_y = ty * tile_h;
                    for y in 0..tile_h {
                        let row_start = pos;
                        for x in 0..tile_w {
                            let mut off = row_start + x * px_stride;
                            for c in &comps {
                                if c.plane != UnciPlane::Skip {
                                    let val = read_sample(
                                        &pixel_data,
                                        off,
                                        c.bytes_per_sample,
                                        c.bit_depth,
                                        le,
                                    );
                                    write_sample(
                                        &mut output,
                                        &mut alpha_plane,
                                        c.plane,
                                        base_x + x,
                                        base_y + y,
                                        val,
                                    );
                                }
                                off += c.bytes_per_sample;
                            }
                        }
                        pos += rb;
                    }
                    pos = tile_start + align_up(pos - tile_start, tile_align)?;
                }
            }
        }
        2 => {
            // Mixed interleave (ISO 23001-17): components appear in uncC order,
            // with subsampled chroma components grouped into one pixel-interleaved
            // plane at the position of the first subsampled component.
            let chroma_px_bytes: usize = comps
                .iter()
                .filter(|c| c.subsampled)
                .map(|c| c.bytes_per_sample)
                .sum();
            for ty in 0..tile_rows as usize {
                for tx in 0..tile_cols as usize {
                    check_stop(stop)?;
                    let tile_start = pos;
                    let mut chroma_done = false;
                    for c in &comps {
                        if !c.subsampled {
                            let base_x = tx * tile_w;
                            let base_y = ty * tile_h;
                            let rb = align_up(tile_w * c.bytes_per_sample, row_align)?;
                            for y in 0..tile_h {
                                let row_start = pos;
                                if c.plane != UnciPlane::Skip {
                                    for x in 0..tile_w {
                                        let val = read_sample(
                                            &pixel_data,
                                            row_start + x * c.bytes_per_sample,
                                            c.bytes_per_sample,
                                            c.bit_depth,
                                            le,
                                        );
                                        write_sample(
                                            &mut output,
                                            &mut alpha_plane,
                                            c.plane,
                                            base_x + x,
                                            base_y + y,
                                            val,
                                        );
                                    }
                                }
                                pos += rb;
                            }
                        } else if !chroma_done && chroma_px_bytes > 0 {
                            chroma_done = true;
                            let cw = tile_w / sub_x;
                            let ch = tile_h / sub_y;
                            let base_x = tx * cw;
                            let base_y = ty * ch;
                            let crb = align_up(cw * chroma_px_bytes, row_align)?;
                            for y in 0..ch {
                                let row_start = pos;
                                for x in 0..cw {
                                    let mut off = row_start + x * chroma_px_bytes;
                                    for sc in comps.iter().filter(|sc| sc.subsampled) {
                                        if sc.plane != UnciPlane::Skip {
                                            let val = read_sample(
                                                &pixel_data,
                                                off,
                                                sc.bytes_per_sample,
                                                sc.bit_depth,
                                                le,
                                            );
                                            write_sample(
                                                &mut output,
                                                &mut alpha_plane,
                                                sc.plane,
                                                base_x + x,
                                                base_y + y,
                                                val,
                                            );
                                        }
                                        off += sc.bytes_per_sample;
                                    }
                                }
                                pos += crb;
                            }
                        }
                    }
                    pos = tile_start + align_up(pos - tile_start, tile_align)?;
                }
            }
        }
        3 => {
            // Row interleave: tile-outer -> row -> component -> col
            for ty in 0..tile_rows as usize {
                for tx in 0..tile_cols as usize {
                    check_stop(stop)?;
                    let tile_start = pos;
                    let base_x = tx * tile_w;
                    let base_y = ty * tile_h;
                    for y in 0..tile_h {
                        for c in &comps {
                            let row_start = pos;
                            let rb = align_up(tile_w * c.bytes_per_sample, row_align)?;
                            if c.plane != UnciPlane::Skip {
                                for x in 0..tile_w {
                                    let val = read_sample(
                                        &pixel_data,
                                        row_start + x * c.bytes_per_sample,
                                        c.bytes_per_sample,
                                        c.bit_depth,
                                        le,
                                    );
                                    write_sample(
                                        &mut output,
                                        &mut alpha_plane,
                                        c.plane,
                                        base_x + x,
                                        base_y + y,
                                        val,
                                    );
                                }
                            }
                            pos += rb;
                        }
                    }
                    pos = tile_start + align_up(pos - tile_start, tile_align)?;
                }
            }
        }
        4 => {
            // Tile-component interleave: component-outer -> tile-inner -> row -> col
            for c in &comps {
                let cw = if c.subsampled { tile_w / sub_x } else { tile_w };
                let ch = if c.subsampled { tile_h / sub_y } else { tile_h };
                let rb = align_up(cw * c.bytes_per_sample, row_align)?;
                for ty in 0..tile_rows as usize {
                    for tx in 0..tile_cols as usize {
                        check_stop(stop)?;
                        let tile_start = pos;
                        let base_x = tx * cw;
                        let base_y = ty * ch;
                        for y in 0..ch {
                            let row_start = pos;
                            if c.plane != UnciPlane::Skip {
                                for x in 0..cw {
                                    let val = read_sample(
                                        &pixel_data,
                                        row_start + x * c.bytes_per_sample,
                                        c.bytes_per_sample,
                                        c.bit_depth,
                                        le,
                                    );
                                    write_sample(
                                        &mut output,
                                        &mut alpha_plane,
                                        c.plane,
                                        base_x + x,
                                        base_y + y,
                                        val,
                                    );
                                }
                            }
                            pos += rb;
                        }
                        pos = tile_start + align_up(pos - tile_start, tile_align)?;
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    if let Some(ap) = alpha_plane {
        output.alpha_plane = Some(ap);
        output.alpha_bit_depth = alpha_bit_depth.or(Some(bit_depth));
    }

    Ok(output)
}

#[derive(Default)]
struct GridDecodeOptions {
    rotation: Option<u16>,
    #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
    packed_orientation: Option<zenpixels::Orientation>,
}

/// Decode a grid-based HEIC image.
fn decode_grid(
    container: &heif::HeifContainer<'_>,
    grid_item: &heif::Item,
    budget: DecodeBudget<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    max_threads: Option<usize>,
    options: GridDecodeOptions,
) -> Result<(DecodedPrimary, bool)> {
    // Parse grid descriptor
    let grid_data = container.get_item_data(grid_item.id)?;

    if grid_data.len() < 8 {
        return Err(at!(HeicError::InvalidData("Grid descriptor too short")));
    }

    let flags = grid_data[1];
    let rows = grid_data[2] as u32 + 1;
    let cols = grid_data[3] as u32 + 1;
    let (output_width, output_height) = if (flags & 1) != 0 {
        if grid_data.len() < 12 {
            return Err(at!(HeicError::InvalidData(
                "Grid descriptor too short for 32-bit dims"
            )));
        }
        (
            u32::from_be_bytes([grid_data[4], grid_data[5], grid_data[6], grid_data[7]]),
            u32::from_be_bytes([grid_data[8], grid_data[9], grid_data[10], grid_data[11]]),
        )
    } else {
        (
            u16::from_be_bytes([grid_data[4], grid_data[5]]) as u32,
            u16::from_be_bytes([grid_data[6], grid_data[7]]) as u32,
        )
    };

    // Check grid output dimensions against limits
    limits.check_dimensions(output_width, output_height)?;
    output_width
        .checked_mul(output_height)
        .ok_or_else(|| crate::error::at_core(heic_core::error::HevcError::DimensionOverflow))?;

    // Get tile item IDs from iref
    let tile_ids = container.get_item_references(grid_item.id, FourCC::DIMG);
    let expected_tiles = (rows * cols) as usize;
    if tile_ids.len() != expected_tiles {
        return Err(at!(HeicError::InvalidData("Grid tile count mismatch")));
    }

    // Get config from the first tile item — supports HEVC, AV1, and unci tiles
    let first_tile = container
        .get_item(tile_ids[0])
        .ok_or_else(|| at!(HeicError::InvalidData("Missing tile item")))?;

    // Determine bit depth and chroma format from the tile's codec config
    let (bit_depth, chroma_format) = if let Some(ref config) = first_tile.hevc_config {
        (config.bit_depth_luma_minus8 + 8, config.chroma_format)
    } else if let Some(ref config) = first_tile.av1_config {
        (config.bit_depth(), config.chroma_format())
    } else if first_tile.uncompressed_config.is_some() {
        // unci tiles: assume 8-bit RGB (chroma_format 3 = 4:4:4)
        let bd = first_tile
            .uncompressed_config
            .as_ref()
            .and_then(|c| c.components.first())
            .map(|c| c.component_bit_depth_minus_one + 1)
            .unwrap_or(8);
        (bd, 3)
    } else {
        return Err(at!(HeicError::InvalidData(
            "Missing tile decoder config (no hvcC, av1C, or uncC)"
        )));
    };

    // Get tile dimensions from ispe
    let (tile_width, tile_height) = first_tile
        .dimensions
        .ok_or_else(|| at!(HeicError::InvalidData("Missing tile dimensions")))?;
    let backends = if let Some(config) = first_tile.hevc_config.as_ref() {
        budget
            .backends
            .for_grid(config, (tile_width, tile_height), stop)?
    } else {
        budget.backends
    };
    // Keep the assembled frame and a bounded number of decoded tiles live.
    check_stop(stop)?;
    let tile_data_list: Vec<Cow<'_, [u8]>> = tile_ids
        .iter()
        .map(|&tid| container.get_item_data(tid))
        .collect::<core::result::Result<_, _>>()?;

    #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
    if let Some(orientation) = options.packed_orientation
        && packed_grid::supports_backend(backends.first())
        && let Some(config) = first_tile.hevc_config.as_ref()
        && chroma_format == 1
        && u64::from(output_width) * u64::from(output_height) >= 1024 * 1024
        && let Some(grid) = packed_grid::Grid::new(
            (output_width, output_height),
            (tile_width, tile_height),
            (cols, rows),
            orientation,
        )
        && let Some(packed) = grid.try_decode(
            config,
            &tile_data_list,
            container.rendition_nclx(grid_item),
            backends,
            limits,
            max_threads,
            stop,
        )?
    {
        return Ok((DecodedPrimary::Packed(packed), true));
    }

    #[cfg(all(feature = "parallel", feature = "fast-transpose"))]
    if let Some(angle) = options.rotation
        && let Some(config) = first_tile.hevc_config.as_ref()
        && chroma_format == 1
        && let Some(grid) = rotated_grid::Grid::new(
            (output_width, output_height),
            (tile_width, tile_height),
            (cols, rows),
            angle == 90,
        )
        && let Some(frame) =
            grid.try_decode(config, &tile_data_list, backends, limits, max_threads, stop)?
    {
        return Ok((DecodedPrimary::Frame(frame), true));
    }
    #[cfg(not(all(feature = "parallel", feature = "fast-transpose")))]
    let _ = options.rotation;

    let mut output = crate::hevc::DecodedFrame::with_params(
        output_width,
        output_height,
        bit_depth,
        chroma_format,
    )
    .map_err(crate::error::at_core)?;

    let resident_bytes = (output.y_plane.len() as u64)
        .saturating_add(output.cb_plane.len() as u64)
        .saturating_add(output.cr_plane.len() as u64)
        .saturating_mul(2);
    let blit = |output: &mut crate::hevc::DecodedFrame,
                tile_idx,
                tile_frame: &crate::hevc::DecodedFrame| {
        if tile_idx == 0 {
            output.full_range = tile_frame.full_range;
            output.matrix_coeffs = tile_frame.matrix_coeffs;
        }
        let (row, col) = (tile_idx as u32 / cols, tile_idx as u32 % cols);
        blit_tile_to_grid(output, tile_frame, (col * tile_width, row * tile_height));
    };

    if let Some(tile_config) = first_tile.hevc_config.as_ref() {
        let mut decoder = crate::backend::TileDecoder::new(backends, tile_data_list.len() > 1);
        let scratch_budget = limits
            .max_memory_bytes
            .unwrap_or(u64::MAX)
            .saturating_sub(resident_bytes);
        #[cfg(all(
            feature = "parallel",
            feature = "backend-rust",
            not(feature = "forbid-software-backend")
        ))]
        if decoder.uses_rust() {
            let workers = grid_tile_workers((tile_width, tile_height), scratch_budget, max_threads)
                .min(tile_data_list.len());
            assemble_rust_grid(
                &mut output,
                &tile_data_list,
                tile_config,
                (tile_width, tile_height),
                workers,
                stop,
                blit,
            )?;
            return Ok((DecodedPrimary::Frame(output), false));
        }

        decoder.for_each_tile(
            tile_config,
            &tile_data_list,
            (tile_width, tile_height),
            scratch_budget,
            stop,
            |index, frame| {
                blit(&mut output, index, &frame);
                Ok(())
            },
        )?;
    } else {
        for (tile_idx, &tile_id) in tile_ids.iter().enumerate() {
            check_stop(stop)?;
            let tile_item = container
                .get_item(tile_id)
                .ok_or_else(|| at!(HeicError::InvalidData("Missing grid tile")))?;
            let frame = decode_item(
                container,
                &tile_item,
                budget.deeper(),
                limits,
                stop,
                max_threads,
            )?;
            blit(&mut output, tile_idx, &frame);
        }
    }

    Ok((DecodedPrimary::Frame(output), false))
}

fn grid_chroma_subsampling(chroma_format: u8) -> (u32, u32) {
    match chroma_format {
        0 | 3 => (1, 1), // Monochrome or 4:4:4
        2 => (2, 1),     // 4:2:2
        _ => (2, 2),     // 4:2:0
    }
}

/// Copy a single decoded tile into the correct position in the output grid frame.
fn blit_tile_to_grid(
    output: &mut crate::hevc::DecodedFrame,
    tile: &crate::hevc::DecodedFrame,
    (dst_x, dst_y): (u32, u32),
) {
    // Luma: copy visible portion (clamp to output dimensions)
    let copy_w = tile.cropped_width().min(output.width.saturating_sub(dst_x));
    let copy_h = tile
        .cropped_height()
        .min(output.height.saturating_sub(dst_y));

    let src_y_start = tile.crop_top;
    let src_x_start = tile.crop_left;

    if copy_w == 0 || copy_h == 0 {
        return;
    }
    let copy_luma = copy_w as usize;
    let src_y_stride = tile.y_stride();
    let dst_y_stride = output.y_stride();
    for row in 0..copy_h {
        let from = (src_y_start + row) as usize * src_y_stride + src_x_start as usize;
        let to = (dst_y + row) as usize * dst_y_stride + dst_x as usize;
        output.y_plane[to..to + copy_luma].copy_from_slice(&tile.y_plane[from..from + copy_luma]);
    }

    // Chroma: copy with subsampling
    if output.chroma_format > 0 {
        let (sub_x, sub_y) = grid_chroma_subsampling(output.chroma_format);
        let c_copy_w = copy_w.div_ceil(sub_x);
        let c_copy_h = copy_h.div_ceil(sub_y);
        let c_dst_x = dst_x / sub_x;
        let c_dst_y = dst_y / sub_y;
        let c_src_x = src_x_start / sub_x;
        let c_src_y = src_y_start / sub_y;

        let src_c_stride = tile.c_stride();
        let dst_c_stride = output.c_stride();

        for row in 0..c_copy_h {
            let from = (c_src_y + row) as usize * src_c_stride + c_src_x as usize;
            let to = (c_dst_y + row) as usize * dst_c_stride + c_dst_x as usize;
            let samples = (c_copy_w as usize)
                .min(tile.cb_plane.len().saturating_sub(from))
                .min(output.cb_plane.len().saturating_sub(to))
                .min(tile.cr_plane.len().saturating_sub(from))
                .min(output.cr_plane.len().saturating_sub(to));
            if samples != 0 {
                output.cb_plane[to..to + samples]
                    .copy_from_slice(&tile.cb_plane[from..from + samples]);
                output.cr_plane[to..to + samples]
                    .copy_from_slice(&tile.cr_plane[from..from + samples]);
            }
        }
    }
}

/// Try to decode a grid image directly into an RGB output buffer,
/// bypassing intermediate full-frame YCbCr assembly.
///
/// Returns `Ok(None)` if the image is not eligible for streaming
/// (not a grid, has transforms, has alpha). Returns `Ok(Some((w, h)))`
/// on success with the streaming path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_decode_grid_streaming(
    data: &[u8],
    limits: Option<&Limits>,
    pulse: &dyn how_far::Pulse,
    layout: PixelLayout,
    output: &mut [u8],
    max_threads: Option<usize>,
    backends: BackendSet<'_>,
) -> Result<Option<(u32, u32)>> {
    let stop: &dyn Stop = pulse;
    let limits = limits.unwrap_or(&DEFAULT_LIMITS);

    check_stop(stop)?;

    let container = heif::parse(data, stop)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    // Eligibility: must be a grid with no transforms and no alpha
    if primary_item.item_type != ItemType::Grid {
        return Ok(None);
    }
    if !primary_item.transforms.is_empty() {
        return Ok(None);
    }

    // Check for alpha auxiliary image
    let has_alpha = !container
        .find_auxiliary_items(primary_item.id, "urn:mpeg:hevc:2015:auxid:1")
        .is_empty()
        || !container
            .find_auxiliary_items(
                primary_item.id,
                "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
            )
            .is_empty();
    if has_alpha {
        return Ok(None);
    }

    // Parse grid descriptor
    let grid_data = container.get_item_data(primary_item.id)?;

    if grid_data.len() < 8 {
        return Err(at!(HeicError::InvalidData("Grid descriptor too short")));
    }

    let flags = grid_data[1];
    let rows = grid_data[2] as u32 + 1;
    let cols = grid_data[3] as u32 + 1;
    let (output_width, output_height) = if (flags & 1) != 0 {
        if grid_data.len() < 12 {
            return Err(at!(HeicError::InvalidData(
                "Grid descriptor too short for 32-bit dims"
            )));
        }
        (
            u32::from_be_bytes([grid_data[4], grid_data[5], grid_data[6], grid_data[7]]),
            u32::from_be_bytes([grid_data[8], grid_data[9], grid_data[10], grid_data[11]]),
        )
    } else {
        (
            u16::from_be_bytes([grid_data[4], grid_data[5]]) as u32,
            u16::from_be_bytes([grid_data[6], grid_data[7]]) as u32,
        )
    };

    limits.check_dimensions(output_width, output_height)?;

    // Check output buffer size
    let bpp = layout.bytes_per_pixel();
    let required = (output_width as usize)
        .checked_mul(output_height as usize)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or_else(|| {
            at!(HeicError::LimitExceeded(
                "output buffer size overflows usize",
            ))
        })?;
    if output.len() < required {
        return Err(at!(HeicError::BufferTooSmall {
            required,
            actual: output.len(),
        }));
    }

    // Get tile info
    let tile_ids = container.get_item_references(primary_item.id, FourCC::DIMG);
    let expected_tiles = (rows * cols) as usize;
    if tile_ids.len() != expected_tiles {
        return Err(at!(HeicError::InvalidData("Grid tile count mismatch")));
    }

    let first_tile = container
        .get_item(tile_ids[0])
        .ok_or_else(|| at!(HeicError::InvalidData("Missing tile item")))?;

    // Streaming grid path only supports HEVC tiles
    let tile_config = match first_tile.hevc_config.as_ref() {
        Some(config) => config,
        None => return Ok(None),
    };

    let (tile_width, tile_height) = first_tile
        .dimensions
        .ok_or_else(|| at!(HeicError::InvalidData("Missing tile dimensions")))?;

    let backends = backends.for_grid(tile_config, (tile_width, tile_height), stop)?;

    // Determine color conversion overrides from the grid or its tiles
    let color_override = match container.rendition_nclx(&primary_item) {
        Some(ColorInfo::Nclx {
            full_range,
            matrix_coefficients,
            ..
        }) => Some((*full_range, *matrix_coefficients as u8)),
        _ => None,
    };

    // Collect tile data
    check_stop(stop)?;
    let tile_data_list: Vec<Cow<'_, [u8]>> = tile_ids
        .iter()
        .map(|&tid| container.get_item_data(tid))
        .collect::<core::result::Result<_, _>>()?;

    crate::progress::total(pulse, tile_data_list.len());
    // Stream tiles: decode, color-convert directly to output, drop
    let mut decoder = crate::backend::TileDecoder::new(backends, tile_data_list.len() > 1);
    let tile_size = (tile_width, tile_height);
    let scratch_budget = limits
        .max_memory_bytes
        .unwrap_or(u64::MAX)
        .saturating_sub(required as u64);
    let write_tile = |tile_idx: usize, mut tile_frame: crate::hevc::DecodedFrame| {
        if let Some((fr, mc)) = color_override {
            tile_frame.full_range = fr;
            tile_frame.matrix_coeffs = mc;
        }
        let dst_x = (tile_idx as u32 % cols) * tile_width;
        let dst_y = (tile_idx as u32 / cols) * tile_height;
        let copy_w = tile_frame
            .cropped_width()
            .min(output_width.saturating_sub(dst_x));
        let copy_h = tile_frame
            .cropped_height()
            .min(output_height.saturating_sub(dst_y));
        convert_tile_to_output(
            &tile_frame,
            output,
            layout,
            dst_x,
            dst_y,
            copy_w,
            copy_h,
            output_width,
        );
        pulse.advance(1);
        check_stop(stop)
    };
    #[cfg(all(
        feature = "parallel",
        feature = "backend-rust",
        not(feature = "forbid-software-backend")
    ))]
    if decoder.uses_rust() {
        for_each_rust_tile_in_order(
            &tile_data_list,
            tile_config,
            grid_tile_workers(tile_size, scratch_budget, max_threads),
            stop,
            write_tile,
        )?;
        return Ok(Some((output_width, output_height)));
    }

    #[cfg(not(all(
        feature = "parallel",
        feature = "backend-rust",
        not(feature = "forbid-software-backend")
    )))]
    let _ = max_threads;
    decoder.for_each_tile(
        tile_config,
        &tile_data_list,
        tile_size,
        scratch_budget,
        stop,
        write_tile,
    )?;

    Ok(Some((output_width, output_height)))
}

/// Try to decode a grid image with row-level streaming to a sink.
///
/// Calls [`RowSink::demand()`](crate::RowSink::demand) for each tile-row and
/// writes color-converted pixels directly. Returns `Ok(None)` if the image
/// is not eligible for streaming (not a grid, has transforms, has alpha).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_decode_grid_to_sink(
    data: &[u8],
    limits: Option<&Limits>,
    pulse: &dyn how_far::Pulse,
    layout: PixelLayout,
    sink: &mut dyn crate::RowSink,
    max_threads: Option<usize>,
    backends: BackendSet<'_>,
) -> Result<Option<(u32, u32)>> {
    #[cfg(not(all(
        feature = "parallel",
        feature = "backend-rust",
        not(feature = "forbid-software-backend")
    )))]
    let _ = max_threads;
    let stop: &dyn Stop = pulse;
    let limits = limits.unwrap_or(&DEFAULT_LIMITS);

    check_stop(stop)?;

    let container = heif::parse(data, stop)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    // Eligibility: must be a grid with no transforms and no alpha
    if primary_item.item_type != ItemType::Grid {
        return Ok(None);
    }
    if !primary_item.transforms.is_empty() {
        return Ok(None);
    }

    // Check for alpha auxiliary image
    let has_alpha = !container
        .find_auxiliary_items(primary_item.id, "urn:mpeg:hevc:2015:auxid:1")
        .is_empty()
        || !container
            .find_auxiliary_items(
                primary_item.id,
                "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha",
            )
            .is_empty();
    if has_alpha {
        return Ok(None);
    }

    // Parse grid descriptor
    let grid_data = container.get_item_data(primary_item.id)?;

    if grid_data.len() < 8 {
        return Err(at!(HeicError::InvalidData("Grid descriptor too short")));
    }

    let flags = grid_data[1];
    let rows = grid_data[2] as u32 + 1;
    let cols = grid_data[3] as u32 + 1;
    let (output_width, output_height) = if (flags & 1) != 0 {
        if grid_data.len() < 12 {
            return Err(at!(HeicError::InvalidData(
                "Grid descriptor too short for 32-bit dims"
            )));
        }
        (
            u32::from_be_bytes([grid_data[4], grid_data[5], grid_data[6], grid_data[7]]),
            u32::from_be_bytes([grid_data[8], grid_data[9], grid_data[10], grid_data[11]]),
        )
    } else {
        (
            u16::from_be_bytes([grid_data[4], grid_data[5]]) as u32,
            u16::from_be_bytes([grid_data[6], grid_data[7]]) as u32,
        )
    };

    limits.check_dimensions(output_width, output_height)?;

    // Get tile info
    let tile_ids = container.get_item_references(primary_item.id, FourCC::DIMG);
    let expected_tiles = (rows * cols) as usize;
    if tile_ids.len() != expected_tiles {
        return Err(at!(HeicError::InvalidData("Grid tile count mismatch")));
    }

    let first_tile = container
        .get_item(tile_ids[0])
        .ok_or_else(|| at!(HeicError::InvalidData("Missing tile item")))?;

    // Streaming grid path only supports HEVC tiles
    let tile_config = match first_tile.hevc_config.as_ref() {
        Some(config) => config,
        None => return Ok(None),
    };

    let (tile_width, tile_height) = first_tile
        .dimensions
        .ok_or_else(|| at!(HeicError::InvalidData("Missing tile dimensions")))?;

    let backends = backends.for_grid(tile_config, (tile_width, tile_height), stop)?;

    // Determine color conversion overrides from the grid or its tiles
    let color_override = match container.rendition_nclx(&primary_item) {
        Some(ColorInfo::Nclx {
            full_range,
            matrix_coefficients,
            ..
        }) => Some((*full_range, *matrix_coefficients as u8)),
        _ => None,
    };

    // Collect tile data
    check_stop(stop)?;
    let tile_data_list: Vec<Cow<'_, [u8]>> = tile_ids
        .iter()
        .map(|&tid| container.get_item_data(tid))
        .collect::<core::result::Result<_, _>>()?;

    let bpp = layout.bytes_per_pixel();

    let mut decoder = crate::backend::TileDecoder::new(backends, tile_data_list.len() > 1);
    #[cfg(not(feature = "parallel"))]
    let _ = max_threads;
    crate::progress::total(pulse, output_height as usize);
    // Stream tile-rows: decode one row at a time, write to sink, drop
    for row in 0..rows {
        check_stop(stop)?;

        let row_start = row as usize * cols as usize;
        let row_end = row_start + cols as usize;

        // Calculate strip height (last row may be clipped)
        let strip_h = tile_height.min(output_height.saturating_sub(row * tile_height));
        if strip_h == 0 {
            break;
        }

        let y_offset = row * tile_height;
        let min_bytes = output_width as usize * strip_h as usize * bpp;
        let strip_buf = sink.demand(y_offset, strip_h, min_bytes);
        let tile_size = (tile_width, tile_height);
        let scratch_budget = limits
            .max_memory_bytes
            .unwrap_or(u64::MAX)
            .saturating_sub(min_bytes as u64);

        let row_data = &tile_data_list[row_start..row_end];
        let write_tile = |col: usize, mut tile_frame: crate::hevc::DecodedFrame| {
            if let Some((fr, mc)) = color_override {
                tile_frame.full_range = fr;
                tile_frame.matrix_coeffs = mc;
            }
            let dst_x = col as u32 * tile_width;
            let copy_w = tile_frame
                .cropped_width()
                .min(output_width.saturating_sub(dst_x));
            let copy_h = tile_frame.cropped_height().min(strip_h);

            // Write into the strip buffer (y=0 within the strip)
            convert_tile_to_output(
                &tile_frame,
                strip_buf,
                layout,
                dst_x,
                0, // relative to strip, not to full image
                copy_w,
                copy_h,
                output_width,
            );
            Ok(())
        };
        #[cfg(all(
            feature = "parallel",
            feature = "backend-rust",
            not(feature = "forbid-software-backend")
        ))]
        if decoder.uses_rust() {
            for_each_rust_tile_in_order(
                row_data,
                tile_config,
                grid_tile_workers(tile_size, scratch_budget, max_threads),
                stop,
                write_tile,
            )?;
            pulse.advance(u64::from(strip_h));
            check_stop(stop)?;
            continue;
        }
        decoder.for_each_tile(
            tile_config,
            row_data,
            tile_size,
            scratch_budget,
            stop,
            write_tile,
        )?;
        pulse.advance(u64::from(strip_h));
        check_stop(stop)?;
    }

    Ok(Some((output_width, output_height)))
}

/// Color-convert a single decoded tile directly into the correct region
/// of the output RGB/RGBA/BGR/BGRA buffer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_tile_to_output(
    tile: &crate::hevc::DecodedFrame,
    output: &mut [u8],
    layout: PixelLayout,
    dst_x: u32,
    dst_y: u32,
    copy_w: u32,
    copy_h: u32,
    output_width: u32,
) {
    let bpp = layout.bytes_per_pixel();
    let shift = tile.bit_depth - 8;
    let src_x_start = tile.crop_left;
    let src_y_start = tile.crop_top;

    // Fast path: 4:2:0 + Rgb8 uses SIMD-accelerated conversion
    if tile.chroma_format == 1 && layout == PixelLayout::Rgb8 {
        let y_stride = tile.y_stride();
        let c_stride = tile.c_stride();

        for r in 0..copy_h {
            let src_row = src_y_start + r;
            let out_offset = ((dst_y + r) as usize * output_width as usize + dst_x as usize) * 3;
            let row_bytes = copy_w as usize * 3;
            crate::hevc::color_convert::convert_420_to_rgb(
                &tile.y_plane,
                &tile.cb_plane,
                &tile.cr_plane,
                y_stride,
                c_stride,
                src_row,
                src_row + 1,
                src_x_start,
                src_x_start + copy_w,
                shift as u32,
                tile.full_range,
                tile.matrix_coeffs,
                &mut output[out_offset..out_offset + row_bytes],
            );
        }
        return;
    }

    // Scalar fallback for other layouts and chroma formats
    let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rnd, shr) = if tile.full_range {
        let (cr_r, cb_g, cr_g, cb_b) = match tile.matrix_coeffs {
            1 => (403i32, -48, -120, 475), // BT.709
            9 => (377, -42, -146, 482),    // BT.2020
            _ => (359i32, -88, -183, 454), // BT.601
        };
        (cr_r, cb_g, cr_g, cb_b, 0i32, 256i32, 128i32, 8i32)
    } else {
        let (cr_r, cb_g, cr_g, cb_b) = match tile.matrix_coeffs {
            1 => (14744i32, -1754, -4383, 17373), // BT.709
            9 => (13806, -1541, -5349, 17615),    // BT.2020
            _ => (13126i32, -3222, -6686, 16591), // BT.601
        };
        (cr_r, cb_g, cr_g, cb_b, 16i32, 9576i32, 4096i32, 13i32)
    };

    let y_stride = tile.y_stride();
    let c_stride = tile.c_stride();

    for r in 0..copy_h {
        let src_y = src_y_start + r;
        let out_row_start = ((dst_y + r) as usize * output_width as usize + dst_x as usize) * bpp;

        for c in 0..copy_w {
            let src_x = src_x_start + c;
            let y_idx = src_y as usize * y_stride + src_x as usize;
            let y_val = (tile.y_plane[y_idx] >> shift) as i32;

            // Get chroma values based on chroma format
            let (cb_val, cr_val) = match tile.chroma_format {
                0 => (128i32, 128i32),
                1 => {
                    let c_idx = (src_y / 2) as usize * c_stride + (src_x / 2) as usize;
                    (
                        (tile.cb_plane[c_idx] >> shift) as i32,
                        (tile.cr_plane[c_idx] >> shift) as i32,
                    )
                }
                2 => {
                    let c_idx = src_y as usize * c_stride + (src_x / 2) as usize;
                    (
                        (tile.cb_plane[c_idx] >> shift) as i32,
                        (tile.cr_plane[c_idx] >> shift) as i32,
                    )
                }
                3 => {
                    let c_idx = src_y as usize * c_stride + src_x as usize;
                    (
                        (tile.cb_plane[c_idx] >> shift) as i32,
                        (tile.cr_plane[c_idx] >> shift) as i32,
                    )
                }
                _ => (128, 128),
            };

            let cb = cb_val - 128;
            let cr = cr_val - 128;
            let yv = (y_val - y_bias) * y_scale;
            let red = ((yv + cr_r * cr + rnd) >> shr).clamp(0, 255) as u8;
            let green = ((yv + cb_g * cb + cr_g * cr + rnd) >> shr).clamp(0, 255) as u8;
            let blue = ((yv + cb_b * cb + rnd) >> shr).clamp(0, 255) as u8;

            let out_offset = out_row_start + c as usize * bpp;
            match layout {
                PixelLayout::Rgb8 => {
                    output[out_offset] = red;
                    output[out_offset + 1] = green;
                    output[out_offset + 2] = blue;
                }
                PixelLayout::Rgba8 => {
                    output[out_offset] = red;
                    output[out_offset + 1] = green;
                    output[out_offset + 2] = blue;
                    output[out_offset + 3] = 255;
                }
                PixelLayout::Bgr8 => {
                    output[out_offset] = blue;
                    output[out_offset + 1] = green;
                    output[out_offset + 2] = red;
                }
                PixelLayout::Bgra8 => {
                    output[out_offset] = blue;
                    output[out_offset + 1] = green;
                    output[out_offset + 2] = red;
                    output[out_offset + 3] = 255;
                }
            }
        }
    }
}

/// Decode an auxiliary alpha plane and return it sized to match the primary frame.
///
/// Returns one sample per cropped pixel and the auxiliary sample depth.
/// An unavailable alpha plane yields `None`; cancellation propagates.
fn decode_alpha_plane(
    container: &heif::HeifContainer<'_>,
    alpha_id: u32,
    primary_frame: &crate::hevc::DecodedFrame,
    limits: &Limits,
    stop: &dyn Stop,
    backends: BackendSet<'_>,
) -> Result<Option<(Vec<u16>, u8)>> {
    let Some(alpha_item) = container.get_item(alpha_id) else {
        return Ok(None);
    };
    let Some(alpha_data) = optional_unless_stopped(container.get_item_data(alpha_id))? else {
        return Ok(None);
    };

    // Check limits on alpha image dimensions before decoding
    if let Some((w, h)) = alpha_item.dimensions {
        if limits.check_dimensions(w, h).is_err() {
            return Ok(None);
        }
        let estimated = DecoderConfig::estimate_memory(w, h, PixelLayout::Rgba8);
        if limits.check_memory(estimated).is_err() {
            return Ok(None);
        }
    }

    check_stop(stop)?;

    // Multi-codec dispatch: try HEVC first, then AV1 (`decode_av1_alpha` is
    // `None` for a non-AV1 item, and always `None` without the `av1` feature).
    let alpha_frame = match alpha_item.hevc_config.as_ref() {
        Some(config) => {
            let (w, h) = alpha_item.dimensions.unwrap_or((0, 0));
            optional_unless_stopped(crate::backend::decode_one_tile(
                backends,
                config,
                &alpha_data,
                w,
                h,
                stop,
            ))?
        }
        None => decode_av1_alpha(&alpha_item, &alpha_data, limits, stop)?,
    };
    let Some(alpha_frame) = alpha_frame else {
        return Ok(None);
    };

    let primary_w = primary_frame.cropped_width();
    let primary_h = primary_frame.cropped_height();
    let alpha_w = alpha_frame.cropped_width();
    let alpha_h = alpha_frame.cropped_height();

    if primary_w == 0 || primary_h == 0 || alpha_w == 0 || alpha_h == 0 {
        return Ok(None);
    }

    // Use u64 arithmetic to avoid u32 overflow
    let Some(total_pixels) = (primary_w as u64)
        .checked_mul(primary_h as u64)
        .and_then(|n| usize::try_from(n).ok())
    else {
        return Ok(None);
    };
    // Preserve best-effort handling of non-cancellation auxiliary failures.
    // Cancellation returns its original typed error instead of absent alpha.
    let Some(mut alpha_plane) = optional_unless_stopped(
        crate::alloc_util::vec_with_capacity::<u16>(limits.alloc_pref, true, total_pixels),
    )?
    else {
        return Ok(None);
    };

    if alpha_w == primary_w && alpha_h == primary_h {
        // Same dimensions — direct copy of Y plane from cropped region.
        // Promote each coordinate to usize before multiplication so the
        // index cannot wrap when alpha_frame.width is large.
        let y_start = alpha_frame.crop_top;
        let x_start = alpha_frame.crop_left;
        let stride = alpha_frame.width as usize;
        for y in 0..primary_h {
            check_stop(stop)?;
            for x in 0..primary_w {
                let src_idx =
                    (y_start as usize + y as usize) * stride + (x_start as usize + x as usize);
                alpha_plane.push(alpha_frame.y_plane[src_idx]);
            }
        }
    } else {
        // Different dimensions — bilinear resize
        for dy in 0..primary_h {
            check_stop(stop)?;
            for dx in 0..primary_w {
                let sx = (dx as f64) * (alpha_w as f64 - 1.0) / (primary_w as f64 - 1.0).max(1.0);
                let sy = (dy as f64) * (alpha_h as f64 - 1.0) / (primary_h as f64 - 1.0).max(1.0);

                let x0 = floor_f64(sx) as u32;
                let y0 = floor_f64(sy) as u32;
                let x1 = (x0 + 1).min(alpha_w - 1);
                let y1 = (y0 + 1).min(alpha_h - 1);
                let fx = sx - x0 as f64;
                let fy = sy - y0 as f64;

                let stride = alpha_frame.width as usize;
                let off_y = alpha_frame.crop_top as usize;
                let off_x = alpha_frame.crop_left as usize;

                let get = |px: u32, py: u32| -> f64 {
                    let idx = (off_y + py as usize) * stride + (off_x + px as usize);
                    alpha_frame.y_plane.get(idx).copied().unwrap_or(0) as f64
                };

                let v00 = get(x0, y0);
                let v10 = get(x1, y0);
                let v01 = get(x0, y1);
                let v11 = get(x1, y1);

                let val = v00 * (1.0 - fx) * (1.0 - fy)
                    + v10 * fx * (1.0 - fy)
                    + v01 * (1.0 - fx) * fy
                    + v11 * fx * fy;

                alpha_plane.push(round_f64(val) as u16);
            }
        }
    }

    Ok(Some((alpha_plane, alpha_frame.bit_depth)))
}

/// Decode the HDR gain map from a HEIC/HEIF file.
///
/// Detects both gain map carriage mechanisms:
/// 1. **Apple aux item** (iOS 14+) — `urn:com:apple:photo:2020:aux:hdrgainmap`
///    auxiliary image with XMP metadata. The grayscale Y plane is the gain
///    map; metadata is parsed from `xmp`.
/// 2. **HEIF Amendment 1 `tmap`** (ISO 23008-12:2025) — `tmap` derived image
///    item whose payload is the ISO 21496-1 binary blob (AVIF tmap variant).
///    `dimg` references point at `[base_image, gain_map_image]`; the second
///    reference is decoded as a numeric grayscale or RGB gain map.
///
/// The ISO path is preferred when both are present.
pub(crate) fn decode_gain_map(data: &[u8], backends: BackendSet<'_>) -> Result<HdrGainMap> {
    decode_gain_map_observed(data, backends, &how_far::NoPulse)
}

pub(crate) fn decode_gain_map_observed(
    data: &[u8],
    backends: BackendSet<'_>,
    pulse: &dyn how_far::Pulse,
) -> Result<HdrGainMap> {
    let mut progress = crate::progress::Sequence::new(pulse, &["Gain map"]);
    let result = progress.run(|pulse| {
        crate::progress::total(pulse, 1);
        let output = decode_gain_map_with_stop(data, backends, pulse)?;
        pulse.advance(1);
        Ok(output)
    });
    progress.complete(result)
}

pub(crate) fn decode_gain_map_with_stop(
    data: &[u8],
    backends: BackendSet<'_>,
    stop: &dyn Stop,
) -> Result<HdrGainMap> {
    let container = heif::parse(data, stop)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    // 1. Prefer the ISO 21496-1 `tmap` derived item (HEIF Amendment 1 — the
    //    cross-vendor standard). Apple "Adaptive HDR" (iOS 18+) and Samsung HDR
    //    files carry it, and it yields parseable ISO 21496-1 metadata
    //    (`iso21496`). Checked BEFORE the legacy Apple aux so dual-format files
    //    — which embed both a `tmap` and the proprietary `aux:hdrgainmap` for
    //    back-compat — surface the standard metadata (a consistent
    //    tmap-image + tmap-metadata pair) instead of the proprietary aux
    //    headroom, which carries no ISO 21496-1 binary.
    if let Some((tmap_item, gainmap_id, iso_bytes)) = find_tmap_gain_map(&container) {
        let gainmap_item = container
            .get_item(gainmap_id)
            .ok_or_else(|| at!(HeicError::InvalidData("Missing tmap gain map item")))?;
        // Optional XMP attached to the tmap item itself (rare but allowed).
        let xmp = container
            .find_xmp_for_item(tmap_item)
            .map(|c| c.into_owned());
        return decode_gainmap_image_item(
            &container,
            &gainmap_item,
            xmp,
            Some(iso_bytes),
            GainMapOrigin::HeifTmap,
            backends,
            stop,
        );
    }

    // 2. Legacy Apple `aux:hdrgainmap` fallback (pre-iOS-18). Proprietary
    //    headroom metadata lives in XMP-RDF; there is no ISO 21496-1 binary, so
    //    `iso21496` is `None` and the origin is `AppleAuxItem`.
    if let Some(&gainmap_id) = container
        .find_auxiliary_items(primary_item.id, "urn:com:apple:photo:2020:aux:hdrgainmap")
        .first()
    {
        let gainmap_item = container
            .get_item(gainmap_id)
            .ok_or_else(|| at!(HeicError::InvalidData("Missing gain map item")))?;
        return decode_gainmap_image_item(
            &container,
            &gainmap_item,
            container
                .find_xmp_for_item(gainmap_id)
                .map(|c| c.into_owned()),
            None,
            GainMapOrigin::AppleAuxItem,
            backends,
            stop,
        );
    }

    Err(at!(HeicError::InvalidData("No HDR gain map found")))
}

/// Locate a `tmap` derived item plus its gain map image reference, if any.
///
/// Returns `(tmap_item_id, gainmap_item_id, iso21496_bytes)`. Per
/// av1-avif §4.2.2 and ISO 21496-1, `tmap` references `[base, gainmap]`
/// via `dimg`; the second reference is the gain map image.
pub(crate) fn find_tmap_gain_map(
    container: &heif::HeifContainer<'_>,
) -> Option<(u32, u32, Vec<u8>)> {
    for tmap in container.items().filter(|i| i.item_type == ItemType::Tmap) {
        let refs = container.get_item_references(tmap.id, FourCC::DIMG);
        // Need at least two references (base + gain map); skip otherwise.
        let [base_id, gainmap_id, ..] = refs.as_slice() else {
            continue;
        };
        if tmap.id != container.primary_item_id && *base_id != container.primary_item_id {
            continue;
        }
        let iso_bytes = container.get_item_data(tmap.id).ok()?.into_owned();
        if iso_bytes.is_empty() {
            continue;
        }
        return Some((tmap.id, *gainmap_id, iso_bytes));
    }
    None
}

/// Decode the numeric gain image, preserving separate RGB samples for ISO items.
fn decode_gainmap_image_item(
    container: &heif::HeifContainer<'_>,
    gainmap_item: &heif::Item,
    xmp: Option<Vec<u8>>,
    iso21496: Option<Vec<u8>>,
    origin: GainMapOrigin,
    backends: BackendSet<'_>,
    stop: &dyn Stop,
) -> Result<HdrGainMap> {
    let counter = DerivedCounter::new(0);
    let frame = decode_item(
        container,
        gainmap_item,
        DecodeBudget::root(&counter, backends),
        &Limits::default(),
        stop,
        None,
    )?;

    let width = frame.cropped_width();
    let height = frame.cropped_height();
    let bit_depth = frame.bit_depth;

    let channels = if origin == GainMapOrigin::HeifTmap && frame.chroma_format != 0 {
        3
    } else {
        1
    };
    if channels == 3 {
        let data = if bit_depth == 8 {
            frame.to_rgb().map_err(crate::error::at_core)?
        } else {
            let widened = frame.to_rgb16().map_err(crate::error::at_core)?;
            let mut data = crate::alloc_util::vec_with_capacity(
                crate::alloc_util::AllocPreference::CodecDefault,
                true,
                widened.len(),
            )?;
            data.extend(
                widened
                    .into_iter()
                    .map(|v| ((u32::from(v) + 128) / 257) as u8),
            );
            data
        };
        return Ok(HdrGainMap {
            data,
            width,
            height,
            bit_depth,
            channels,
            xmp,
            iso21496,
            origin,
        });
    }

    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| at!(HeicError::LimitExceeded("gain map dimensions overflow")))?;

    let max_val = ((1u32 << bit_depth) - 1) as u32;
    let y_start = frame.crop_top;
    let x_start = frame.crop_left;

    // Full-image gain-map grayscale plane. Direct-API path (no caller
    // AllocPreference reaches here), so `CodecDefault` resolves to this site's
    // own default: fallible, because `total_pixels` is image-sized.
    let mut grayscale: Vec<u8> = crate::alloc_util::vec_with_capacity(
        crate::alloc_util::AllocPreference::CodecDefault,
        true,
        total_pixels,
    )?;

    for y in 0..height {
        check_stop(stop)?;
        for x in 0..width {
            let src_idx = ((y_start + y) * frame.width + (x_start + x)) as usize;
            let raw = frame.y_plane[src_idx] as u32;
            let val = if bit_depth == 8 {
                raw as u8
            } else {
                ((raw * 255 + max_val / 2) / max_val) as u8
            };
            grayscale.push(val);
        }
    }

    Ok(HdrGainMap {
        data: grayscale,
        channels,
        width,
        height,
        bit_depth,
        xmp,
        iso21496,
        origin,
    })
}

/// Check if the primary image has an HDR gain map, by either mechanism.
pub(crate) fn has_gain_map(data: &[u8]) -> Result<bool> {
    let container = heif::parse(data, &Unstoppable)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    if !container
        .find_auxiliary_items(primary_item.id, "urn:com:apple:photo:2020:aux:hdrgainmap")
        .is_empty()
    {
        return Ok(true);
    }
    Ok(find_tmap_gain_map(&container).is_some())
}

/// Apply clean aperture (clap box) crop to a decoded frame
fn apply_clean_aperture(frame: &mut crate::hevc::DecodedFrame, clap: &CleanAperture) {
    let conf_width = frame.cropped_width();
    let conf_height = frame.cropped_height();

    let clean_width = clap.width_n.checked_div(clap.width_d).unwrap_or(conf_width);
    let clean_height = clap
        .height_n
        .checked_div(clap.height_d)
        .unwrap_or(conf_height);

    if clean_width >= conf_width && clean_height >= conf_height {
        return;
    }

    let horiz_off_pixels = if clap.horiz_off_d > 0 {
        (clap.horiz_off_n as f64) / (clap.horiz_off_d as f64)
    } else {
        0.0
    };
    let vert_off_pixels = if clap.vert_off_d > 0 {
        (clap.vert_off_n as f64) / (clap.vert_off_d as f64)
    } else {
        0.0
    };

    // Clamp the offsets to the available crop budget. `horiz_off`/`vert_off`
    // come straight from the clap box and are unbounded, so without the
    // `.min()` a crafted clap inflated `extra_left`/`extra_top` past the frame
    // dimensions; a later `irot` then swapped a huge offset into
    // crop_right/crop_bottom and the YCbCr→RGB `width - crop_right` underflowed
    // (panic/OOB). Clamping extra_left to [0, conf_width-clean_width] keeps
    // extra_left+extra_right == conf_width-clean_width exactly, so the total
    // crop can never exceed the frame size. (`as u32` already saturates a
    // negative round to 0.)
    let max_extra_horiz = conf_width.saturating_sub(clean_width);
    let max_extra_vert = conf_height.saturating_sub(clean_height);
    let extra_left = (round_f64((conf_width as f64 - clean_width as f64) / 2.0 + horiz_off_pixels)
        as u32)
        .min(max_extra_horiz);
    let extra_top = (round_f64((conf_height as f64 - clean_height as f64) / 2.0 + vert_off_pixels)
        as u32)
        .min(max_extra_vert);
    let extra_right = max_extra_horiz.saturating_sub(extra_left);
    let extra_bottom = max_extra_vert.saturating_sub(extra_top);

    if let Some(alpha) = &mut frame.alpha_plane {
        let w = (conf_width - max_extra_horiz) as usize;
        let h = (conf_height - max_extra_vert) as usize;
        for row in 0..h {
            let src = (row + extra_top as usize) * conf_width as usize + extra_left as usize;
            alpha.copy_within(src..src + w, row * w);
        }
        alpha.truncate(w * h);
    }

    frame.crop_left += extra_left;
    frame.crop_right += extra_right;
    frame.crop_top += extra_top;
    frame.crop_bottom += extra_bottom;
}

/// Extract EXIF TIFF data from HEIC container
pub(crate) fn extract_exif<'a>(data: &'a [u8]) -> Result<Option<Cow<'a, [u8]>>> {
    Ok(heif::parse(data, &Unstoppable)?.exif_data())
}

/// Decode thumbnail image from HEIC container
pub(crate) fn decode_thumbnail(
    data: &[u8],
    layout: PixelLayout,
    backends: BackendSet<'_>,
) -> Result<Option<DecodeOutput>> {
    let container = heif::parse(data, &Unstoppable)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    let thumb_ids = container.find_thumbnails(primary_item.id);
    let Some(&thumb_id) = thumb_ids.first() else {
        return Ok(None);
    };

    let thumb_item = container
        .get_item(thumb_id)
        .ok_or_else(|| at!(HeicError::InvalidData("Thumbnail item not found")))?;

    let stop: &dyn Stop = &Unstoppable;
    let counter = DerivedCounter::new(0);
    let frame = decode_item(
        &container,
        &thumb_item,
        DecodeBudget::root(&counter, backends),
        &DEFAULT_LIMITS,
        stop,
        None,
    )?;

    let width = frame.cropped_width();
    let height = frame.cropped_height();

    let pixels = match layout {
        PixelLayout::Rgb8 => frame.to_rgb().map_err(crate::error::at_core)?,
        PixelLayout::Rgba8 => frame.to_rgba().map_err(crate::error::at_core)?,
        PixelLayout::Bgr8 => frame.to_bgr().map_err(crate::error::at_core)?,
        PixelLayout::Bgra8 => frame.to_bgra().map_err(crate::error::at_core)?,
    };

    Ok(Some(DecodeOutput {
        data: pixels,
        width,
        height,
        layout,
    }))
}

/// Extract XMP XML data from HEIC container
pub(crate) fn extract_xmp<'a>(data: &'a [u8]) -> Result<Option<Cow<'a, [u8]>>> {
    let container = heif::parse(data, &Unstoppable)?;

    // Find mime items with XMP content type
    for info in &container.item_infos {
        if info.item_type == FourCC(*b"mime")
            && (info.content_type.contains("xmp")
                || info.content_type.contains("rdf+xml")
                || info.content_type == "application/rdf+xml")
            && let Ok(xmp_data) = container.get_item_data(info.item_id)
        {
            return Ok(Some(xmp_data));
        }
    }

    Ok(None)
}

/// List all auxiliary images linked to the primary item.
pub(crate) fn list_auxiliary_images(data: &[u8]) -> Result<Vec<crate::AuxiliaryImageDescriptor>> {
    use crate::auxiliary::AuxiliaryImageType;

    let container = heif::parse(data, &Unstoppable)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    let aux_items = container.find_all_auxiliary_items(primary_item.id);

    let mut result = Vec::new();
    for (item_id, urn) in aux_items {
        let aux_type = AuxiliaryImageType::from_urn(&urn);
        let item = container.get_item(item_id);
        let dimensions = item.and_then(|it| it.dimensions);
        result.push(crate::AuxiliaryImageDescriptor {
            aux_type,
            item_id,
            dimensions,
        });
    }

    Ok(result)
}

/// Check if the primary image has a depth auxiliary image.
pub(crate) fn has_depth(data: &[u8]) -> Result<bool> {
    let container = heif::parse(data, &Unstoppable)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    let depth_ids = container.find_auxiliary_items(primary_item.id, "urn:mpeg:hevc:2015:auxid:2");
    if !depth_ids.is_empty() {
        return Ok(true);
    }
    let depth_ids = container.find_auxiliary_items(
        primary_item.id,
        "urn:mpeg:mpegB:cicp:systems:auxiliary:depth",
    );
    Ok(!depth_ids.is_empty())
}

/// Decode the depth map auxiliary image.
pub(crate) fn decode_depth(data: &[u8], backends: BackendSet<'_>) -> Result<crate::DepthMap> {
    decode_depth_with_options(data, backends, &Limits::default(), &Unstoppable, false)
}

pub(crate) fn decode_depth_with_options(
    data: &[u8],
    backends: BackendSet<'_>,
    limits: &Limits,
    stop: &dyn Stop,
    strict: bool,
) -> Result<crate::DepthMap> {
    use crate::auxiliary::{parse_auxc_depth_info, parse_depth_representation_info};
    check_stop(stop)?;

    let container = heif::parse(data, stop)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    // Find depth auxiliary item (try MPEG URN first, then CICP URN)
    let depth_id = container
        .find_auxiliary_items(primary_item.id, "urn:mpeg:hevc:2015:auxid:2")
        .first()
        .copied()
        .or_else(|| {
            container
                .find_auxiliary_items(
                    primary_item.id,
                    "urn:mpeg:mpegB:cicp:systems:auxiliary:depth",
                )
                .first()
                .copied()
        })
        .ok_or_else(|| at!(HeicError::InvalidData("no depth auxiliary image found")))?;

    let depth_item = container
        .get_item(depth_id)
        .ok_or_else(|| at!(HeicError::InvalidData("depth item not found")))?;

    let subtype = depth_item
        .auxiliary_type_property
        .as_ref()
        .map(|p| p.subtype_data.as_slice())
        .unwrap_or(&[]);
    limits.check_memory(subtype.len() as u64)?;
    let depth_info = if strict || (subtype.len() >= 4 && subtype[0] == 0) {
        parse_auxc_depth_info(subtype)?
    } else {
        // Compatibility for callers of the historical unbounded helper. The
        // strict bounded entry point never guesses a representation.
        parse_depth_representation_info(subtype)
    };
    if let Some((w, h)) = depth_item.dimensions {
        limits.check_dimensions(w, h)?;
    }
    // Decode the depth image using the same item decode pipeline
    let counter = DerivedCounter::new(0);
    let frame = decode_item(
        &container,
        &depth_item,
        DecodeBudget::root(&counter, backends),
        limits,
        stop,
        None,
    )?;

    let width = frame.cropped_width();
    let height = frame.cropped_height();
    let bit_depth = frame.bit_depth;
    limits.check_dimensions(width, height)?;
    check_stop(stop)?;

    // Extract the Y (luma) plane as the grayscale depth data
    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| at!(HeicError::LimitExceeded("depth map dimensions overflow")))?;

    // Full-image depth (Y) plane. Direct-API path; `CodecDefault` resolves to
    // the site default: fallible, because `total_pixels` is image-sized.
    let mut depth_data: Vec<u16> = crate::alloc_util::vec_with_capacity(
        crate::alloc_util::AllocPreference::CodecDefault,
        true,
        total_pixels,
    )?;

    let y_start = frame.crop_top;
    let x_start = frame.crop_left;
    for y in 0..height {
        check_stop(stop)?;
        for x in 0..width {
            let src_idx = ((y_start + y) * frame.width + (x_start + x)) as usize;
            depth_data.push(frame.y_plane[src_idx]);
        }
    }

    Ok(crate::DepthMap {
        data: depth_data,
        width,
        height,
        bit_depth,
        depth_info,
    })
}

/// Decode a specific auxiliary image by item ID to grayscale u16 pixels.
///
/// This is a general-purpose decoder for any auxiliary image item,
/// returning the luma plane as u16 samples.
pub(crate) fn decode_auxiliary_item(
    data: &[u8],
    item_id: u32,
    layout: PixelLayout,
    backends: BackendSet<'_>,
) -> Result<DecodeOutput> {
    let container = heif::parse(data, &Unstoppable)?;
    let item = container
        .get_item(item_id)
        .ok_or_else(|| at!(HeicError::InvalidData("auxiliary item not found")))?;

    let counter = DerivedCounter::new(0);
    let frame = decode_item(
        &container,
        &item,
        DecodeBudget::root(&counter, backends),
        &Limits::default(),
        &Unstoppable,
        None,
    )?;

    let width = frame.cropped_width();
    let height = frame.cropped_height();

    let pixels = match layout {
        PixelLayout::Rgb8 => frame.to_rgb().map_err(crate::error::at_core)?,
        PixelLayout::Rgba8 => frame.to_rgba().map_err(crate::error::at_core)?,
        PixelLayout::Bgr8 => frame.to_bgr().map_err(crate::error::at_core)?,
        PixelLayout::Bgra8 => frame.to_bgra().map_err(crate::error::at_core)?,
    };

    Ok(DecodeOutput {
        data: pixels,
        width,
        height,
        layout,
    })
}

/// Decode a single auxiliary item to grayscale 8-bit pixels.
///
/// The Y plane of the decoded HEVC frame is extracted and scaled
/// to 8-bit if the source bit depth is greater than 8.
fn decode_aux_to_grayscale(
    container: &heif::HeifContainer<'_>,
    item_id: u32,
    backends: BackendSet<'_>,
) -> Result<(Vec<u8>, u32, u32)> {
    let item = container
        .get_item(item_id)
        .ok_or_else(|| at!(HeicError::InvalidData("auxiliary item not found")))?;

    let counter = DerivedCounter::new(0);
    let frame = decode_item(
        container,
        &item,
        DecodeBudget::root(&counter, backends),
        &Limits::default(),
        &Unstoppable,
        None,
    )?;

    let width = frame.cropped_width();
    let height = frame.cropped_height();
    let max_val = ((1u32 << frame.bit_depth) - 1) as u32;
    let y_start = frame.crop_top;
    let x_start = frame.crop_left;

    // Overflow-checked so a large auxiliary image can't wrap the byte count to
    // a small value before the allocation.
    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| at!(HeicError::LimitExceeded("auxiliary dimensions overflow")))?;
    // Full-image auxiliary grayscale plane. Direct-API path; `CodecDefault`
    // resolves to the site default: fallible, because it is image-sized.
    let mut grayscale: Vec<u8> = crate::alloc_util::vec_with_capacity(
        crate::alloc_util::AllocPreference::CodecDefault,
        true,
        total_pixels,
    )?;
    for y in 0..height {
        for x in 0..width {
            let src_idx = ((y_start + y) * frame.width + (x_start + x)) as usize;
            let raw = frame.y_plane[src_idx] as u32;
            // Scale to 8-bit
            let val = if frame.bit_depth == 8 {
                raw as u8
            } else {
                ((raw * 255 + max_val / 2) / max_val) as u8
            };
            grayscale.push(val);
        }
    }

    Ok((grayscale, width, height))
}

/// Decode all segmentation mattes from a HEIC file.
///
/// Looks for all known matte auxiliary types (portrait, skin, hair, teeth,
/// glasses) and decodes each to an 8-bit grayscale matte.
pub(crate) fn decode_mattes(
    data: &[u8],
    backends: BackendSet<'_>,
) -> Result<Vec<crate::SegmentationMatte>> {
    use crate::auxiliary::AuxiliaryImageType;

    let container = heif::parse(data, &Unstoppable)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    let matte_urns: &[(AuxiliaryImageType, &str)] = &[
        (
            AuxiliaryImageType::PortraitMatte,
            AuxiliaryImageType::PortraitMatte.urn(),
        ),
        (
            AuxiliaryImageType::SkinMatte,
            AuxiliaryImageType::SkinMatte.urn(),
        ),
        (
            AuxiliaryImageType::HairMatte,
            AuxiliaryImageType::HairMatte.urn(),
        ),
        (
            AuxiliaryImageType::TeethMatte,
            AuxiliaryImageType::TeethMatte.urn(),
        ),
        (
            AuxiliaryImageType::GlassesMatte,
            AuxiliaryImageType::GlassesMatte.urn(),
        ),
    ];

    let mut mattes = Vec::new();

    for (aux_type, urn) in matte_urns {
        let aux_ids = container.find_auxiliary_items(primary_item.id, urn);
        if let Some(&aux_id) = aux_ids.first() {
            let (pixels, width, height) = decode_aux_to_grayscale(&container, aux_id, backends)?;
            mattes.push(crate::SegmentationMatte {
                data: pixels,
                width,
                height,
                matte_type: aux_type.clone(),
            });
        }
    }

    Ok(mattes)
}

/// Decode a specific segmentation matte type from a HEIC file.
///
/// Returns `None` if the requested matte type is not present.
pub(crate) fn decode_matte(
    data: &[u8],
    matte_type: &crate::auxiliary::AuxiliaryImageType,
    backends: BackendSet<'_>,
) -> Result<Option<crate::SegmentationMatte>> {
    let container = heif::parse(data, &Unstoppable)?;
    let primary_item = container
        .primary_item()
        .ok_or_else(|| at!(HeicError::NoPrimaryImage))?;

    let aux_ids = container.find_auxiliary_items(primary_item.id, matte_type.urn());
    let Some(&aux_id) = aux_ids.first() else {
        return Ok(None);
    };

    let (pixels, width, height) = decode_aux_to_grayscale(&container, aux_id, backends)?;
    Ok(Some(crate::SegmentationMatte {
        data: pixels,
        width,
        height,
        matte_type: matte_type.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// H-2 regression: the per-decode-request `decode_item` budget caps
    /// the total number of derived-image traversals, so a crafted graph
    /// with shallow depth but enormous fan-out cannot drive the
    /// container parser into multi-second linear scans.
    #[test]
    fn decode_budget_charges_until_exhausted() {
        let counter = DerivedCounter::new(0);
        let budget = DecodeBudget::root(&counter, BackendSet::new(&[]));
        // The counter should accept exactly MAX_DERIVED_INVOCATIONS calls.
        for _ in 0..MAX_DERIVED_INVOCATIONS {
            budget.charge().expect("under cap should succeed");
        }
        assert!(budget.charge().is_err(), "must reject past the cap");
    }

    /// H-2 regression: deeper budgets share the same counter, so fan-out
    /// at depth 2 with thousands of children is accounted for in the
    /// same total as the parent.
    #[test]
    fn decode_budget_shared_counter_across_depths() {
        let counter = DerivedCounter::new(0);
        let parent = DecodeBudget::root(&counter, BackendSet::new(&[]));
        let child = parent.deeper();
        let grandchild = child.deeper();
        for _ in 0..10 {
            parent.charge().unwrap();
            child.charge().unwrap();
            grandchild.charge().unwrap();
        }
        assert_eq!(counter.get(), 30, "all charges share the same counter");
        assert_eq!(parent.depth, 0);
        assert_eq!(child.depth, 1);
        assert_eq!(grandchild.depth, 2);
    }

    /// CR-2 regression: the default `Limits` applied when a caller
    /// passes `None` reject obvious OOM-bait dimensions like
    /// 65535x65535.
    #[test]
    fn default_limits_reject_large_dimensions() {
        // The audit's CR-2 example: pic_width=65535, pic_height=65535.
        // Under an all-`None` limits config, check_dimensions returned
        // Ok and the decoder went on to allocate ~8 GiB. The default
        // limits must reject this.
        let res = DEFAULT_LIMITS.check_dimensions(65535, 65535);
        assert!(res.is_err(), "default limits must reject 65535x65535");

        // A reasonable still (8K) is accepted.
        let ok = DEFAULT_LIMITS.check_dimensions(7680, 4320);
        assert!(ok.is_ok(), "default limits must accept 8K");
    }
}
