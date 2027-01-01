//! Worker allocation, tile scheduling, and packed RGB output.

#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use alloc::borrow::Cow;
use alloc::vec::Vec;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use enough::Stop;
use rayon::prelude::*;
#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use whereat::ResultAtExt;
use whereat::at;

#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use super::grid_chroma_subsampling;
use crate::{DecoderConfig, HeicError, PixelLayout, Result};

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "macos", target_os = "android")
))]
use archmage::{NeonToken, SimdToken};

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "macos", target_os = "android")
))]
pub(super) mod neon;

#[cfg(target_arch = "wasm32")]
mod wasm;

const WORKER_LIMIT_WITHOUT_CPU_COUNT: usize = 16;

/// Reuse a pool for an explicit thread limit across decode requests.
/// Keep the caller's Rayon scope and environment configuration authoritative.
pub(crate) fn in_decode_pool<T: Send>(
    max_threads: Option<usize>,
    decode: impl FnOnce() -> T + Send,
) -> T {
    let Some(limit) = max_threads.filter(|&count| count > 1) else {
        return decode();
    };
    if rayon::current_thread_index().is_some() {
        return decode();
    }
    static ENV_POOL: OnceLock<bool> = OnceLock::new();
    if *ENV_POOL.get_or_init(|| {
        std::env::var_os("RAYON_NUM_THREADS").is_some()
            || std::env::var_os("RAYON_RS_NUM_CPUS").is_some()
    }) {
        return decode();
    }

    // WASI reports one processor even on the shared-memory threads target.
    // Try the caller's limit and let pool creation detect support.
    let available = if cfg!(target_os = "wasi") {
        WORKER_LIMIT_WITHOUT_CPU_COUNT
    } else {
        std::thread::available_parallelism().map_or(WORKER_LIMIT_WITHOUT_CPU_COUNT, |n| n.get())
    };
    let count = available.min(limit);
    if count == 1 {
        return decode();
    }

    static EXPLICIT_POOL: Mutex<Option<Arc<rayon::ThreadPool>>> = Mutex::new(None);
    let pool = {
        let mut cached = EXPLICIT_POOL.lock().unwrap_or_else(PoisonError::into_inner);
        if cached
            .as_ref()
            .is_none_or(|pool| pool.current_num_threads() != count)
        {
            *cached = rayon::ThreadPoolBuilder::new()
                .num_threads(count)
                .build()
                .ok()
                .map(Arc::new);
        }
        cached.clone()
    };
    match pool {
        Some(pool) => pool.install(decode),
        None => decode(),
    }
}

/// Convert a large 4:2:0 frame in disjoint packed output bands.
pub(crate) fn to_pixels_parallel(
    frame: &crate::hevc::DecodedFrame,
    layout: PixelLayout,
    max_threads: Option<usize>,
) -> Result<Vec<u8>> {
    let width = frame.cropped_width();
    let height = frame.cropped_height();
    let serial = || {
        match layout {
            PixelLayout::Rgb8 => frame.to_rgb(),
            PixelLayout::Rgba8 => frame.to_rgba(),
            PixelLayout::Bgr8 => frame.to_bgr(),
            PixelLayout::Bgra8 => frame.to_bgra(),
        }
        .map_err(crate::error::at_core)
    };
    let chroma_samples = frame
        .c_stride()
        .saturating_mul(frame.height.div_ceil(2) as usize);
    let area = u64::from(width) * u64::from(height);
    let simd_alpha_layout = layout == PixelLayout::Rgba8
        || (cfg!(all(target_arch = "aarch64", target_os = "macos"))
            && layout == PixelLayout::Bgra8);
    // Native four-channel SIMD pays off before the cutoff for RGB.
    let small_frame = area < 1024 * 1024
        && (cfg!(target_arch = "wasm32")
            || !simd_alpha_layout
            || area < 512 * 1024
            || tile_worker_limit(max_threads) == 1);
    // The paired SIMD kernel makes even sub-megapixel RGBA conversion cheap
    // on Wasm. Convert the whole frame in one call below the threading cutoff.
    #[cfg(target_arch = "wasm32")]
    let small_simd_rgba = small_frame
        && layout == PixelLayout::Rgba8
        && height != 0
        && height.is_multiple_of(2)
        && wasm::paired_token(frame, frame.crop_top, width as usize).is_some();
    #[cfg(not(target_arch = "wasm32"))]
    let small_simd_rgba = false;
    let can_pack = frame.chroma_format == 1
        && frame.matrix_coeffs != 0
        && (!layout.has_alpha() || frame.alpha_plane.is_none())
        && frame.cb_plane.len() >= chroma_samples
        && frame.cr_plane.len() >= chroma_samples;
    if !can_pack || (small_frame && !small_simd_rgba) {
        // An eligible medium frame can use one SIMD band when it falls
        // below the native threading cutoff.
        #[cfg(not(target_arch = "wasm32"))]
        if can_pack && simd_alpha_layout && area >= 512 * 1024 {
            return pack_serial_rgba(
                frame,
                width as usize,
                area as usize,
                layout == PixelLayout::Bgra8,
            );
        }
        return serial();
    }
    let workers = if small_frame {
        1
    } else {
        tile_worker_limit(max_threads)
    };
    if workers == 1 && layout == PixelLayout::Rgb8 {
        return serial();
    }

    let bpp = layout.bytes_per_pixel();
    let len = usize::try_from(u64::from(width) * u64::from(height))
        .ok()
        .and_then(|pixels| pixels.checked_mul(bpp))
        .ok_or_else(|| {
            at!(HeicError::LimitExceeded(
                "packed output size overflows usize"
            ))
        })?;
    let mut pixels =
        bytemuck::allocation::try_zeroed_vec(len).map_err(|()| at!(HeicError::OutOfMemory))?;
    let band_rows = (height as usize)
        .div_ceil(workers)
        .next_multiple_of(2)
        .max(64)
        .min(height as usize);
    let row_bytes = width as usize * bpp;
    let band_bytes = band_rows * row_bytes;
    let bottom = frame.crop_top + height;
    let left = frame.crop_left;
    let right = left + width;
    let convert = |y_start, y_end, x_start, x_end, rgb: &mut [u8]| {
        crate::hevc::color_convert::convert_420_to_rgb(
            &frame.y_plane,
            &frame.cb_plane,
            &frame.cr_plane,
            frame.y_stride(),
            frame.c_stride(),
            y_start,
            y_end,
            x_start,
            x_end,
            u32::from(frame.bit_depth - 8),
            frame.full_range,
            frame.matrix_coeffs,
            rgb,
        );
    };
    let convert_band = |(index, pixels): (usize, &mut [u8])| {
        let top = frame.crop_top + (index * band_rows) as u32;
        if bpp == 3 {
            convert(
                top,
                bottom.min(top.saturating_add(band_rows as u32)),
                left,
                right,
                pixels,
            );
            if layout == PixelLayout::Bgr8 {
                for rgb in pixels.as_chunks_mut::<3>().0 {
                    rgb.swap(0, 2);
                }
            }
            return;
        }

        convert_420_to_rgba(
            frame,
            top,
            width as usize,
            (frame.full_range, frame.matrix_coeffs),
            layout == PixelLayout::Bgra8,
            pixels,
        );
    };
    if workers == 1 {
        convert_band((0, &mut pixels));
    } else {
        pixels
            .par_chunks_mut(band_bytes)
            .enumerate()
            .for_each(convert_band);
    }
    Ok(pixels)
}

#[cfg(not(target_arch = "wasm32"))]
#[inline(never)]
fn pack_serial_rgba(
    frame: &crate::hevc::DecodedFrame,
    width: usize,
    area: usize,
    swap_red_blue: bool,
) -> Result<Vec<u8>> {
    let mut pixels =
        bytemuck::allocation::try_zeroed_vec(area * 4).map_err(|()| at!(HeicError::OutOfMemory))?;
    convert_420_to_rgba(
        frame,
        frame.crop_top,
        width,
        (frame.full_range, frame.matrix_coeffs),
        swap_red_blue,
        &mut pixels,
    );
    Ok(pixels)
}

/// Convert rows of a validated 4:2:0 region with opaque alpha, starting at
/// the frame's visible left edge. `output` holds exactly `width` pixels per row.
#[inline]
pub(super) fn convert_420_to_rgba(
    frame: &crate::hevc::DecodedFrame,
    top: u32,
    width: usize,
    (full_range, matrix): (bool, u8),
    swap_red_blue: bool,
    output: &mut [u8],
) {
    #[cfg(target_arch = "wasm32")]
    if !swap_red_blue
        && let Some(token) = wasm::paired_token(frame, top, width)
        && output.len().is_multiple_of(width * 8)
    {
        let color = (full_range, matrix);
        if frame.bit_depth == 8 {
            wasm::convert_pairs::<false>(token, frame, top, width, color, output);
        } else {
            wasm::convert_pairs::<true>(token, frame, top, width, color, output);
        }
        return;
    }
    #[cfg(all(
        target_arch = "aarch64",
        any(target_os = "macos", target_os = "android")
    ))]
    if (!swap_red_blue || cfg!(target_os = "macos"))
        && width.is_multiple_of(8)
        && top.is_multiple_of(2)
        && frame.crop_left.is_multiple_of(2)
        && output.len().is_multiple_of(width * 8)
        && let Some(token) = NeonToken::summon()
    {
        let color = (full_range, matrix);
        match (frame.bit_depth == 8, swap_red_blue) {
            (true, false) => {
                neon::convert_pairs::<false, false>(token, frame, top, width, color, output)
            }
            (true, true) => {
                neon::convert_pairs::<false, true>(token, frame, top, width, color, output)
            }
            (false, false) => {
                neon::convert_pairs::<true, false>(token, frame, top, width, color, output)
            }
            (false, true) => {
                neon::convert_pairs::<true, true>(token, frame, top, width, color, output)
            }
        }
        return;
    }
    convert_420_rgba_rows(
        frame,
        top,
        (full_range, matrix),
        swap_red_blue,
        output.chunks_exact_mut(width * 4),
    );
}

#[cfg(all(target_arch = "x86_64", target_os = "android"))]
mod sse;

pub(super) fn convert_420_rgba_rows<'a>(
    frame: &crate::hevc::DecodedFrame,
    top: u32,
    color: (bool, u8),
    swap_red_blue: bool,
    rows: impl IntoIterator<Item = &'a mut [u8]>,
) {
    #[cfg(all(target_arch = "x86_64", target_os = "android"))]
    {
        use archmage::{SimdToken, X64V2Token, X64V3Token};
        if !swap_red_blue
            && frame.crop_left.is_multiple_of(2)
            && top.is_multiple_of(2)
            && X64V3Token::summon().is_none()
            && let Some(token) = X64V2Token::summon()
        {
            sse::convert_rows(token, frame, top, color, rows.into_iter());
            return;
        }
    }
    convert_rows_via_rgb(frame, top, color, swap_red_blue, rows);
}

fn convert_rows_via_rgb<'a>(
    frame: &crate::hevc::DecodedFrame,
    top: u32,
    (full_range, matrix): (bool, u8),
    swap_red_blue: bool,
    rows: impl IntoIterator<Item = &'a mut [u8]>,
) {
    const CHUNK_PIXELS: usize = 512;
    let mut scratch = [0; CHUNK_PIXELS * 3];
    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();
    let shift = u32::from(frame.bit_depth - 8);
    for (offset, row) in rows.into_iter().enumerate() {
        let y = top + offset as u32;
        for (chunk, target) in row.chunks_mut(CHUNK_PIXELS * 4).enumerate() {
            let count = target.len() / 4;
            let x = frame.crop_left + (chunk * CHUNK_PIXELS) as u32;
            let rgb = &mut scratch[..count * 3];
            crate::hevc::color_convert::convert_420_to_rgb(
                &frame.y_plane,
                &frame.cb_plane,
                &frame.cr_plane,
                y_stride,
                c_stride,
                y,
                y + 1,
                x,
                x + count as u32,
                shift,
                full_range,
                matrix,
                rgb,
            );
            let target = target.as_chunks_mut::<4>().0;
            let source = rgb.as_chunks::<3>().0;
            if swap_red_blue {
                for (dst, &[r, g, b]) in target.iter_mut().zip(source) {
                    *dst = [b, g, r, 255];
                }
            } else {
                for (dst, &[r, g, b]) in target.iter_mut().zip(source) {
                    *dst = [r, g, b, 255];
                }
            }
        }
    }
}

#[cfg(all(
    test,
    any(
        target_arch = "wasm32",
        all(target_arch = "x86_64", target_os = "windows")
    )
))]
pub(super) fn paired_conversion_frame(bit_depth: u8) -> crate::hevc::DecodedFrame {
    let mut frame = crate::hevc::DecodedFrame::with_params(24, 8, bit_depth, 1).unwrap();
    frame.crop_left = 2;
    frame.crop_right = 6;
    frame.crop_top = 2;
    frame.crop_bottom = 2;
    let mask = (1u16 << bit_depth) - 1;
    for (i, value) in frame.y_plane.iter_mut().enumerate() {
        *value = (i as u16 * 13 + 29) & mask;
    }
    for (i, (cb, cr)) in frame
        .cb_plane
        .iter_mut()
        .zip(&mut frame.cr_plane)
        .enumerate()
    {
        *cb = (i as u16 * 37 + 43) & mask;
        *cr = (i as u16 * 59 + 53) & mask;
    }
    frame
}

#[cfg(test)]
#[test]
fn packed_bands_match_single_pass_with_odd_crop() {
    let mut frame = crate::hevc::DecodedFrame::with_params(1041, 1031, 10, 1).unwrap();
    frame.crop_left = 1;
    frame.crop_top = 1;
    frame.crop_right = 5;
    frame.crop_bottom = 4;
    frame.matrix_coeffs = 1;
    for (i, sample) in frame.y_plane.iter_mut().enumerate() {
        *sample = 64 + ((i * 13) % 876) as u16;
    }
    for (i, (cb, cr)) in frame
        .cb_plane
        .iter_mut()
        .zip(&mut frame.cr_plane)
        .enumerate()
    {
        *cb = 64 + ((i * 7) % 896) as u16;
        *cr = 64 + ((i * 11) % 896) as u16;
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    for full_range in [false, true] {
        frame.full_range = full_range;
        for (layout, expected) in [
            (PixelLayout::Rgb8, frame.to_rgb().unwrap()),
            (PixelLayout::Bgr8, frame.to_bgr().unwrap()),
            (PixelLayout::Rgba8, frame.to_rgba().unwrap()),
            (PixelLayout::Bgra8, frame.to_bgra().unwrap()),
        ] {
            for max_threads in [None, Some(1), Some(2)] {
                let actual = pool
                    .install(|| to_pixels_parallel(&frame, layout, max_threads))
                    .unwrap();
                assert!(actual == expected, "{layout:?} with {max_threads:?}");
            }
        }
    }

    let pixels = (frame.cropped_width() * frame.cropped_height()) as usize;
    frame.alpha_plane = Some((0..pixels).map(|i| (i % 256) as u16).collect());
    frame.alpha_bit_depth = Some(8);
    for (layout, expected) in [
        (PixelLayout::Rgba8, frame.to_rgba().unwrap()),
        (PixelLayout::Bgra8, frame.to_bgra().unwrap()),
    ] {
        let actual = pool
            .install(|| to_pixels_parallel(&frame, layout, None))
            .unwrap();
        assert!(actual == expected, "{layout:?} with decoded alpha");
    }
}

pub(super) fn tile_worker_limit(max_threads: Option<usize>) -> usize {
    if max_threads == Some(1) {
        return 1;
    }
    let available = rayon::current_num_threads();
    max_threads
        .filter(|&count| count != 0)
        .map_or(available, |count| count.min(available))
}

#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
fn decode_rust_tile(
    config: &crate::heif::HevcDecoderConfig,
    data: &[u8],
    stop: &dyn Stop,
) -> Result<crate::hevc::DecodedFrame> {
    crate::hevc::decode_with_config_stop(config, data, stop)
        .map_err(crate::error::hevc_at)
        .at()
}

pub(super) fn grid_tile_workers(
    (width, height): (u32, u32),
    scratch_budget: u64,
    max_threads: Option<usize>,
) -> usize {
    let tile_bytes = DecoderConfig::estimate_memory(width, height, PixelLayout::Rgba8);
    usize::try_from(scratch_budget / tile_bytes.max(1))
        .unwrap_or(usize::MAX)
        .clamp(1, tile_worker_limit(max_threads))
}

/// Deliver decoded tiles in raster order while bounding the number of
/// decoded frames waiting for the stream's consumer.
#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
pub(super) fn for_each_rust_tile_in_order(
    tiles: &[Cow<'_, [u8]>],
    config: &crate::heif::HevcDecoderConfig,
    workers: usize,
    stop: &dyn Stop,
    mut consume: impl FnMut(usize, crate::hevc::DecodedFrame) -> Result<()>,
) -> Result<()> {
    if workers == 1 {
        for (index, data) in tiles.iter().enumerate() {
            consume(index, decode_rust_tile(config, data, stop)?)?;
        }
        return Ok(());
    }

    for (batch_index, batch) in tiles.chunks(workers).enumerate() {
        let frames = batch
            .par_iter()
            .map(|data| decode_rust_tile(config, data, stop))
            .collect::<Result<Vec<_>>>()?;
        for (offset, frame) in frames.into_iter().enumerate() {
            consume(batch_index * workers + offset, frame)?;
        }
    }
    Ok(())
}

/// Keep one decoded tile per worker. Each worker claims another tile as soon as
/// the consumer finishes with its last one, including when decode times differ.
/// A rejected tile lets the caller retry through its raster-ordered path.
/// Prioritize compressed tile sizes on Android when output rows are disjoint.
#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
pub(super) fn for_each_rust_tile<const PRIORITIZE: bool>(
    data: &[Cow<'_, [u8]>],
    config: &crate::heif::HevcDecoderConfig,
    workers: usize,
    stop: &dyn Stop,
    consume: impl Fn(usize, &crate::hevc::DecodedFrame) -> Result<bool> + Sync,
) -> Result<bool> {
    for_each_rust_tile_with::<_, PRIORITIZE>(
        data,
        config,
        workers,
        stop,
        || (),
        |(), index, tile| consume(index, tile),
    )
}

/// Give each tile worker its own scratch state for the lifetime of the job.
#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
pub(super) fn for_each_rust_tile_with<S, const PRIORITIZE: bool>(
    data: &[Cow<'_, [u8]>],
    config: &crate::heif::HevcDecoderConfig,
    workers: usize,
    stop: &dyn Stop,
    prepare: impl Fn() -> S + Sync,
    consume: impl Fn(&mut S, usize, &crate::hevc::DecodedFrame) -> Result<bool> + Sync,
) -> Result<bool> {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const REUSE_ANDROID_FRAMES: bool = cfg!(all(
        any(target_arch = "aarch64", target_arch = "x86_64"),
        target_os = "android",
    ));
    let decode_tile = |data: &[u8], recycled: &mut Option<crate::hevc::DecodedFrame>| {
        if REUSE_ANDROID_FRAMES {
            crate::hevc::decode_with_config_reusing(config, data, stop, recycled.take())
                .map_err(crate::error::hevc_at)
                .at()
        } else {
            decode_rust_tile(config, data, stop)
        }
    };

    if workers == 1 {
        let mut scratch = prepare();
        let mut recycled = None;
        for (index, tile_data) in data.iter().enumerate() {
            let tile = decode_tile(tile_data, &mut recycled)?;
            if !consume(&mut scratch, index, &tile)? {
                return Ok(false);
            }
            if REUSE_ANDROID_FRAMES {
                recycled = Some(tile);
            }
        }
        return Ok(true);
    }

    #[cfg(all(target_arch = "aarch64", target_os = "android"))]
    let mut ordered_indices: [u8; 256] = core::array::from_fn(|index| index as u8);
    #[cfg(all(target_arch = "aarch64", target_os = "android"))]
    let order = if PRIORITIZE
        && workers >= 7
        && data.len() / 2 >= workers
        && data.len() <= ordered_indices.len()
    {
        // Start costlier tiles early so a heavy tile is less likely to keep
        // the remaining workers idle at the end. Keep typical phone grids
        // on the stack so the schedule doesn't need a scratch allocation.
        let indices = &mut ordered_indices[..data.len()];
        indices.sort_unstable_by_key(|&index| {
            (core::cmp::Reverse(data[usize::from(index)].len()), index)
        });
        &indices[..]
    } else {
        &[]
    };
    let next = AtomicUsize::new(0);
    let rejected = AtomicBool::new(false);
    (0..workers)
        .into_par_iter()
        .try_for_each(|_| -> Result<()> {
            let mut scratch = prepare();
            let mut recycled = None;
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                #[cfg(all(target_arch = "aarch64", target_os = "android"))]
                let index = order.get(index).copied().map_or(index, usize::from);
                let Some(tile_data) = data.get(index) else {
                    return Ok(());
                };
                let accepted = decode_tile(tile_data, &mut recycled)
                    .and_then(|tile| {
                        let accepted = consume(&mut scratch, index, &tile)?;
                        if REUSE_ANDROID_FRAMES {
                            recycled = Some(tile);
                        }
                        Ok(accepted)
                    })
                    .inspect_err(|_| {
                        next.fetch_max(data.len(), Ordering::Relaxed);
                    })?;
                if !accepted {
                    rejected.store(true, Ordering::Relaxed);
                    next.fetch_max(data.len(), Ordering::Relaxed);
                    return Ok(());
                }
            }
        })?;
    Ok(!rejected.into_inner())
}

#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
pub(super) fn assemble_rust_grid(
    output: &mut crate::hevc::DecodedFrame,
    data: &[Cow<'_, [u8]>],
    config: &crate::heif::HevcDecoderConfig,
    tile_size: (u32, u32),
    workers: usize,
    stop: &dyn Stop,
    blit: impl Fn(&mut crate::hevc::DecodedFrame, usize, &crate::hevc::DecodedFrame) + Sync,
) -> Result<()> {
    let (tile_width, tile_height) = tile_size;
    let (sub_x, sub_y) = grid_chroma_subsampling(output.chroma_format);
    // Chroma samples are shared across unaligned tile boundaries, where the
    // last tile in raster order must win.
    if workers > 1 && tile_width.is_multiple_of(sub_x) && tile_height.is_multiple_of(sub_y) {
        let assembly = Mutex::new(&mut *output);
        if for_each_rust_tile::<false>(data, config, workers, stop, |index, tile| {
            // The bitstream can override the container's tile dimensions.
            // An oversized tile may also overlap the next tile.
            if tile.cropped_width() > tile_width || tile.cropped_height() > tile_height {
                return Ok(false);
            }
            let mut output = assembly.lock().unwrap_or_else(PoisonError::into_inner);
            blit(&mut output, index, tile);
            Ok(true)
        })? {
            return Ok(());
        }

        use heic_core::frame::UNINIT_SAMPLE;
        output.y_plane.fill(UNINIT_SAMPLE);
        output.cb_plane.fill(UNINIT_SAMPLE);
        output.cr_plane.fill(UNINIT_SAMPLE);
    }

    for (index, tile_data) in data.iter().enumerate() {
        let tile = decode_rust_tile(config, tile_data, stop)?;
        blit(output, index, &tile);
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn medium_rgba_conversion_matches_serial_with_crop() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    for depth in [8, 10] {
        let mut frame = crate::hevc::DecodedFrame::with_params(1024, 768, depth, 1).unwrap();
        let mask = (1 << depth) - 1;
        for (plane, factor) in [
            (&mut frame.y_plane, 73),
            (&mut frame.cb_plane, 19),
            (&mut frame.cr_plane, 29),
        ] {
            for (i, sample) in plane.iter_mut().enumerate() {
                *sample = (i as u16).wrapping_mul(factor) & mask;
            }
        }
        frame.matrix_coeffs = 1;
        for (left, top, full_range) in [(0, 0, false), (1, 1, true)] {
            frame.crop_left = left;
            frame.crop_top = top;
            frame.full_range = full_range;
            let expected = frame.to_rgba().unwrap();
            for workers in [1, 4] {
                let actual = pool
                    .install(|| to_pixels_parallel(&frame, PixelLayout::Rgba8, Some(workers)))
                    .unwrap();
                assert!(
                    actual == expected,
                    "workers={workers}, depth={depth}, crop=({left}, {top})"
                );
            }
        }
    }
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
#[test]
fn overlapping_grid_tiles_keep_raster_order() {
    use super::blit_tile_to_grid;
    use crate::heif::{self, FourCC};
    use enough::Unstoppable;

    let container = heif::parse(
        include_bytes!("../../testdata/features/grid.heic"),
        &Unstoppable,
    )
    .unwrap();
    let primary = container.primary_item().unwrap();
    let ids = container.get_item_references(primary.id, FourCC::DIMG);
    let first = container.get_item(ids[0]).unwrap();
    let config = first.hevc_config.as_ref().unwrap();
    let (width, height) = first.dimensions.unwrap();
    let data = [
        container.get_item_data(ids[0]).unwrap(),
        container.get_item_data(ids[1]).unwrap(),
    ];
    let tile_width = width - 2;
    let assemble = |workers| {
        let mut output =
            crate::hevc::DecodedFrame::with_params(width + tile_width, height, 8, 1).unwrap();
        assemble_rust_grid(
            &mut output,
            &data,
            config,
            (tile_width, height),
            workers,
            &Unstoppable,
            |output, index, tile| {
                assert_eq!(tile.cropped_width(), width);
                blit_tile_to_grid(output, tile, (index as u32 * tile_width, 0));
            },
        )
        .unwrap();
        output
    };
    let serial = assemble(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let parallel = pool.install(|| assemble(2));
    assert!(parallel.y_plane == serial.y_plane);
    assert!(parallel.cb_plane == serial.cb_plane);
    assert!(parallel.cr_plane == serial.cr_plane);
}
