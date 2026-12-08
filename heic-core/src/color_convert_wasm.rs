//! WebAssembly SIMD128 YCbCr→RGB color conversion.
//!
//! Processes 8 pixels per outer iteration using 128-bit `v128` lanes,
//! mirroring the AArch64 NEON layout: two `i32x4` halves per 8-pixel
//! tile. The math matches `convert_420_to_rgb_scalar` bit-for-bit.

#![allow(clippy::too_many_arguments)]

#[cfg(target_arch = "wasm32")]
use archmage::prelude::*;

#[cfg(target_arch = "wasm32")]
use safe_unaligned_simd::wasm32::{u32x4_load_extend_u16x4, v128_load, v128_store};

/// WASM128 YCbCr→RGB conversion — 8 pixels per iteration.
#[cfg(target_arch = "wasm32")]
#[arcane]
pub(crate) fn convert_420_to_rgb_wasm128(
    _token: Wasm128Token,
    y_plane: &[u16],
    cb_plane: &[u16],
    cr_plane: &[u16],
    y_stride: usize,
    c_stride: usize,
    y_start: u32,
    y_end: u32,
    x_start: u32,
    x_end: u32,
    shift: u32,
    full_range: bool,
    matrix_coeffs: u8,
    rgb: &mut [u8],
) {
    let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rnd, shr) =
        super::color_convert::get_coefficients(full_range, matrix_coeffs);

    let cr_r_v = i32x4_splat(cr_r);
    let cb_g_v = i32x4_splat(cb_g);
    let cr_g_v = i32x4_splat(cr_g);
    let cb_b_v = i32x4_splat(cb_b);
    let y_bias_v = i32x4_splat(y_bias);
    let y_scale_v = i32x4_splat(y_scale);
    let rnd_v = i32x4_splat(rnd);
    let bias128_v = i32x4_splat(128);
    let shr_u = shr as u32;
    let shift_u = shift;

    let x_simd_start = x_start.next_multiple_of(2);
    let row_pixels = x_end.saturating_sub(x_simd_start) as usize;
    let simd_count = (row_pixels / 8) * 8;
    let x_simd_end = x_simd_start + simd_count as u32;

    let mut out_idx = 0;

    for y in y_start..y_end {
        let y_row = y as usize * y_stride;
        let c_row = (y as usize / 2) * c_stride;

        // Scalar prefix
        for x in x_start..x_simd_start.min(x_end) {
            super::color_convert::scalar_pixel(
                y_plane,
                cb_plane,
                cr_plane,
                y_row,
                c_row,
                x as usize,
                shift,
                y_bias,
                y_scale,
                cr_r,
                cb_g,
                cr_g,
                cb_b,
                rnd,
                shr,
                rgb,
                &mut out_idx,
            );
        }

        let mut x = x_simd_start as usize;
        let x_end_simd = x_simd_end as usize;
        while x < x_end_simd {
            let cx = x / 2;

            // Load 8 Y values (u16) — widen to two i32x4
            let y_raw: v128 =
                v128_load::<[u16; 8]>(y_plane[y_row + x..y_row + x + 8].try_into().unwrap());
            let mut y_lo = u32x4_extend_low_u16x8(y_raw);
            let mut y_hi = u32x4_extend_high_u16x8(y_raw);

            // Load four samples per chroma plane. Share each chroma contribution
            // across its two luma samples after the matrix multiply.
            let mut cb = u32x4_load_extend_u16x4::<[u16; 4]>(
                cb_plane[c_row + cx..c_row + cx + 4].try_into().unwrap(),
            );
            let mut cr = u32x4_load_extend_u16x4::<[u16; 4]>(
                cr_plane[c_row + cx..c_row + cx + 4].try_into().unwrap(),
            );
            if shift_u > 0 {
                y_lo = u32x4_shr(y_lo, shift_u);
                y_hi = u32x4_shr(y_hi, shift_u);
                cb = u32x4_shr(cb, shift_u);
                cr = u32x4_shr(cr, shift_u);
            }

            let y_lo = i32x4_add(i32x4_mul(i32x4_sub(y_lo, y_bias_v), y_scale_v), rnd_v);
            let y_hi = i32x4_add(i32x4_mul(i32x4_sub(y_hi, y_bias_v), y_scale_v), rnd_v);
            let cb = i32x4_sub(cb, bias128_v);
            let cr = i32x4_sub(cr, bias128_v);
            let chroma = [
                i32x4_mul(cr_r_v, cr),
                i32x4_add(i32x4_mul(cb_g_v, cb), i32x4_mul(cr_g_v, cr)),
                i32x4_mul(cb_b_v, cb),
            ];
            let [r, g, b] = chroma.map(|channel| {
                let lo = i32x4_shuffle::<0, 0, 1, 1>(channel, channel);
                let hi = i32x4_shuffle::<2, 2, 3, 3>(channel, channel);
                let lo = i32x4_shr(i32x4_add(y_lo, lo), shr_u);
                let hi = i32x4_shr(i32x4_add(y_hi, hi), shr_u);
                let channel = i16x8_narrow_i32x4(lo, hi);
                u8x16_narrow_i16x8(channel, channel)
            });

            // Interleave eight triples and store the exact 24-byte output.
            let rg = u8x16_shuffle::<0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23>(r, g);
            let first =
                u8x16_shuffle::<0, 1, 16, 2, 3, 17, 4, 5, 18, 6, 7, 19, 8, 9, 20, 10>(rg, b);
            let last =
                u8x16_shuffle::<11, 21, 12, 13, 22, 14, 15, 23, 0, 0, 0, 0, 0, 0, 0, 0>(rg, b);
            let out = &mut rgb[out_idx..out_idx + 24];
            v128_store::<[u8; 16]>((&mut out[..16]).try_into().unwrap(), first);
            out[16..].copy_from_slice(&u64x2_extract_lane::<0>(last).to_le_bytes());
            out_idx += 24;

            x += 8;
        }

        // Scalar tail
        for x in x_simd_end..x_end {
            super::color_convert::scalar_pixel(
                y_plane,
                cb_plane,
                cr_plane,
                y_row,
                c_row,
                x as usize,
                shift,
                y_bias,
                y_scale,
                cr_r,
                cb_g,
                cr_g,
                cb_b,
                rnd,
                shr,
                rgb,
                &mut out_idx,
            );
        }
    }
}
