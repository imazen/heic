//! SIMD-accelerated YCbCr→RGB color conversion
//!
//! Uses archmage for safe runtime dispatch across x86, AArch64 and Wasm SIMD
//! with a scalar fallback.

// The `#[arcane]` macro generates multiple function variants for SIMD dispatch;
// the allow attribute on individual functions does not propagate to generated code.
#![allow(clippy::too_many_arguments)]

use archmage::incant;
use archmage::prelude::*;

// Explicit imports for safe SIMD load/store (can't glob-import alongside core::arch)
#[cfg(target_arch = "x86_64")]
use safe_unaligned_simd::x86_64::{
    _mm_loadu_si64, _mm_loadu_si128, _mm_storeu_si64, _mm_storeu_si128, _mm256_storeu_si256,
};

#[cfg(target_arch = "aarch64")]
use super::color_convert_neon::{convert_420_to_rgb_neon, convert_444_to_rgb_neon};

#[cfg(target_arch = "wasm32")]
use super::color_convert_wasm::convert_420_to_rgb_wasm128;

/// Get color matrix coefficients for YCbCr→RGB conversion.
///
/// Returns (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rounding, shift_bits).
/// Full-range uses ×256 fixed-point, limited-range uses ×8192.
#[doc(hidden)]
#[inline]
pub fn get_coefficients(
    full_range: bool,
    matrix_coeffs: u8,
) -> (i32, i32, i32, i32, i32, i32, i32, i32) {
    if full_range {
        let (cr_r, cb_g, cr_g, cb_b) = match matrix_coeffs {
            1 => (403, -48, -120, 475), // BT.709
            9 => (377, -42, -146, 482), // BT.2020
            _ => (359, -88, -183, 454), // BT.601
        };
        (cr_r, cb_g, cr_g, cb_b, 0, 256, 128, 8)
    } else {
        let (cr_r, cb_g, cr_g, cb_b) = match matrix_coeffs {
            1 => (14744, -1754, -4383, 17373), // BT.709
            9 => (13806, -1541, -5349, 17615), // BT.2020
            _ => (13126, -3222, -6686, 16591), // BT.601
        };
        (cr_r, cb_g, cr_g, cb_b, 16, 9576, 4096, 13)
    }
}

/// Forward conversion: RGB888 → YCbCr (returned as u16 in the canvas bit
/// depth's natural range, but the caller is responsible for shifting up if
/// the canvas bit depth differs from 8). Used by overlay (`iovl`) canvas
/// fill, where the descriptor stores fill values in the canvas RGB color
/// space (per ISO/IEC 23008-12) and we composite in YCbCr.
///
/// `matrix_coeffs` follows the CICP convention (1=BT.709, 9=BT.2020, all
/// other values fall through to BT.601, matching the inverse table in
/// `get_coefficients`).
#[must_use]
pub fn rgb_to_ycbcr8(r: u8, g: u8, b: u8, full_range: bool, matrix_coeffs: u8) -> (u8, u8, u8) {
    // Coefficients in ×1024 fixed point. Y row is fully positive, chroma
    // rows are zero-sum modulo rounding. Pulled from ITU-R BT.601-7 §2.5.1
    // (limited range) and the equivalent full-range derivations used by
    // get_coefficients.
    let (cy_r, cy_g, cy_b, cb_r, cb_g, cb_b, cr_r, cr_g, cr_b) = match (full_range, matrix_coeffs) {
        // BT.709 limited (×1024)
        (false, 1) => (187, 629, 63, -103, -347, 450, 450, -409, -41),
        // BT.2020 limited (×1024)
        (false, 9) => (230, 595, 51, -123, -319, 450, 450, -413, -36),
        // BT.601 limited (×1024)
        (false, _) => (263, 516, 100, -152, -298, 450, 450, -377, -73),
        // BT.709 full (×1024)
        (true, 1) => (218, 732, 74, -118, -394, 512, 512, -465, -47),
        // BT.2020 full (×1024)
        (true, 9) => (269, 692, 60, -141, -369, 512, 512, -469, -41),
        // BT.601 full (×1024)
        (true, _) => (306, 601, 117, -173, -339, 512, 512, -429, -83),
    };
    let (y_bias, c_bias) = if full_range { (0, 128) } else { (16, 128) };

    let r32 = i32::from(r);
    let g32 = i32::from(g);
    let b32 = i32::from(b);
    let rnd = 512; // 0.5 * 1024

    let y = ((cy_r * r32 + cy_g * g32 + cy_b * b32 + rnd) >> 10) + y_bias;
    let cb = ((cb_r * r32 + cb_g * g32 + cb_b * b32 + rnd) >> 10) + c_bias;
    let cr = ((cr_r * r32 + cr_g * g32 + cr_b * b32 + rnd) >> 10) + c_bias;

    (
        y.clamp(0, 255) as u8,
        cb.clamp(0, 255) as u8,
        cr.clamp(0, 255) as u8,
    )
}

/// Convert 4:2:0 YCbCr planes to interleaved RGB bytes.
///
/// Uses AVX2, SSE4.1, NEON or Wasm SIMD128 when available.
/// Writes exactly `(y_end - y_start) * (x_end - x_start) * 3` bytes to `rgb`.
#[allow(clippy::too_many_arguments)]
pub fn convert_420_to_rgb(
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
    incant!(
        convert_420_to_rgb(
            y_plane,
            cb_plane,
            cr_plane,
            y_stride,
            c_stride,
            y_start,
            y_end,
            x_start,
            x_end,
            shift,
            full_range,
            matrix_coeffs,
            rgb
        ),
        [v3, v2, neon, wasm128, scalar]
    )
}

/// Scalar YCbCr→RGB conversion (fallback for all platforms)
#[allow(clippy::too_many_arguments)]
fn convert_420_to_rgb_scalar(
    _token: ScalarToken,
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
        get_coefficients(full_range, matrix_coeffs);

    let mut out_idx = 0;
    for y in y_start..y_end {
        let y_row = y as usize * y_stride;
        let c_row = (y as usize / 2) * c_stride;
        for x in x_start..x_end {
            let y_val = (y_plane[y_row + x as usize] >> shift) as i32;
            let cx = x as usize / 2;
            let c_idx = c_row + cx;
            let cb_val = (cb_plane[c_idx] >> shift) as i32;
            let cr_val = (cr_plane[c_idx] >> shift) as i32;

            let cb = cb_val - 128;
            let cr = cr_val - 128;
            let yv = (y_val - y_bias) * y_scale;
            let r = (yv + cr_r * cr + rnd) >> shr;
            let g = (yv + cb_g * cb + cr_g * cr + rnd) >> shr;
            let b = (yv + cb_b * cb + rnd) >> shr;

            rgb[out_idx] = r.clamp(0, 255) as u8;
            rgb[out_idx + 1] = g.clamp(0, 255) as u8;
            rgb[out_idx + 2] = b.clamp(0, 255) as u8;
            out_idx += 3;
        }
    }
}

/// AVX2 YCbCr→RGB conversion — processes 8 pixels per iteration
#[arcane]
#[allow(clippy::too_many_arguments)]
fn convert_420_to_rgb_v3(
    _token: X64V3Token,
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
        get_coefficients(full_range, matrix_coeffs);

    // Coefficient vectors (hoisted out of loop)
    let cr_r_v = _mm256_set1_epi32(cr_r);
    let cb_g_v = _mm256_set1_epi32(cb_g);
    let cr_g_v = _mm256_set1_epi32(cr_g);
    let cb_b_v = _mm256_set1_epi32(cb_b);
    let y_bias_v = _mm256_set1_epi32(y_bias);
    let y_scale_v = _mm256_set1_epi32(y_scale);
    let rnd_v = _mm256_set1_epi32(rnd);
    let bias128_v = _mm256_set1_epi32(128);
    let zero = _mm256_setzero_si256();
    let shr_v = _mm_cvtsi32_si128(shr);
    let shift_v = _mm_cvtsi32_si128(shift as i32);
    let needs_shift = shift > 0;

    // Shuffle mask: interleave packed [R0..R3, G0..G3, B0..B3, 0000] per lane
    // into [R0,G0,B0, R1,G1,B1, R2,G2,B2, R3,G3,B3, 0000]
    let shuffle = _mm256_setr_epi8(
        0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11, -1, -1, -1, -1, 0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11,
        -1, -1, -1, -1,
    );

    // Align SIMD start to even x for 4:2:0 chroma alignment
    let x_simd_start = x_start.next_multiple_of(2);
    let row_pixels = x_end.saturating_sub(x_simd_start) as usize;
    let simd_count = (row_pixels / 8) * 8;
    let x_simd_end = x_simd_start + simd_count as u32;

    let mut out_idx = 0;

    for y in y_start..y_end {
        let y_row = y as usize * y_stride;
        let c_row = (y as usize / 2) * c_stride;

        // Scalar prefix: handle odd x_start (0 or 1 pixel)
        for x in x_start..x_simd_start.min(x_end) {
            scalar_pixel(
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

        // SIMD: 8 pixels per iteration
        let mut x = x_simd_start as usize;
        let x_end_simd = x_simd_end as usize;
        while x < x_end_simd {
            let cx = x / 2;

            // Load 8 Y values (u16) → zero-extend to 8×i32
            let y_arr: &[u16; 8] = (&y_plane[y_row + x..y_row + x + 8]).try_into().unwrap();
            let y_raw = _mm_loadu_si128(y_arr);
            let mut y_i32 = _mm256_cvtepu16_epi32(y_raw);

            // Load 4 Cb/Cr values, duplicate each for 4:2:0 → 8×i32
            let cb_arr: &[u16; 4] = (&cb_plane[c_row + cx..c_row + cx + 4]).try_into().unwrap();
            let cr_arr: &[u16; 4] = (&cr_plane[c_row + cx..c_row + cx + 4]).try_into().unwrap();
            let cb_raw = _mm_loadu_si64(cb_arr);
            let cr_raw = _mm_loadu_si64(cr_arr);
            let cb_dup = _mm_unpacklo_epi16(cb_raw, cb_raw);
            let cr_dup = _mm_unpacklo_epi16(cr_raw, cr_raw);
            let mut cb_i32 = _mm256_cvtepu16_epi32(cb_dup);
            let mut cr_i32 = _mm256_cvtepu16_epi32(cr_dup);

            // 10-bit → 8-bit shift
            if needs_shift {
                y_i32 = _mm256_srl_epi32(y_i32, shift_v);
                cb_i32 = _mm256_srl_epi32(cb_i32, shift_v);
                cr_i32 = _mm256_srl_epi32(cr_i32, shift_v);
            }

            // Fixed-point YCbCr → RGB
            let yv = _mm256_mullo_epi32(_mm256_sub_epi32(y_i32, y_bias_v), y_scale_v);
            let cb_adj = _mm256_sub_epi32(cb_i32, bias128_v);
            let cr_adj = _mm256_sub_epi32(cr_i32, bias128_v);

            let r = _mm256_sra_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(yv, _mm256_mullo_epi32(cr_r_v, cr_adj)),
                    rnd_v,
                ),
                shr_v,
            );
            let g = _mm256_sra_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(yv, _mm256_mullo_epi32(cb_g_v, cb_adj)),
                        _mm256_mullo_epi32(cr_g_v, cr_adj),
                    ),
                    rnd_v,
                ),
                shr_v,
            );
            let b = _mm256_sra_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(yv, _mm256_mullo_epi32(cb_b_v, cb_adj)),
                    rnd_v,
                ),
                shr_v,
            );

            // Signed narrowing followed by unsigned narrowing clamps to
            // [0, 255] while packing four pixels per lane.
            let rg = _mm256_packs_epi32(r, g);
            let bz = _mm256_packs_epi32(b, zero);
            let packed = _mm256_packus_epi16(rg, bz);
            let interleaved = _mm256_shuffle_epi8(packed, shuffle);

            // Fill the low lane's four padding bytes from the high lane.
            let lo = _mm256_castsi256_si128(interleaved);
            let hi = _mm256_extracti128_si256::<1>(interleaved);
            let first = _mm_or_si128(lo, _mm_slli_si128::<12>(hi));
            let last = _mm_srli_si128::<4>(hi);
            let out = &mut rgb[out_idx..out_idx + 24];
            _mm_storeu_si128::<[u8; 16]>((&mut out[..16]).try_into().unwrap(), first);
            _mm_storeu_si64::<[u8; 8]>((&mut out[16..]).try_into().unwrap(), last);
            out_idx += 24;

            x += 8;
        }

        // Scalar tail: remaining 0–7 pixels
        for x in x_simd_end..x_end {
            scalar_pixel(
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

/// SSE4.1 and SSSE3 conversion for four pixels at a time.
#[attune(wrap, import_intrinsics)]
fn convert_420_to_rgb_v2(
    _token: X64V2Token,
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
        get_coefficients(full_range, matrix_coeffs);
    let cr_r_v = _mm_set1_epi32(cr_r);
    let cb_g_v = _mm_set1_epi32(cb_g);
    let cr_g_v = _mm_set1_epi32(cr_g);
    let cb_b_v = _mm_set1_epi32(cb_b);
    let y_bias_v = _mm_set1_epi32(y_bias);
    let y_scale_v = _mm_set1_epi32(y_scale);
    let rnd_v = _mm_set1_epi32(rnd);
    let chroma_bias = _mm_set1_epi32(128);
    let zero = _mm_setzero_si128();
    let shr_v = _mm_cvtsi32_si128(shr);
    let shift_v = _mm_cvtsi32_si128(shift as i32);
    let rgb_order = _mm_setr_epi8(0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11, -1, -1, -1, -1);

    let start = x_start.next_multiple_of(2).min(x_end) as usize;
    let pixels = (x_end as usize - start) / 4 * 4;
    let end = start + pixels;
    let mut out_idx = 0;

    for y in y_start as usize..y_end as usize {
        let y_row = y * y_stride;
        let c_row = y / 2 * c_stride;
        for x in x_start as usize..start {
            scalar_pixel(
                y_plane,
                cb_plane,
                cr_plane,
                y_row,
                c_row,
                x,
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
        if pixels != 0 {
            let luma = y_plane[y_row + start..y_row + end].as_chunks::<4>().0;
            let chroma = c_row + start / 2..c_row + end / 2;
            let cb = cb_plane[chroma.clone()].as_chunks::<2>().0;
            let cr = cr_plane[chroma].as_chunks::<2>().0;
            let output = rgb[out_idx..out_idx + pixels * 3].as_chunks_mut::<12>().0;
            for ((luma, (cb, cr)), output) in luma.iter().zip(cb.iter().zip(cr)).zip(output) {
                let y = _mm_cvtepu16_epi32(_mm_srl_epi16(_mm_loadu_si64(luma), shift_v));
                let cb = _mm_srl_epi16(_mm_loadu_si32(cb), shift_v);
                let cr = _mm_srl_epi16(_mm_loadu_si32(cr), shift_v);
                let cb = _mm_sub_epi32(_mm_cvtepu16_epi32(_mm_unpacklo_epi16(cb, cb)), chroma_bias);
                let cr = _mm_sub_epi32(_mm_cvtepu16_epi32(_mm_unpacklo_epi16(cr, cr)), chroma_bias);
                let y = _mm_add_epi32(
                    _mm_mullo_epi32(_mm_sub_epi32(y, y_bias_v), y_scale_v),
                    rnd_v,
                );
                let r = _mm_sra_epi32(_mm_add_epi32(y, _mm_mullo_epi32(cr, cr_r_v)), shr_v);
                let g = _mm_add_epi32(_mm_mullo_epi32(cb, cb_g_v), _mm_mullo_epi32(cr, cr_g_v));
                let g = _mm_sra_epi32(_mm_add_epi32(y, g), shr_v);
                let b = _mm_sra_epi32(_mm_add_epi32(y, _mm_mullo_epi32(cb, cb_b_v)), shr_v);

                let rg = _mm_packs_epi32(r, g);
                let bz = _mm_packs_epi32(b, zero);
                let packed = _mm_shuffle_epi8(_mm_packus_epi16(rg, bz), rgb_order);
                let (first, last) = output.split_first_chunk_mut::<8>().unwrap();
                _mm_storeu_si64(first, packed);
                _mm_storeu_si32(
                    last.first_chunk_mut::<4>().unwrap(),
                    _mm_srli_si128::<8>(packed),
                );
            }
            out_idx += pixels * 3;
        }
        for x in end..x_end as usize {
            scalar_pixel(
                y_plane,
                cb_plane,
                cr_plane,
                y_row,
                c_row,
                x,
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

/// Convert a single 4:2:0 pixel (shared between SIMD prefix/tail and scalar path)
#[inline(always)]
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // only used from #[arcane] AVX2/NEON paths
pub(crate) fn scalar_pixel(
    y_plane: &[u16],
    cb_plane: &[u16],
    cr_plane: &[u16],
    y_row: usize,
    c_row: usize,
    x: usize,
    shift: u32,
    y_bias: i32,
    y_scale: i32,
    cr_r: i32,
    cb_g: i32,
    cr_g: i32,
    cb_b: i32,
    rnd: i32,
    shr: i32,
    rgb: &mut [u8],
    out_idx: &mut usize,
) {
    let y_val = (y_plane[y_row + x] >> shift) as i32;
    let cx = x / 2;
    let c_idx = c_row + cx;
    let cb_val = (cb_plane[c_idx] >> shift) as i32;
    let cr_val = (cr_plane[c_idx] >> shift) as i32;

    let cb = cb_val - 128;
    let cr = cr_val - 128;
    let yv = (y_val - y_bias) * y_scale;
    let r = (yv + cr_r * cr + rnd) >> shr;
    let g = (yv + cb_g * cb + cr_g * cr + rnd) >> shr;
    let b = (yv + cb_b * cb + rnd) >> shr;

    rgb[*out_idx] = r.clamp(0, 255) as u8;
    rgb[*out_idx + 1] = g.clamp(0, 255) as u8;
    rgb[*out_idx + 2] = b.clamp(0, 255) as u8;
    *out_idx += 3;
}

/// Scalar single-pixel 4:4:4 conversion (full-resolution chroma: `cx == x`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn scalar_pixel_444(
    y_plane: &[u16],
    cb_plane: &[u16],
    cr_plane: &[u16],
    y_row: usize,
    c_row: usize,
    x: usize,
    shift: u32,
    y_bias: i32,
    y_scale: i32,
    cr_r: i32,
    cb_g: i32,
    cr_g: i32,
    cb_b: i32,
    rnd: i32,
    shr: i32,
    rgb: &mut [u8],
    out_idx: &mut usize,
) {
    let y_val = (y_plane[y_row + x] >> shift) as i32;
    let cb = ((cb_plane[c_row + x] >> shift) as i32) - 128;
    let cr = ((cr_plane[c_row + x] >> shift) as i32) - 128;
    let yv = (y_val - y_bias) * y_scale;
    let r = (yv + cr_r * cr + rnd) >> shr;
    let g = (yv + cb_g * cb + cr_g * cr + rnd) >> shr;
    let b = (yv + cb_b * cb + rnd) >> shr;
    rgb[*out_idx] = r.clamp(0, 255) as u8;
    rgb[*out_idx + 1] = g.clamp(0, 255) as u8;
    rgb[*out_idx + 2] = b.clamp(0, 255) as u8;
    *out_idx += 3;
}

/// YCbCr 4:4:4 → RGB (full-resolution chroma, no upsampling). SIMD-dispatched.
/// Same math as the 4:2:0 path; the only difference is that Cb/Cr are loaded at
/// full resolution (one per luma sample) instead of subsampled + duplicated.
#[allow(clippy::too_many_arguments)]
pub fn convert_444_to_rgb(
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
    incant!(
        convert_444_to_rgb(
            y_plane,
            cb_plane,
            cr_plane,
            y_stride,
            c_stride,
            y_start,
            y_end,
            x_start,
            x_end,
            shift,
            full_range,
            matrix_coeffs,
            rgb
        ),
        [v3, neon, scalar]
    )
}

/// Scalar 4:4:4 → RGB (tight loop, hoisted coefficients).
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_444_to_rgb_scalar(
    _token: ScalarToken,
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
        get_coefficients(full_range, matrix_coeffs);
    let mut out_idx = 0;
    for y in y_start..y_end {
        let y_row = y as usize * y_stride;
        let c_row = y as usize * c_stride;
        for x in x_start as usize..x_end as usize {
            scalar_pixel_444(
                y_plane,
                cb_plane,
                cr_plane,
                y_row,
                c_row,
                x,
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

/// AVX2 4:4:4 → RGB — 8 pixels per iteration, full-res chroma loaded directly.
#[arcane]
#[allow(clippy::too_many_arguments)]
fn convert_444_to_rgb_v3(
    _token: X64V3Token,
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
        get_coefficients(full_range, matrix_coeffs);

    let cr_r_v = _mm256_set1_epi32(cr_r);
    let cb_g_v = _mm256_set1_epi32(cb_g);
    let cr_g_v = _mm256_set1_epi32(cr_g);
    let cb_b_v = _mm256_set1_epi32(cb_b);
    let y_bias_v = _mm256_set1_epi32(y_bias);
    let y_scale_v = _mm256_set1_epi32(y_scale);
    let rnd_v = _mm256_set1_epi32(rnd);
    let bias128_v = _mm256_set1_epi32(128);
    let zero = _mm256_setzero_si256();
    let max255 = _mm256_set1_epi32(255);
    let shr_v = _mm_cvtsi32_si128(shr);
    let shift_v = _mm_cvtsi32_si128(shift as i32);
    let needs_shift = shift > 0;

    let shuffle = _mm256_setr_epi8(
        0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11, -1, -1, -1, -1, 0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11,
        -1, -1, -1, -1,
    );

    let row_pixels = x_end.saturating_sub(x_start) as usize;
    let simd_count = (row_pixels / 8) * 8;
    let x_simd_end = x_start + simd_count as u32;

    let mut out_idx = 0;
    for y in y_start..y_end {
        let y_row = y as usize * y_stride;
        let c_row = y as usize * c_stride;

        let mut x = x_start as usize;
        let x_end_simd = x_simd_end as usize;
        while x < x_end_simd {
            let y_arr: &[u16; 8] = (&y_plane[y_row + x..y_row + x + 8]).try_into().unwrap();
            let mut y_i32 = _mm256_cvtepu16_epi32(_mm_loadu_si128(y_arr));

            // 4:4:4: full-resolution chroma — load 8 directly, no duplication.
            let cb_arr: &[u16; 8] = (&cb_plane[c_row + x..c_row + x + 8]).try_into().unwrap();
            let cr_arr: &[u16; 8] = (&cr_plane[c_row + x..c_row + x + 8]).try_into().unwrap();
            let mut cb_i32 = _mm256_cvtepu16_epi32(_mm_loadu_si128(cb_arr));
            let mut cr_i32 = _mm256_cvtepu16_epi32(_mm_loadu_si128(cr_arr));

            if needs_shift {
                y_i32 = _mm256_srl_epi32(y_i32, shift_v);
                cb_i32 = _mm256_srl_epi32(cb_i32, shift_v);
                cr_i32 = _mm256_srl_epi32(cr_i32, shift_v);
            }

            let yv = _mm256_mullo_epi32(_mm256_sub_epi32(y_i32, y_bias_v), y_scale_v);
            let cb_adj = _mm256_sub_epi32(cb_i32, bias128_v);
            let cr_adj = _mm256_sub_epi32(cr_i32, bias128_v);

            let r = _mm256_sra_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(yv, _mm256_mullo_epi32(cr_r_v, cr_adj)),
                    rnd_v,
                ),
                shr_v,
            );
            let g = _mm256_sra_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(yv, _mm256_mullo_epi32(cb_g_v, cb_adj)),
                        _mm256_mullo_epi32(cr_g_v, cr_adj),
                    ),
                    rnd_v,
                ),
                shr_v,
            );
            let b = _mm256_sra_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(yv, _mm256_mullo_epi32(cb_b_v, cb_adj)),
                    rnd_v,
                ),
                shr_v,
            );

            let r = _mm256_min_epi32(_mm256_max_epi32(r, zero), max255);
            let g = _mm256_min_epi32(_mm256_max_epi32(g, zero), max255);
            let b = _mm256_min_epi32(_mm256_max_epi32(b, zero), max255);

            let rg = _mm256_packs_epi32(r, g);
            let bz = _mm256_packs_epi32(b, zero);
            let packed = _mm256_packus_epi16(rg, bz);
            let interleaved = _mm256_shuffle_epi8(packed, shuffle);

            let mut buf = [0u8; 32];
            _mm256_storeu_si256(&mut buf, interleaved);
            rgb[out_idx..out_idx + 12].copy_from_slice(&buf[..12]);
            rgb[out_idx + 12..out_idx + 24].copy_from_slice(&buf[16..28]);
            out_idx += 24;

            x += 8;
        }

        for x in x_simd_end..x_end {
            scalar_pixel_444(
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// Pure-black YCbCr (Y=16, Cb=Cr=128 for BT.709 limited range) should
    /// convert to pure-black RGB (0,0,0). Regression gate for the
    /// matrix-coefficient + y_bias math.
    #[test]
    fn convert_420_black_bt709_limited() {
        let y = vec![16u16; 4]; // 2x2
        let cb = vec![128u16; 1]; // 1x1 (4:2:0)
        let cr = vec![128u16; 1];
        let mut rgb = vec![0u8; 4 * 3];
        convert_420_to_rgb(
            &y, &cb, &cr, 2,     /*y_stride*/
            1,     /*c_stride*/
            0,     /*y_start*/
            2,     /*y_end*/
            0,     /*x_start*/
            2,     /*x_end*/
            0,     /*shift*/
            false, /*limited range*/
            1,     /*BT.709*/
            &mut rgb,
        );
        // All four pixels = (0, 0, 0)
        assert_eq!(rgb, vec![0u8; 12]);
    }

    /// Pure-white YCbCr (Y=235, Cb=Cr=128 for BT.709 limited range) →
    /// pure-white RGB (255, 255, 255).
    #[test]
    fn convert_420_white_bt709_limited() {
        let y = vec![235u16; 4];
        let cb = vec![128u16; 1];
        let cr = vec![128u16; 1];
        let mut rgb = vec![0u8; 4 * 3];
        convert_420_to_rgb(&y, &cb, &cr, 2, 1, 0, 2, 0, 2, 0, false, 1, &mut rgb);
        for px in rgb.as_chunks::<3>().0 {
            assert_eq!(*px, [255, 255, 255]);
        }
    }

    #[test]
    fn convert_420_packed_simd_matches_scalar_with_strides_and_odd_crop() {
        let (y_stride, c_stride) = (49, 25);
        let (x_start, x_end, y_start, y_end) = (1, 39, 1, 6);
        let output_len = ((x_end - x_start) * (y_end - y_start) * 3) as usize;
        for depth in [8, 10, 12, 16] {
            let mask = (1u32 << depth) - 1;
            let make_plane = |len, seed| {
                (0..len)
                    .map(|i| ((i * seed + i * i * 67) & mask) as u16)
                    .collect::<alloc::vec::Vec<_>>()
            };
            let mut y = make_plane((y_stride * 7) as u32, 1498);
            let cb = make_plane((c_stride * 4) as u32, 911);
            let cr = make_plane((c_stride * 4) as u32, 1727);
            // Exercise both saturating ends, including out-of-range input.
            y[y_stride + 2] = u16::MAX;
            y[y_stride + 3] = 0;
            for (full_range, matrix) in [(false, 1), (true, 9), (false, 5)] {
                let mut expected = vec![0x5a; output_len + 12];
                let mut output = expected.clone();
                convert_420_to_rgb_scalar(
                    ScalarToken,
                    &y,
                    &cb,
                    &cr,
                    y_stride,
                    c_stride,
                    y_start,
                    y_end,
                    x_start,
                    x_end,
                    depth - 8,
                    full_range,
                    matrix,
                    &mut expected,
                );
                convert_420_to_rgb(
                    &y,
                    &cb,
                    &cr,
                    y_stride,
                    c_stride,
                    y_start,
                    y_end,
                    x_start,
                    x_end,
                    depth - 8,
                    full_range,
                    matrix,
                    &mut output,
                );
                assert_eq!(
                    output, expected,
                    "depth {depth}, full {full_range}, matrix {matrix}"
                );
                #[cfg(target_arch = "x86_64")]
                if let Some(token) = X64V2Token::summon() {
                    output.fill(0x5a);
                    convert_420_to_rgb_v2(
                        token,
                        &y,
                        &cb,
                        &cr,
                        y_stride,
                        c_stride,
                        y_start,
                        y_end,
                        x_start,
                        x_end,
                        depth - 8,
                        full_range,
                        matrix,
                        &mut output,
                    );
                    assert_eq!(
                        output, expected,
                        "SSE4.1 depth {depth}, full {full_range}, matrix {matrix}"
                    );
                }
            }
        }
    }

    /// 4:4:4 SIMD↔scalar parity: the dispatched `convert_444_to_rgb` (AVX2 on
    /// x86, scalar elsewhere) must be bit-exact with an independent scalar
    /// reference over a width that exercises both the SIMD body (16-px stride)
    /// and the scalar tail. Covers black, white, and a full Y/Cb/Cr ramp.
    #[test]
    fn convert_444_matches_scalar_reference() {
        let (w, h) = (20usize, 3usize); // 20 = one 16-px SIMD block + 4-px tail
        let mut y = vec![0u16; w * h];
        let mut cb = vec![0u16; w * h];
        let mut cr = vec![0u16; w * h];
        for j in 0..h {
            for i in 0..w {
                let p = j * w + i;
                y[p] = ((i * 13 + j * 7) % 256) as u16;
                cb[p] = ((i * 5 + j * 11 + 30) % 256) as u16;
                cr[p] = ((i * 3 + j * 17 + 200) % 256) as u16;
            }
        }
        for &(full_range, matrix) in &[(false, 1u8), (true, 9u8), (false, 5u8)] {
            let mut got = vec![0u8; w * h * 3];
            convert_444_to_rgb(
                &y, &cb, &cr, w, w, 0, h as u32, 0, w as u32, 0, full_range, matrix, &mut got,
            );
            // Independent scalar reference.
            let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rnd, shr) =
                get_coefficients(full_range, matrix);
            let mut want = vec![0u8; w * h * 3];
            let mut o = 0;
            for p in 0..w * h {
                let yv = (y[p] as i32 - y_bias) * y_scale;
                let cbv = cb[p] as i32 - 128;
                let crv = cr[p] as i32 - 128;
                want[o] = (((yv + cr_r * crv + rnd) >> shr).clamp(0, 255)) as u8;
                want[o + 1] = (((yv + cb_g * cbv + cr_g * crv + rnd) >> shr).clamp(0, 255)) as u8;
                want[o + 2] = (((yv + cb_b * cbv + rnd) >> shr).clamp(0, 255)) as u8;
                o += 3;
            }
            assert_eq!(
                got, want,
                "444 SIMD≠scalar for full_range={full_range} matrix={matrix}"
            );
        }
    }

    /// Pure-red BT.709 limited range: Y=63, Cb=102, Cr=240 → RGB(255, 0, 0).
    /// Values from the ITU-T H.273 Table 4 BT.709 inverse matrix.
    #[test]
    fn convert_420_red_bt709_limited() {
        let y = vec![63u16; 4];
        let cb = vec![102u16; 1];
        let cr = vec![240u16; 1];
        let mut rgb = vec![0u8; 4 * 3];
        convert_420_to_rgb(&y, &cb, &cr, 2, 1, 0, 2, 0, 2, 0, false, 1, &mut rgb);
        // Allow ±2 channel-steps for fixed-point rounding noise.
        for px in rgb.as_chunks::<3>().0 {
            assert!(
                px[0] >= 250 && px[1] <= 5 && px[2] <= 5,
                "expected red ~(255,0,0), got {:?}",
                px
            );
        }
    }

    /// Full-range BT.601 gray: Y=128, Cb=Cr=128 → RGB(128, 128, 128).
    /// Exercises both the full_range path and the matrix_coeffs=5 fallback.
    #[test]
    fn convert_420_gray_bt601_full() {
        let y = vec![128u16; 4];
        let cb = vec![128u16; 1];
        let cr = vec![128u16; 1];
        let mut rgb = vec![0u8; 4 * 3];
        convert_420_to_rgb(&y, &cb, &cr, 2, 1, 0, 2, 0, 2, 0, true, 5, &mut rgb);
        for px in rgb.as_chunks::<3>().0 {
            assert_eq!(*px, [128, 128, 128]);
        }
    }
}
