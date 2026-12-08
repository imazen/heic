//! Spatial transforms: rotation and mirror operations on decoded frames.
//!
//! Implemented as an extension trait on [`DecodedFrame`] because the type now
//! lives in the `heic-core` crate and Rust's coherence rules forbid inherent
//! impls on foreign types. Callers that previously wrote `frame.rotate_90_cw(1)`
//! continue to work — `DecodedFrameTransformExt` is imported alongside
//! `DecodedFrame` in `crate::hevc::mod` so method-syntax resolution picks it
//! up automatically.

use alloc::vec::Vec;

use super::DecodedFrame;

use super::Result;
use crate::error::HevcError;
use whereat::at;

#[cfg(all(feature = "fast-transpose", target_arch = "wasm32"))]
use archmage::prelude::*;

/// Spatial-transform methods (`mirror_*`, `rotate_*`) on a [`DecodedFrame`].
///
/// Implemented for `DecodedFrame` directly; consumers reach the methods via
/// the usual `frame.rotate_180()?` syntax once the trait is in scope.
pub trait DecodedFrameTransformExt: Sized {
    /// Rotate the frame 90° clockwise, returning a new frame.
    fn rotate_90_cw(&self, workers: usize) -> Result<Self>;
    /// Rotate the frame 180°.
    fn rotate_180(&self) -> Result<Self>;
    /// Rotate the frame 270° clockwise (= 90° counter-clockwise).
    fn rotate_270_cw(&self, workers: usize) -> Result<Self>;
    /// Mirror the frame horizontally (left ↔ right).
    fn mirror_horizontal(&self) -> Result<Self>;
    /// Mirror the frame vertically (top ↔ bottom).
    fn mirror_vertical(&self) -> Result<Self>;
}

impl DecodedFrameTransformExt for DecodedFrame {
    /// Rotate the frame 90° clockwise, returning a new frame.
    ///
    /// Output dimensions are swapped: `(width, height)` becomes `(height, width)`.
    /// Crop offsets are transformed accordingly.
    fn rotate_90_cw(&self, workers: usize) -> Result<Self> {
        rotate_quarter::<true>(self, workers)
    }

    /// Rotate the frame 180°, returning a new frame.
    ///
    /// Dimensions remain the same. Crop offsets are swapped (left↔right, top↔bottom).
    fn rotate_180(&self) -> Result<Self> {
        let w = self.width;
        let h = self.height;

        // Rotate luma: dst(dx, dy) = src(w-1-dx, h-1-dy)
        let mut y_plane =
            try_vec![0u16; (w * h) as usize].map_err(|_| at!(HevcError::AllocationFailed))?;
        for dy in 0..h {
            for dx in 0..w {
                y_plane[(dy * w + dx) as usize] =
                    self.y_plane[((h - 1 - dy) * w + (w - 1 - dx)) as usize];
            }
        }

        // Rotate alpha plane
        let alpha_plane = transform_alpha(self, |x, y, w, h| (w - 1 - x, h - 1 - y))?;

        // Rotate chroma planes
        let (cw, ch) = self.chroma_dims();
        let (cb_plane, cr_plane) = if cw > 0 && ch > 0 {
            let csz = (cw * ch) as usize;
            let mut cb = try_vec![0u16; csz].map_err(|_| at!(HevcError::AllocationFailed))?;
            let mut cr = try_vec![0u16; csz].map_err(|_| at!(HevcError::AllocationFailed))?;
            for dy in 0..ch {
                for dx in 0..cw {
                    let si = (ch - 1 - dy) as usize * cw as usize + (cw - 1 - dx) as usize;
                    let di = dy as usize * cw as usize + dx as usize;
                    if si < self.cb_plane.len() {
                        cb[di] = self.cb_plane[si];
                        cr[di] = self.cr_plane[si];
                    }
                }
            }
            (cb, cr)
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Self {
            width: w,
            height: h,
            y_plane,
            cb_plane,
            cr_plane,
            bit_depth: self.bit_depth,
            chroma_format: self.chroma_format,
            crop_left: self.crop_right,
            crop_right: self.crop_left,
            crop_top: self.crop_bottom,
            crop_bottom: self.crop_top,
            deblock_flags: Vec::new(),
            deblock_stride: 0,
            qp_map: Vec::new(),
            alpha_plane,
            alpha_bit_depth: self.alpha_bit_depth,
            full_range: self.full_range,
            matrix_coeffs: self.matrix_coeffs,
            color_primaries: self.color_primaries,
            transfer_characteristics: self.transfer_characteristics,
        })
    }

    /// Rotate the frame 270° clockwise (= 90° counter-clockwise), returning a new frame.
    ///
    /// Output dimensions are swapped: `(width, height)` becomes `(height, width)`.
    /// Crop offsets are transformed accordingly.
    fn rotate_270_cw(&self, workers: usize) -> Result<Self> {
        rotate_quarter::<false>(self, workers)
    }

    /// Mirror the frame about the vertical axis (left-right flip), returning a new frame.
    ///
    /// Dimensions remain the same. Left and right crop offsets are swapped.
    fn mirror_horizontal(&self) -> Result<Self> {
        let w = self.width;
        let h = self.height;

        let mut y_plane =
            try_vec![0u16; (w * h) as usize].map_err(|_| at!(HevcError::AllocationFailed))?;
        for dy in 0..h {
            for dx in 0..w {
                y_plane[(dy * w + dx) as usize] = self.y_plane[(dy * w + (w - 1 - dx)) as usize];
            }
        }

        let alpha_plane = transform_alpha(self, |x, y, w, _| (w - 1 - x, y))?;

        let (cw, ch) = self.chroma_dims();
        let (cb_plane, cr_plane) = if cw > 0 && ch > 0 {
            let csz = (cw * ch) as usize;
            let mut cb = try_vec![0u16; csz].map_err(|_| at!(HevcError::AllocationFailed))?;
            let mut cr = try_vec![0u16; csz].map_err(|_| at!(HevcError::AllocationFailed))?;
            for dy in 0..ch {
                for dx in 0..cw {
                    let si = dy as usize * cw as usize + (cw - 1 - dx) as usize;
                    let di = dy as usize * cw as usize + dx as usize;
                    if si < self.cb_plane.len() {
                        cb[di] = self.cb_plane[si];
                        cr[di] = self.cr_plane[si];
                    }
                }
            }
            (cb, cr)
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Self {
            width: w,
            height: h,
            y_plane,
            cb_plane,
            cr_plane,
            bit_depth: self.bit_depth,
            chroma_format: self.chroma_format,
            crop_left: self.crop_right,
            crop_right: self.crop_left,
            crop_top: self.crop_top,
            crop_bottom: self.crop_bottom,
            deblock_flags: Vec::new(),
            deblock_stride: 0,
            qp_map: Vec::new(),
            alpha_plane,
            alpha_bit_depth: self.alpha_bit_depth,
            full_range: self.full_range,
            matrix_coeffs: self.matrix_coeffs,
            color_primaries: self.color_primaries,
            transfer_characteristics: self.transfer_characteristics,
        })
    }

    /// Mirror the frame about the horizontal axis (top-bottom flip), returning a new frame.
    ///
    /// Dimensions remain the same. Top and bottom crop offsets are swapped.
    fn mirror_vertical(&self) -> Result<Self> {
        let w = self.width;
        let h = self.height;

        let mut y_plane =
            try_vec![0u16; (w * h) as usize].map_err(|_| at!(HevcError::AllocationFailed))?;
        for dy in 0..h {
            for dx in 0..w {
                y_plane[(dy * w + dx) as usize] = self.y_plane[((h - 1 - dy) * w + dx) as usize];
            }
        }

        let alpha_plane = transform_alpha(self, |x, y, _, h| (x, h - 1 - y))?;

        let (cw, ch) = self.chroma_dims();
        let (cb_plane, cr_plane) = if cw > 0 && ch > 0 {
            let csz = (cw * ch) as usize;
            let mut cb = try_vec![0u16; csz].map_err(|_| at!(HevcError::AllocationFailed))?;
            let mut cr = try_vec![0u16; csz].map_err(|_| at!(HevcError::AllocationFailed))?;
            for dy in 0..ch {
                for dx in 0..cw {
                    let si = (ch - 1 - dy) as usize * cw as usize + dx as usize;
                    let di = dy as usize * cw as usize + dx as usize;
                    if si < self.cb_plane.len() {
                        cb[di] = self.cb_plane[si];
                        cr[di] = self.cr_plane[si];
                    }
                }
            }
            (cb, cr)
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Self {
            width: w,
            height: h,
            y_plane,
            cb_plane,
            cr_plane,
            bit_depth: self.bit_depth,
            chroma_format: self.chroma_format,
            crop_left: self.crop_left,
            crop_right: self.crop_right,
            crop_top: self.crop_bottom,
            crop_bottom: self.crop_top,
            deblock_flags: Vec::new(),
            deblock_stride: 0,
            qp_map: Vec::new(),
            alpha_plane,
            alpha_bit_depth: self.alpha_bit_depth,
            full_range: self.full_range,
            matrix_coeffs: self.matrix_coeffs,
            color_primaries: self.color_primaries,
            transfer_characteristics: self.transfer_characteristics,
        })
    }
}

fn rotate_quarter<const CLOCKWISE: bool>(
    frame: &DecodedFrame,
    workers: usize,
) -> Result<DecodedFrame> {
    let (w, h) = (frame.width, frame.height);
    let (cw, ch) = frame.chroma_dims();
    let (crop_left, crop_right, crop_top, crop_bottom) = if CLOCKWISE {
        (
            frame.crop_bottom,
            frame.crop_top,
            frame.crop_left,
            frame.crop_right,
        )
    } else {
        (
            frame.crop_top,
            frame.crop_bottom,
            frame.crop_right,
            frame.crop_left,
        )
    };

    let y_plane = rotate_plane::<CLOCKWISE>(&frame.y_plane, w, h, workers)?;
    let cb_plane = rotate_plane::<CLOCKWISE>(&frame.cb_plane, cw, ch, workers)?;
    let cr_plane = rotate_plane::<CLOCKWISE>(&frame.cr_plane, cw, ch, workers)?;
    let alpha_plane = frame
        .alpha_plane
        .as_ref()
        .map(|alpha| {
            rotate_plane::<CLOCKWISE>(
                alpha,
                frame.cropped_width(),
                frame.cropped_height(),
                workers,
            )
        })
        .transpose()?;

    Ok(DecodedFrame {
        width: h,
        height: w,
        y_plane,
        cb_plane,
        cr_plane,
        bit_depth: frame.bit_depth,
        chroma_format: frame.chroma_format,
        crop_left,
        crop_right,
        crop_top,
        crop_bottom,
        deblock_flags: Vec::new(),
        deblock_stride: 0,
        qp_map: Vec::new(),
        alpha_plane,
        alpha_bit_depth: frame.alpha_bit_depth,
        full_range: frame.full_range,
        matrix_coeffs: frame.matrix_coeffs,
        color_primaries: frame.color_primaries,
        transfer_characteristics: frame.transfer_characteristics,
    })
}

fn rotate_plane<const CLOCKWISE: bool>(
    src: &[u16],
    w: u32,
    h: u32,
    workers: usize,
) -> Result<Vec<u16>> {
    let len = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| at!(HevcError::DimensionOverflow))?;
    let mut dst = try_vec![0u16; len].map_err(|_| at!(HevcError::AllocationFailed))?;
    if len == 0 {
        return Ok(dst);
    }

    #[cfg(all(feature = "fast-transpose", target_arch = "wasm32"))]
    if w >= 8
        && h >= 8
        && let Some(src) = src.get(..len)
        && let Some(token) = Wasm128Token::summon()
    {
        rotate_plane_wasm::<CLOCKWISE>(
            token, src, w as usize, h as usize, w as usize, h as usize, &mut dst,
        );
        return Ok(dst);
    }

    #[cfg(not(all(
        feature = "parallel",
        feature = "fast-transpose",
        not(target_arch = "wasm32")
    )))]
    let _ = workers;

    #[cfg(feature = "fast-transpose")]
    if let Some(src) = src.get(..len) {
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if workers > 1 && len >= 1024 * 1024 {
            use rayon::prelude::*;

            let band_width = (w as usize)
                .div_ceil(workers)
                .next_multiple_of(16)
                .min(w as usize);
            // Each band of output rows comes from a vertical strip of the
            // source. A counterclockwise turn visits those strips in reverse.
            dst.par_chunks_mut(band_width * h as usize)
                .enumerate()
                .try_for_each(|(band, dst)| {
                    let width = dst.len() / h as usize;
                    let left = if CLOCKWISE {
                        band * band_width
                    } else {
                        w as usize - band * band_width - width
                    };
                    orient_plane::<CLOCKWISE>(&src[left..], dst, width as u32, h, w as usize)
                })?;
            return Ok(dst);
        }

        orient_plane::<CLOCKWISE>(src, &mut dst, w, h, w as usize)?;
        return Ok(dst);
    }

    let (w, h) = (w as usize, h as usize);
    for (y, row) in dst.chunks_exact_mut(h).enumerate() {
        for (x, out) in row.iter_mut().enumerate() {
            let src_idx = if CLOCKWISE {
                (h - 1 - x) * w + y
            } else {
                x * w + (w - 1 - y)
            };
            if let Some(&sample) = src.get(src_idx) {
                *out = sample;
            }
        }
    }
    Ok(dst)
}

#[cfg(feature = "fast-transpose")]
fn orient_plane<const CLOCKWISE: bool>(
    src: &[u16],
    dst: &mut [u16],
    width: u32,
    height: u32,
    src_stride: usize,
) -> Result<()> {
    orient_plane_into(
        src,
        dst,
        width,
        height,
        src_stride,
        height as usize,
        CLOCKWISE,
    )
}

#[cfg(feature = "fast-transpose")]
pub(crate) fn orient_plane_into(
    src: &[u16],
    dst: &mut [u16],
    width: u32,
    height: u32,
    src_stride: usize,
    dst_stride: usize,
    clockwise: bool,
) -> Result<()> {
    #[cfg(target_arch = "wasm32")]
    {
        let w = width as usize;
        let h = height as usize;
        let fits = |width: usize, height: usize, stride: usize, len: usize| {
            stride >= width
                && (height - 1)
                    .checked_mul(stride)
                    .and_then(|last_row| last_row.checked_add(width))
                    .is_some_and(|required| required <= len)
        };
        if w >= 8
            && h >= 8
            && let Some(token) = Wasm128Token::summon()
            && fits(w, h, src_stride, src.len())
            && fits(h, w, dst_stride, dst.len())
        {
            if clockwise {
                rotate_plane_wasm::<true>(token, src, w, h, src_stride, dst_stride, dst);
            } else {
                rotate_plane_wasm::<false>(token, src, w, h, src_stride, dst_stride, dst);
            }
            return Ok(());
        }
    }

    use zenpixels::{Orientation, PixelFormat, PixelView, PixelViewMut};
    use zenpixels_convert::orient::apply_orientation_into;

    let format = &PixelFormat::GRAY16_SRGB;
    let src = PixelView::new(
        bytemuck::cast_slice(src),
        width,
        height,
        src_stride * size_of::<u16>(),
        format,
    )
    .map_err(|_| at!(HevcError::DimensionOverflow))?;
    let mut dst = PixelViewMut::new(
        bytemuck::cast_slice_mut(dst),
        height,
        width,
        dst_stride * size_of::<u16>(),
        format,
    )
    .map_err(|_| at!(HevcError::DimensionOverflow))?;
    let orientation = if clockwise {
        Orientation::Rotate90
    } else {
        Orientation::Rotate270
    };
    apply_orientation_into(&src, orientation, &mut dst)
        .map_err(|_| at!(HevcError::DimensionOverflow))
}

/// Rotate complete 8x8 tiles in registers, then copy the trailing rows and columns.
#[cfg(all(feature = "fast-transpose", target_arch = "wasm32"))]
#[arcane]
fn rotate_plane_wasm<const CLOCKWISE: bool>(
    _token: Wasm128Token,
    src: &[u16],
    width: usize,
    height: usize,
    src_stride: usize,
    dst_stride: usize,
    dst: &mut [u16],
) {
    use super::transform_simd::transpose_8x8_wasm;
    use safe_unaligned_simd::wasm32::{v128_load, v128_store};

    let tile_width = width / 8 * 8;
    let tile_height = height / 8 * 8;
    for y in (0..tile_height).step_by(8) {
        for x in (0..tile_width).step_by(8) {
            let rows = core::array::from_fn(|i| {
                let row = if CLOCKWISE { y + 7 - i } else { y + i };
                let start = row * src_stride + x;
                v128_load::<[u16; 8]>(src[start..start + 8].try_into().unwrap())
            });
            let columns = transpose_8x8_wasm(&rows);
            let (dx, dy) = if CLOCKWISE {
                (height - y - 8, x)
            } else {
                (y, width - x - 8)
            };
            for (i, column) in columns.into_iter().enumerate() {
                let row = if CLOCKWISE { dy + i } else { dy + 7 - i };
                let start = row * dst_stride + dx;
                v128_store::<[u16; 8]>((&mut dst[start..start + 8]).try_into().unwrap(), column);
            }
        }
    }
    for y in 0..height {
        let start_x = if y < tile_height { tile_width } else { 0 };
        for x in start_x..width {
            let (dx, dy) = if CLOCKWISE {
                (height - 1 - y, x)
            } else {
                (y, width - 1 - x)
            };
            dst[dy * dst_stride + dx] = src[y * src_stride + x];
        }
    }
}

/// Alpha is registered to the visible rectangle and has no coded padding.
fn transform_alpha(
    frame: &DecodedFrame,
    source_xy: impl Fn(u32, u32, u32, u32) -> (u32, u32),
) -> Result<Option<Vec<u16>>> {
    let Some(alpha) = &frame.alpha_plane else {
        return Ok(None);
    };
    let (w, h) = (frame.cropped_width(), frame.cropped_height());
    debug_assert_eq!(alpha.len(), w as usize * h as usize);
    let mut result = try_vec![0u16; alpha.len()].map_err(|_| at!(HevcError::AllocationFailed))?;
    for y in 0..h {
        for x in 0..w {
            let (sx, sy) = source_xy(x, y, w, h);
            result[y as usize * w as usize + x as usize] =
                alpha[sy as usize * w as usize + sx as usize];
        }
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hevc::DecodedFrame;

    #[cfg(all(
        feature = "parallel",
        feature = "fast-transpose",
        not(target_arch = "wasm32")
    ))]
    #[test]
    fn rotated_bands_match_serial_on_odd_dimensions() {
        let (width, height) = (1047, 1013);
        let source: Vec<u16> = (0..width * height)
            .map(|i| (i * 37 + i / width) as u16)
            .collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let clockwise = rotate_plane::<true>(&source, width, height, 1).unwrap();
        let counterclockwise = rotate_plane::<false>(&source, width, height, 1).unwrap();
        pool.install(|| {
            assert!(rotate_plane::<true>(&source, width, height, 4).unwrap() == clockwise);
            assert!(rotate_plane::<false>(&source, width, height, 4).unwrap() == counterclockwise);
        });
    }

    /// Build a small frame with distinct, deterministic per-plane pixel values.
    fn frame(w: u32, h: u32, chroma: u8) -> DecodedFrame {
        let mut f = DecodedFrame::with_params(w, h, 8, chroma).unwrap();
        for (i, p) in f.y_plane.iter_mut().enumerate() {
            *p = (i as u16) & 0x3FF;
        }
        for (i, p) in f.cb_plane.iter_mut().enumerate() {
            *p = ((i as u16).wrapping_mul(3).wrapping_add(1)) & 0x3FF;
        }
        for (i, p) in f.cr_plane.iter_mut().enumerate() {
            *p = ((i as u16).wrapping_mul(5).wrapping_add(2)) & 0x3FF;
        }
        f
    }

    fn planes_eq(a: &DecodedFrame, b: &DecodedFrame) -> bool {
        a.width == b.width
            && a.height == b.height
            && a.y_plane == b.y_plane
            && a.cb_plane == b.cb_plane
            && a.cr_plane == b.cr_plane
    }

    #[test]
    fn quarter_turns_preserve_odd_sized_coded_and_visible_planes() {
        let mut f = frame(39, 23, 1);
        (f.crop_left, f.crop_right, f.crop_top, f.crop_bottom) = (1, 2, 3, 4);
        f.alpha_bit_depth = Some(16);
        let (aw, ah) = (f.cropped_width(), f.cropped_height());
        f.alpha_plane = Some((0..(aw * ah)).map(|i| (i * 107) as u16).collect());
        let (cw, ch) = f.chroma_dims();

        for (clockwise, rotated) in [(true, f.rotate_90_cw(1)), (false, f.rotate_270_cw(1))] {
            let rotated = rotated.unwrap();
            assert_eq!((rotated.width, rotated.height), (23, 39));
            assert_eq!(rotated.alpha_bit_depth, Some(16));
            let crop = (
                rotated.crop_left,
                rotated.crop_right,
                rotated.crop_top,
                rotated.crop_bottom,
            );
            assert_eq!(
                crop,
                if clockwise {
                    (4, 3, 1, 2)
                } else {
                    (3, 4, 2, 1)
                }
            );
            for (w, h, src, dst) in [
                (f.width, f.height, &f.y_plane, &rotated.y_plane),
                (cw, ch, &f.cb_plane, &rotated.cb_plane),
                (cw, ch, &f.cr_plane, &rotated.cr_plane),
                (
                    aw,
                    ah,
                    f.alpha_plane.as_ref().unwrap(),
                    rotated.alpha_plane.as_ref().unwrap(),
                ),
            ] {
                assert_eq!(dst.len(), (w * h) as usize);
                for y in 0..h {
                    for x in 0..w {
                        let (dx, dy) = if clockwise {
                            (h - 1 - y, x)
                        } else {
                            (y, w - 1 - x)
                        };
                        assert_eq!(dst[(dy * h + dx) as usize], src[(y * w + x) as usize]);
                    }
                }
            }
        }
    }

    #[test]
    fn rotate_90_swaps_dims_and_roundtrips() {
        let f = frame(4, 6, 1); // 4:2:0, even dims
        let r1 = f.rotate_90_cw(1).unwrap();
        assert_eq!((r1.width, r1.height), (6, 4), "90° swaps w/h");
        let back = f
            .rotate_90_cw(1)
            .unwrap()
            .rotate_90_cw(1)
            .unwrap()
            .rotate_90_cw(1)
            .unwrap()
            .rotate_90_cw(1)
            .unwrap();
        assert!(planes_eq(&f, &back), "rotate_90 ×4 must be identity");
    }

    #[test]
    fn rotate_180_is_double_90_and_involution() {
        let f = frame(4, 6, 1);
        let r180 = f.rotate_180().unwrap();
        assert_eq!((r180.width, r180.height), (4, 6));
        let via_90 = f.rotate_90_cw(1).unwrap().rotate_90_cw(1).unwrap();
        assert!(planes_eq(&r180, &via_90), "rotate_180 == two rotate_90");
        assert!(
            planes_eq(&f, &r180.rotate_180().unwrap()),
            "rotate_180 is an involution"
        );
    }

    #[test]
    fn rotate_270_inverts_90() {
        let f = frame(4, 6, 1);
        let r270 = f.rotate_270_cw(1).unwrap();
        assert_eq!((r270.width, r270.height), (6, 4));
        let back = f.rotate_90_cw(1).unwrap().rotate_270_cw(1).unwrap();
        assert!(planes_eq(&f, &back), "rotate_270 inverts rotate_90");
    }

    #[test]
    fn mirrors_are_involutions_and_compose_to_180() {
        let f = frame(4, 6, 1);
        let h = f.mirror_horizontal().unwrap();
        assert_eq!((h.width, h.height), (4, 6));
        assert!(
            planes_eq(&f, &h.mirror_horizontal().unwrap()),
            "mirror_h involution"
        );
        let v = f.mirror_vertical().unwrap();
        assert!(
            planes_eq(&f, &v.mirror_vertical().unwrap()),
            "mirror_v involution"
        );
        let hv = f.mirror_horizontal().unwrap().mirror_vertical().unwrap();
        assert!(
            planes_eq(&hv, &f.rotate_180().unwrap()),
            "mirror_h∘mirror_v == rotate_180"
        );
    }
}
