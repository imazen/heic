//! Convert two 4:2:0 rows at a time to packed RGBA on Wasm SIMD128.

use archmage::prelude::*;
use safe_unaligned_simd::wasm32::{u32x4_load_extend_u16x4, v128_load, v128_store};

use crate::hevc::{DecodedFrame, color_convert::get_coefficients};

pub(super) fn paired_token(frame: &DecodedFrame, top: u32, width: usize) -> Option<Wasm128Token> {
    if width != 0
        && width.is_multiple_of(8)
        && top.is_multiple_of(2)
        && frame.crop_left.is_multiple_of(2)
    {
        Wasm128Token::summon()
    } else {
        None
    }
}

#[arcane]
pub(super) fn convert_pairs<const SHIFT: bool>(
    _token: Wasm128Token,
    frame: &DecodedFrame,
    top: u32,
    width: usize,
    (full_range, matrix): (bool, u8),
    output: &mut [u8],
) {
    let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rnd, shr) = get_coefficients(full_range, matrix);
    let cr_r = i32x4_splat(cr_r);
    let cb_g = i32x4_splat(cb_g);
    let cr_g = i32x4_splat(cr_g);
    let cb_b = i32x4_splat(cb_b);
    let y_bias = i32x4_splat(y_bias);
    let y_scale = i32x4_splat(y_scale);
    let rnd = i32x4_splat(rnd);
    let bias = i32x4_splat(128);
    let alpha = u8x16_splat(255);
    let shr = shr as u32;
    let shift = u32::from(frame.bit_depth - 8);
    let left = frame.crop_left as usize;
    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();
    let row_bytes = width * 4;
    for (pair, dst) in output.chunks_exact_mut(row_bytes * 2).enumerate() {
        let y = top as usize + pair * 2;
        let top_y = y * y_stride + left;
        let bottom_y = top_y + y_stride;
        let chroma = y / 2 * c_stride + left / 2;
        let y_rows = [
            &frame.y_plane[top_y..top_y + width],
            &frame.y_plane[bottom_y..bottom_y + width],
        ];
        let (out_top, out_bottom) = dst.split_at_mut(row_bytes);
        let mut targets = [out_top, out_bottom];
        let cb = frame.cb_plane[chroma..chroma + width / 2]
            .as_chunks::<4>()
            .0;
        let cr = frame.cr_plane[chroma..chroma + width / 2]
            .as_chunks::<4>()
            .0;
        for (column, (cb, cr)) in cb.iter().zip(cr).enumerate() {
            let mut cb = u32x4_load_extend_u16x4::<[u16; 4]>(cb);
            let mut cr = u32x4_load_extend_u16x4::<[u16; 4]>(cr);
            if SHIFT {
                cb = u32x4_shr(cb, shift);
                cr = u32x4_shr(cr, shift);
            }
            let cb = i32x4_sub(cb, bias);
            let cr = i32x4_sub(cr, bias);
            let colors = [
                i32x4_mul(cr_r, cr),
                i32x4_add(i32x4_mul(cb_g, cb), i32x4_mul(cr_g, cr)),
                i32x4_mul(cb_b, cb),
            ];
            for (luma, target) in y_rows.iter().zip(&mut targets) {
                let x = column * 8;
                let raw = v128_load::<[u16; 8]>(luma[x..].first_chunk::<8>().unwrap());
                let mut lo = u32x4_extend_low_u16x8(raw);
                let mut hi = u32x4_extend_high_u16x8(raw);
                if SHIFT {
                    lo = u32x4_shr(lo, shift);
                    hi = u32x4_shr(hi, shift);
                }
                let lo = i32x4_add(i32x4_mul(i32x4_sub(lo, y_bias), y_scale), rnd);
                let hi = i32x4_add(i32x4_mul(i32x4_sub(hi, y_bias), y_scale), rnd);
                let [r, g, b] = colors.map(|c| {
                    let c_lo = i32x4_shuffle::<0, 0, 1, 1>(c, c);
                    let c_hi = i32x4_shuffle::<2, 2, 3, 3>(c, c);
                    let c_lo = i32x4_shr(i32x4_add(lo, c_lo), shr);
                    let c_hi = i32x4_shr(i32x4_add(hi, c_hi), shr);
                    let bytes = i16x8_narrow_i32x4(c_lo, c_hi);
                    u8x16_narrow_i16x8(bytes, bytes)
                });
                let rg =
                    u8x16_shuffle::<0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23>(r, g);
                let ba = u8x16_shuffle::<0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23>(
                    b, alpha,
                );
                let rgba_lo = u16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(rg, ba);
                let rgba_hi = u16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(rg, ba);
                let dst = &mut target[x * 4..x * 4 + 32];
                let (dst_lo, dst_hi) = dst.split_at_mut(16);
                v128_store::<[u8; 16]>(dst_lo.try_into().unwrap(), rgba_lo);
                v128_store::<[u8; 16]>(dst_hi.try_into().unwrap(), rgba_hi);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn paired_rgba_matches_frame_conversion_at_each_depth() {
    use super::{paired_conversion_frame, to_pixels_parallel};
    use crate::PixelLayout;

    let Some(token) = Wasm128Token::summon() else {
        return;
    };
    for depth in [8, 10, 12] {
        let mut frame = paired_conversion_frame(depth);
        for (full_range, matrix) in [(false, 1), (true, 9), (false, 5)] {
            frame.full_range = full_range;
            frame.matrix_coeffs = matrix;
            let expected = frame.to_rgba().unwrap();
            let mut actual = alloc::vec![0; expected.len()];
            let color = (full_range, matrix);
            if depth == 8 {
                convert_pairs::<false>(token, &frame, frame.crop_top, 16, color, &mut actual);
            } else {
                convert_pairs::<true>(token, &frame, frame.crop_top, 16, color, &mut actual);
            }
            assert_eq!(actual, expected, "{depth}-bit, {color:?}");
            let packed = to_pixels_parallel(&frame, PixelLayout::Rgba8, Some(1)).unwrap();
            assert_eq!(packed, expected, "sub-megapixel {depth}-bit, {color:?}");
        }
    }
}
