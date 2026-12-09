//! Rotate packed pixels into disjoint destination rows.

use archmage::prelude::*;
use safe_unaligned_simd::wasm32::{v128_load, v128_store};

#[arcane]
pub(super) fn rotate_strip<const CLOCKWISE: bool>(
    _token: Wasm128Token,
    src: &[u8],
    dst: &mut [&mut [u8]],
    left: usize,
    height: usize,
) {
    let width = dst.len();
    let stride = width * 4;
    let full_w = width & !3;
    let full_h = height & !3;
    for (row, block) in src.chunks_exact(stride * 4).enumerate() {
        let y = row * 4;
        let dx = (left + if CLOCKWISE { height - y - 4 } else { y }) * 4;
        for x in (0..full_w).step_by(4) {
            let [a, b, c, d] = core::array::from_fn(|i| {
                let r = if CLOCKWISE { 3 - i } else { i };
                v128_load::<[u8; 16]>(block[r * stride + x * 4..].first_chunk().unwrap())
            });
            let ab_lo = i32x4_shuffle::<0, 4, 1, 5>(a, b);
            let ab_hi = i32x4_shuffle::<2, 6, 3, 7>(a, b);
            let cd_lo = i32x4_shuffle::<0, 4, 1, 5>(c, d);
            let cd_hi = i32x4_shuffle::<2, 6, 3, 7>(c, d);
            let columns = [
                i64x2_shuffle::<0, 2>(ab_lo, cd_lo),
                i64x2_shuffle::<1, 3>(ab_lo, cd_lo),
                i64x2_shuffle::<0, 2>(ab_hi, cd_hi),
                i64x2_shuffle::<1, 3>(ab_hi, cd_hi),
            ];
            for (i, col) in columns.into_iter().enumerate() {
                let dy = if CLOCKWISE { x + i } else { width - 1 - x - i };
                v128_store::<[u8; 16]>(dst[dy][dx..].first_chunk_mut().unwrap(), col);
            }
        }
    }
    for (y, row) in src.chunks_exact(stride).enumerate() {
        let dx = (left + if CLOCKWISE { height - 1 - y } else { y }) * 4;
        for x in if y < full_h { full_w..width } else { 0..width } {
            let dy = if CLOCKWISE { x } else { width - 1 - x };
            dst[dy][dx..dx + 4].copy_from_slice(&row[x * 4..x * 4 + 4]);
        }
    }
}
