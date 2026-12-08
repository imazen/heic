//! Write rotated color-converted strips into a tile's disjoint output rows.

use alloc::vec::Vec;

#[cfg(target_os = "android")]
pub(super) use archmage::X64V2Token as RotationToken;
#[cfg(not(target_os = "android"))]
pub(super) use archmage::X64V3Token as RotationToken;
use archmage::attune;
#[cfg(target_os = "windows")]
use archmage::{X64V3Token, arcane};
#[cfg(target_os = "android")]
use rotate_strip_v2_t as rotate_strip;
#[cfg(not(target_os = "android"))]
use rotate_strip_v3_t as rotate_strip;
use whereat::at;
use zenpixels::Orientation;

use super::convert_420_to_rgba;
use crate::{HeicError, Result};

pub(super) fn convert_rotated_tile(
    token: RotationToken,
    tile: &crate::hevc::DecodedFrame,
    orientation: Orientation,
    color: (bool, u8),
    rows: &mut [&mut [u8]],
    scratch: &mut Vec<u8>,
) -> Result<()> {
    // Consume the packed strip while it is hot rather than staging the whole tile.
    const STRIP_ROWS: usize = 32;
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

#[cfg_attr(target_os = "android", attune(_v2_t, import_intrinsics))]
#[cfg_attr(not(target_os = "android"), attune(_v3_t, import_intrinsics))]
fn rotate_strip<const CLOCKWISE: bool>(
    _token: Token,
    src: &[u8],
    dst: &mut [&mut [u8]],
    left: usize,
    height: usize,
) {
    let width = dst.len();
    let stride = width * 4;
    let full_w = width & !3;
    let full_h = height & !3;
    let src_rows = src.chunks_exact(stride);
    for (row, block) in src.chunks_exact(stride * 4).enumerate() {
        let y = row * 4;
        let dx = (left + if CLOCKWISE { height - y - 4 } else { y }) * 4;
        for x in (0..full_w).step_by(4) {
            let [a, b, c, d] = core::array::from_fn(|i| {
                let r = if CLOCKWISE { 3 - i } else { i };
                _mm_loadu_si128(block[r * stride + x * 4..].first_chunk::<16>().unwrap())
            });
            let ab_lo = _mm_unpacklo_epi32(a, b);
            let ab_hi = _mm_unpackhi_epi32(a, b);
            let cd_lo = _mm_unpacklo_epi32(c, d);
            let cd_hi = _mm_unpackhi_epi32(c, d);
            let columns = [
                _mm_unpacklo_epi64(ab_lo, cd_lo),
                _mm_unpackhi_epi64(ab_lo, cd_lo),
                _mm_unpacklo_epi64(ab_hi, cd_hi),
                _mm_unpackhi_epi64(ab_hi, cd_hi),
            ];
            for (i, col) in columns.into_iter().enumerate() {
                let dy = if CLOCKWISE { x + i } else { width - 1 - x - i };
                _mm_storeu_si128(dst[dy][dx..].first_chunk_mut::<16>().unwrap(), col);
            }
        }
    }
    for (y, source) in src_rows.enumerate() {
        let dx = (left + if CLOCKWISE { height - 1 - y } else { y }) * 4;
        for x in if y < full_h { full_w..width } else { 0..width } {
            let dy = if CLOCKWISE { x } else { width - 1 - x };
            dst[dy][dx..dx + 4].copy_from_slice(&source[x * 4..x * 4 + 4]);
        }
    }
}

#[cfg(target_os = "windows")]
pub(super) fn convert_identity_tile(
    token: X64V3Token,
    tile: &crate::hevc::DecodedFrame,
    color: (bool, u8),
    rows: &mut [&mut [u8]],
) {
    if tile.bit_depth == 8 {
        convert_identity_pairs::<false>(token, tile, color, rows);
    } else {
        convert_identity_pairs::<true>(token, tile, color, rows);
    }
}

#[cfg(target_os = "windows")]
#[arcane(import_intrinsics)]
fn convert_identity_pairs<const SHIFT: bool>(
    _token: X64V3Token,
    tile: &crate::hevc::DecodedFrame,
    (full_range, matrix): (bool, u8),
    rows: &mut [&mut [u8]],
) {
    let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rnd, shr) =
        crate::hevc::color_convert::get_coefficients(full_range, matrix);
    let cr_r = _mm256_set1_epi32(cr_r);
    let cb_g = _mm256_set1_epi32(cb_g);
    let cr_g = _mm256_set1_epi32(cr_g);
    let cb_b = _mm256_set1_epi32(cb_b);
    let y_bias = _mm256_set1_epi32(y_bias);
    let y_scale = _mm256_set1_epi32(y_scale);
    let rnd = _mm256_set1_epi32(rnd);
    let bias = _mm256_set1_epi32(128);
    let alpha = _mm256_set1_epi32(255);
    let shr = _mm_cvtsi32_si128(shr);
    let shift = _mm_cvtsi32_si128(i32::from(tile.bit_depth - 8));
    let rgba_order = _mm256_setr_epi8(
        0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15, 0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10,
        14, 3, 7, 11, 15,
    );

    let width = rows[0].len() / 4;
    let y_stride = tile.y_stride();
    let c_stride = tile.c_stride();
    let x_start = tile.crop_left as usize;
    for (pair, [top, bottom]) in rows.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let y = tile.crop_top as usize + 2 * pair;
        let top_y = y * y_stride + x_start;
        let bottom_y = top_y + y_stride;
        let chroma = y / 2 * c_stride + x_start / 2;
        let y_rows = [
            &tile.y_plane[top_y..top_y + width],
            &tile.y_plane[bottom_y..bottom_y + width],
        ];
        let mut targets = [&mut **top, &mut **bottom];
        let cb = tile.cb_plane[chroma..chroma + width / 2].as_chunks::<4>().0;
        let cr = tile.cr_plane[chroma..chroma + width / 2].as_chunks::<4>().0;
        for (column, (cb, cr)) in cb.iter().zip(cr).enumerate() {
            let cb = _mm_loadu_si64(cb);
            let cr = _mm_loadu_si64(cr);
            let mut cb = _mm256_cvtepu16_epi32(_mm_unpacklo_epi16(cb, cb));
            let mut cr = _mm256_cvtepu16_epi32(_mm_unpacklo_epi16(cr, cr));
            if SHIFT {
                cb = _mm256_srl_epi32(cb, shift);
                cr = _mm256_srl_epi32(cr, shift);
            }
            let cb = _mm256_sub_epi32(cb, bias);
            let cr = _mm256_sub_epi32(cr, bias);
            let r = _mm256_mullo_epi32(cr, cr_r);
            let g = _mm256_add_epi32(_mm256_mullo_epi32(cb, cb_g), _mm256_mullo_epi32(cr, cr_g));
            let b = _mm256_mullo_epi32(cb, cb_b);
            for (luma, output) in y_rows.iter().zip(&mut targets) {
                let x = column * 8;
                let mut lum =
                    _mm256_cvtepu16_epi32(_mm_loadu_si128(luma[x..].first_chunk::<8>().unwrap()));
                if SHIFT {
                    lum = _mm256_srl_epi32(lum, shift);
                }
                let lum = _mm256_add_epi32(
                    _mm256_mullo_epi32(_mm256_sub_epi32(lum, y_bias), y_scale),
                    rnd,
                );
                let r = _mm256_sra_epi32(_mm256_add_epi32(lum, r), shr);
                let g = _mm256_sra_epi32(_mm256_add_epi32(lum, g), shr);
                let b = _mm256_sra_epi32(_mm256_add_epi32(lum, b), shr);
                let rg = _mm256_packs_epi32(r, g);
                let ba = _mm256_packs_epi32(b, alpha);
                let rgba = _mm256_shuffle_epi8(_mm256_packus_epi16(rg, ba), rgba_order);
                _mm256_storeu_si256(output[x * 4..].first_chunk_mut::<32>().unwrap(), rgba);
            }
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
#[test]
fn paired_rgba_preserves_cropped_output_and_padding() {
    use crate::decode::parallel::{convert_420_rgba_rows, paired_conversion_frame};
    use archmage::SimdToken;

    let Some(token) = X64V3Token::summon() else {
        return;
    };
    for depth in [8, 10, 12] {
        let tile = paired_conversion_frame(depth);
        for color in [(false, 1), (true, 9), (false, 5)] {
            let mut actual = [[0x63; 72]; 4];
            let mut expected = actual;
            let mut rows = actual.each_mut().map(|row| &mut row[4..68]);
            convert_identity_tile(token, &tile, color, &mut rows);
            convert_420_rgba_rows(
                &tile,
                tile.crop_top,
                color,
                false,
                expected.iter_mut().map(|row| &mut row[4..68]),
            );
            assert_eq!(actual, expected, "{depth}-bit, {color:?}");
        }
    }
}
