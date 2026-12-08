use archmage::prelude::*;
use safe_unaligned_simd::wasm32::{v128_load, v128_load64_zero, v128_store};

/// Filter four luma samples along the edge. Each vector holds the four
/// samples at one distance from the edge, first on the p side then on q.
/// The caller checks the footprint and limits the sample range to 10 bits.
#[arcane]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn filter_luma(
    _token: Wasm128Token,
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
    let [near, inner, outer, far] = if vertical {
        let load_row =
            |row: usize| v128_load::<[u16; 8]>(plane[base + row * stride..].first_chunk().unwrap());
        let [a, b, c, d] = [0, 1, 2, 3].map(load_row);
        let low = |a, b| i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(a, b);
        let high = |a, b| i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(a, b);
        let p_ab = low(a, b);
        let p_cd = low(c, d);
        let q_ab = high(a, b);
        let q_cd = high(c, d);
        let p32 = i32x4_shuffle::<0, 4, 1, 5>(p_ab, p_cd);
        let p10 = i32x4_shuffle::<2, 6, 3, 7>(p_ab, p_cd);
        let q01 = i32x4_shuffle::<0, 4, 1, 5>(q_ab, q_cd);
        let q23 = i32x4_shuffle::<2, 6, 3, 7>(q_ab, q_cd);
        [
            i64x2_shuffle::<1, 2>(p10, q01),
            i64x2_shuffle::<0, 3>(p10, q01),
            i64x2_shuffle::<1, 2>(p32, q23),
            i64x2_shuffle::<0, 3>(p32, q23),
        ]
    } else {
        let load = |row: usize| {
            v128_load64_zero::<[u16; 4]>(plane[base + row * stride..].first_chunk().unwrap())
        };
        core::array::from_fn(|i| i64x2_shuffle::<0, 2>(load(3 - i), load(4 + i)))
    };
    let max = i16x8_splat(max);
    let largest = u16x8_max(u16x8_max(near, inner), u16x8_max(outer, far));
    if v128_any_true(u16x8_gt(largest, max)) {
        // Invalid samples can occur in the padding of an edge.
        return false;
    }

    let other_side = |samples| i64x2_shuffle::<1, 0>(samples, samples);
    let twice = |samples| i16x8_shl(samples, 1);
    let curvature = i16x8_abs(i16x8_sub(i16x8_add(near, outer), twice(inner)));
    let dp = i16x8_extract_lane::<0>(curvature) + i16x8_extract_lane::<3>(curvature);
    let dq = i16x8_extract_lane::<4>(curvature) + i16x8_extract_lane::<7>(curvature);
    if dp + dq >= beta {
        return true;
    }

    let change = i16x8_abs(i16x8_sub(far, near));
    let low_curvature = i16x8_lt(
        twice(i16x8_add(curvature, other_side(curvature))),
        i16x8_splat(beta >> 2),
    );
    let flat_sides = i16x8_lt(
        i16x8_add(change, other_side(change)),
        i16x8_splat(beta >> 3),
    );
    let small_step = i16x8_lt(
        i16x8_abs(i16x8_sub(near, other_side(near))),
        i16x8_splat((5 * tc + 1) >> 1),
    );
    let strong =
        i16x8_bitmask(v128_and(low_curvature, v128_and(flat_sides, small_step))) & 0b1001 == 0b1001;
    let threshold = (beta + (beta >> 1)) >> 3;
    let filter_p = dp < threshold;
    let filter_q = dq < threshold;

    let zero = i16x8_splat(0);
    let (near, inner, outer) = if strong {
        let limit = i16x8_splat(tc * 2);
        // The averaging is convex, so the filtered values already lie in
        // the sample range before limiting the departure from the input.
        let update = |sample, filtered| {
            i16x8_min(
                i16x8_max(filtered, i16x8_sub(sample, limit)),
                i16x8_add(sample, limit),
            )
        };
        let middle = i16x8_add(near, other_side(near));
        let round4 = i16x8_splat(4);
        let filtered_near = i16x8_add(
            i16x8_add(outer, other_side(inner)),
            twice(i16x8_add(middle, inner)),
        );
        let filtered_inner = i16x8_add(i16x8_add(outer, inner), middle);
        let filtered_outer = i16x8_add(
            i16x8_add(twice(far), i16x8_add(twice(outer), outer)),
            i16x8_add(inner, middle),
        );
        (
            update(near, i16x8_shr(i16x8_add(filtered_near, round4), 3)),
            update(
                inner,
                i16x8_shr(i16x8_add(filtered_inner, i16x8_splat(2)), 2),
            ),
            update(outer, i16x8_shr(i16x8_add(filtered_outer, round4), 3)),
        )
    } else {
        let clip = |v| i16x8_max(zero, i16x8_min(v, max));
        let clamp_delta =
            |v, limit: i16| i16x8_max(i16x8_splat(-limit), i16x8_min(v, i16x8_splat(limit)));
        let diff_near = i16x8_sub(other_side(near), near);
        let diff_inner = i16x8_sub(other_side(inner), inner);
        let raw = i16x8_shr(
            i16x8_add(
                i16x8_sub(
                    i16x8_mul(diff_near, i16x8_splat(9)),
                    i16x8_mul(diff_inner, i16x8_splat(3)),
                ),
                i16x8_splat(8),
            ),
            4,
        );
        // Round the p-side delta, then negate it for q.
        let delta = i64x2_shuffle::<0, 2>(raw, i16x8_sub(zero, raw));
        let active = i16x8_lt(i16x8_abs(delta), i16x8_splat(tc * 10));
        if !v128_any_true(active) {
            return true;
        }
        let delta = clamp_delta(delta, tc);
        let nearest = v128_bitselect(clip(i16x8_add(near, delta)), near, active);
        let next = if filter_p || filter_q {
            let mask = i64x2(-i64::from(filter_p), -i64::from(filter_q));
            let mean = u16x8_avgr(outer, near);
            let adjustment = i16x8_shr(i16x8_add(i16x8_sub(mean, inner), delta), 1);
            let updated = clip(i16x8_add(inner, clamp_delta(adjustment, tc >> 1)));
            v128_bitselect(updated, inner, v128_and(active, mask))
        } else {
            inner
        };
        (nearest, next, outer)
    };

    if vertical {
        let p32 = i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(far, outer);
        let p10 = i16x8_shuffle::<0, 8, 1, 9, 2, 10, 3, 11>(inner, near);
        let q01 = i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(near, inner);
        let q23 = i16x8_shuffle::<4, 12, 5, 13, 6, 14, 7, 15>(outer, far);
        let p_ab = i32x4_shuffle::<0, 4, 1, 5>(p32, p10);
        let p_cd = i32x4_shuffle::<2, 6, 3, 7>(p32, p10);
        let q_ab = i32x4_shuffle::<0, 4, 1, 5>(q01, q23);
        let q_cd = i32x4_shuffle::<2, 6, 3, 7>(q01, q23);
        let rows = [
            i64x2_shuffle::<0, 2>(p_ab, q_ab),
            i64x2_shuffle::<1, 3>(p_ab, q_ab),
            i64x2_shuffle::<0, 2>(p_cd, q_cd),
            i64x2_shuffle::<1, 3>(p_cd, q_cd),
        ];
        for (row, values) in rows.into_iter().enumerate() {
            v128_store::<[u16; 8]>(
                plane[base + row * stride..].first_chunk_mut().unwrap(),
                values,
            );
        }
    } else {
        let mut store = |row, values| {
            *plane[base + row * stride..].first_chunk_mut::<4>().unwrap() =
                bytemuck::cast::<u64, [u16; 4]>(values);
        };
        store(3, u64x2_extract_lane::<0>(near));
        store(4, u64x2_extract_lane::<1>(near));
        if strong || filter_p {
            store(2, u64x2_extract_lane::<0>(inner));
        }
        if strong || filter_q {
            store(5, u64x2_extract_lane::<1>(inner));
        }
        if strong {
            store(1, u64x2_extract_lane::<0>(outer));
            store(6, u64x2_extract_lane::<1>(outer));
        }
    }
    true
}
