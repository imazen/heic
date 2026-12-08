//! Convert opaque, aligned 4:2:0 tiles directly into the packed output.

use alloc::{borrow::Cow, vec::Vec};
use std::sync::{Mutex, PoisonError};

use enough::Stop;
use whereat::at;
use zenpixels::{Orientation, PixelFormat, PixelView, PixelViewMut};

use super::parallel::{convert_420_to_rgba, for_each_rust_tile, grid_tile_workers};
use crate::heif::{ColorInfo, HevcDecoderConfig, Transform};
use crate::hevc::{bitstream, params};
use crate::{DecodeOutput, HeicError, Limits, PixelLayout, Result};

pub(super) fn orientation(transforms: &[Transform], apply: bool) -> Option<Orientation> {
    match transforms {
        [] => Some(Orientation::Identity),
        [Transform::Rotation(_)] if !apply => Some(Orientation::Identity),
        [Transform::Rotation(rotation)] if rotation.angle == 0 => Some(Orientation::Identity),
        // Wasm quarter-turns use the planar SIMD transpose.
        #[cfg(not(target_arch = "wasm32"))]
        [Transform::Rotation(rotation)] if rotation.angle == 90 => Some(Orientation::Rotate90),
        #[cfg(not(target_arch = "wasm32"))]
        [Transform::Rotation(rotation)] if rotation.angle == 270 => Some(Orientation::Rotate270),
        _ => None,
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

    pub(super) fn try_decode(
        &self,
        config: &HevcDecoderConfig,
        tiles: &[Cow<'_, [u8]>],
        rendition: Option<&ColorInfo>,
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
        if workers < 2 {
            return Ok(None);
        }

        let Some((full_range, matrix)) = rendition_color(rendition).or_else(|| sps_color(config))
        else {
            return Ok(None);
        };
        if matrix == 0 {
            return Ok(None);
        }

        let len = usize::try_from(bytes)
            .map_err(|_| at!(HeicError::LimitExceeded("packed grid size overflows usize")))?;
        let mut output =
            bytemuck::allocation::try_zeroed_vec(len).map_err(|()| at!(HeicError::OutOfMemory))?;
        let stride = out_width as usize * 4;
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

        let complete = for_each_rust_tile(tiles, config, workers, stop, |index, tile| {
            let (col, row) = (index as u32 % self.columns, index as u32 / self.columns);
            let x = col * self.tile_width;
            let y = row * self.tile_height;
            let width = self.tile_width.min(self.width - x);
            let height = self.tile_height.min(self.height - y);
            let chroma_samples = tile
                .c_stride()
                .saturating_mul(tile.height.div_ceil(2) as usize);
            if tile.chroma_format != 1
                || tile.bit_depth != config.bit_depth_luma_minus8 + 8
                || !tile.crop_left.is_multiple_of(2)
                || !tile.crop_top.is_multiple_of(2)
                || !(width..=self.tile_width).contains(&tile.cropped_width())
                || !(height..=self.tile_height).contains(&tile.cropped_height())
                || tile.cb_plane.len() < chroma_samples
                || tile.cr_plane.len() < chroma_samples
                || (index == 0
                    && rendition.is_none()
                    && (tile.full_range, tile.matrix_coeffs) != (full_range, matrix))
            {
                // A nonstandard tile geometry or in-band SPS can change the
                // pixels the original ordered assembly would produce.
                return Ok(false);
            }

            let mut packed =
                bytemuck::allocation::try_zeroed_vec(width as usize * height as usize * 4)
                    .map_err(|()| at!(HeicError::OutOfMemory))?;
            convert_420_to_rgba(
                tile,
                tile.crop_top,
                width as usize,
                (full_range, matrix),
                false,
                &mut packed,
            );

            let (band, dest_x, dest_width, dest_height) = match self.orientation {
                Orientation::Rotate90 => (col, self.height - y - height, height, width),
                Orientation::Rotate270 => (band_index(col), y, height, width),
                _ => (row, x, width, height),
            };
            let mut band = bands[band as usize]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let format = &PixelFormat::RGBA8_SRGB;
            let source = PixelView::new(&packed, width, height, width as usize * 4, format)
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
            zenpixels_convert::orient::apply_orientation_into(&source, self.orientation, &mut dest)
                .map_err(|_| at!(HeicError::InvalidData("Packed grid tile placement failed")))?;
            Ok(true)
        })?;
        drop(bands);
        Ok(complete.then_some(DecodeOutput {
            data: output,
            width: out_width,
            height: out_height,
            layout: PixelLayout::Rgba8,
        }))
    }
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

#[cfg(test)]
#[test]
fn packed_grid_matches_full_frame_in_each_orientation() {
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
    let (width, height) = (2 * tile_width - 6, 2 * tile_height - 10);
    let tiles: Vec<_> = ids
        .iter()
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
                (index % 2) as u32 * tile_width,
                (index / 2) as u32 * tile_height,
            ),
        );
    }
    super::apply_rendition_color(&container, &item, &mut raster);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let rendition = container.rendition_nclx(&item);
    for orientation in [
        Orientation::Identity,
        Orientation::Rotate90,
        Orientation::Rotate270,
    ] {
        let grid = Grid::new(
            (width, height),
            (tile_width, tile_height),
            (2, 2),
            orientation,
        )
        .unwrap();
        let output = pool
            .install(|| {
                grid.try_decode(
                    config,
                    &tiles,
                    rendition,
                    &super::DEFAULT_LIMITS,
                    Some(2),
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
    }
}

#[cfg(test)]
#[test]
fn primary_rgba_request_uses_packed_grid() {
    use crate::Backend;
    use enough::Unstoppable;

    let data = include_bytes!("../../testdata/apple-hdr/hdr-sample.heic");
    let pulse = how_far::StopOnly::borrowed(&Unstoppable);
    let backends = &[Backend::Rust];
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
