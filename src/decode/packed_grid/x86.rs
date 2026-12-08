//! Write rotated color-converted strips into a tile's disjoint output rows.

use alloc::vec::Vec;

use archmage::{X64V3Token, arcane};
use whereat::at;
use zenpixels::Orientation;

use super::convert_420_to_rgba;
use crate::{HeicError, Result};

pub(super) fn convert_rotated_tile(
    token: X64V3Token,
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

#[arcane(import_intrinsics)]
fn rotate_strip<const CLOCKWISE: bool>(
    _token: X64V3Token,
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
