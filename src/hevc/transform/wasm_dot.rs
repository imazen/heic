//! Packed dot products for the Wasm 16-point and mid-width 32-point inverse DCTs.

use super::odd::{DCT8_ODD, DCT16_ODD, DCT32_ODD};
use archmage::prelude::*;
use safe_unaligned_simd::wasm32::{v128_load, v128_store};

type Weights<const GROUPS: usize, const PAIRS: usize> = [[[i16; 8]; PAIRS]; GROUPS];

// Pack two weights for each of four output positions into one SIMD vector.
const fn pack_weights<const N: usize, const GROUPS: usize, const PAIRS: usize>(
    matrix: &[[i16; N]; N],
) -> Weights<GROUPS, PAIRS> {
    assert!(N == GROUPS * 4 && N == PAIRS * 2);
    let mut table = [[[0; 8]; PAIRS]; GROUPS];
    let mut group = 0;
    while group < GROUPS {
        let mut pair = 0;
        while pair < PAIRS {
            let mut lane = 0;
            while lane < 4 {
                table[group][pair][lane * 2] = matrix[pair * 2][group * 4 + lane];
                table[group][pair][lane * 2 + 1] = matrix[pair * 2 + 1][group * 4 + lane];
                lane += 1;
            }
            pair += 1;
        }
        group += 1;
    }
    table
}

const W8: Weights<1, 2> = pack_weights(&DCT8_ODD);
const W16: Weights<2, 4> = pack_weights(&DCT16_ODD);
const W32: Weights<4, 8> = pack_weights(&DCT32_ODD);

/// One vector lane holds the sum for one output position.
#[rite]
fn odd<const GROUPS: usize, const PAIRS: usize, const STEP: usize, const N: usize>(
    _token: Wasm128Token,
    source: &[i16; N],
    weights: &Weights<GROUPS, PAIRS>,
) -> [v128; GROUPS] {
    let pairs: [i32; PAIRS] = core::array::from_fn(|i| {
        let lo = (i32::from(source[(4 * i + 1) * STEP])) & 0xffff;
        let hi = i32::from(source[(4 * i + 3) * STEP]) << 16;
        lo | hi
    });
    let active = pairs.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
    let mut accumulators = [i32x4_splat(0); GROUPS];
    for (pair, &input) in pairs[..active].iter().enumerate() {
        // Repeat the two input coefficients for all four output lanes.
        let samples = i32x4_splat(input);
        for (sum, group) in accumulators.iter_mut().zip(weights) {
            *sum = i32x4_add(*sum, i32x4_dot_i16x8(samples, v128_load(&group[pair])));
        }
    }
    accumulators
}

#[rite]
fn flip(_token: Wasm128Token, v: v128) -> v128 {
    i32x4_shuffle::<3, 2, 1, 0>(v, v)
}

#[rite]
fn even8<const STEP: usize, const N: usize>(token: Wasm128Token, source: &[i16; N]) -> [v128; 2] {
    let s0 = i32::from(source[0]);
    let s2 = i32::from(source[2 * STEP]);
    let s4 = i32::from(source[4 * STEP]);
    let s6 = i32::from(source[6 * STEP]);
    let a = (s0 + s4) * 64;
    let b = (s0 - s4) * 64;
    let c = 83 * s2 + 36 * s6;
    let d = 36 * s2 - 83 * s6;
    let even = i32x4(a + c, b + d, b - d, a - c);
    let [odd] = odd::<1, 2, STEP, N>(token, source, &W8);
    [i32x4_add(even, odd), flip(token, i32x4_sub(even, odd))]
}

#[rite]
fn column(token: Wasm128Token, source: &[i16; 32], shift: u32, output: &mut [i16; 32]) {
    let add = 1i32 << (shift - 1);
    if source[1..].iter().all(|&value| value == 0) {
        output.fill(((i32::from(source[0]) * 64 + add) >> shift).clamp(-32768, 32767) as i16);
        return;
    }
    let [e8_0, e8_1] = even8::<4, 32>(token, source);
    let [o16_0, o16_1] = odd::<2, 4, 2, 32>(token, source, &W16);
    let e16 = [
        i32x4_add(e8_0, o16_0),
        i32x4_add(e8_1, o16_1),
        flip(token, i32x4_sub(e8_1, o16_1)),
        flip(token, i32x4_sub(e8_0, o16_0)),
    ];
    let o32 = odd::<4, 8, 1, 32>(token, source, &W32);
    let add = i32x4_splat(add);
    let scale = |v| i32x4_shr(i32x4_add(v, add), shift);
    let dst = output.as_chunks_mut::<8>().0;
    for i in 0..2 {
        let (e0, e1) = (e16[2 * i], e16[2 * i + 1]);
        let (o0, o1) = (o32[2 * i], o32[2 * i + 1]);
        let lo = i16x8_narrow_i32x4(scale(i32x4_add(e0, o0)), scale(i32x4_add(e1, o1)));
        let hi = i16x8_narrow_i32x4(
            scale(flip(token, i32x4_sub(e1, o1))),
            scale(flip(token, i32x4_sub(e0, o0))),
        );
        v128_store(&mut dst[i], lo);
        v128_store(&mut dst[3 - i], hi);
    }
}

#[arcane]
#[inline(never)]
pub(in crate::hevc) fn idct32_24_columns(
    token: Wasm128Token,
    coeffs: &[i16; 1024],
    output: &mut [i16; 1024],
    bit_depth: u8,
) {
    let mut intermediate = [[0i16; 32]; 32];
    // The caller has checked that columns 24 through 31 are zero.
    let input = coeffs.as_chunks::<32>().0;
    let mut transformed = [0i16; 32];
    for x in 0..24 {
        let source = core::array::from_fn(|y| input[y][x]);
        column(token, &source, 7, &mut transformed);
        for (dst, pixel) in intermediate.iter_mut().zip(transformed) {
            dst[x] = pixel;
        }
    }
    let shift = u32::from(20 - bit_depth);
    for (source, dst) in intermediate.iter().zip(output.as_chunks_mut::<32>().0) {
        column(token, source, shift, dst);
    }
}

#[rite]
fn column16(token: Wasm128Token, src: &[i16; 16], shift: u32, out: &mut [i16; 16]) {
    let [e0, e1] = even8::<2, 16>(token, src);
    let [o0, o1] = odd::<2, 4, 1, 16>(token, src, &W16);
    let bias = i32x4_splat(1 << (shift - 1));
    let quantize = |v| i32x4_shr(i32x4_add(v, bias), shift);
    let low = i16x8_narrow_i32x4(quantize(i32x4_add(e0, o0)), quantize(i32x4_add(e1, o1)));
    let high = i16x8_narrow_i32x4(
        quantize(flip(token, i32x4_sub(e1, o1))),
        quantize(flip(token, i32x4_sub(e0, o0))),
    );
    let lanes = out.as_chunks_mut::<8>().0;
    v128_store(&mut lanes[0], low);
    v128_store(&mut lanes[1], high);
}

#[arcane]
#[inline(never)]
pub(in crate::hevc) fn idct16(
    token: Wasm128Token,
    coeffs: &[i16; 256],
    output: &mut [i16; 256],
    bit_depth: u8,
) {
    let source_rows = coeffs.as_chunks::<16>().0;
    let mut intermediate = [[0i16; 16]; 16];
    let mut transformed = [0i16; 16];
    for x in 0..16 {
        let source = core::array::from_fn(|y| source_rows[y][x]);
        column16(token, &source, 7, &mut transformed);
        for (row, value) in intermediate.iter_mut().zip(transformed) {
            row[x] = value;
        }
    }
    let shift = u32::from(20 - bit_depth);
    for (row, dst) in intermediate.iter().zip(output.as_chunks_mut::<16>().0) {
        column16(token, row, shift, dst);
    }
}
