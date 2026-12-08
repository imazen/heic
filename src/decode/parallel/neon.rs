//! Convert pairs of 4:2:0 rows to RGBA or BGRA with one chroma calculation per pair.

use archmage::{NeonToken, arcane};

use crate::hevc::{DecodedFrame, color_convert::get_coefficients};

#[inline(never)]
pub(super) fn convert_pairs<const SHIFT: bool, const BGRA: bool>(
    token: NeonToken,
    frame: &DecodedFrame,
    top: u32,
    width: usize,
    color: (bool, u8),
    output: &mut [u8],
) {
    let row_bytes = width * 4;
    let pairs = output.chunks_exact_mut(row_bytes * 2).map(|pair| {
        let (first, second) = pair.split_at_mut(row_bytes);
        [first, second]
    });
    convert_pairs_neon::<SHIFT, BGRA, _>(token, frame, top, width, color, pairs);
}

/// Write directly into the tile's segments of the final output rows.
#[cfg(all(target_os = "android", feature = "fast-transpose"))]
pub(in crate::decode) fn convert_disjoint_pairs(
    token: NeonToken,
    frame: &DecodedFrame,
    color: (bool, u8),
    rows: &mut [&mut [u8]],
) {
    let width = rows[0].len() / 4;
    let pairs = rows
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .map(|[first, second]| [&mut **first, &mut **second]);
    if frame.bit_depth == 8 {
        convert_pairs_neon::<false, false, _>(token, frame, frame.crop_top, width, color, pairs);
    } else {
        convert_pairs_neon::<true, false, _>(token, frame, frame.crop_top, width, color, pairs);
    }
}

#[arcane(import_intrinsics)]
fn convert_pairs_neon<
    'a,
    const SHIFT: bool,
    const BGRA: bool,
    I: Iterator<Item = [&'a mut [u8]; 2]>,
>(
    _token: NeonToken,
    frame: &DecodedFrame,
    top: u32,
    width: usize,
    (full_range, matrix): (bool, u8),
    pairs: I,
) {
    let (cr_r, cb_g, cr_g, cb_b, y_bias, y_scale, rnd, shr) = get_coefficients(full_range, matrix);
    let cr_r = vdupq_n_s32(cr_r);
    let cb_g = vdupq_n_s32(cb_g);
    let cr_g = vdupq_n_s32(cr_g);
    let cb_b = vdupq_n_s32(cb_b);
    let y_bias = vdupq_n_s32(y_bias);
    let y_scale = vdupq_n_s32(y_scale);
    let rnd = vdupq_n_s32(rnd);
    let cbcr_bias = vdupq_n_s32(128);
    let shr = vdupq_n_s32(-shr);
    let shift = -(i16::from(frame.bit_depth) - 8);
    let alpha = vdup_n_u8(255);
    let left = frame.crop_left as usize;
    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();
    for (pair, mut targets) in pairs.enumerate() {
        let y = top as usize + pair * 2;
        let first_y = y * y_stride + left;
        let last_y = first_y + y_stride;
        let chroma = y / 2 * c_stride + left / 2;
        let rows_y = [
            &frame.y_plane[first_y..first_y + width],
            &frame.y_plane[last_y..last_y + width],
        ];
        let cb = &frame.cb_plane[chroma..chroma + width / 2];
        let cr = &frame.cr_plane[chroma..chroma + width / 2];
        for (column, (cb, cr)) in cb
            .as_chunks::<4>()
            .0
            .iter()
            .zip(cr.as_chunks::<4>().0)
            .enumerate()
        {
            let mut cb = vld1_u16(cb);
            let mut cr = vld1_u16(cr);
            if SHIFT {
                cb = vshl_u16(cb, vdup_n_s16(shift));
                cr = vshl_u16(cr, vdup_n_s16(shift));
            }
            let cb = vsubq_s32(vreinterpretq_s32_u32(vmovl_u16(cb)), cbcr_bias);
            let cr = vsubq_s32(vreinterpretq_s32_u32(vmovl_u16(cr)), cbcr_bias);
            let colors = [
                vmulq_s32(cr, cr_r),
                vmlaq_s32(vmulq_s32(cb, cb_g), cr, cr_g),
                vmulq_s32(cb, cb_b),
            ];
            for (luma, output) in rows_y.iter().zip(&mut targets) {
                let x = column * 8;
                let mut y = vld1q_u16(luma[x..].first_chunk::<8>().unwrap());
                if SHIFT {
                    y = vshlq_u16(y, vdupq_n_s16(shift));
                }
                let y_lo = vreinterpretq_s32_u32(vmovl_u16(vget_low_u16(y)));
                let y_hi = vreinterpretq_s32_u32(vmovl_high_u16(y));
                let y_lo = vmlaq_s32(rnd, vsubq_s32(y_lo, y_bias), y_scale);
                let y_hi = vmlaq_s32(rnd, vsubq_s32(y_hi, y_bias), y_scale);
                let [r, g, b] = colors.map(|c| {
                    let lo = vshlq_s32(vaddq_s32(y_lo, vzip1q_s32(c, c)), shr);
                    let hi = vshlq_s32(vaddq_s32(y_hi, vzip2q_s32(c, c)), shr);
                    vqmovn_u16(vcombine_u16(vqmovun_s32(lo), vqmovun_s32(hi)))
                });
                let (r, b) = if BGRA { (b, r) } else { (r, b) };
                let rg = vzip_u8(r, g);
                let ba = vzip_u8(b, alpha);
                let rg = vreinterpretq_u16_u8(vcombine_u8(rg.0, rg.1));
                let ba = vreinterpretq_u16_u8(vcombine_u8(ba.0, ba.1));
                let rgba = vzipq_u16(rg, ba);
                let target = output[x * 4..].first_chunk_mut::<32>().unwrap();
                let target = bytemuck::cast_mut::<[u8; 32], [[u8; 16]; 2]>(target);
                vst1q_u8_x2(
                    target,
                    uint8x16x2_t(vreinterpretq_u8_u16(rgba.0), vreinterpretq_u8_u16(rgba.1)),
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn packed_neon_pairs_match_row_conversion() {
    use super::convert_420_rgba_rows;
    use archmage::SimdToken;

    let token = NeonToken::summon().expect("NEON is required on this target");
    const WIDTH: usize = 40;
    const HEIGHT: usize = 4;
    const ROW_BYTES: usize = WIDTH * 4;
    let mut expected = [0; ROW_BYTES * HEIGHT];
    let mut actual = [0; ROW_BYTES * HEIGHT];
    for depth in [8, 10, 12] {
        let mut frame = DecodedFrame::with_params(48, 8, depth, 1).unwrap();
        frame.crop_left = 2;
        for (i, sample) in frame.y_plane.iter_mut().enumerate() {
            *sample = ((i * 107 + i / 3) % (1 << depth)) as u16;
        }
        for (i, (cb, cr)) in frame
            .cb_plane
            .iter_mut()
            .zip(&mut frame.cr_plane)
            .enumerate()
        {
            *cb = ((i * 139 + 31) % (1 << depth)) as u16;
            *cr = ((i * 109 + 73) % (1 << depth)) as u16;
        }
        for full_range in [false, true] {
            for matrix in [1, 6, 9] {
                let color = (full_range, matrix);
                convert_420_rgba_rows(
                    &frame,
                    2,
                    color,
                    false,
                    expected
                        .as_chunks_mut::<ROW_BYTES>()
                        .0
                        .iter_mut()
                        .map(|row| row.as_mut_slice()),
                );
                if depth == 8 {
                    convert_pairs::<false, false>(token, &frame, 2, WIDTH, color, &mut actual);
                } else {
                    convert_pairs::<true, false>(token, &frame, 2, WIDTH, color, &mut actual);
                }
                assert!(actual == expected, "{depth} bit, {color:?}");
                if depth == 8 {
                    convert_pairs::<false, true>(token, &frame, 2, WIDTH, color, &mut actual);
                } else {
                    convert_pairs::<true, true>(token, &frame, 2, WIDTH, color, &mut actual);
                }
                for (pixel, &[r, g, b, a]) in actual
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(expected.as_chunks::<4>().0)
                {
                    assert_eq!(*pixel, [b, g, r, a], "{depth} bit, {color:?}");
                }
                #[cfg(all(target_os = "android", feature = "fast-transpose"))]
                {
                    let mut padded = [[0xa5; ROW_BYTES + 8]; HEIGHT];
                    let mut rows = padded.each_mut().map(|row| &mut row[4..ROW_BYTES + 4]);
                    frame.crop_top = 2;
                    convert_disjoint_pairs(token, &frame, color, &mut rows);
                    frame.crop_top = 0;
                    for (row, expected) in padded.iter().zip(expected.as_chunks::<ROW_BYTES>().0) {
                        assert_eq!(&row[4..ROW_BYTES + 4], expected, "{depth} bit, {color:?}");
                        assert_eq!(row[..4], [0xa5; 4]);
                        assert_eq!(row[ROW_BYTES + 4..], [0xa5; 4]);
                    }
                }
            }
        }
    }
}
