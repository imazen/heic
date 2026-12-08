//! NEON (AArch64) SIMD implementations of HEVC inverse transforms and utilities.
//!
//! Provides NEON paths for:
//! - IDST 4x4 (native NEON intrinsics)
//! - IDCT 8x8 (native NEON intrinsics)
//! - IDCT 16x16 and 32x32 (NEON widening butterfly and blocked transpose)
//! - add_residual_block (native NEON)
//! - dequantize (native NEON)

// The `#[arcane]` macro generates multiple function variants for SIMD dispatch;
// the allow attribute on individual functions does not propagate to generated code.
#![allow(clippy::too_many_arguments)]

use archmage::prelude::*;

#[cfg(target_arch = "aarch64")]
use safe_unaligned_simd::aarch64::{
    vld1_s16, vld1_u8, vld1_u16, vld1q_s16, vld1q_u16, vst1_u16, vst1q_s16, vst1q_u16,
};

/// Two packed row pairs become two packed column pairs.
#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn transpose4_neon(lo: int16x8_t, hi: int16x8_t) -> (int16x8_t, int16x8_t) {
    let a = vzip1q_s16(lo, hi);
    let b = vzip2q_s16(lo, hi);
    (vzip1q_s16(a, b), vzip2q_s16(a, b))
}

/// Four columns of a 4-point inverse DCT butterfly.
#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn idct4_columns_neon(lo: int16x8_t, hi: int16x8_t) -> [int32x4_t; 4] {
    let row0 = vget_low_s16(lo);
    let row1 = vget_high_s16(lo);
    let row2 = vget_low_s16(hi);
    let row3 = vget_high_s16(hi);
    let e0 = vshlq_n_s32::<6>(vaddl_s16(row0, row2));
    let e1 = vshlq_n_s32::<6>(vsubl_s16(row0, row2));
    let o0 = vmlal_n_s16(vmull_n_s16(row1, 83), row3, 36);
    let o1 = vmlal_n_s16(vmull_n_s16(row1, 36), row3, -83);
    [
        vaddq_s32(e0, o0),
        vaddq_s32(e1, o1),
        vsubq_s32(e1, o1),
        vsubq_s32(e0, o0),
    ]
}

#[cfg(target_arch = "aarch64")]
#[attune(wrap)]
pub(super) fn idct4_neon(
    _token: NeonToken,
    coeffs: &[i16; 16],
    output: &mut [i16; 16],
    bit_depth: u8,
) {
    let lo = vld1q_s16(coeffs[..8].try_into().unwrap());
    let hi = vld1q_s16(coeffs[8..].try_into().unwrap());
    let [a, b, c, d] = idct4_columns_neon(lo, hi).map(|sum| vrshrq_n_s32::<7>(sum));
    let (lo, hi) = transpose4_neon(
        vqmovn_high_s32(vqmovn_s32(a), b),
        vqmovn_high_s32(vqmovn_s32(c), d),
    );
    let shift = vdupq_n_s32(i32::from(bit_depth) - 20);
    let [a, b, c, d] = idct4_columns_neon(lo, hi).map(|sum| vrshlq_s32(sum, shift));
    // Match the scalar DCT's i16 cast in the second pass.
    let (lo, hi) = transpose4_neon(
        vmovn_high_s32(vmovn_s32(a), b),
        vmovn_high_s32(vmovn_s32(c), d),
    );
    let (lo_out, hi_out) = output.split_at_mut(8);
    vst1q_s16(lo_out.try_into().unwrap(), lo);
    vst1q_s16(hi_out.try_into().unwrap(), hi);
}

// =============================================================================
// 4x4 IDST — native NEON (128-bit, maps perfectly)
// =============================================================================

/// NEON inverse DST 4x4: processes all 4 columns in parallel using 128-bit SIMD.
///
/// Two-pass approach identical to the SSE4.1 version:
/// - Pass 1 (vertical): load 4 rows as i32, multiply by DST4 coefficients, shift/clamp
/// - Transpose 4x4 i16 matrix
/// - Pass 2 (horizontal): same multiply pattern, pack and store
#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn idst4_neon(
    _token: NeonToken,
    coeffs: &[i16; 16],
    output: &mut [i16; 16],
    bit_depth: u8,
) {
    // Load all 16 i16 coefficients as 4 rows of 4 i32 values
    let load01 = vld1q_s16(coeffs[0..8].try_into().unwrap());
    let load23 = vld1q_s16(coeffs[8..16].try_into().unwrap());
    // Sign-extend low/high halves to i32
    let row0 = vmovl_s16(vget_low_s16(load01));
    let row1 = vmovl_s16(vget_high_s16(load01));
    let row2 = vmovl_s16(vget_low_s16(load23));
    let row3 = vmovl_s16(vget_high_s16(load23));

    // === Pass 1 (vertical): DST4^T x COEFFS, 4 columns in parallel ===
    let add1 = vdupq_n_s32(64); // 1 << (7 - 1)

    // j=0: 29*r0 + 74*r1 + 84*r2 + 55*r3
    let t0 = vshrq_n_s32::<7>(vaddq_s32(
        vaddq_s32(
            vaddq_s32(vmulq_n_s32(row0, 29), vmulq_n_s32(row1, 74)),
            vaddq_s32(vmulq_n_s32(row2, 84), vmulq_n_s32(row3, 55)),
        ),
        add1,
    ));

    // j=1: 55*r0 + 74*r1 - 29*r2 - 84*r3
    let t1 = vshrq_n_s32::<7>(vaddq_s32(
        vaddq_s32(
            vaddq_s32(vmulq_n_s32(row0, 55), vmulq_n_s32(row1, 74)),
            vaddq_s32(vmulq_n_s32(row2, -29), vmulq_n_s32(row3, -84)),
        ),
        add1,
    ));

    // j=2: 74*(r0 - r2 + r3)
    let t2 = vshrq_n_s32::<7>(vaddq_s32(
        vmulq_n_s32(vaddq_s32(vsubq_s32(row0, row2), row3), 74),
        add1,
    ));

    // j=3: 84*r0 - 74*r1 + 55*r2 - 29*r3
    let t3 = vshrq_n_s32::<7>(vaddq_s32(
        vaddq_s32(
            vaddq_s32(vmulq_n_s32(row0, 84), vmulq_n_s32(row1, -74)),
            vaddq_s32(vmulq_n_s32(row2, 55), vmulq_n_s32(row3, -29)),
        ),
        add1,
    ));

    // Clamp to i16 range: vqmovn_s32 saturates i32 -> i16
    let packed01 = vcombine_s16(vqmovn_s32(t0), vqmovn_s32(t1));
    let packed23 = vcombine_s16(vqmovn_s32(t2), vqmovn_s32(t3));

    // Transpose 4x4 i16 matrix for pass 2
    let a = vzip1q_s16(packed01, packed23);
    let b = vzip2q_s16(packed01, packed23);
    let tp_lo = vzip1q_s16(a, b);
    let tp_hi = vzip2q_s16(a, b);

    // === Pass 2 (horizontal): DST4^T x TMP^T ===
    let r0 = vmovl_s16(vget_low_s16(tp_lo));
    let r1 = vmovl_s16(vget_high_s16(tp_lo));
    let r2 = vmovl_s16(vget_low_s16(tp_hi));
    let r3 = vmovl_s16(vget_high_s16(tp_hi));

    let shift2 = 20 - bit_depth as i32;
    let add2 = vdupq_n_s32(1i32 << (shift2 - 1));
    let neg_shift2 = vdupq_n_s32(-shift2);

    let o0 = vshlq_s32(
        vaddq_s32(
            vaddq_s32(
                vaddq_s32(vmulq_n_s32(r0, 29), vmulq_n_s32(r1, 74)),
                vaddq_s32(vmulq_n_s32(r2, 84), vmulq_n_s32(r3, 55)),
            ),
            add2,
        ),
        neg_shift2,
    );

    let o1 = vshlq_s32(
        vaddq_s32(
            vaddq_s32(
                vaddq_s32(vmulq_n_s32(r0, 55), vmulq_n_s32(r1, 74)),
                vaddq_s32(vmulq_n_s32(r2, -29), vmulq_n_s32(r3, -84)),
            ),
            add2,
        ),
        neg_shift2,
    );

    let o2 = vshlq_s32(
        vaddq_s32(vmulq_n_s32(vaddq_s32(vsubq_s32(r0, r2), r3), 74), add2),
        neg_shift2,
    );

    let o3 = vshlq_s32(
        vaddq_s32(
            vaddq_s32(
                vaddq_s32(vmulq_n_s32(r0, 84), vmulq_n_s32(r1, -74)),
                vaddq_s32(vmulq_n_s32(r2, 55), vmulq_n_s32(r3, -29)),
            ),
            add2,
        ),
        neg_shift2,
    );

    // Pack to i16 and transpose back to row-major
    let out01 = vcombine_s16(vqmovn_s32(o0), vqmovn_s32(o1));
    let out23 = vcombine_s16(vqmovn_s32(o2), vqmovn_s32(o3));

    let a = vzip1q_s16(out01, out23);
    let b = vzip2q_s16(out01, out23);
    let final_lo = vzip1q_s16(a, b);
    let final_hi = vzip2q_s16(a, b);

    vst1q_s16((&mut output[0..8]).try_into().unwrap(), final_lo);
    vst1q_s16((&mut output[8..16]).try_into().unwrap(), final_hi);
}

// =============================================================================
// 8x8 IDCT — native NEON (128-bit registers, same width as SSE)
// =============================================================================

/// Transpose an 8x8 matrix of i16 values stored in 8 int16x8_t registers.
#[cfg(target_arch = "aarch64")]
#[rite]
fn transpose_8x8_neon(
    _token: NeonToken,
    r0: int16x8_t,
    r1: int16x8_t,
    r2: int16x8_t,
    r3: int16x8_t,
    r4: int16x8_t,
    r5: int16x8_t,
    r6: int16x8_t,
    r7: int16x8_t,
) -> (
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
) {
    // Phase 1: interleave 16-bit pairs
    let t0 = vzip1q_s16(r0, r1);
    let t1 = vzip2q_s16(r0, r1);
    let t2 = vzip1q_s16(r2, r3);
    let t3 = vzip2q_s16(r2, r3);
    let t4 = vzip1q_s16(r4, r5);
    let t5 = vzip2q_s16(r4, r5);
    let t6 = vzip1q_s16(r6, r7);
    let t7 = vzip2q_s16(r6, r7);

    // Phase 2: interleave 32-bit pairs (reinterpret as s32)
    let t0_32 = vreinterpretq_s32_s16(t0);
    let t2_32 = vreinterpretq_s32_s16(t2);
    let t1_32 = vreinterpretq_s32_s16(t1);
    let t3_32 = vreinterpretq_s32_s16(t3);
    let t4_32 = vreinterpretq_s32_s16(t4);
    let t6_32 = vreinterpretq_s32_s16(t6);
    let t5_32 = vreinterpretq_s32_s16(t5);
    let t7_32 = vreinterpretq_s32_s16(t7);

    let u0 = vreinterpretq_s16_s32(vzip1q_s32(t0_32, t2_32));
    let u1 = vreinterpretq_s16_s32(vzip2q_s32(t0_32, t2_32));
    let u2 = vreinterpretq_s16_s32(vzip1q_s32(t1_32, t3_32));
    let u3 = vreinterpretq_s16_s32(vzip2q_s32(t1_32, t3_32));
    let u4 = vreinterpretq_s16_s32(vzip1q_s32(t4_32, t6_32));
    let u5 = vreinterpretq_s16_s32(vzip2q_s32(t4_32, t6_32));
    let u6 = vreinterpretq_s16_s32(vzip1q_s32(t5_32, t7_32));
    let u7 = vreinterpretq_s16_s32(vzip2q_s32(t5_32, t7_32));

    // Phase 3: interleave 64-bit pairs (reinterpret as s64)
    let u0_64 = vreinterpretq_s64_s16(u0);
    let u4_64 = vreinterpretq_s64_s16(u4);
    let u1_64 = vreinterpretq_s64_s16(u1);
    let u5_64 = vreinterpretq_s64_s16(u5);
    let u2_64 = vreinterpretq_s64_s16(u2);
    let u6_64 = vreinterpretq_s64_s16(u6);
    let u3_64 = vreinterpretq_s64_s16(u3);
    let u7_64 = vreinterpretq_s64_s16(u7);

    (
        vreinterpretq_s16_s64(vzip1q_s64(u0_64, u4_64)),
        vreinterpretq_s16_s64(vzip2q_s64(u0_64, u4_64)),
        vreinterpretq_s16_s64(vzip1q_s64(u1_64, u5_64)),
        vreinterpretq_s16_s64(vzip2q_s64(u1_64, u5_64)),
        vreinterpretq_s16_s64(vzip1q_s64(u2_64, u6_64)),
        vreinterpretq_s16_s64(vzip2q_s64(u2_64, u6_64)),
        vreinterpretq_s16_s64(vzip1q_s64(u3_64, u7_64)),
        vreinterpretq_s16_s64(vzip2q_s64(u3_64, u7_64)),
    )
}

/// Multiply and accumulate in widened lanes, one transform per column.
#[cfg(target_arch = "aarch64")]
#[rite]
fn widen_madd_neon(
    _token: NeonToken,
    ra: int16x8_t,
    rb: int16x8_t,
    ca: i16,
    cb: i16,
) -> (int32x4_t, int32x4_t) {
    let lo = vmull_n_s16(vget_low_s16(ra), ca);
    let hi = vmull_high_n_s16(ra, ca);
    (
        vmlal_n_s16(lo, vget_low_s16(rb), cb),
        vmlal_high_n_s16(hi, rb, cb),
    )
}

/// 8-point 1D IDCT on 8 columns simultaneously using NEON.
///
/// Input: 8 rows as int16x8_t (each row = 8 i16 values, one per column).
/// Output: 8 transformed rows as int16x8_t (i16, clamped via saturating narrowing).
#[cfg(target_arch = "aarch64")]
#[rite]
fn idct8_1d_columns_neon(
    _token: NeonToken,
    r0: int16x8_t,
    r1: int16x8_t,
    r2: int16x8_t,
    r3: int16x8_t,
    r4: int16x8_t,
    r5: int16x8_t,
    r6: int16x8_t,
    r7: int16x8_t,
    shift: i32,
    add: int32x4_t,
) -> (
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
    int16x8_t,
) {
    let neg_shift = vdupq_n_s32(-shift);

    // Odd part using interleave+madd pattern
    let (o0_13l, o0_13h) = widen_madd_neon(_token, r1, r3, 89, 75);
    let (o0_57l, o0_57h) = widen_madd_neon(_token, r5, r7, 50, 18);
    let o0l = vaddq_s32(o0_13l, o0_57l);
    let o0h = vaddq_s32(o0_13h, o0_57h);

    let (o1_13l, o1_13h) = widen_madd_neon(_token, r1, r3, 75, -18);
    let (o1_57l, o1_57h) = widen_madd_neon(_token, r5, r7, -89, -50);
    let o1l = vaddq_s32(o1_13l, o1_57l);
    let o1h = vaddq_s32(o1_13h, o1_57h);

    let (o2_13l, o2_13h) = widen_madd_neon(_token, r1, r3, 50, -89);
    let (o2_57l, o2_57h) = widen_madd_neon(_token, r5, r7, 18, 75);
    let o2l = vaddq_s32(o2_13l, o2_57l);
    let o2h = vaddq_s32(o2_13h, o2_57h);

    let (o3_13l, o3_13h) = widen_madd_neon(_token, r1, r3, 18, -50);
    let (o3_57l, o3_57h) = widen_madd_neon(_token, r5, r7, 75, -89);
    let o3l = vaddq_s32(o3_13l, o3_57l);
    let o3h = vaddq_s32(o3_13h, o3_57h);

    // Even part
    let (ee0l, ee0h) = widen_madd_neon(_token, r0, r4, 64, 64);
    let (ee1l, ee1h) = widen_madd_neon(_token, r0, r4, 64, -64);
    let (eo0l, eo0h) = widen_madd_neon(_token, r2, r6, 83, 36);
    let (eo1l, eo1h) = widen_madd_neon(_token, r2, r6, 36, -83);

    let e0l = vaddq_s32(ee0l, eo0l);
    let e0h = vaddq_s32(ee0h, eo0h);
    let e1l = vaddq_s32(ee1l, eo1l);
    let e1h = vaddq_s32(ee1h, eo1h);
    let e2l = vsubq_s32(ee1l, eo1l);
    let e2h = vsubq_s32(ee1h, eo1h);
    let e3l = vsubq_s32(ee0l, eo0l);
    let e3h = vsubq_s32(ee0h, eo0h);

    // Butterfly + round + shift + pack
    macro_rules! butterfly_pack {
        ($el:expr, $eh:expr, $ol:expr, $oh:expr, add) => {{
            let dl = vshlq_s32(vaddq_s32(vaddq_s32($el, $ol), add), neg_shift);
            let dh = vshlq_s32(vaddq_s32(vaddq_s32($eh, $oh), add), neg_shift);
            vcombine_s16(vqmovn_s32(dl), vqmovn_s32(dh))
        }};
        ($el:expr, $eh:expr, $ol:expr, $oh:expr, sub) => {{
            let dl = vshlq_s32(vaddq_s32(vsubq_s32($el, $ol), add), neg_shift);
            let dh = vshlq_s32(vaddq_s32(vsubq_s32($eh, $oh), add), neg_shift);
            vcombine_s16(vqmovn_s32(dl), vqmovn_s32(dh))
        }};
    }

    (
        butterfly_pack!(e0l, e0h, o0l, o0h, add),
        butterfly_pack!(e1l, e1h, o1l, o1h, add),
        butterfly_pack!(e2l, e2h, o2l, o2h, add),
        butterfly_pack!(e3l, e3h, o3l, o3h, add),
        butterfly_pack!(e3l, e3h, o3l, o3h, sub),
        butterfly_pack!(e2l, e2h, o2l, o2h, sub),
        butterfly_pack!(e1l, e1h, o1l, o1h, sub),
        butterfly_pack!(e0l, e0h, o0l, o0h, sub),
    )
}

/// NEON 8x8 IDCT entry point
#[arcane]
pub(crate) fn idct8_neon(
    _token: NeonToken,
    coeffs: &[i16; 64],
    output: &mut [i16; 64],
    bit_depth: u8,
) {
    // Load 8 input rows
    let r0 = vld1q_s16(coeffs[0..8].try_into().unwrap());
    let r1 = vld1q_s16(coeffs[8..16].try_into().unwrap());
    let r2 = vld1q_s16(coeffs[16..24].try_into().unwrap());
    let r3 = vld1q_s16(coeffs[24..32].try_into().unwrap());
    let r4 = vld1q_s16(coeffs[32..40].try_into().unwrap());
    let r5 = vld1q_s16(coeffs[40..48].try_into().unwrap());
    let r6 = vld1q_s16(coeffs[48..56].try_into().unwrap());
    let r7 = vld1q_s16(coeffs[56..64].try_into().unwrap());

    // Pass 1: vertical (column transform), shift = 7
    let add1 = vdupq_n_s32(1 << 6); // 1 << (7-1)
    let (d0, d1, d2, d3, d4, d5, d6, d7) =
        idct8_1d_columns_neon(_token, r0, r1, r2, r3, r4, r5, r6, r7, 7, add1);

    // Transpose for horizontal pass
    let (t0, t1, t2, t3, t4, t5, t6, t7) =
        transpose_8x8_neon(_token, d0, d1, d2, d3, d4, d5, d6, d7);

    // Pass 2: horizontal (row transform), shift = 20 - bit_depth
    let shift2 = 20 - bit_depth as i32;
    let add2 = vdupq_n_s32(1 << (shift2 - 1));
    let (e0, e1, e2, e3, e4, e5, e6, e7) =
        idct8_1d_columns_neon(_token, t0, t1, t2, t3, t4, t5, t6, t7, shift2, add2);

    // Transpose back for row-major storage
    let (f0, f1, f2, f3, f4, f5, f6, f7) =
        transpose_8x8_neon(_token, e0, e1, e2, e3, e4, e5, e6, e7);

    // Store 8 output rows
    vst1q_s16((&mut output[0..8]).try_into().unwrap(), f0);
    vst1q_s16((&mut output[8..16]).try_into().unwrap(), f1);
    vst1q_s16((&mut output[16..24]).try_into().unwrap(), f2);
    vst1q_s16((&mut output[24..32]).try_into().unwrap(), f3);
    vst1q_s16((&mut output[32..40]).try_into().unwrap(), f4);
    vst1q_s16((&mut output[40..48]).try_into().unwrap(), f5);
    vst1q_s16((&mut output[48..56]).try_into().unwrap(), f6);
    vst1q_s16((&mut output[56..64]).try_into().unwrap(), f7);
}

#[cfg(target_arch = "aarch64")]
// Each row holds the weights of one odd input across half the butterfly.
const DCT8_ODD: [[i16; 4]; 4] = [
    [89, 75, 50, 18],
    [75, -18, -89, -50],
    [50, -89, 18, 75],
    [18, -50, 75, -89],
];

#[cfg(target_arch = "aarch64")]
const DCT16_ODD: [[i16; 8]; 8] = [
    [90, 87, 80, 70, 57, 43, 25, 9],
    [87, 57, 9, -43, -80, -90, -70, -25],
    [80, 9, -70, -87, -25, 57, 90, 43],
    [70, -43, -87, 9, 90, 25, -80, -57],
    [57, -80, -25, 90, -9, -87, 43, 70],
    [43, -90, 57, 25, -87, 70, 9, -80],
    [25, -70, 90, -80, 43, 9, -57, 87],
    [9, -25, 43, -57, 70, -80, 87, -90],
];

#[cfg(target_arch = "aarch64")]
const DCT32_ODD: [[i16; 16]; 16] = [
    [
        90, 90, 88, 85, 82, 78, 73, 67, 61, 54, 46, 38, 31, 22, 13, 4,
    ],
    [
        90, 82, 67, 46, 22, -4, -31, -54, -73, -85, -90, -88, -78, -61, -38, -13,
    ],
    [
        88, 67, 31, -13, -54, -82, -90, -78, -46, -4, 38, 73, 90, 85, 61, 22,
    ],
    [
        85, 46, -13, -67, -90, -73, -22, 38, 82, 88, 54, -4, -61, -90, -78, -31,
    ],
    [
        82, 22, -54, -90, -61, 13, 78, 85, 31, -46, -90, -67, 4, 73, 88, 38,
    ],
    [
        78, -4, -82, -73, 13, 85, 67, -22, -88, -61, 31, 90, 54, -38, -90, -46,
    ],
    [
        73, -31, -90, -22, 78, 67, -38, -90, -13, 82, 61, -46, -88, -4, 85, 54,
    ],
    [
        67, -54, -78, 38, 85, -22, -90, 4, 90, 13, -88, -31, 82, 46, -73, -61,
    ],
    [
        61, -73, -46, 82, 31, -88, -13, 90, -4, -90, 22, 85, -38, -78, 54, 67,
    ],
    [
        54, -85, -4, 88, -46, -61, 82, 13, -90, 38, 67, -78, -22, 90, -31, -73,
    ],
    [
        46, -90, 38, 54, -90, 31, 61, -88, 22, 67, -85, 13, 73, -82, 4, 78,
    ],
    [
        38, -88, 73, -4, -67, 90, -46, -31, 85, -78, 13, 61, -90, 54, 22, -82,
    ],
    [
        31, -78, 90, -61, 4, 54, -88, 82, -38, -22, 73, -90, 67, -13, -46, 85,
    ],
    [
        22, -61, 85, -90, 73, -38, -4, 46, -78, 90, -82, 54, -13, -31, 67, -88,
    ],
    [
        13, -38, 61, -78, 88, -90, 85, -73, 54, -31, 4, 22, -46, 67, -82, 90,
    ],
    [
        4, -13, 22, -31, 38, -46, 54, -61, 67, -73, 78, -82, 85, -88, 90, -90,
    ],
];

#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn fold_idct_neon<const N: usize, const HALF: usize>(
    src: &[int16x4_t; N],
    even: [int32x4_t; HALF],
    coefficients: &[[i16; HALF]; HALF],
    terms: usize,
) -> [int32x4_t; N] {
    let mut odd = [vdupq_n_s32(0); HALF];
    for (factor, weights) in src
        .iter()
        .skip(1)
        .step_by(2)
        .zip(coefficients)
        .take(terms / 2)
    {
        for (accumulator, &weight) in odd.iter_mut().zip(weights) {
            *accumulator = vmlal_n_s16(*accumulator, *factor, weight);
        }
    }
    let mut output = [vdupq_n_s32(0); N];
    for (i, (even, odd)) in even.into_iter().zip(odd).enumerate() {
        output[i] = vaddq_s32(even, odd);
        output[N - 1 - i] = vsubq_s32(even, odd);
    }
    output
}

#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn idct4_unscaled_neon(s: [int16x4_t; 4]) -> [int32x4_t; 4] {
    idct4_columns_neon(vcombine_s16(s[0], s[1]), vcombine_s16(s[2], s[3]))
}

#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn idct8_unscaled_neon(src: [int16x4_t; 8], terms: usize) -> [int32x4_t; 8] {
    let even = idct4_unscaled_neon(core::array::from_fn(|i| src[2 * i]));
    fold_idct_neon(&src, even, &DCT8_ODD, terms)
}

#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn idct16_unscaled_neon(src: [int16x4_t; 16], terms: usize) -> [int32x4_t; 16] {
    let even = idct8_unscaled_neon(core::array::from_fn(|i| src[2 * i]), terms.div_ceil(2));
    fold_idct_neon(&src, even, &DCT16_ODD, terms)
}

#[cfg(target_arch = "aarch64")]
#[attune(neon)]
fn idct32_unscaled_neon(src: [int16x4_t; 32], terms: usize) -> [int32x4_t; 32] {
    let even = idct16_unscaled_neon(core::array::from_fn(|i| src[2 * i]), terms.div_ceil(2));
    fold_idct_neon(&src, even, &DCT32_ODD, terms)
}

#[cfg(target_arch = "aarch64")]
/// Transform eight columns at a time and transpose each 8×8 output block.
#[rite]
fn idct_pass_neon<const N: usize>(
    token: NeonToken,
    input: &[i16],
    output: &mut [i16],
    shift: i32,
    butterfly: impl Fn([int16x4_t; N], usize) -> [int32x4_t; N],
) {
    let shift = vdupq_n_s32(-shift);
    for col in (0..N).step_by(8) {
        let rows: [int16x8_t; N] =
            core::array::from_fn(|row| vld1q_s16(input[row * N + col..].first_chunk().unwrap()));
        // Trailing all-zero rows contribute nothing to either half.
        let terms = rows
            .iter()
            .rposition(|&row| vmaxvq_u16(vreinterpretq_u16_s16(row)) != 0)
            .map_or(0, |row| row + 1);
        if terms <= 1 {
            // With only the DC term, every output in a lane has the same value.
            let round = |dc| vrshlq_s32(vshlq_n_s32::<6>(vmovl_s16(dc)), shift);
            let values = vqmovn_high_s32(
                vqmovn_s32(round(vget_low_s16(rows[0]))),
                round(vget_high_s16(rows[0])),
            );
            let mut values_by_lane = [0; 8];
            vst1q_s16(&mut values_by_lane, values);
            for (lane, value) in values_by_lane.into_iter().enumerate() {
                let offset = (col + lane) * N;
                output[offset..offset + N].fill(value);
            }
            continue;
        }
        let lo = butterfly(rows.map(|row| vget_low_s16(row)), terms);
        let hi = butterfly(rows.map(|row| vget_high_s16(row)), terms);
        for row in (0..N).step_by(8) {
            let [a, b, c, d, e, f, g, h] = core::array::from_fn(|lane| {
                let index = row + lane;
                vqmovn_high_s32(
                    vqmovn_s32(vrshlq_s32(lo[index], shift)),
                    vrshlq_s32(hi[index], shift),
                )
            });
            let (a, b, c, d, e, f, g, h) = transpose_8x8_neon(token, a, b, c, d, e, f, g, h);
            for (lane, pixels) in [a, b, c, d, e, f, g, h].into_iter().enumerate() {
                let offset = (col + lane) * N + row;
                vst1q_s16(output[offset..].first_chunk_mut().unwrap(), pixels);
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn idct16_neon(
    token: NeonToken,
    coeffs: &[i16; 256],
    output: &mut [i16; 256],
    bit_depth: u8,
) {
    let mut intermediate = [0; 256];
    idct_pass_neon::<16>(token, coeffs, &mut intermediate, 7, |src, terms| {
        idct16_unscaled_neon(src, terms)
    });
    idct_pass_neon::<16>(
        token,
        &intermediate,
        output,
        20 - i32::from(bit_depth),
        |src, terms| idct16_unscaled_neon(src, terms),
    );
}

#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn idct32_neon(
    token: NeonToken,
    coeffs: &[i16; 1024],
    output: &mut [i16; 1024],
    bit_depth: u8,
) {
    let mut intermediate = [0; 1024];
    idct_pass_neon::<32>(token, coeffs, &mut intermediate, 7, |src, terms| {
        idct32_unscaled_neon(src, terms)
    });
    idct_pass_neon::<32>(
        token,
        &intermediate,
        output,
        20 - i32::from(bit_depth),
        |src, terms| idct32_unscaled_neon(src, terms),
    );
}

// =============================================================================
// NEON residual add: u16 prediction + i16 residual -> clamped u16
// =============================================================================

/// Add i16 residual block to u16 prediction block with clamping to [0, max_val].
/// Processes full block (multiple rows) with NEON 128-bit operations (8 u16 per iteration).
#[cfg(target_arch = "aarch64")]
#[arcane]
pub(crate) fn add_residual_block_neon(
    _token: NeonToken,
    plane: &mut [u16],
    stride: usize,
    x0: usize,
    y0: usize,
    residual: &[i16],
    size: usize,
    max_val: i32,
) {
    // XOR maps unsigned [0,65535] to signed [-32768,32767]. Saturating
    // signed addition in that domain, then XOR back, is unsigned clamping
    // of (prediction + signed residual), including 16-bit prediction values.
    let bias = vdupq_n_u16(0x8000);
    let max_v = vdupq_n_u16(max_val as u16);

    if size == 4 {
        let bias = vget_low_u16(bias);
        let max_v = vget_low_u16(max_v);
        for (py, res_row) in residual[..16].as_chunks::<4>().0.iter().enumerate() {
            let start = (y0 + py) * stride + x0;
            let row: &mut [u16; 4] = (&mut plane[start..start + 4]).try_into().unwrap();
            let prediction = vreinterpret_s16_u16(veor_u16(vld1_u16(row), bias));
            let sum = vqadd_s16(prediction, vld1_s16(res_row));
            vst1_u16(
                row,
                vmin_u16(veor_u16(vreinterpret_u16_s16(sum), bias), max_v),
            );
        }
        return;
    }

    for py in 0..size {
        let row_start = (y0 + py) * stride + x0;
        let row = &mut plane[row_start..row_start + size];
        let res_row = &residual[py * size..(py + 1) * size];

        let chunks = size / 8;
        for c in 0..chunks {
            let offset = c * 8;
            let pred_u = vld1q_u16(row[offset..offset + 8].try_into().unwrap());
            let pred = vreinterpretq_s16_u16(veorq_u16(pred_u, bias));
            let res = vld1q_s16(res_row[offset..offset + 8].try_into().unwrap());
            let sum = vqaddq_s16(pred, res);
            let clamped_u = vminq_u16(veorq_u16(vreinterpretq_u16_s16(sum), bias), max_v);
            vst1q_u16(
                (&mut row[offset..offset + 8]).try_into().unwrap(),
                clamped_u,
            );
        }
        // Scalar remainder
        for i in (chunks * 8)..size {
            let pred = row[i] as i32;
            let r = res_row[i] as i32;
            row[i] = (pred + r).clamp(0, max_val) as u16;
        }
    }
}

// =============================================================================
// NEON dequantize: i16 x const -> i16 with shift and clamp
// =============================================================================

/// Inverse quantize a flat matrix, folding its power-of-two factor into the shift.
#[cfg(target_arch = "aarch64")]
#[attune(wrap)]
pub(super) fn dequantize_flat_neon(
    _token: NeonToken,
    coeffs: &mut [i16],
    level_scale: i16,
    shift: i32,
) {
    let shift = vdupq_n_s32(shift);
    for block in coeffs.as_chunks_mut::<8>().0 {
        let coefficients = vld1q_s16(block);
        let lo = vmull_n_s16(vget_low_s16(coefficients), level_scale);
        let hi = vmull_high_n_s16(coefficients, level_scale);
        let lo = vqmovn_s32(vqrshlq_s32(lo, shift));
        vst1q_s16(block, vqmovn_high_s32(lo, vqrshlq_s32(hi, shift)));
    }
}

/// Scale the coefficients using their raster-order matrix factors.
/// The caller passes matching whole transform blocks, with no partial vectors.
#[cfg(target_arch = "aarch64")]
#[attune(wrap)]
pub(super) fn dequantize_scaled_neon(
    _token: NeonToken,
    coeffs: &mut [i16],
    scaling: &[u8],
    level_scale: u16,
    shift: i32,
) {
    let shift = vdupq_n_s32(shift);
    for (coeffs, scaling) in coeffs
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(scaling.as_chunks::<8>().0)
    {
        // 255 * 72 fits in i16. Widen the coefficient products before
        // applying the rounded right shift or saturating left shift.
        let factors = vreinterpretq_s16_u16(vmulq_n_u16(vmovl_u8(vld1_u8(scaling)), level_scale));
        let values = vld1q_s16(coeffs);
        let lo = vmull_s16(vget_low_s16(values), vget_low_s16(factors));
        let hi = vmull_high_s16(values, factors);
        let lo = vqmovn_s32(vqrshlq_s32(lo, shift));
        vst1q_s16(coeffs, vqmovn_high_s32(lo, vqrshlq_s32(hi, shift)));
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod large_idct_tests {
    use super::*;

    fn compare<const N: usize>(
        size: usize,
        neon: impl Fn(NeonToken, &[i16; N], &mut [i16; N], u8),
        scalar: impl Fn(&[i16; N], &mut [i16; N], u8),
    ) {
        let token = NeonToken::summon().expect("AArch64 NEON");
        let mut state = 1u32;
        let dense = core::array::from_fn(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as i16
        });
        for depth in 8..=16 {
            let mut actual = [0; N];
            let mut expected = [0; N];
            neon(token, &dense, &mut actual, depth);
            scalar(&dense, &mut expected, depth);
            assert_eq!(actual, expected, "dense {size}-point IDCT at {depth} bits");
            for row in 0..size {
                let mut coeffs = [0; N];
                coeffs[row * size + (row * 11) % size] = if row.is_multiple_of(2) {
                    i16::MIN
                } else {
                    i16::MAX
                };
                neon(token, &coeffs, &mut actual, depth);
                scalar(&coeffs, &mut expected, depth);
                assert_eq!(
                    actual, expected,
                    "sparse {size}-point IDCT at row {row}, {depth} bits"
                );
            }
        }
    }

    #[test]
    fn large_idcts_match_scalar_for_dense_and_sparse_coefficients() {
        compare(16, idct16_neon, super::super::transform::idct16_inner);
        compare(32, idct32_neon, super::super::transform::idct32_inner);
    }
}
