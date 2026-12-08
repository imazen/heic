//! Write pairs of 4:2:0 rows directly as opaque RGBA.

use archmage::{X64V2Token, arcane};

use crate::hevc::{DecodedFrame, color_convert::get_coefficients};

pub(super) fn convert_rows<'a>(
    token: X64V2Token,
    frame: &DecodedFrame,
    top: u32,
    color: (bool, u8),
    rows: impl Iterator<Item = &'a mut [u8]>,
) {
    let mut rows = rows.peekable();
    let Some(width) = rows.peek().map(|row| row.len() / 4) else {
        return;
    };
    if !width.is_multiple_of(8) {
        super::convert_rows_via_rgb(frame, top, color, false, rows);
        return;
    }
    let mut tail = None;
    let mut next_y = top;
    let mut pairs = core::iter::from_fn(|| {
        let first = rows.next()?;
        let Some(second) = rows.next() else {
            tail = Some(first);
            return None;
        };
        next_y += 2;
        Some([first, second])
    });
    if frame.bit_depth == 8 {
        convert_pairs::<false>(token, frame, top, width, color, &mut pairs);
    } else {
        convert_pairs::<true>(token, frame, top, width, color, &mut pairs);
    }
    if let Some(tail) = tail {
        super::convert_rows_via_rgb(frame, next_y, color, false, [tail]);
    }
}

#[arcane(import_intrinsics)]
fn convert_pairs<'a, const SHIFT: bool>(
    _token: X64V2Token,
    frame: &DecodedFrame,
    top: u32,
    width: usize,
    (full_range, matrix): (bool, u8),
    pairs: &mut dyn Iterator<Item = [&'a mut [u8]; 2]>,
) {
    let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, round, shrink) =
        get_coefficients(full_range, matrix);
    // PMADDWD reads signed words. XORing the sign bit subtracts 32768
    // from each unsigned sample. Fold the correction, color bias, and
    // rounding into the channel offsets before the final shift.
    const WORD_BIAS: i32 = 32768;
    let y_offset = (WORD_BIAS - y_bias) * y_scale + round;
    let chroma_offset = WORD_BIAS - 128;
    let r_offset = _mm_set1_epi32(y_offset + chroma_offset * cr_r);
    let g_offset = _mm_set1_epi32(y_offset + chroma_offset * (cb_g + cr_g));
    let b_offset = _mm_set1_epi32(y_offset + chroma_offset * cb_b);
    let red = _mm_set1_epi32(cr_r << 16);
    let green = _mm_set1_epi32(cr_g << 16 | i32::from(cb_g as u16));
    let blue = _mm_set1_epi32(cb_b);
    let luma_scale = _mm_set1_epi32(y_scale);
    let signed_bias = _mm_set1_epi16(i16::MIN);
    let zero = _mm_setzero_si128();
    let alpha = _mm_set1_epi8(-1);
    let shrink = _mm_cvtsi32_si128(shrink);
    let shift = _mm_cvtsi32_si128(i32::from(frame.bit_depth - 8));
    let left = frame.crop_left as usize;
    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();
    for (pair, [first, second]) in pairs.enumerate() {
        let y = top as usize + pair * 2;
        let y0 = y * y_stride + left;
        let y1 = y0 + y_stride;
        let start = y / 2 * c_stride + left / 2;
        let end = start + width / 2;
        let cb = frame.cb_plane[start..end].as_chunks::<4>().0;
        let cr = frame.cr_plane[start..end].as_chunks::<4>().0;
        let y0 = frame.y_plane[y0..y0 + width].as_chunks::<8>().0;
        let y1 = frame.y_plane[y1..y1 + width].as_chunks::<8>().0;
        let dest0 = first.as_chunks_mut::<32>().0;
        let dest1 = second.as_chunks_mut::<32>().0;
        for (((cb, cr), (y0, y1)), (dest0, dest1)) in cb
            .iter()
            .zip(cr)
            .zip(y0.iter().zip(y1))
            .zip(dest0.iter_mut().zip(dest1))
        {
            let mut cb = _mm_loadu_si64(cb);
            let mut cr = _mm_loadu_si64(cr);
            if SHIFT {
                cb = _mm_srl_epi16(cb, shift);
                cr = _mm_srl_epi16(cr, shift);
            }
            let chroma = _mm_unpacklo_epi16(
                _mm_xor_si128(cb, signed_bias),
                _mm_xor_si128(cr, signed_bias),
            );
            let r = _mm_add_epi32(_mm_madd_epi16(chroma, red), r_offset);
            let g = _mm_add_epi32(_mm_madd_epi16(chroma, green), g_offset);
            let b = _mm_add_epi32(_mm_madd_epi16(chroma, blue), b_offset);

            let r_lo = _mm_unpacklo_epi32(r, r);
            let r_hi = _mm_unpackhi_epi32(r, r);
            let g_lo = _mm_unpacklo_epi32(g, g);
            let g_hi = _mm_unpackhi_epi32(g, g);
            let b_lo = _mm_unpacklo_epi32(b, b);
            let b_hi = _mm_unpackhi_epi32(b, b);
            for (luma, output) in [(y0, dest0), (y1, dest1)] {
                let mut luma = _mm_loadu_si128(luma);
                if SHIFT {
                    luma = _mm_srl_epi16(luma, shift);
                }
                let luma = _mm_xor_si128(luma, signed_bias);
                let y_lo = _mm_madd_epi16(_mm_unpacklo_epi16(luma, zero), luma_scale);
                let y_hi = _mm_madd_epi16(_mm_unpackhi_epi16(luma, zero), luma_scale);
                let channel = |lo, hi| {
                    _mm_packs_epi32(
                        _mm_sra_epi32(_mm_add_epi32(y_lo, lo), shrink),
                        _mm_sra_epi32(_mm_add_epi32(y_hi, hi), shrink),
                    )
                };
                let rg = _mm_packus_epi16(channel(r_lo, r_hi), channel(g_lo, g_hi));
                let b = channel(b_lo, b_hi);
                let b = _mm_packus_epi16(b, b);
                let rg = _mm_unpacklo_epi8(rg, _mm_srli_si128::<8>(rg));
                let ba = _mm_unpacklo_epi8(b, alpha);
                let [first, second] = output.as_chunks_mut::<16>().0 else {
                    unreachable!()
                };
                _mm_storeu_si128(first, _mm_unpacklo_epi16(rg, ba));
                _mm_storeu_si128(second, _mm_unpackhi_epi16(rg, ba));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn packed_sse_rows_match_rgb_conversion_with_crop_and_padding() {
    use archmage::SimdToken;
    let token = X64V2Token::summon().expect("SSE4.1 conversion requires an x86-64-v2 CPU");
    for depth in [8, 10, 12, 16] {
        let mut frame = DecodedFrame::with_params(48, 8, depth, 1).unwrap();
        frame.crop_left = 2;
        for (i, value) in frame.y_plane.iter_mut().enumerate() {
            *value = (i as u16).wrapping_mul(7919);
        }
        for (i, (cb, cr)) in frame
            .cb_plane
            .iter_mut()
            .zip(&mut frame.cr_plane)
            .enumerate()
        {
            *cb = (i as u16).wrapping_mul(3217);
            *cr = (i as u16).wrapping_mul(1277);
        }
        for (width, height) in [(40, 4), (40, 3), (40, 1), (37, 3), (40, 0)] {
            let row = width * 4;
            let stride = row + 11;
            let mut expected = vec![123; height * stride];
            let mut actual = expected.clone();
            for color in [
                (false, 1),
                (true, 1),
                (false, 6),
                (true, 6),
                (false, 9),
                (true, 9),
            ] {
                super::convert_rows_via_rgb(
                    &frame,
                    2,
                    color,
                    false,
                    expected.chunks_exact_mut(stride).map(|r| &mut r[..row]),
                );
                convert_rows(
                    token,
                    &frame,
                    2,
                    color,
                    actual.chunks_exact_mut(stride).map(|r| &mut r[..row]),
                );
                assert_eq!(
                    actual, expected,
                    "depth {depth}, color {color:?}, {width}x{height}"
                );
            }
        }
    }
}
