use archmage::prelude::*;

/// Select and apply the luma filter to an eight-by-four footprint.
/// Each vector pairs four p-side samples with the corresponding four q-side
/// samples, so both sides use the same arithmetic.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn filter_luma(
    token: X64V2Token,
    plane: &mut [u16],
    base: usize,
    stride: usize,
    vertical: bool,
    beta: i16,
    tc: i16,
    max: i16,
) -> bool {
    filter_luma_inner(token, plane, base, stride, vertical, beta, tc, max)
}

#[arcane(import_intrinsics)]
#[allow(clippy::too_many_arguments)]
fn filter_luma_inner(
    _token: X64V2Token,
    plane: &mut [u16],
    base: usize,
    stride: usize,
    vertical: bool,
    beta: i16,
    tc: i16,
    max: i16,
) -> bool {
    if beta == 0 {
        return true;
    }
    let [s0, s1, s2, s3] = if vertical {
        let [a, b, c, d] = core::array::from_fn(|row| {
            _mm_loadu_si128(plane[base + row * stride..].first_chunk::<8>().unwrap())
        });
        let ab_p = _mm_unpacklo_epi16(a, b);
        let cd_p = _mm_unpacklo_epi16(c, d);
        let ab_q = _mm_unpackhi_epi16(a, b);
        let cd_q = _mm_unpackhi_epi16(c, d);
        let p32 = _mm_unpacklo_epi32(ab_p, cd_p);
        let p10 = _mm_unpackhi_epi32(ab_p, cd_p);
        let q01 = _mm_unpacklo_epi32(ab_q, cd_q);
        let q23 = _mm_unpackhi_epi32(ab_q, cd_q);
        [
            _mm_unpacklo_epi64(_mm_srli_si128::<8>(p10), q01),
            _mm_unpacklo_epi64(p10, _mm_srli_si128::<8>(q01)),
            _mm_unpacklo_epi64(_mm_srli_si128::<8>(p32), q23),
            _mm_unpacklo_epi64(p32, _mm_srli_si128::<8>(q23)),
        ]
    } else {
        let load = |row| _mm_loadu_si64(plane[base + row * stride..].first_chunk::<4>().unwrap());
        core::array::from_fn(|i| _mm_unpacklo_epi64(load(3 - i), load(4 + i)))
    };
    let max = _mm_set1_epi16(max);
    let largest = _mm_max_epu16(_mm_max_epu16(s0, s1), _mm_max_epu16(s2, s3));
    let over = _mm_subs_epu16(largest, max);
    if _mm_testz_si128(over, over) == 0 {
        // Uninitialized or out-of-range samples need the scalar arithmetic.
        return false;
    }

    let other = |sample| _mm_shuffle_epi32::<0x4e>(sample);
    let double = |sample| _mm_slli_epi16::<1>(sample);
    let curve = _mm_abs_epi16(_mm_sub_epi16(_mm_add_epi16(s0, s2), double(s1)));
    let dp = _mm_extract_epi16::<0>(curve) + _mm_extract_epi16::<3>(curve);
    let dq = _mm_extract_epi16::<4>(curve) + _mm_extract_epi16::<7>(curve);
    if dp + dq >= i32::from(beta) {
        return true;
    }
    let gap = _mm_abs_epi16(_mm_sub_epi16(s3, s0));
    let low_curvature = _mm_cmpgt_epi16(
        _mm_set1_epi16(beta >> 2),
        double(_mm_add_epi16(curve, other(curve))),
    );
    let flat_sides = _mm_cmpgt_epi16(_mm_set1_epi16(beta >> 3), _mm_add_epi16(gap, other(gap)));
    let small_step = _mm_cmpgt_epi16(
        _mm_set1_epi16((5 * tc + 1) >> 1),
        _mm_abs_epi16(_mm_sub_epi16(s0, other(s0))),
    );
    let strong = _mm_movemask_epi8(_mm_and_si128(
        low_curvature,
        _mm_and_si128(flat_sides, small_step),
    )) & 0xc3
        == 0xc3;
    let limit = i32::from((beta + (beta >> 1)) >> 3);
    let filter_inner = (dp < limit, dq < limit);
    let zero = _mm_setzero_si128();
    let (s0, s1, s2) = if strong {
        let limit = _mm_set1_epi16(tc * 2);
        let update = |sample, filtered| {
            _mm_min_epi16(
                _mm_max_epi16(filtered, _mm_sub_epi16(sample, limit)),
                _mm_add_epi16(sample, limit),
            )
        };
        let middle = _mm_add_epi16(s0, other(s0));
        let round4 = _mm_set1_epi16(4);
        let r0 = _mm_add_epi16(
            _mm_add_epi16(s2, other(s1)),
            double(_mm_add_epi16(middle, s1)),
        );
        let r1 = _mm_add_epi16(_mm_add_epi16(s2, s1), middle);
        let r2 = _mm_add_epi16(
            _mm_add_epi16(double(s3), _mm_add_epi16(double(s2), s2)),
            _mm_add_epi16(s1, middle),
        );
        (
            update(s0, _mm_srli_epi16::<3>(_mm_add_epi16(r0, round4))),
            update(
                s1,
                _mm_srli_epi16::<2>(_mm_add_epi16(r1, _mm_set1_epi16(2))),
            ),
            update(s2, _mm_srli_epi16::<3>(_mm_add_epi16(r2, round4))),
        )
    } else {
        let clip = |v| _mm_max_epi16(zero, _mm_min_epi16(v, max));
        let clamp_delta = |v, limit: i16| {
            _mm_max_epi16(
                _mm_set1_epi16(-limit),
                _mm_min_epi16(v, _mm_set1_epi16(limit)),
            )
        };
        let diff0 = _mm_sub_epi16(other(s0), s0);
        let diff1 = _mm_sub_epi16(other(s1), s1);
        let raw = _mm_srai_epi16::<4>(_mm_add_epi16(
            _mm_sub_epi16(
                _mm_mullo_epi16(diff0, _mm_set1_epi16(9)),
                _mm_mullo_epi16(diff1, _mm_set1_epi16(3)),
            ),
            _mm_set1_epi16(8),
        ));
        // Round the p side once, then negate it for the q side.
        let delta = _mm_unpacklo_epi64(raw, _mm_sub_epi16(zero, raw));
        let active = _mm_cmpgt_epi16(_mm_set1_epi16(tc * 10), _mm_abs_epi16(delta));
        if _mm_testz_si128(active, active) != 0 {
            return true;
        }
        let delta = clamp_delta(delta, tc);
        let next0 = _mm_blendv_epi8(s0, clip(_mm_add_epi16(s0, delta)), active);
        let next1 = if filter_inner.0 || filter_inner.1 {
            let sides = _mm_set_epi64x(-i64::from(filter_inner.1), -i64::from(filter_inner.0));
            let adjust = _mm_srai_epi16::<1>(_mm_add_epi16(
                _mm_sub_epi16(_mm_avg_epu16(s2, s0), s1),
                delta,
            ));
            let next = clip(_mm_add_epi16(s1, clamp_delta(adjust, tc >> 1)));
            _mm_blendv_epi8(s1, next, _mm_and_si128(active, sides))
        } else {
            s1
        };
        (next0, next1, s2)
    };

    if vertical {
        let p32 = _mm_unpacklo_epi16(s3, s2);
        let p10 = _mm_unpacklo_epi16(s1, s0);
        let q01 = _mm_unpackhi_epi16(s0, s1);
        let q23 = _mm_unpackhi_epi16(s2, s3);
        let p_ab = _mm_unpacklo_epi32(p32, p10);
        let p_cd = _mm_unpackhi_epi32(p32, p10);
        let q_ab = _mm_unpacklo_epi32(q01, q23);
        let q_cd = _mm_unpackhi_epi32(q01, q23);
        let rows = [
            _mm_unpacklo_epi64(p_ab, q_ab),
            _mm_unpackhi_epi64(p_ab, q_ab),
            _mm_unpacklo_epi64(p_cd, q_cd),
            _mm_unpackhi_epi64(p_cd, q_cd),
        ];
        for (row, values) in rows.into_iter().enumerate() {
            _mm_storeu_si128(
                plane[base + row * stride..].first_chunk_mut::<8>().unwrap(),
                values,
            );
        }
    } else {
        let mut store = |row, values| {
            _mm_storeu_si64(
                plane[base + row * stride..].first_chunk_mut::<4>().unwrap(),
                values,
            );
        };
        store(3, s0);
        store(4, _mm_srli_si128::<8>(s0));
        if strong || filter_inner.0 {
            store(2, s1);
        }
        if strong || filter_inner.1 {
            store(5, _mm_srli_si128::<8>(s1));
        }
        if strong {
            store(1, s2);
            store(6, _mm_srli_si128::<8>(s2));
        }
    }
    true
}
