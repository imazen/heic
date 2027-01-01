//! Assemble aligned 4:2:0 grids in their final quarter-turn orientation.

use alloc::{borrow::Cow, vec::Vec};
use std::sync::{Mutex, PoisonError};

use enough::Stop;
use whereat::{ResultAtExt, at};

use crate::backend::TileDecoder;
use crate::heif::HevcDecoderConfig;
use crate::hevc::{DecodedFrame, transforms::orient_plane_into};
use crate::{HeicError, Limits, Result};

#[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
use super::parallel::for_each_rust_tile;
use super::parallel::grid_tile_workers;

pub(super) struct Grid {
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    columns: u32,
    clockwise: bool,
}

type PlaceTile<'a> = dyn Fn(usize, &DecodedFrame) -> Result<bool> + Sync + 'a;

struct Band<'a> {
    y: &'a mut [u16],
    cb: &'a mut [u16],
    cr: &'a mut [u16],
}

impl Grid {
    pub(super) fn new(
        (width, height): (u32, u32),
        (tile_width, tile_height): (u32, u32),
        (columns, rows): (u32, u32),
        clockwise: bool,
    ) -> Option<Self> {
        // Each tile must contribute whole chroma samples, including along
        // the cropped right and bottom borders.
        if [width, height, tile_width, tile_height]
            .into_iter()
            .all(|size| size > 0 && size.is_multiple_of(2))
            && width.div_ceil(tile_width) == columns
            && height.div_ceil(tile_height) == rows
        {
            Some(Self {
                width,
                height,
                tile_width,
                tile_height,
                columns,
                clockwise,
            })
        } else {
            None
        }
    }

    pub(super) fn try_decode(
        &self,
        config: &HevcDecoderConfig,
        data: &[Cow<'_, [u8]>],
        backends: crate::backend::BackendSet<'_>,
        limits: &Limits,
        max_threads: Option<usize>,
        stop: &dyn Stop,
    ) -> Result<Option<DecodedFrame>> {
        let resident = u64::from(self.width) * u64::from(self.height) * 3;
        let scratch = limits
            .max_memory_bytes
            .unwrap_or(u64::MAX)
            .saturating_sub(resident);
        let tile_size = (self.tile_width, self.tile_height);
        let workers = grid_tile_workers(tile_size, scratch, max_threads).min(data.len());
        let serial_rust = super::supports_serial_rust_rotation(backends)
            && max_threads == Some(1)
            && scratch
                >= crate::DecoderConfig::estimate_memory(
                    self.tile_width,
                    self.tile_height,
                    crate::PixelLayout::Rgba8,
                );
        if resident < 3 * 1024 * 1024
            || (workers == 1 && !cfg!(target_arch = "wasm32") && !serial_rust)
        {
            return Ok(None);
        }

        let mut decoder = TileDecoder::new(backends, data.len() > 1);
        self.assemble(config.bit_depth_luma_minus8 + 8, |place| {
            #[cfg(all(feature = "backend-rust", not(feature = "forbid-software-backend")))]
            if decoder.uses_rust() {
                return for_each_rust_tile::<false>(data, config, workers, stop, place);
            }
            let mut complete = true;
            decoder.for_each_tile(config, data, tile_size, scratch, stop, |index, tile| {
                if complete {
                    complete = place(index, &tile)?;
                }
                Ok(())
            })?;
            Ok(complete)
        })
    }

    fn assemble(
        &self,
        bit_depth: u8,
        decode_tiles: impl FnOnce(&PlaceTile<'_>) -> Result<bool>,
    ) -> Result<Option<DecodedFrame>> {
        let mut output = DecodedFrame::with_params(self.height, self.width, bit_depth, 1)
            .map_err(crate::error::at_core)?;
        // Each source tile column becomes a contiguous band of output rows.
        // Workers may transpose into different bands at the same time.
        let mut bands = Vec::with_capacity(self.columns as usize);
        let mut y = output.y_plane.as_mut_slice();
        let mut cb = output.cb_plane.as_mut_slice();
        let mut cr = output.cr_plane.as_mut_slice();
        for band in 0..self.columns {
            let column = self.output_band(band);
            let width = (self.width - column * self.tile_width).min(self.tile_width) as usize;
            let len = width * self.height as usize;
            let (band_y, rest_y) = y.split_at_mut(len);
            let (band_cb, rest_cb) = cb.split_at_mut(len / 4);
            let (band_cr, rest_cr) = cr.split_at_mut(len / 4);
            bands.push(Mutex::new(Band {
                y: band_y,
                cb: band_cb,
                cr: band_cr,
            }));
            y = rest_y;
            cb = rest_cb;
            cr = rest_cr;
        }

        let color = Mutex::new(None);
        let complete = decode_tiles(&|index, tile| {
            let (column, row) = (index as u32 % self.columns, index as u32 / self.columns);
            let x = column * self.tile_width;
            let y = row * self.tile_height;
            let w = (self.width - x).min(self.tile_width);
            let h = (self.height - y).min(self.tile_height);
            let chroma_samples = tile
                .c_stride()
                .saturating_mul(tile.height.div_ceil(2) as usize);
            if tile.bit_depth != bit_depth
                || tile.chroma_format != 1
                || tile.cb_plane.len() < chroma_samples
                || tile.cr_plane.len() < chroma_samples
                || !(w..=self.tile_width).contains(&tile.cropped_width())
                || !(h..=self.tile_height).contains(&tile.cropped_height())
            {
                // A nonstandard tile can leave holes or overlap another tile.
                return Ok(false);
            }

            let out_x = if self.clockwise {
                self.height - y - h
            } else {
                y
            } as usize;
            let mut band = bands[self.output_band(column) as usize]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            band.place(self, tile, out_x, w, h)?;
            if index == 0 {
                *color.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some((tile.full_range, tile.matrix_coeffs));
            }
            Ok(true)
        })?;
        if !complete {
            return Ok(None);
        }
        let (full_range, matrix_coeffs) = color
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .ok_or_else(|| at!(HeicError::InvalidData("Missing first grid tile")))?;
        output.full_range = full_range;
        output.matrix_coeffs = matrix_coeffs;
        output.deblock_flags = Vec::new();
        output.deblock_stride = 0;
        output.qp_map = Vec::new();
        Ok(Some(output))
    }

    fn output_band(&self, column: u32) -> u32 {
        if self.clockwise {
            column
        } else {
            self.columns - 1 - column
        }
    }
}

impl Band<'_> {
    fn place(
        &mut self,
        grid: &Grid,
        tile: &DecodedFrame,
        x: usize,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let y_stride = tile.y_stride();
        let c_stride = tile.c_stride();
        let src_left = tile.crop_left as usize;
        let src_top = tile.crop_top as usize;
        let luma_start = src_top * y_stride + src_left;
        let chroma_start = src_top / 2 * c_stride + src_left / 2;
        orient_plane_into(
            &tile.y_plane[luma_start..],
            &mut self.y[x..],
            width,
            height,
            y_stride,
            grid.height as usize,
            grid.clockwise,
        )
        .map_err(crate::error::hevc_at)
        .at()?;
        for (src, dst) in [
            (&tile.cb_plane, &mut self.cb),
            (&tile.cr_plane, &mut self.cr),
        ] {
            orient_plane_into(
                &src[chroma_start..],
                &mut dst[x / 2..],
                width / 2,
                height / 2,
                c_stride,
                grid.height as usize / 2,
                grid.clockwise,
            )
            .map_err(crate::error::hevc_at)
            .at()?;
        }
        Ok(())
    }
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
#[test]
fn rotating_grid_tiles_matches_rotating_the_assembled_frame() {
    use crate::heif::{self, FourCC};
    use crate::hevc::transforms::DecodedFrameTransformExt;
    use enough::Unstoppable;

    let container = heif::parse(
        include_bytes!("../../testdata/features/grid.heic"),
        &Unstoppable,
    )
    .unwrap();
    let grid = container.primary_item().unwrap();
    let ids = container.get_item_references(grid.id, FourCC::DIMG);
    assert_eq!(ids.len(), 4);
    let first_tile = container.get_item(ids[0]).unwrap();
    let config = first_tile.hevc_config.as_ref().unwrap();
    let (tile_width, tile_height) = first_tile.dimensions.unwrap();
    let width = tile_width * 2 - 6;
    let height = tile_height * 2 - 10;
    let depth = config.bit_depth_luma_minus8 + 8;
    let tiles: Vec<_> = ids
        .iter()
        .map(|&id| container.get_item_data(id).unwrap())
        .collect();
    let mut raster = DecodedFrame::with_params(width, height, depth, 1).unwrap();
    for (index, tile) in tiles.iter().enumerate() {
        let tile = crate::hevc::decode_with_config(config, tile).unwrap();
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

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    for clockwise in [true, false] {
        let grid = Grid::new(
            (width, height),
            (tile_width, tile_height),
            (2, 2),
            clockwise,
        )
        .unwrap();
        let expected = if clockwise {
            raster.rotate_90_cw(1)
        } else {
            raster.rotate_270_cw(1)
        }
        .unwrap();
        for workers in [1, 2] {
            let actual = pool
                .install(|| {
                    grid.assemble(depth, |place| {
                        for_each_rust_tile::<false>(&tiles, config, workers, &Unstoppable, place)
                    })
                })
                .unwrap()
                .unwrap();
            assert_eq!((actual.width, actual.height), (height, width));
            assert_eq!(actual.full_range, expected.full_range);
            assert_eq!(actual.matrix_coeffs, expected.matrix_coeffs);
            assert!(actual.y_plane == expected.y_plane);
            assert!(actual.cb_plane == expected.cb_plane);
            assert!(actual.cr_plane == expected.cr_plane);
        }
    }
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend"),
    target_arch = "x86_64",
    target_os = "linux"
))]
#[test]
fn serial_rotation_uses_the_rotated_grid_with_room_for_a_tile() {
    use crate::backend::BackendSet;
    use crate::heif::{self, FourCC};
    use crate::hevc::transforms::DecodedFrameTransformExt;
    use crate::{Backend, DecoderConfig};
    use enough::Unstoppable;

    let bytes = include_bytes!("../../testdata/apple-hdr/hdr-sample.heic");
    let container = heif::parse(bytes, &Unstoppable).unwrap();
    let grid = container.base_rendition_item().unwrap();
    let ids = container.get_item_references(grid.id, FourCC::DIMG);
    let first = container.get_item(ids[0]).unwrap();
    let config = first.hevc_config.as_ref().unwrap();
    let (tile_width, tile_height) = first.dimensions.unwrap();
    let inputs = ids
        .iter()
        .map(|&id| container.get_item_data(id).unwrap())
        .collect::<Vec<_>>();
    let decode = DecoderConfig::new().with_backend(Backend::Rust);
    let raster = decode
        .decode_request(bytes)
        .with_max_threads(1)
        .with_apply_orientation(false)
        .decode_yuv()
        .unwrap();
    let width = raster.cropped_width();
    let height = raster.cropped_height();
    let columns = width.div_ceil(tile_width);
    let rows = height.div_ceil(tile_height);
    assert_eq!(inputs.len(), (columns * rows) as usize);
    let backends = BackendSet::new(&[Backend::Rust]);
    for clockwise in [true, false] {
        let rotated = Grid::new(
            (width, height),
            (tile_width, tile_height),
            (columns, rows),
            clockwise,
        )
        .unwrap();
        let expected = if clockwise {
            raster.rotate_90_cw(1)
        } else {
            raster.rotate_270_cw(1)
        }
        .unwrap();
        let actual = rotated
            .try_decode(
                config,
                &inputs,
                backends,
                &Limits::default(),
                Some(1),
                &Unstoppable,
            )
            .unwrap()
            .expect("eligible single-worker rotation must assemble the grid");
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
        assert!(actual.y_plane == expected.y_plane);
        assert!(actual.cb_plane == expected.cb_plane);
        assert!(actual.cr_plane == expected.cr_plane);

        let output_only = Limits {
            max_memory_bytes: Some(u64::from(width) * u64::from(height) * 3),
            ..Limits::default()
        };
        assert!(
            rotated
                .try_decode(
                    config,
                    &inputs,
                    backends,
                    &output_only,
                    Some(1),
                    &Unstoppable
                )
                .unwrap()
                .is_none()
        );
    }
}
