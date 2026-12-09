//! SSE inverse transform over four columns at a time.

use archmage::{X64V2Token, arcane, rite};
use core::arch::x86_64::__m128i;

use super::odd::{DCT8_ODD, DCT16_ODD, DCT32_ODD};

const fn pair(a: i16, b: i16) -> i32 {
    (b as i32) << 16 | a as u16 as i32
}

/// Each vector coefficient multiplies a pair of odd inputs and sums them.
const fn pack<const HALF: usize, const PAIRS: usize>(
    matrix: &[[i16; HALF]; HALF],
) -> [[i32; HALF]; PAIRS] {
    let mut packed = [[0; HALF]; PAIRS];
    let mut row = 0;
    while row < PAIRS {
        let mut col = 0;
        while col < HALF {
            packed[row][col] = pair(matrix[2 * row][col], matrix[2 * row + 1][col]);
            col += 1;
        }
        row += 1;
    }
    packed
}

const ODD8: [[i32; 4]; 2] = pack(&DCT8_ODD);
const ODD16: [[i32; 8]; 4] = pack(&DCT16_ODD);
const ODD32: [[i32; 16]; 8] = pack(&DCT32_ODD);

#[rite(import_intrinsics)]
fn fold<const N: usize, const HALF: usize, const PAIRS: usize>(
    _token: X64V2Token,
    src: &[__m128i; N],
    coefficients: &[[i32; HALF]; PAIRS],
    terms: usize,
    output: &mut [__m128i; N],
    pitch: usize,
) {
    let mut odd = [_mm_setzero_si128(); HALF];
    let nonzero_pairs = (terms.div_ceil(pitch) / 2).div_ceil(2);
    for (input, weights) in coefficients.iter().take(nonzero_pairs).enumerate() {
        let first = (4 * input + 1) * pitch;
        let factors = _mm_unpacklo_epi16(src[first], src[first + 2 * pitch]);
        for (sum, &weight) in odd.iter_mut().zip(weights) {
            *sum = _mm_add_epi32(*sum, _mm_madd_epi16(factors, _mm_set1_epi32(weight)));
        }
    }
    for (index, odd) in odd.into_iter().enumerate() {
        let even = output[index];
        output[index] = _mm_add_epi32(even, odd);
        output[2 * HALF - 1 - index] = _mm_sub_epi32(even, odd);
    }
}

#[rite(import_intrinsics)]
fn pass<const N: usize>(
    token: X64V2Token,
    input: &[[i16; N]; N],
    output: &mut [[i16; N]; N],
    columns: usize,
    terms: usize,
    shift: i32,
) {
    let zero = _mm_setzero_si128();
    let rounding = _mm_set1_epi32(1 << (shift - 1));
    let shift = _mm_cvtsi32_si128(shift);
    for col in (0..columns).step_by(4) {
        let mut src = [zero; N];
        for (v, row) in src.iter_mut().zip(input).take(terms) {
            *v = _mm_loadu_si64(row[col..].first_chunk::<4>().unwrap());
        }
        if terms == 1 {
            let dc = _mm_slli_epi32::<6>(_mm_cvtepi16_epi32(src[0]));
            let dc = _mm_sra_epi32(_mm_add_epi32(dc, rounding), shift);
            let mut values = [0i16; 4];
            _mm_storeu_si64(&mut values, _mm_packs_epi32(dc, dc));
            for (lane, value) in values.into_iter().enumerate() {
                output[col + lane].fill(value);
            }
            continue;
        }

        let even = _mm_unpacklo_epi16(src[0], src[N / 2]);
        let odd = _mm_unpacklo_epi16(src[N / 4], src[N * 3 / 4]);
        let a = _mm_madd_epi16(even, _mm_set1_epi32(pair(64, 64)));
        let b = _mm_madd_epi16(even, _mm_set1_epi32(pair(64, -64)));
        let c = _mm_madd_epi16(odd, _mm_set1_epi32(pair(83, 36)));
        let d = _mm_madd_epi16(odd, _mm_set1_epi32(pair(36, -83)));
        let mut result = [zero; N];
        result[..4].copy_from_slice(&[
            _mm_add_epi32(a, c),
            _mm_add_epi32(b, d),
            _mm_sub_epi32(b, d),
            _mm_sub_epi32(a, c),
        ]);
        fold::<N, 4, 2>(token, &src, &ODD8, terms, &mut result, N / 8);
        if N >= 16 {
            fold::<N, 8, 4>(token, &src, &ODD16, terms, &mut result, N / 16);
        }
        if N == 32 {
            fold::<N, 16, 8>(token, &src, &ODD32, terms, &mut result, 1);
        }

        for (block, values) in result.as_chunks::<4>().0.iter().enumerate() {
            let [a, b, c, d] = values.map(|x| {
                let x = _mm_sra_epi32(_mm_add_epi32(x, rounding), shift);
                _mm_packs_epi32(x, x)
            });
            // Transpose each output block into its contiguous destination rows.
            let ab = _mm_unpacklo_epi16(a, b);
            let cd = _mm_unpacklo_epi16(c, d);
            let lo = _mm_unpacklo_epi32(ab, cd);
            let hi = _mm_unpackhi_epi32(ab, cd);
            for (lane, row) in [lo, _mm_srli_si128::<8>(lo), hi, _mm_srli_si128::<8>(hi)]
                .into_iter()
                .enumerate()
            {
                let dst = output[col + lane].as_chunks_mut::<4>().0;
                _mm_storeu_si64(&mut dst[block], row);
            }
        }
    }
}

/// The transform cannot introduce terms on the axis it has yet to process.
/// A single scan supplies the limits for both passes.
#[rite(import_intrinsics)]
fn extent<const N: usize>(_token: X64V2Token, coeffs: &[[i16; N]; N]) -> (usize, usize) {
    let zero = _mm_setzero_si128();
    let mut columns = [zero; 4];
    let mut height = 0;
    for (y, row) in coeffs.iter().enumerate() {
        let mut combined = zero;
        for (column, block) in columns.iter_mut().zip(row.as_chunks::<8>().0) {
            let value = _mm_loadu_si128(block);
            *column = _mm_or_si128(*column, value);
            combined = _mm_or_si128(combined, value);
        }
        if _mm_testz_si128(combined, combined) == 0 {
            height = y + 1;
        }
    }
    for (i, value) in columns.into_iter().enumerate().rev() {
        let nonzero = !(_mm_movemask_epi8(_mm_cmpeq_epi16(value, zero)) as u16);
        if nonzero != 0 {
            let samples = (u16::BITS - nonzero.leading_zeros()) / 2;
            return (i * 8 + samples as usize, height);
        }
    }
    (0, 0)
}

#[rite]
fn inverse<const N: usize>(
    token: X64V2Token,
    coeffs: &[[i16; N]; N],
    output: &mut [[i16; N]; N],
    depth: u8,
) {
    let (cols, terms) = extent(token, coeffs);
    if cols == 0 {
        output.fill([0; N]);
        return;
    }
    let mut transposed = [[0; N]; N];
    pass(token, coeffs, &mut transposed, cols, terms, 7);
    pass(token, &transposed, output, N, cols, 20 - i32::from(depth));
}

#[arcane]
pub(super) fn idct8_v2(token: X64V2Token, coeffs: &[i16; 64], output: &mut [i16; 64], depth: u8) {
    inverse::<8>(
        token,
        bytemuck::cast_ref(coeffs),
        bytemuck::cast_mut(output),
        depth,
    );
}

#[arcane]
pub(super) fn idct16_v2(
    token: X64V2Token,
    coeffs: &[i16; 256],
    output: &mut [i16; 256],
    depth: u8,
) {
    inverse::<16>(
        token,
        bytemuck::cast_ref(coeffs),
        bytemuck::cast_mut(output),
        depth,
    );
}

#[arcane]
pub(super) fn idct32_v2(
    token: X64V2Token,
    coeffs: &[i16; 1024],
    output: &mut [i16; 1024],
    depth: u8,
) {
    inverse::<32>(
        token,
        bytemuck::cast_ref(coeffs),
        bytemuck::cast_mut(output),
        depth,
    );
}
#[cfg(test)]
#[test]
fn idct32_v2_matches_scalar() {
    use archmage::SimdToken;
    let Some(token) = X64V2Token::summon() else {
        return;
    };
    let mut source = [0; 1024];
    let mut reference = [0; 1024];
    let mut actual = [0; 1024];
    for depth in 8..=16 {
        for (width, height) in [
            (0, 0),
            (1, 1),
            (3, 31),
            (31, 3),
            (7, 9),
            (8, 16),
            (15, 24),
            (16, 17),
            (32, 32),
        ] {
            source.fill(0);
            for (row, values) in source
                .as_chunks_mut::<32>()
                .0
                .iter_mut()
                .take(height)
                .enumerate()
            {
                for (col, value) in values.iter_mut().take(width).enumerate() {
                    *value = ((row * 32 + col) as i16)
                        .wrapping_mul(21911)
                        .wrapping_add(-17);
                }
            }
            super::idct32_inner(&source, &mut reference, depth);
            idct32_v2(token, &source, &mut actual, depth);
            assert_eq!(actual, reference, "depth {depth}, extent {width}x{height}");
        }
    }
}

#[cfg(test)]
#[test]
fn idct8_and_idct16_v2_match_scalar() {
    use archmage::SimdToken;
    let Some(token) = X64V2Token::summon() else {
        return;
    };
    fn check<const LEN: usize>(
        token: X64V2Token,
        size: usize,
        scalar: fn(&[i16; LEN], &mut [i16; LEN], u8),
        simd: fn(X64V2Token, &[i16; LEN], &mut [i16; LEN], u8),
    ) {
        let mut source = [0; LEN];
        let mut expected = [0; LEN];
        let mut actual = [0; LEN];
        for (width, height) in [(0, 0), (1, 1), (7, 3), (3, size), (size, size)] {
            source.fill(0);
            for (row, samples) in source.chunks_exact_mut(size).take(height).enumerate() {
                for (col, sample) in samples.iter_mut().take(width).enumerate() {
                    *sample = ((row * size + col) as i16)
                        .wrapping_mul(21911)
                        .wrapping_add(-17);
                }
            }
            for depth in 8..=16 {
                scalar(&source, &mut expected, depth);
                simd(token, &source, &mut actual, depth);
                assert_eq!(
                    actual, expected,
                    "{size}: depth {depth}, extent {width}x{height}"
                );
            }
        }
    }
    check(token, 8, super::idct8_inner, idct8_v2);
    check(token, 16, super::idct16_inner, idct16_v2);
}
