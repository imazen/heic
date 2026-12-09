use archmage::prelude::*;
use safe_unaligned_simd::aarch64::{vld1_u16, vld1q_u16, vst1_u16, vst1q_u16};

#[rite]
fn transpose4(_token: NeonToken, [a, b, c, d]: [uint16x4_t; 4]) -> [uint16x4_t; 4] {
    let ab0 = vreinterpret_u32_u16(vzip1_u16(a, b));
    let ab1 = vreinterpret_u32_u16(vzip2_u16(a, b));
    let cd0 = vreinterpret_u32_u16(vzip1_u16(c, d));
    let cd1 = vreinterpret_u32_u16(vzip2_u16(c, d));
    [
        vreinterpret_u16_u32(vzip1_u32(ab0, cd0)),
        vreinterpret_u16_u32(vzip2_u32(ab0, cd0)),
        vreinterpret_u16_u32(vzip1_u32(ab1, cd1)),
        vreinterpret_u16_u32(vzip2_u32(ab1, cd1)),
    ]
}

/// Filter four luma samples along one edge. The caller checks the complete
/// eight-by-four footprint and supplies thresholds for an 8–10-bit plane.
#[arcane]
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(super) fn filter_luma_neon(
    token: NeonToken,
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
    let (p, q) = if vertical {
        let rows: [uint16x8_t; 4] = core::array::from_fn(|row| {
            vld1q_u16(plane[base + row * stride..].first_chunk().unwrap())
        });
        let [a, b, c, d] = rows;
        if vmaxvq_u16(vmaxq_u16(vmaxq_u16(a, b), vmaxq_u16(c, d))) > max as u16 {
            return false;
        }
        (
            transpose4(token, rows.map(|v| vget_low_u16(v))),
            transpose4(token, rows.map(|v| vget_high_u16(v))),
        )
    } else {
        let samples = |row: usize| vld1_u16(plane[base + row * stride..].first_chunk().unwrap());
        let p: [uint16x4_t; 4] = core::array::from_fn(samples);
        let q: [uint16x4_t; 4] = core::array::from_fn(|row| samples(row + 4));
        // Uninitialized padding can contain samples outside the coded range.
        let max_sample = p
            .into_iter()
            .zip(q)
            .map(|(a, b)| vmax_u16(a, b))
            .reduce(|a, b| vmax_u16(a, b))
            .unwrap();
        if vmaxv_u16(max_sample) > max as u16 {
            return false;
        }
        (p, q)
    };

    let [p3, p2, p1, p0] = p.map(|v| vreinterpret_s16_u16(v));
    let [q0, q1, q2, q3] = q.map(|v| vreinterpret_s16_u16(v));
    let dp = vabs_s16(vsub_s16(vadd_s16(p0, p2), vshl_n_s16::<1>(p1)));
    let dq = vabs_s16(vsub_s16(vadd_s16(q0, q2), vshl_n_s16::<1>(q1)));
    let ends = |values| vget_lane_s16::<0>(values) + vget_lane_s16::<3>(values);
    let dp_sum = ends(dp);
    let dq_sum = ends(dq);
    if dp_sum + dq_sum >= beta {
        return true;
    }
    let endpoints = |x| vget_lane_u16::<0>(x) != 0 && vget_lane_u16::<3>(x) != 0;
    let dpq = vadd_s16(dp, dq);
    let strong = endpoints(vclt_s16(vshl_n_s16::<1>(dpq), vdup_n_s16(beta >> 2)))
        && endpoints(vclt_s16(
            vadd_s16(vabs_s16(vsub_s16(p3, p0)), vabs_s16(vsub_s16(q0, q3))),
            vdup_n_s16(beta >> 3),
        ))
        && endpoints(vclt_s16(
            vabs_s16(vsub_s16(p0, q0)),
            vdup_n_s16((5 * tc + 1) >> 1),
        ));
    let clip = |value| vmax_s16(vdup_n_s16(0), vmin_s16(value, vdup_n_s16(max)));
    let (p2, p1, p0, q0, q1, q2) = if strong {
        let shift1 = |x| vshl_n_s16::<1>(x);
        let limit = vdup_n_s16(2 * tc);
        let update = |value, center| {
            clip(vmax_s16(
                vsub_s16(center, limit),
                vmin_s16(value, vadd_s16(center, limit)),
            ))
        };
        let middle = vadd_s16(p0, q0);
        let p0_filtered =
            vrshr_n_s16::<3>(vadd_s16(vadd_s16(p2, q1), shift1(vadd_s16(middle, p1))));
        let q0_filtered =
            vrshr_n_s16::<3>(vadd_s16(vadd_s16(q2, p1), shift1(vadd_s16(middle, q1))));
        let p1_filtered = vrshr_n_s16::<2>(vadd_s16(vadd_s16(p2, p1), middle));
        let q1_filtered = vrshr_n_s16::<2>(vadd_s16(vadd_s16(q2, q1), middle));
        let p2_filtered = vrshr_n_s16::<3>(vadd_s16(
            vadd_s16(shift1(p3), vmla_s16(p1, p2, vdup_n_s16(3))),
            middle,
        ));
        let q2_filtered = vrshr_n_s16::<3>(vadd_s16(
            vadd_s16(shift1(q3), vmla_s16(q1, q2, vdup_n_s16(3))),
            middle,
        ));
        (
            update(p2_filtered, p2),
            update(p1_filtered, p1),
            update(p0_filtered, p0),
            update(q0_filtered, q0),
            update(q1_filtered, q1),
            update(q2_filtered, q2),
        )
    } else {
        let delta = vrshr_n_s16::<4>(vmls_s16(
            vmul_n_s16(vsub_s16(q0, p0), 9),
            vsub_s16(q1, p1),
            vdup_n_s16(3),
        ));
        let active = vclt_s16(vabs_s16(delta), vdup_n_s16(10 * tc));
        let clamp =
            |value, limit: i16| vmax_s16(vdup_n_s16(-limit), vmin_s16(value, vdup_n_s16(limit)));
        let delta = clamp(delta, tc);
        let threshold = (beta + (beta >> 1)) >> 3;
        let update_inner = |a, b, c, adjustment| {
            let inner = vshr_n_s16::<1>(vadd_s16(vsub_s16(vrhadd_s16(a, c), b), adjustment));
            vbsl_s16(active, clip(vadd_s16(b, clamp(inner, tc >> 1))), b)
        };
        (
            p2,
            if dp_sum < threshold {
                update_inner(p2, p1, p0, delta)
            } else {
                p1
            },
            vbsl_s16(active, clip(vadd_s16(p0, delta)), p0),
            vbsl_s16(active, clip(vsub_s16(q0, delta)), q0),
            if dq_sum < threshold {
                update_inner(q2, q1, q0, vneg_s16(delta))
            } else {
                q1
            },
            q2,
        )
    };

    if vertical {
        let p = transpose4(token, [p3, p2, p1, p0].map(|v| vreinterpret_u16_s16(v)));
        let q = transpose4(token, [q0, q1, q2, q3].map(|v| vreinterpret_u16_s16(v)));
        for (row, (p, q)) in p.into_iter().zip(q).enumerate() {
            vst1q_u16(
                plane[base + row * stride..].first_chunk_mut().unwrap(),
                vcombine_u16(p, q),
            );
        }
    } else {
        for (row, values) in [p2, p1, p0, q0, q1, q2].into_iter().enumerate() {
            vst1_u16(
                plane[base + (row + 1) * stride..]
                    .first_chunk_mut()
                    .unwrap(),
                vreinterpret_u16_s16(values),
            );
        }
    }
    true
}
