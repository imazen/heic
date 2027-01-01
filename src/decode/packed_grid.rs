//! Convert opaque, aligned 4:2:0 tiles directly into the packed output.

use alloc::{borrow::Cow, vec::Vec};
use std::sync::{Mutex, PoisonError};

use enough::Stop;
use whereat::at;
use zenpixels::{Orientation, PixelFormat, PixelView, PixelViewMut};

#[cfg(target_arch = "wasm32")]
use archmage::{SimdToken, Wasm128Token};

#[cfg(all(target_arch = "aarch64", target_os = "android"))]
use archmage::{NeonToken, SimdToken};

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "linux", target_os = "windows", target_os = "android")
))]
use archmage::SimdToken;

#[cfg(all(target_arch = "x86_64", target_os = "android"))]
use archmage::X64V2Token;

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "linux", target_os = "windows")
))]
use archmage::X64V3Token;

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "linux", target_os = "windows", target_os = "android")
))]
mod x86;

#[cfg(target_arch = "wasm32")]
mod wasm;

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "linux", target_os = "windows", target_os = "android")
))]
use self::x86::{RotationToken, rotate_strip};
#[cfg(target_arch = "wasm32")]
use {self::wasm::rotate_strip, archmage::Wasm128Token as RotationToken};

#[cfg(all(
    feature = "backend-rust",
    not(feature = "forbid-software-backend"),
    any(
        target_arch = "wasm32",
        all(target_arch = "aarch64", target_os = "android"),
        all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "windows", target_os = "android")
        )
    )
))]
use super::parallel::convert_420_rgba_rows;
use super::parallel::{convert_420_to_rgba, grid_tile_workers};
#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use super::parallel::{for_each_rust_tile, for_each_rust_tile_with};
use crate::heif::{ColorInfo, HevcDecoderConfig, Transform};
use crate::hevc::{bitstream, params};
use crate::{Backend, DecodeOutput, HeicError, Limits, PixelLayout, Result};

pub(super) fn supports_backend(backend: Option<&Backend>) -> bool {
    match backend {
        #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
        Some(Backend::Rust) => true,
        _ => supports_native_backend(backend),
    }
}

fn supports_native_backend(backend: Option<&Backend>) -> bool {
    match backend {
        #[cfg(all(
            target_os = "macos",
            target_arch = "aarch64",
            feature = "backend-videotoolbox"
        ))]
        Some(Backend::VideoToolbox) => true,
        #[cfg(all(target_os = "windows", feature = "backend-mediafoundation"))]
        Some(Backend::MediaFoundation) => true,
        #[cfg(all(target_os = "windows", feature = "backend-d3d11va"))]
        Some(Backend::D3d11va) => true,
        #[cfg(all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            target_os = "android",
            feature = "backend-mediacodec"
        ))]
        Some(Backend::MediaCodec) => true,
        _ => false,
    }
}

pub(super) fn supports_serial_native_rotation(
    orientation: Orientation,
    backend: Option<&Backend>,
) -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && matches!(orientation, Orientation::Rotate90 | Orientation::Rotate270)
        && supports_native_backend(backend)
}

pub(super) fn orientation(transforms: &[Transform], apply: bool) -> Option<Orientation> {
    match transforms {
        [] => Some(Orientation::Identity),
        [Transform::Rotation(_)] if !apply => Some(Orientation::Identity),
        [Transform::Rotation(rotation)] if rotation.angle == 0 => Some(Orientation::Identity),
        [Transform::Rotation(rotation)] if has_packed_transpose() => match rotation.angle {
            90 => Some(Orientation::Rotate90),
            270 => Some(Orientation::Rotate270),
            _ => None,
        },
        _ => None,
    }
}

fn has_packed_transpose() -> bool {
    #[cfg(target_arch = "wasm32")]
    return Wasm128Token::summon().is_some();
    #[cfg(not(target_arch = "wasm32"))]
    true
}

#[cfg(any(
    target_arch = "wasm32",
    all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows", target_os = "android")
    )
))]
#[allow(dead_code)]
fn convert_rotated_tile(
    token: RotationToken,
    tile: &crate::hevc::DecodedFrame,
    orientation: Orientation,
    color: (bool, u8),
    rows: &mut [&mut [u8]],
    scratch: &mut Vec<u8>,
) -> Result<()> {
    // Consume the packed strip while it is hot rather than staging the whole tile.
    const STRIP_ROWS: usize = if cfg!(target_arch = "wasm32") { 64 } else { 32 };
    let stride = rows.len() * 4;
    let height = rows[0].len() / 4;
    let len = stride * height.min(STRIP_ROWS);
    if scratch.len() < len {
        scratch
            .try_reserve_exact(len - scratch.len())
            .map_err(|_| at!(HeicError::OutOfMemory))?;
        scratch.resize(len, 0);
    }
    for y in (0..height).step_by(STRIP_ROWS) {
        let count = (height - y).min(STRIP_ROWS);
        let strip = &mut scratch[..stride * count];
        convert_420_to_rgba(
            tile,
            tile.crop_top + y as u32,
            stride / 4,
            color,
            false,
            strip,
        );
        if orientation == Orientation::Rotate90 {
            rotate_strip::<true>(token, strip, rows, height - y - count, count);
        } else {
            rotate_strip::<false>(token, strip, rows, y, count);
        }
    }
    Ok(())
}

pub(super) fn supports_serial_grid(orientation: Orientation) -> bool {
    #[cfg(target_arch = "wasm32")]
    return matches!(orientation, Orientation::Rotate90 | Orientation::Rotate270)
        && Wasm128Token::summon().is_some();
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    return matches!(orientation, Orientation::Rotate90 | Orientation::Rotate270)
        && X64V3Token::summon().is_some();
    #[cfg(all(target_arch = "aarch64", target_os = "android"))]
    return matches!(
        orientation,
        Orientation::Identity | Orientation::Rotate90 | Orientation::Rotate270
    ) && NeonToken::summon().is_some();
    #[cfg(all(target_arch = "x86_64", target_os = "android"))]
    return matches!(
        orientation,
        Orientation::Identity | Orientation::Rotate90 | Orientation::Rotate270
    ) && X64V2Token::summon().is_some();
    #[cfg(not(any(
        target_arch = "wasm32",
        all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "android")
        ),
        all(target_arch = "aarch64", target_os = "android"),
    )))]
    {
        let _ = orientation;
        false
    }
}

#[cfg(any(
    target_arch = "wasm32",
    all(target_arch = "aarch64", target_os = "android"),
    all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows", target_os = "android")
    )
))]
#[allow(dead_code)]
type TileRows<'a> = Mutex<Vec<&'a mut [u8]>>;

#[cfg(any(
    target_arch = "wasm32",
    all(target_arch = "aarch64", target_os = "android"),
    all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows", target_os = "android")
    )
))]
#[allow(dead_code)]
enum RowPlacement {
    Identity,
    #[cfg(any(target_arch = "x86_64", target_arch = "wasm32"))]
    Rotated(RotationToken),
}

#[cfg(any(
    target_arch = "wasm32",
    all(target_arch = "aarch64", target_os = "android"),
    all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows", target_os = "android")
    )
))]
#[allow(dead_code)]
impl RowPlacement {
    fn for_grid(orientation: Orientation, workers: usize) -> Option<(Self, usize)> {
        // Wasm benefits from disjoint output rows only at high worker counts.
        let identity_workers = if cfg!(target_arch = "wasm32") {
            24
        } else if cfg!(target_os = "linux") {
            7
        } else if cfg!(target_os = "android") {
            1
        } else {
            8
        };
        match orientation {
            Orientation::Identity if workers >= identity_workers => {
                #[cfg(all(target_arch = "x86_64", target_os = "android"))]
                X64V2Token::summon()?;
                #[cfg(target_arch = "wasm32")]
                Wasm128Token::summon()?;
                Some((Self::Identity, identity_workers))
            }
            #[cfg(target_arch = "x86_64")]
            Orientation::Rotate90 | Orientation::Rotate270 => {
                // Whole-tile placement avoids strip overhead at intermediate Linux counts.
                let rotation_workers = if workers == 1 || cfg!(target_os = "android") {
                    1
                } else if cfg!(target_os = "linux") {
                    24
                } else {
                    8
                };
                if workers < rotation_workers {
                    return None;
                }
                #[cfg(target_os = "android")]
                let token = X64V2Token::summon()?;
                #[cfg(not(target_os = "android"))]
                let token = X64V3Token::summon()?;
                Some((Self::Rotated(token), rotation_workers))
            }
            #[cfg(target_arch = "wasm32")]
            Orientation::Rotate90 | Orientation::Rotate270 if workers == 1 => {
                Some((Self::Rotated(Wasm128Token::summon()?), 1))
            }
            _ => None,
        }
    }
}

pub(super) struct Grid {
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    columns: u32,
    rows: u32,
    orientation: Orientation,
}

impl Grid {
    pub(super) fn new(
        (width, height): (u32, u32),
        (tile_width, tile_height): (u32, u32),
        (columns, rows): (u32, u32),
        orientation: Orientation,
    ) -> Option<Self> {
        // The full-frame conversion shares chroma between pairs of pixels.
        // Each tile and the clipped right/bottom edges must contain whole pairs.
        if [width, height, tile_width, tile_height]
            .into_iter()
            .any(|size| size == 0 || !size.is_multiple_of(2))
            || width.div_ceil(tile_width) != columns
            || height.div_ceil(tile_height) != rows
        {
            return None;
        }
        Some(Self {
            width,
            height,
            tile_width,
            tile_height,
            columns,
            rows,
            orientation,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_decode(
        &self,
        config: &HevcDecoderConfig,
        tiles: &[Cow<'_, [u8]>],
        rendition: Option<&ColorInfo>,
        backends: crate::backend::BackendSet<'_>,
        limits: &Limits,
        max_threads: Option<usize>,
        stop: &dyn Stop,
    ) -> Result<Option<DecodeOutput>> {
        let (out_width, out_height, band_count, band_height) =
            if self.orientation == Orientation::Identity {
                (self.width, self.height, self.rows, self.tile_height)
            } else {
                (self.height, self.width, self.columns, self.tile_width)
            };
        let bytes = u64::from(out_width) * u64::from(out_height) * 4;
        if limits.check_dimensions(out_width, out_height).is_err()
            || limits.check_memory(bytes).is_err()
        {
            // Let the regular path apply its limit checks in their usual order.
            return Ok(None);
        }
        let scratch = limits
            .max_memory_bytes
            .unwrap_or(u64::MAX)
            .saturating_sub(bytes);
        let workers = grid_tile_workers((self.tile_width, self.tile_height), scratch, max_threads)
            .min(tiles.len());
        let use_native = supports_native_backend(backends.first());
        let serial_native =
            workers == 1 && supports_serial_native_rotation(self.orientation, backends.first());
        if workers == 0
            || workers == 1
                && !serial_native
                && (use_native || !supports_serial_grid(self.orientation))
        {
            return Ok(None);
        }
        #[cfg(all(target_arch = "aarch64", target_os = "android"))]
        if workers == 1
            && scratch
                < crate::DecoderConfig::estimate_memory(
                    self.tile_width,
                    self.tile_height,
                    PixelLayout::Rgba8,
                )
        {
            return Ok(None);
        }
        let use_rotation_strips = self.orientation != Orientation::Identity
            && ((cfg!(target_arch = "wasm32") && workers >= 16)
                || (cfg!(all(target_arch = "aarch64", target_os = "android")) && !use_native));
        #[cfg(any(
            all(
                target_os = "macos",
                target_arch = "aarch64",
                feature = "backend-videotoolbox"
            ),
            all(
                any(target_arch = "x86_64", target_arch = "aarch64"),
                target_os = "android",
                feature = "backend-mediacodec"
            ),
            all(
                target_os = "windows",
                any(feature = "backend-mediafoundation", feature = "backend-d3d11va")
            )
        ))]
        let native_scratch = if use_native {
            let tile = crate::DecoderConfig::estimate_memory(
                self.tile_width,
                self.tile_height,
                PixelLayout::Rgba8,
            );
            // Serial conversion holds a single tile. The channel path can
            // also hold a queued tile and a tile completing readback.
            let reserved_tiles = if serial_native { 1 } else { 3 };
            let available = scratch.saturating_sub(tile.saturating_mul(reserved_tiles));
            if available < tile {
                return Ok(None);
            }
            available
        } else {
            0
        };

        let Some((full_range, matrix)) = rendition_color(rendition).or_else(|| sps_color(config))
        else {
            return Ok(None);
        };
        if matrix == 0 {
            return Ok(None);
        }

        #[cfg(all(
            feature = "backend-rust",
            not(feature = "forbid-software-backend"),
            any(
                target_arch = "wasm32",
                all(target_arch = "aarch64", target_os = "android"),
                all(
                    target_arch = "x86_64",
                    any(target_os = "linux", target_os = "windows", target_os = "android")
                )
            )
        ))]
        let row_placement = if use_native {
            None
        } else {
            RowPlacement::for_grid(self.orientation, workers).and_then(|(placement, minimum)| {
                let horizontal_tiles = match placement {
                    RowPlacement::Identity => self.columns,
                    #[cfg(any(target_arch = "x86_64", target_arch = "wasm32"))]
                    RowPlacement::Rotated(_) => self.rows,
                };
                let row_count = u64::from(out_height) * u64::from(horizontal_tiles);
                let row_bytes = row_count.saturating_mul(core::mem::size_of::<&mut [u8]>() as u64);
                let tile_bytes = (tiles.len() as u64)
                    .saturating_mul(core::mem::size_of::<TileRows<'_>>() as u64);
                let row_scratch = scratch.saturating_sub(row_bytes.saturating_add(tile_bytes));
                let row_workers = grid_tile_workers(
                    (self.tile_width, self.tile_height),
                    row_scratch,
                    max_threads,
                )
                .min(tiles.len());
                let fits = workers != 1
                    || row_scratch
                        >= crate::DecoderConfig::estimate_memory(
                            self.tile_width,
                            self.tile_height,
                            PixelLayout::Rgba8,
                        );
                (fits && row_workers >= minimum).then_some((placement, row_workers))
            })
        };
        #[cfg(all(
            feature = "backend-rust",
            not(feature = "forbid-software-backend"),
            any(
                target_arch = "wasm32",
                all(
                    target_arch = "x86_64",
                    any(target_os = "linux", target_os = "windows", target_os = "android")
                )
            )
        ))]
        if workers == 1 && row_placement.is_none() {
            return Ok(None);
        }

        let len = usize::try_from(bytes)
            .map_err(|_| at!(HeicError::LimitExceeded("packed grid size overflows usize")))?;
        let mut output =
            bytemuck::allocation::try_zeroed_vec(len).map_err(|()| at!(HeicError::OutOfMemory))?;
        let stride = out_width as usize * 4;
        let valid_tile = |index: usize, tile: &crate::hevc::DecodedFrame, width, height| {
            let chroma_samples = tile
                .c_stride()
                .saturating_mul(tile.height.div_ceil(2) as usize);
            tile.chroma_format == 1
                && tile.bit_depth == config.bit_depth_luma_minus8 + 8
                && tile.crop_left.is_multiple_of(2)
                && tile.crop_top.is_multiple_of(2)
                && (width..=self.tile_width).contains(&tile.cropped_width())
                && (height..=self.tile_height).contains(&tile.cropped_height())
                && tile.cb_plane.len() >= chroma_samples
                && tile.cr_plane.len() >= chroma_samples
                && (index != 0
                    || rendition.is_some()
                    || (tile.full_range, tile.matrix_coeffs) == (full_range, matrix))
        };
        #[cfg(all(
            feature = "backend-rust",
            not(feature = "forbid-software-backend"),
            any(
                target_arch = "wasm32",
                all(target_arch = "aarch64", target_os = "android"),
                all(
                    target_arch = "x86_64",
                    any(target_os = "linux", target_os = "windows", target_os = "android")
                )
            )
        ))]
        if let Some((placement, row_workers)) = row_placement {
            let tile_rows = self.split_tile_rows(&mut output, stride, tiles.len(), stop)?;
            let complete = match placement {
                #[cfg(any(target_arch = "x86_64", target_arch = "wasm32"))]
                RowPlacement::Rotated(token) => for_each_rust_tile_with::<_, false>(
                    tiles,
                    config,
                    row_workers,
                    stop,
                    Vec::new,
                    |scratch, index, tile| {
                        let mut rows = tile_rows[index]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        let width = rows.len();
                        let height = rows[0].len() / 4;
                        if !valid_tile(index, tile, width as u32, height as u32) {
                            return Ok(false);
                        }
                        convert_rotated_tile(
                            token,
                            tile,
                            self.orientation,
                            (full_range, matrix),
                            &mut rows,
                            scratch,
                        )?;
                        Ok(true)
                    },
                )?,
                RowPlacement::Identity => {
                    for_each_rust_tile::<true>(tiles, config, row_workers, stop, |index, tile| {
                        let mut rows = tile_rows[index]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        let width = (rows[0].len() / 4) as u32;
                        if !valid_tile(index, tile, width, rows.len() as u32) {
                            return Ok(false);
                        }
                        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
                        if width.is_multiple_of(8)
                            && rows.len().is_multiple_of(2)
                            && let Some(token) = X64V3Token::summon()
                        {
                            x86::convert_identity_tile(
                                token,
                                tile,
                                (full_range, matrix),
                                &mut rows,
                            );
                            return Ok(true);
                        }
                        #[cfg(all(target_arch = "aarch64", target_os = "android"))]
                        if width.is_multiple_of(8)
                            && rows.len().is_multiple_of(2)
                            && let Some(token) = NeonToken::summon()
                        {
                            super::parallel::neon::convert_disjoint_pairs(
                                token,
                                tile,
                                (full_range, matrix),
                                &mut rows,
                            );
                            return Ok(true);
                        }
                        convert_420_rgba_rows(
                            tile,
                            tile.crop_top,
                            (full_range, matrix),
                            false,
                            rows.iter_mut().map(|row| &mut **row),
                        );
                        Ok(true)
                    })?
                }
            };
            drop(tile_rows);
            return Ok(complete.then_some(DecodeOutput {
                data: output,
                width: out_width,
                height: out_height,
                layout: PixelLayout::Rgba8,
            }));
        }
        let mut remainder = output.as_mut_slice();
        let mut bands = Vec::with_capacity(band_count as usize);
        let band_index = |index| {
            if self.orientation == Orientation::Rotate270 {
                band_count - index - 1
            } else {
                index
            }
        };
        for band in 0..band_count {
            let rows = (out_height - band_index(band) * band_height).min(band_height);
            let (current, rest) = remainder.split_at_mut(rows as usize * stride);
            bands.push(Mutex::new(current));
            remainder = rest;
        }

        let place_tile = |scratch: Option<&mut Vec<u8>>,
                          index: usize,
                          tile: &crate::hevc::DecodedFrame|
         -> Result<bool> {
            let (col, row) = (index as u32 % self.columns, index as u32 / self.columns);
            let x = col * self.tile_width;
            let y = row * self.tile_height;
            let width = self.tile_width.min(self.width - x);
            let height = self.tile_height.min(self.height - y);
            if !valid_tile(index, tile, width, height) {
                // A nonstandard tile geometry or in-band SPS can change the
                // pixels the original ordered assembly would produce.
                return Ok(false);
            }

            if use_native && self.orientation == Orientation::Identity {
                let mut band = bands[row as usize]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let x_bytes = x as usize * 4;
                let width_bytes = width as usize * 4;
                super::parallel::convert_420_rgba_rows(
                    tile,
                    tile.crop_top,
                    (full_range, matrix),
                    false,
                    band.chunks_exact_mut(stride)
                        .map(|row| &mut row[x_bytes..x_bytes + width_bytes]),
                );
                return Ok(true);
            }

            // Keep the packed intermediate small when several workers rotate
            // tiles. Each strip occupies its own columns in the band.
            const ROTATION_STRIP_ROWS: u32 = 32;
            let strip_rows = if use_rotation_strips {
                height.min(ROTATION_STRIP_ROWS)
            } else {
                height
            };
            let len = width as usize * strip_rows as usize * 4;
            let mut fresh;
            let packed = if let Some(buffer) = scratch {
                if buffer.len() < len {
                    buffer
                        .try_reserve_exact(len - buffer.len())
                        .map_err(|_| at!(HeicError::OutOfMemory))?;
                    buffer.resize(len, 0);
                }
                &mut buffer[..len]
            } else {
                fresh = bytemuck::allocation::try_zeroed_vec(len)
                    .map_err(|()| at!(HeicError::OutOfMemory))?;
                &mut fresh
            };
            let format = &PixelFormat::RGBA8_SRGB;
            for strip in (0..height).step_by(strip_rows as usize) {
                let rows = (height - strip).min(strip_rows);
                let rgba = &mut packed[..width as usize * rows as usize * 4];
                convert_420_to_rgba(
                    tile,
                    tile.crop_top + strip,
                    width as usize,
                    (full_range, matrix),
                    false,
                    rgba,
                );

                let (band, dest_x, dest_width, dest_height) = match self.orientation {
                    Orientation::Rotate90 => (col, self.height - y - strip - rows, rows, width),
                    Orientation::Rotate270 => (band_index(col), y + strip, rows, width),
                    _ => (row, x, width, rows),
                };
                let mut band = bands[band as usize]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let source = PixelView::new(rgba, width, rows, width as usize * 4, format)
                    .map_err(|_| {
                        at!(HeicError::InvalidData(
                            "Invalid packed grid tile dimensions"
                        ))
                    })?;
                let mut dest = PixelViewMut::new(
                    &mut band[dest_x as usize * 4..],
                    dest_width,
                    dest_height,
                    stride,
                    format,
                )
                .map_err(|_| {
                    at!(HeicError::InvalidData(
                        "Invalid packed grid output dimensions"
                    ))
                })?;
                zenpixels_convert::orient::apply_orientation_into(
                    &source,
                    self.orientation,
                    &mut dest,
                )
                .map_err(|_| at!(HeicError::InvalidData("Packed grid tile placement failed")))?;
            }
            Ok(true)
        };
        #[cfg(any(
            all(
                target_os = "macos",
                target_arch = "aarch64",
                feature = "backend-videotoolbox"
            ),
            all(
                any(target_arch = "x86_64", target_arch = "aarch64"),
                target_os = "android",
                feature = "backend-mediacodec"
            ),
            all(
                target_os = "windows",
                any(feature = "backend-mediafoundation", feature = "backend-d3d11va")
            )
        ))]
        let native = if use_native {
            let place = |index: usize, tile: &crate::hevc::DecodedFrame, scratch: &mut Vec<u8>| {
                place_tile(Some(scratch), index, tile)
            };
            #[cfg(all(
                target_os = "android",
                target_arch = "x86_64",
                feature = "backend-mediacodec"
            ))]
            let partitions = dense_grid_split(tiles, workers).and_then(|split| {
                let capacity = crate::backend::mediacodec_grid_session_capacity(
                    config,
                    (self.tile_width, self.tile_height),
                    native_scratch,
                );
                if capacity < 2 {
                    return None;
                }
                let (first, second) = tiles.split_at(split);
                let pixels = u64::from(self.width) * u64::from(self.height);
                let [first, second, third] = if capacity >= 3 {
                    dense_grid_thirds(tiles, workers, pixels).unwrap_or([first, second, &[]])
                } else {
                    [first, second, &[]]
                };
                Some(([first, second, third], if third.is_empty() { 2 } else { 3 }))
            });
            #[cfg(all(
                target_os = "macos",
                target_arch = "aarch64",
                feature = "backend-videotoolbox"
            ))]
            // Each partition owns a decoder and places its completed tiles
            // directly in the shared output. Leave small grids on one session.
            let partitions = (workers >= 2
                && tiles.len() >= 8
                && native_scratch
                    >= crate::DecoderConfig::estimate_memory(
                        self.tile_width,
                        self.tile_height,
                        PixelLayout::Rgba8,
                    )
                    .saturating_mul(2))
            .then(|| {
                let split = tiles.len() / 2;
                let (first, second) = tiles.split_at(split);
                ([first, second, &[]], 2)
            });
            #[cfg(not(any(
                all(
                    target_os = "android",
                    target_arch = "x86_64",
                    feature = "backend-mediacodec"
                ),
                all(
                    target_os = "macos",
                    target_arch = "aarch64",
                    feature = "backend-videotoolbox"
                )
            )))]
            let partitions = None::<()>;

            Some(match partitions {
                #[cfg(any(
                    all(
                        target_os = "android",
                        target_arch = "x86_64",
                        feature = "backend-mediacodec"
                    ),
                    all(
                        target_os = "macos",
                        target_arch = "aarch64",
                        feature = "backend-videotoolbox"
                    )
                ))]
                Some((partitions, count)) => {
                    let decoded = Self::decode_native_partitions(
                        config,
                        &partitions[..count],
                        (self.tile_width, self.tile_height),
                        backends,
                        native_scratch,
                        stop,
                        place,
                    );
                    if cfg!(all(target_os = "macos", target_arch = "aarch64"))
                        && decoded.as_ref().is_err_and(|err| {
                            matches!(err.error(), HeicError::AllBackendsFailed { .. })
                        })
                    {
                        // Session limits can allow one decoder while rejecting
                        // concurrent decoders. The joined partitions have
                        // released their sessions. Retry using one decoder.
                        crate::error::check_stop(stop)?;
                        self.decode_native_tiles(
                            config,
                            tiles,
                            backends,
                            native_scratch,
                            stop,
                            place,
                        )?
                    } else {
                        decoded?
                    }
                }
                _ if serial_native => {
                    let mut decoder = crate::backend::TileDecoder::new(backends, tiles.len() > 1);
                    let mut tile_scratch = Vec::new();
                    let mut complete = true;
                    let decoded = decoder.for_each_tile(
                        config,
                        tiles,
                        (self.tile_width, self.tile_height),
                        native_scratch,
                        stop,
                        |index, tile| {
                            complete = place(index, &tile, &mut tile_scratch)?;
                            if !complete {
                                return Err(at!(HeicError::InvalidData(
                                    "Packed tile geometry rejected"
                                )));
                            }
                            Ok(())
                        },
                    );
                    if complete {
                        decoded?;
                    }
                    complete
                }
                _ => {
                    self.decode_native_tiles(config, tiles, backends, native_scratch, stop, place)?
                }
            })
        } else {
            None
        };
        #[cfg(not(any(
            all(
                target_os = "macos",
                target_arch = "aarch64",
                feature = "backend-videotoolbox"
            ),
            all(
                any(target_arch = "x86_64", target_arch = "aarch64"),
                target_os = "android",
                feature = "backend-mediacodec"
            ),
            all(
                target_os = "windows",
                any(feature = "backend-mediafoundation", feature = "backend-d3d11va")
            )
        )))]
        let native = None;
        #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
        let complete = {
            let reuse_packed_tile =
                use_rotation_strips || cfg!(all(target_arch = "x86_64", target_os = "windows"));
            if let Some(complete) = native {
                complete
            } else if reuse_packed_tile {
                for_each_rust_tile_with::<_, false>(
                    tiles,
                    config,
                    workers,
                    stop,
                    Vec::new,
                    |scratch, index, tile| place_tile(Some(scratch), index, tile),
                )?
            } else {
                for_each_rust_tile::<false>(tiles, config, workers, stop, |index, tile| {
                    place_tile(None, index, tile)
                })?
            }
        };
        #[cfg(not(all(feature = "backend-rust", not(feature = "forbid-software-backend"))))]
        let complete = {
            let _ = (&place_tile, use_rotation_strips, workers, stop);
            matches!(native, Some(true))
        };
        drop(bands);
        Ok(complete.then_some(DecodeOutput {
            data: output,
            width: out_width,
            height: out_height,
            layout: PixelLayout::Rgba8,
        }))
    }

    /// Overlap bounded native readback with conversion of the preceding tile.
    /// On MediaCodec, a finished tile can supply its planes to the next readback.
    #[cfg(any(
        all(
            target_os = "macos",
            target_arch = "aarch64",
            feature = "backend-videotoolbox"
        ),
        all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            target_os = "android",
            feature = "backend-mediacodec"
        ),
        all(
            target_os = "windows",
            any(feature = "backend-mediafoundation", feature = "backend-d3d11va")
        )
    ))]
    fn decode_native_tiles(
        &self,
        config: &HevcDecoderConfig,
        tiles: &[Cow<'_, [u8]>],
        backends: crate::backend::BackendSet<'_>,
        scratch: u64,
        stop: &dyn Stop,
        place: impl Fn(usize, &crate::hevc::DecodedFrame, &mut Vec<u8>) -> Result<bool> + Send,
    ) -> Result<bool> {
        std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            #[cfg(target_os = "android")]
            let (recycle, recycled) = std::sync::mpsc::sync_channel(1);
            let worker = scope.spawn(move || -> Result<bool> {
                let mut scratch = Vec::new();
                for (index, tile) in receive {
                    crate::error::check_stop(stop)?;
                    if !place(index, &tile, &mut scratch)? {
                        return Ok(false);
                    }
                    #[cfg(target_os = "android")]
                    let _ = recycle.try_send(tile);
                }
                Ok(true)
            });
            let decoder = crate::backend::TileDecoder::new(backends, tiles.len() > 1);
            #[cfg(target_os = "android")]
            let decoder = decoder.with_recycled_frames(recycled);
            let mut decoder = decoder;
            let decoded = decoder.for_each_tile(
                config,
                tiles,
                (self.tile_width, self.tile_height),
                scratch,
                stop,
                |index, tile| {
                    send.send((index, tile))
                        .map_err(|_| at!(HeicError::InvalidData("Packed tile conversion stopped")))
                },
            );
            drop(send);
            let complete = worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
            if complete {
                decoded?;
            }
            Ok(complete)
        })
    }

    #[cfg(any(
        all(
            target_os = "android",
            target_arch = "x86_64",
            feature = "backend-mediacodec"
        ),
        all(
            target_os = "macos",
            target_arch = "aarch64",
            feature = "backend-videotoolbox"
        )
    ))]
    fn decode_native_partitions(
        config: &HevcDecoderConfig,
        partitions: &[&[Cow<'_, [u8]>]],
        tile_size: (u32, u32),
        backends: crate::backend::BackendSet<'_>,
        scratch: u64,
        stop: &dyn Stop,
        place: impl Fn(usize, &crate::hevc::DecodedFrame, &mut Vec<u8>) -> Result<bool> + Sync,
    ) -> Result<bool> {
        use core::sync::atomic::{AtomicBool, Ordering};

        struct PartitionStop<'a> {
            caller: &'a dyn Stop,
            failed: AtomicBool,
        }

        impl Stop for PartitionStop<'_> {
            fn check(&self) -> core::result::Result<(), enough::StopReason> {
                self.caller.check()?;
                if self.failed.load(Ordering::Relaxed) {
                    return Err(enough::StopReason::Cancelled);
                }
                Ok(())
            }
        }

        let stop = PartitionStop {
            caller: stop,
            failed: AtomicBool::new(false),
        };
        let failure = Mutex::new(None);
        let decode_partition = |offset, tiles: &[Cow<'_, [u8]>]| {
            let decoder = crate::backend::TileDecoder::new(backends, true);
            #[cfg(target_os = "android")]
            let (recycle, recycled) = std::sync::mpsc::sync_channel(1);
            #[cfg(target_os = "android")]
            let decoder = decoder.with_recycled_frames(recycled);
            let mut decoder = decoder;
            let mut tile_scratch = Vec::new();
            let mut complete = true;
            let result = decoder.for_each_tile(
                config,
                tiles,
                tile_size,
                scratch / partitions.len() as u64,
                &stop,
                |index, tile| {
                    complete = place(offset + index, &tile, &mut tile_scratch)?;
                    if !complete {
                        return Err(at!(HeicError::InvalidData("Packed tile geometry rejected")));
                    }
                    #[cfg(target_os = "android")]
                    let _ = recycle.try_send(tile);
                    Ok(())
                },
            );
            let result = if complete {
                result.map(|()| true)
            } else {
                Ok(false)
            };
            // Only the first failed partition provides the returned result.
            if !matches!(result, Ok(true)) && !stop.failed.swap(true, Ordering::Relaxed) {
                *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            }
        };
        std::thread::scope(|scope| {
            let [first, remaining @ ..] = partitions else {
                unreachable!("native decode has at least two partitions");
            };
            let mut offset = first.len();
            for &partition in remaining {
                let start = offset;
                let decode_partition = &decode_partition;
                scope.spawn(move || decode_partition(start, partition));
                offset += partition.len();
            }
            decode_partition(0, first);
        });
        failure
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or(Ok(true))
    }

    #[cfg(any(
        target_arch = "wasm32",
        all(target_arch = "aarch64", target_os = "android"),
        all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "windows", target_os = "android")
        )
    ))]
    #[allow(dead_code)]
    fn split_tile_rows<'a>(
        &self,
        output: &'a mut [u8],
        stride: usize,
        tile_count: usize,
        stop: &dyn Stop,
    ) -> Result<Vec<TileRows<'a>>> {
        // Partition each row once so independently decoded tiles can write
        // disjoint regions without holding a shared row-band lock.
        let mut tile_rows = Vec::new();
        tile_rows
            .try_reserve_exact(tile_count)
            .map_err(|_| at!(HeicError::OutOfMemory))?;
        let rotated = self.orientation != Orientation::Identity;
        let clockwise = self.orientation == Orientation::Rotate90;
        let counterclockwise = self.orientation == Orientation::Rotate270;
        let (image_width, image_height, tile_width, tile_height) = if rotated {
            (self.height, self.width, self.tile_height, self.tile_width)
        } else {
            (self.width, self.height, self.tile_width, self.tile_height)
        };
        for index in 0..tile_count {
            if index.is_multiple_of(self.columns as usize) {
                crate::error::check_stop(stop)?;
            }
            let mut rows = Vec::new();
            let band = if rotated {
                index as u32 % self.columns
            } else {
                index as u32 / self.columns
            };
            let height = tile_height.min(image_height - band * tile_height);
            rows.try_reserve_exact(height as usize)
                .map_err(|_| at!(HeicError::OutOfMemory))?;
            tile_rows.push(Mutex::new(rows));
        }
        let columns = self.columns as usize;
        let height = tile_height as usize;
        let tile_bytes = tile_width as usize * 4;
        // A clockwise turn puts the clipped bottom row at the left edge.
        let first_width = if clockwise {
            (image_width - (self.rows - 1) * tile_width) as usize * 4
        } else {
            tile_bytes.min(image_width as usize * 4)
        };
        for (y, row) in output.chunks_exact_mut(stride).enumerate() {
            if y.is_multiple_of(64) {
                crate::error::check_stop(stop)?;
            }
            // A counterclockwise turn puts the clipped right column at the top.
            let band = if counterclockwise {
                (image_height as usize - 1 - y) / height
            } else {
                y / height
            };
            let (first, rest) = row.split_at_mut(first_width);
            for (column, pixels) in core::iter::once(first)
                .chain(rest.chunks_mut(tile_bytes))
                .enumerate()
            {
                let index = if clockwise {
                    (self.rows as usize - 1 - column) * columns + band
                } else if counterclockwise {
                    column * columns + band
                } else {
                    band * columns + column
                };
                tile_rows[index]
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(pixels);
            }
        }
        Ok(tile_rows)
    }
}

#[cfg(any(
    test,
    all(
        target_os = "android",
        target_arch = "x86_64",
        feature = "backend-mediacodec"
    )
))]
fn dense_grid_split(tiles: &[Cow<'_, [u8]>], workers: usize) -> Option<usize> {
    // Keep enough work in each session to amortize a second codec.
    if workers < 4 || tiles.len() < 8 {
        return None;
    }
    let total = tiles
        .iter()
        .fold(0u64, |sum, tile| sum.saturating_add(tile.len() as u64));
    // With eight available workers, two codec sessions can overlap on
    // smaller grids without competing for the four-worker path's CPU budget.
    let minimum_bytes = if workers >= 8 {
        512 * 1024
    } else {
        2 * 1024 * 1024
    };
    if total < minimum_bytes {
        return None;
    }
    // Every tile has some fixed reconstruction cost. Use payload size to
    // distribute the variable work while keeping each partition contiguous.
    let overhead = (total / tiles.len() as u64) / 2;
    let half = total.saturating_add(overhead * tiles.len() as u64) / 2;
    let mut accumulated = 0u64;
    let mut split = tiles.len().div_ceil(2);
    let mut best = u64::MAX;
    for (i, tile) in tiles.iter().enumerate().take(tiles.len() - 2) {
        accumulated = accumulated
            .saturating_add(tile.len() as u64)
            .saturating_add(overhead);
        let distance = accumulated.abs_diff(half);
        if i != 0 && distance < best {
            best = distance;
            split = i + 1;
        }
    }
    Some(split)
}

#[cfg(any(
    test,
    all(
        target_os = "android",
        target_arch = "x86_64",
        feature = "backend-mediacodec"
    )
))]
fn dense_grid_thirds<'a, 'b>(
    tiles: &'a [Cow<'b, [u8]>],
    workers: usize,
    pixels: u64,
) -> Option<[&'a [Cow<'b, [u8]>]; 3]> {
    // Each codec has its own startup and queued surfaces. A third one
    // pays off when a high-resolution grid keeps it busy for many tiles.
    if workers < 8 || tiles.len() < 128 || pixels < 48_000_000 {
        return None;
    }
    let payload = tiles
        .iter()
        .fold(0u64, |sum, tile| sum.saturating_add(tile.len() as u64));
    // Sparse pictures can have many tiles while still keeping two
    // sessions busy for too little time to amortize another startup.
    let overhead = payload / tiles.len() as u64;
    if payload < 8 * 1024 * 1024 || overhead < 48 * 1024 {
        return None;
    }

    let total = payload.saturating_add(overhead * tiles.len() as u64);
    let mut next = 0;
    let mut used = 0u64;
    let mut splits = [0; 2];
    for (part, split) in splits.iter_mut().enumerate() {
        let target = (total / 3) * (part as u64 + 1);
        let start = next;
        let end = tiles.len() - (2 - part) * 2;
        while next < end {
            let weight = (tiles[next].len() as u64).saturating_add(overhead);
            let with_tile = used.saturating_add(weight);
            if next >= start + 2 && with_tile.abs_diff(target) > used.abs_diff(target) {
                break;
            }
            used = with_tile;
            next += 1;
        }
        *split = next;
    }
    let [first, second] = splits;
    Some([&tiles[..first], &tiles[first..second], &tiles[second..]])
}

#[cfg(test)]
#[test]
fn dense_grid_thirds_require_enough_tiles_payload_and_workers() {
    let large = vec![0; 64 * 1024];
    let grid = vec![Cow::Borrowed(large.as_slice()); 192];
    assert!(dense_grid_thirds(&grid, 7, 48_000_000).is_none());
    assert!(dense_grid_thirds(&grid[..127], 8, 48_000_000).is_none());
    assert!(dense_grid_thirds(&grid, 8, 47_999_999).is_none());
    let sparse = vec![Cow::Borrowed(&large[..16 * 1024]); 192];
    assert!(dense_grid_thirds(&sparse, 8, 48_000_000).is_none());
    let low_density = vec![Cow::Borrowed(&large[..32 * 1024]); 480];
    assert!(dense_grid_thirds(&low_density, 120, 124_000_000).is_none());
    let parts = dense_grid_thirds(&grid, 8, 48_000_000).unwrap();
    assert_eq!(parts.map(<[_]>::len), [64; 3]);
}

#[cfg(all(
    test,
    target_os = "android",
    target_arch = "x86_64",
    feature = "backend-mediacodec"
))]
#[test]
fn parallel_mediacodec_partitions_deliver_exact_tiles() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use enough::Unstoppable;

    let container = crate::heif::parse(
        include_bytes!("../../testdata/apple-hdr/hdr-sample.heic"),
        &Unstoppable,
    )
    .unwrap();
    let image = container.primary_item().unwrap();
    let ids = container.get_item_references(image.id, crate::heif::FourCC::DIMG);
    let first = container.get_item(ids[0]).unwrap();
    let config = first.hevc_config.as_ref().unwrap();
    let size = first.dimensions.unwrap();
    // Refill both codec queues and reuse plane storage across tiles.
    let tiles: Vec<_> = ids
        .iter()
        .cycle()
        .take(18)
        .map(|&id| container.get_item_data(id).unwrap())
        .collect();
    let backends = crate::backend::BackendSet::new(&[Backend::MediaCodec]);
    let mut expected = Vec::new();
    crate::backend::TileDecoder::new(backends, true)
        .for_each_tile(config, &tiles, size, u64::MAX, &Unstoppable, |_, frame| {
            expected.push(frame);
            Ok(())
        })
        .unwrap();
    assert_eq!(expected.len(), tiles.len());

    for partitions in [
        &[&tiles[..9], &tiles[9..]][..],
        &[&tiles[..6], &tiles[6..12], &tiles[12..]][..],
    ] {
        let received = AtomicUsize::new(0);
        assert!(
            Grid::decode_native_partitions(
                config,
                partitions,
                size,
                backends,
                u64::MAX,
                &Unstoppable,
                |index, frame, _| {
                    for component in 0..3 {
                        assert_eq!(frame.plane(component), expected[index].plane(component));
                    }
                    received.fetch_add(1, Ordering::Relaxed);
                    Ok(true)
                },
            )
            .unwrap()
        );
        assert_eq!(received.into_inner(), tiles.len());

        let rejected = Grid::decode_native_partitions(
            config,
            partitions,
            size,
            backends,
            u64::MAX,
            &Unstoppable,
            |index, _, _| Ok(index != 0),
        )
        .unwrap();
        assert!(!rejected);
    }
}

#[cfg(test)]
#[test]
fn dense_grid_split_accounts_for_payload_and_workers() {
    let small = vec![0; 16 * 1024];
    let large = vec![0; 512 * 1024];
    let light: Vec<_> = (0..10).map(|_| Cow::Borrowed(small.as_slice())).collect();
    assert_eq!(dense_grid_split(&light, 4), None);
    assert_eq!(dense_grid_split(&light, 8), None);
    let medium = vec![0; 64 * 1024];
    let medium_grid = vec![Cow::Borrowed(medium.as_slice()); 8];
    assert_eq!(dense_grid_split(&medium_grid, 7), None);
    assert_eq!(dense_grid_split(&medium_grid, 8), Some(4));
    let heavy: Vec<_> = light
        .iter()
        .take(6)
        .cloned()
        .chain((0..4).map(|_| Cow::Borrowed(large.as_slice())))
        .collect();
    assert_eq!(dense_grid_split(&heavy, 3), None);
    assert_eq!(dense_grid_split(&heavy, 4), Some(7));
}

fn rendition_color(color: Option<&ColorInfo>) -> Option<(bool, u8)> {
    match color {
        Some(ColorInfo::Nclx {
            full_range,
            matrix_coefficients,
            ..
        }) => Some((*full_range, *matrix_coefficients as u8)),
        _ => None,
    }
}

fn sps_color(config: &HevcDecoderConfig) -> Option<(bool, u8)> {
    let nal = config
        .nal_units
        .iter()
        .rev()
        .filter_map(|bytes| bitstream::parse_single_nal(bytes).ok())
        .find(|unit| unit.nal_type == bitstream::NalType::SpsNut)?;
    let sps = params::parse_sps(&nal.payload).ok()?;
    Some((sps.video_full_range_flag, sps.matrix_coeffs))
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
#[test]
fn packed_grid_matches_full_frame_in_each_orientation() {
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows", target_os = "android")
    ))]
    for (columns, rows) in [(4, 2), (1, 8), (8, 1)] {
        assert_packed_grid_matches_full_frame(columns, rows, 8);
    }
    #[cfg(not(all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "windows", target_os = "android")
    )))]
    assert_packed_grid_matches_full_frame(2, 2, 4);
    #[cfg(all(target_arch = "aarch64", target_os = "android"))]
    assert_packed_grid_matches_full_frame(4, 4, 8);
    #[cfg(target_arch = "wasm32")]
    assert_packed_grid_matches_full_frame(6, 4, 24);
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
fn assert_packed_grid_matches_full_frame(columns: u32, rows: u32, workers: usize) {
    use crate::heif::{self, FourCC};
    use crate::hevc::{self, transforms::DecodedFrameTransformExt};
    use enough::Unstoppable;

    let container = heif::parse(
        include_bytes!("../../testdata/features/grid.heic"),
        &Unstoppable,
    )
    .unwrap();
    let item = container.primary_item().unwrap();
    let ids = container.get_item_references(item.id, FourCC::DIMG);
    assert_eq!(ids.len(), 4);
    let first = container.get_item(ids[0]).unwrap();
    let config = first.hevc_config.as_ref().unwrap();
    let (tile_width, tile_height) = first.dimensions.unwrap();
    let (width, height) = (columns * tile_width - 6, rows * tile_height - 10);
    let tiles: Vec<_> = ids
        .iter()
        .cycle()
        .take((columns * rows) as usize)
        .map(|&id| container.get_item_data(id).unwrap())
        .collect();
    let mut raster =
        hevc::DecodedFrame::with_params(width, height, config.bit_depth_luma_minus8 + 8, 1)
            .unwrap();
    for (index, tile) in tiles.iter().enumerate() {
        let tile = hevc::decode_with_config(config, tile).unwrap();
        if index == 0 {
            raster.full_range = tile.full_range;
            raster.matrix_coeffs = tile.matrix_coeffs;
        }
        super::blit_tile_to_grid(
            &mut raster,
            &tile,
            (
                (index as u32 % columns) * tile_width,
                (index as u32 / columns) * tile_height,
            ),
        );
    }
    super::apply_rendition_color(&container, &item, &mut raster);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .unwrap();
    let rendition = container.rendition_nclx(&item);
    for orientation in [
        Orientation::Identity,
        Orientation::Rotate90,
        Orientation::Rotate270,
    ] {
        #[cfg(target_arch = "wasm32")]
        if orientation == Orientation::Identity && workers == 24 {
            assert_eq!(
                matches!(
                    RowPlacement::for_grid(orientation, workers),
                    Some((RowPlacement::Identity, 24))
                ),
                Wasm128Token::summon().is_some()
            );
        }
        let grid = Grid::new(
            (width, height),
            (tile_width, tile_height),
            (columns, rows),
            orientation,
        )
        .unwrap();
        let output = pool
            .install(|| {
                grid.try_decode(
                    config,
                    &tiles,
                    rendition,
                    crate::backend::BackendSet::new(&[Backend::Rust]),
                    &super::DEFAULT_LIMITS,
                    Some(workers),
                    &Unstoppable,
                )
            })
            .unwrap()
            .expect("aligned 4:2:0 grid qualifies for packed decode");
        let (w, h, expected) = match orientation {
            Orientation::Rotate90 => (
                height,
                width,
                raster.rotate_90_cw(1).unwrap().to_rgba().unwrap(),
            ),
            Orientation::Rotate270 => (
                height,
                width,
                raster.rotate_270_cw(1).unwrap().to_rgba().unwrap(),
            ),
            _ => (width, height, raster.to_rgba().unwrap()),
        };
        assert_eq!((output.width, output.height), (w, h));
        assert!(output.data == expected, "{orientation:?}");

        #[cfg(all(target_arch = "aarch64", target_os = "android"))]
        assert!(supports_serial_grid(orientation));
        #[cfg(all(target_arch = "x86_64", target_os = "android"))]
        if X64V2Token::summon().is_some() {
            assert!(supports_serial_grid(orientation));
            let (placement, minimum) =
                RowPlacement::for_grid(orientation, 1).expect("SSE can place disjoint tile rows");
            assert_eq!(minimum, 1);
            assert_eq!(
                matches!(placement, RowPlacement::Identity),
                orientation == Orientation::Identity,
            );
        }
        if supports_serial_grid(orientation) {
            let decode = |limits| {
                grid.try_decode(
                    config,
                    &tiles,
                    rendition,
                    crate::backend::BackendSet::new(&[Backend::Rust]),
                    limits,
                    Some(1),
                    &Unstoppable,
                )
                .unwrap()
            };
            let serial = decode(&super::DEFAULT_LIMITS).expect("one worker can place packed tiles");
            assert_eq!((serial.width, serial.height), (w, h));
            assert!(serial.data == expected, "{orientation:?}, one worker");

            let output_only_limit = Limits {
                max_memory_bytes: Some(u64::from(w) * u64::from(h) * 4),
                ..Limits::default()
            };
            assert!(decode(&output_only_limit).is_none());
        }
    }
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
#[test]
fn primary_rgba_request_uses_packed_grid() {
    assert_packed_grid_matches_frame(Backend::Rust);
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend"),
    target_arch = "wasm32",
    target_feature = "simd128"
))]
#[test]
fn wasm_packed_rotation_matches_frame_over_multiple_strips() {
    use crate::hevc::{DecodedFrame, transforms::DecodedFrameTransformExt};

    let (width, height) = (70, 134);
    let mut tile = DecodedFrame::with_params(width, height, 10, 1).unwrap();
    tile.full_range = true;
    tile.matrix_coeffs = 1;
    for (plane, step) in [
        (&mut tile.y_plane, 47),
        (&mut tile.cb_plane, 71),
        (&mut tile.cr_plane, 131),
    ] {
        for (index, sample) in plane.iter_mut().enumerate() {
            *sample = ((index * step + 319) & 1023) as u16;
        }
    }

    let token = Wasm128Token::summon().unwrap();
    let mut scratch = Vec::new();
    for (orientation, expected) in [
        (
            Orientation::Rotate90,
            tile.rotate_90_cw(1).unwrap().to_rgba().unwrap(),
        ),
        (
            Orientation::Rotate270,
            tile.rotate_270_cw(1).unwrap().to_rgba().unwrap(),
        ),
    ] {
        let mut output = vec![0; expected.len()];
        let mut rows: Vec<_> = output.chunks_exact_mut(height as usize * 4).collect();
        convert_rotated_tile(
            token,
            &tile,
            orientation,
            (true, 1),
            &mut rows,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(output, expected, "{orientation:?}");
    }
}

#[cfg(all(
    test,
    target_os = "macos",
    target_arch = "aarch64",
    feature = "backend-videotoolbox"
))]
#[test]
fn videotoolbox_primary_rgba_request_uses_packed_grid() {
    assert_packed_grid_matches_frame(Backend::VideoToolbox);
}

#[cfg(all(
    test,
    target_os = "macos",
    target_arch = "aarch64",
    feature = "backend-videotoolbox"
))]
#[test]
fn videotoolbox_partitions_preserve_tile_indices_and_samples() {
    use core::sync::atomic::{AtomicU16, Ordering};
    use enough::Unstoppable;

    let data = include_bytes!("../../testdata/apple-hdr/hdr-sample.heic");
    let container = crate::heif::parse(data, &Unstoppable).unwrap();
    let primary = container.primary_item().unwrap();
    let references = container.get_item_references(primary.id, crate::heif::FourCC::DIMG);
    let first_tile = container.get_item(references[0]).unwrap();
    let decoder_config = first_tile.hevc_config.as_ref().unwrap();
    let (width, height) = first_tile.dimensions.unwrap();
    let tiles: Vec<_> = references
        .iter()
        .cycle()
        .take(8)
        .map(|&id| container.get_item_data(id).unwrap())
        .collect();
    let order = [Backend::VideoToolbox];
    let backends = crate::backend::BackendSet::new(&order);
    let mut decoder = crate::backend::TileDecoder::new(backends, true);
    let mut expected = Vec::new();
    decoder
        .for_each_tile(
            decoder_config,
            &tiles,
            (width, height),
            u64::MAX,
            &Unstoppable,
            |_, tile| {
                expected.push(tile);
                Ok(())
            },
        )
        .unwrap();
    drop(decoder);
    let (first, second) = tiles.split_at(4);
    let seen = AtomicU16::new(0);
    assert!(
        Grid::decode_native_partitions(
            decoder_config,
            &[first, second],
            (width, height),
            backends,
            u64::MAX,
            &Unstoppable,
            |index, tile, _| {
                let bit = 1 << index;
                assert_eq!(seen.fetch_or(bit, Ordering::Relaxed) & bit, 0);
                let reference = &expected[index];
                assert_eq!(tile.y_plane, reference.y_plane);
                assert_eq!(tile.cb_plane, reference.cb_plane);
                assert_eq!(tile.cr_plane, reference.cr_plane);
                Ok(true)
            },
        )
        .unwrap()
    );
    assert_eq!(seen.into_inner(), 0xff);
    assert!(
        !Grid::decode_native_partitions(
            decoder_config,
            &[first, second],
            (width, height),
            backends,
            u64::MAX,
            &Unstoppable,
            |index, _, _| Ok(index != 0),
        )
        .unwrap()
    );
}

#[cfg(all(
    test,
    all(
        any(target_arch = "x86_64", target_arch = "aarch64"),
        target_os = "android",
        feature = "backend-mediacodec"
    )
))]
#[test]
fn mediacodec_primary_rgba_request_uses_packed_grid() {
    assert_packed_grid_matches_frame(Backend::MediaCodec);
}

#[cfg(all(test, target_os = "windows", feature = "backend-mediafoundation"))]
#[test]
fn mediafoundation_primary_rgba_request_uses_packed_grid() {
    if std::env::var_os("HEIC_REQUIRE_MF_HEVC").as_deref() == Some(std::ffi::OsStr::new("1")) {
        assert_packed_grid_matches_frame(Backend::MediaFoundation);
    }
}

#[cfg(all(test, target_os = "windows", feature = "backend-d3d11va"))]
#[test]
fn d3d11va_primary_rgba_request_uses_packed_grid() {
    if std::env::var_os("HEIC_D3D11VA_HW").is_some() {
        assert_packed_grid_matches_frame(Backend::D3d11va);
    }
}

#[cfg(all(
    test,
    any(
        all(feature = "backend-rust", not(feature = "forbid-software-backend")),
        all(
            target_os = "macos",
            target_arch = "aarch64",
            feature = "backend-videotoolbox"
        ),
        all(
            target_os = "windows",
            any(feature = "backend-mediafoundation", feature = "backend-d3d11va")
        ),
        all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            target_os = "android",
            feature = "backend-mediacodec"
        )
    )
))]
fn assert_packed_grid_matches_frame(backend: Backend) {
    use enough::Unstoppable;

    let data = include_bytes!("../../testdata/apple-hdr/hdr-sample.heic");
    let pulse = how_far::StopOnly::borrowed(&Unstoppable);
    let order = [backend];
    let backends = crate::backend::BackendSet::new(&order);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let decoded = pool
        .install(|| {
            super::decode_primary_pulse(
                data,
                None,
                &pulse,
                Some(2),
                backends,
                true,
                Some(PixelLayout::Rgba8),
            )
        })
        .unwrap();
    let super::DecodedPrimary::Packed(packed) = decoded else {
        panic!("the HDR image grid must qualify for packed decode");
    };
    let frame = super::decode_to_frame_pulse(data, None, &pulse, Some(1), backends, true).unwrap();
    assert_eq!((packed.width, packed.height), (1512, 850));
    assert!(packed.data == frame.to_rgba().unwrap());
}
