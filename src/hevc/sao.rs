//! Sample Adaptive Offset filter (H.265 Section 8.7.3)
//!
//! Applied after deblocking to reduce banding and ringing artifacts.
//! Two modes per CTB: Band Offset (BO) and Edge Offset (EO).

use crate::error::HevcError;
use alloc::vec::Vec;
use archmage::prelude::*;
use magetypes::simd::generic::u16x8 as U16x8;
use whereat::at;

use super::picture::DecodedFrame;

/// SAO parameters for one CTB
#[derive(Clone, Copy, Debug, Default)]
pub struct SaoInfo {
    /// SAO type per component: 0=off, 1=band offset, 2=edge offset
    /// [0]=Y, [1]=Cb, [2]=Cr
    pub sao_type_idx: [u8; 3],
    /// Edge offset class per component (0-3, only used when type==2)
    /// 0=horizontal, 1=vertical, 2=diagonal 135°, 3=diagonal 45°
    pub sao_eo_class: [u8; 3],
    /// Band position per component (0-31, only used when type==1)
    pub sao_band_position: [u8; 3],
    /// Signed offset values per component, 4 values each
    /// For band offset: offsets for 4 consecutive bands starting at band_position
    /// For edge offset: offsets[0]=cat1(+), [1]=cat2(+), [2]=cat3(-), [3]=cat4(-)
    /// Stored as i16 to handle high bit depths (>10-bit) without truncation.
    pub sao_offset_val: [[i16; 4]; 3],
}

/// SAO map for the entire frame, stored at CTB granularity
pub struct SaoMap {
    pub data: Vec<SaoInfo>,
    pub width_ctbs: u32,
    pub height_ctbs: u32,
}

impl SaoMap {
    pub fn new(width_ctbs: u32, height_ctbs: u32) -> super::Result<Self> {
        let size = (width_ctbs as usize)
            .checked_mul(height_ctbs as usize)
            .ok_or_else(|| at!(crate::error::HevcError::DimensionOverflow))?;
        let data =
            try_vec![SaoInfo::default(); size].map_err(|_| at!(HevcError::AllocationFailed))?;
        Ok(Self {
            data,
            width_ctbs,
            height_ctbs,
        })
    }

    /// Default SAO info returned for out-of-bounds accesses from crafted bitstreams.
    const OOB_DEFAULT: SaoInfo = SaoInfo {
        sao_type_idx: [0; 3],
        sao_eo_class: [0; 3],
        sao_band_position: [0; 3],
        sao_offset_val: [[0; 4]; 3],
    };

    #[inline]
    pub fn get(&self, ctb_x: u32, ctb_y: u32) -> &SaoInfo {
        self.data
            .get((ctb_y * self.width_ctbs + ctb_x) as usize)
            .unwrap_or(&Self::OOB_DEFAULT)
    }

    #[inline]
    pub fn get_mut(&mut self, ctb_x: u32, ctb_y: u32) -> Option<&mut SaoInfo> {
        self.data
            .get_mut((ctb_y * self.width_ctbs + ctb_x) as usize)
    }
}

/// Edge offset direction lookup: (dx0, dy0, dx1, dy1) for each eo_class
/// eo_class 0: horizontal (left, right)
/// eo_class 1: vertical (above, below)
/// eo_class 2: diagonal 135° (upper-left, lower-right)
/// eo_class 3: diagonal 45° (upper-right, lower-left)
const EO_OFFSETS: [(i32, i32, i32, i32); 4] = [
    (-1, 0, 1, 0),  // class 0: horizontal
    (0, -1, 0, 1),  // class 1: vertical
    (-1, -1, 1, 1), // class 2: 135° diagonal
    (1, -1, -1, 1), // class 3: 45° diagonal
];

/// Apply SAO filter to the entire frame
pub fn apply_sao(frame: &mut DecodedFrame, sao_map: &SaoMap, ctb_size: u32) {
    let width = frame.width;
    let height = frame.height;
    let bit_depth = frame.bit_depth;

    // Only clone planes that have edge offset (type 2), since edge offset
    // reads neighbors that may be modified. Band offset (type 1) is in-place.
    let mut need_y_clone = false;
    let mut need_cb_clone = false;
    let mut need_cr_clone = false;
    for sao in &sao_map.data {
        if sao.sao_type_idx[0] == 2 {
            need_y_clone = true;
        }
        if sao.sao_type_idx[1] == 2 {
            need_cb_clone = true;
        }
        if sao.sao_type_idx[2] == 2 {
            need_cr_clone = true;
        }
        if need_y_clone && need_cb_clone && need_cr_clone {
            break;
        }
    }

    let orig_y = if need_y_clone {
        frame.y_plane.clone()
    } else {
        Vec::new()
    };
    let orig_cb = if need_cb_clone {
        frame.cb_plane.clone()
    } else {
        Vec::new()
    };
    let orig_cr = if need_cr_clone {
        frame.cr_plane.clone()
    } else {
        Vec::new()
    };

    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();

    let (sub_x, sub_y) = match frame.chroma_format {
        1 => (2u32, 2u32),
        2 => (2, 1),
        3 => (1, 1),
        _ => (1, 1),
    };

    // Process each CTB
    for ctb_y in 0..sao_map.height_ctbs {
        for ctb_x in 0..sao_map.width_ctbs {
            let sao = sao_map.get(ctb_x, ctb_y);
            let ctb_x_px = ctb_x * ctb_size;
            let ctb_y_px = ctb_y * ctb_size;

            // Luma
            match sao.sao_type_idx[0] {
                1 => {
                    let x_end = (ctb_x_px + ctb_size).min(width);
                    let y_end = (ctb_y_px + ctb_size).min(height);
                    apply_sao_band_inplace(
                        &mut frame.y_plane,
                        y_stride as u32,
                        ctb_x_px,
                        ctb_y_px,
                        x_end,
                        y_end,
                        sao.sao_band_position[0],
                        &sao.sao_offset_val[0],
                        bit_depth,
                    );
                }
                2 => {
                    let x_end = (ctb_x_px + ctb_size).min(width);
                    let y_end = (ctb_y_px + ctb_size).min(height);
                    apply_sao_edge(
                        &orig_y,
                        &mut frame.y_plane,
                        y_stride as u32,
                        width,
                        height,
                        ctb_x_px,
                        ctb_y_px,
                        x_end,
                        y_end,
                        sao.sao_eo_class[0],
                        &sao.sao_offset_val[0],
                        bit_depth,
                    );
                }
                _ => {}
            }

            // Chroma (4:2:0: halved coordinates)
            if frame.chroma_format > 0 {
                let cx_start = ctb_x_px / sub_x;
                let cy_start = ctb_y_px / sub_y;
                let cx_end = ((ctb_x_px + ctb_size) / sub_x).min(width / sub_x);
                let cy_end = ((ctb_y_px + ctb_size) / sub_y).min(height / sub_y);
                let c_w = width / sub_x;
                let c_h = height / sub_y;

                // Cb
                match sao.sao_type_idx[1] {
                    1 => {
                        apply_sao_band_inplace(
                            &mut frame.cb_plane,
                            c_stride as u32,
                            cx_start,
                            cy_start,
                            cx_end,
                            cy_end,
                            sao.sao_band_position[1],
                            &sao.sao_offset_val[1],
                            bit_depth,
                        );
                    }
                    2 => {
                        apply_sao_edge(
                            &orig_cb,
                            &mut frame.cb_plane,
                            c_stride as u32,
                            c_w,
                            c_h,
                            cx_start,
                            cy_start,
                            cx_end,
                            cy_end,
                            sao.sao_eo_class[1],
                            &sao.sao_offset_val[1],
                            bit_depth,
                        );
                    }
                    _ => {}
                }

                // Cr
                match sao.sao_type_idx[2] {
                    1 => {
                        apply_sao_band_inplace(
                            &mut frame.cr_plane,
                            c_stride as u32,
                            cx_start,
                            cy_start,
                            cx_end,
                            cy_end,
                            sao.sao_band_position[2],
                            &sao.sao_offset_val[2],
                            bit_depth,
                        );
                    }
                    2 => {
                        apply_sao_edge(
                            &orig_cr,
                            &mut frame.cr_plane,
                            c_stride as u32,
                            c_w,
                            c_h,
                            cx_start,
                            cy_start,
                            cx_end,
                            cy_end,
                            sao.sao_eo_class[2],
                            &sao.sao_offset_val[2],
                            bit_depth,
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Apply SAO edge offset to a single pixel with bounds checking
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn apply_sao_edge_pixel(
    src: &[u16],
    dst: &mut [u16],
    row: usize,
    x: u32,
    dx0: i32,
    dy0: i32,
    dx1: i32,
    dy1: i32,
    stride: u32,
    plane_w: u32,
    plane_h: u32,
    max_val: i32,
    offset_table: &[i32; 5],
) {
    let nx0 = x as i32 + dx0;
    let ny0 = (row / stride as usize) as i32 + dy0;
    let nx1 = x as i32 + dx1;
    let ny1 = (row / stride as usize) as i32 + dy1;

    if nx0 < 0
        || nx0 >= plane_w as i32
        || ny0 < 0
        || ny0 >= plane_h as i32
        || nx1 < 0
        || nx1 >= plane_w as i32
        || ny1 < 0
        || ny1 >= plane_h as i32
    {
        return;
    }

    let idx = row + x as usize;
    let sample = src[idx] as i32;
    let n0 = src[(ny0 as u32 * stride + nx0 as u32) as usize] as i32;
    let n1 = src[(ny1 as u32 * stride + nx1 as u32) as usize] as i32;

    let sign0 = (sample - n0).signum();
    let sign1 = (sample - n1).signum();
    let edge_idx = (2 + sign0 + sign1) as usize;

    let offset = offset_table[edge_idx];
    if offset != 0 {
        dst[idx] = (sample + offset).clamp(0, max_val) as u16;
    }
}

/// Apply SAO band offset in-place (type 1). Reads and writes same buffer.
#[allow(clippy::too_many_arguments)]
fn apply_sao_band_inplace(
    plane: &mut [u16],
    stride: u32,
    x_start: u32,
    y_start: u32,
    x_end: u32,
    y_end: u32,
    band_position: u8,
    offsets: &[i16; 4],
    bit_depth: u8,
) {
    let max_val = (1i32 << bit_depth) - 1;
    let band_shift = bit_depth.saturating_sub(5);

    // Build lookup table for the 32 bands
    let mut band_table = [0i16; 32];
    for k in 0..4u8 {
        let band_idx = (band_position + k) & 31;
        band_table[band_idx as usize] = offsets[k as usize];
    }

    // Defensive clamp: a malformed SPS can make the SAO region exceed the
    // plane buffer (plane.len() < stride*height), so an unclamped index would
    // panic on untrusted input. This is a no-op for valid images, where
    // plane.len() == stride*height and x_end <= width <= stride.
    let stride_us = stride as usize;
    if stride_us == 0 {
        return;
    }
    let y_end = y_end.min((plane.len() / stride_us) as u32);
    let x_end = x_end.min(stride);

    for y in y_start..y_end {
        let row = (y * stride) as usize;
        for x in x_start..x_end {
            let idx = row + x as usize;
            let sample = (plane[idx] as i32).min(max_val);
            let band = (sample >> band_shift) as usize;
            let offset = band_table[band] as i32;
            if offset != 0 {
                plane[idx] = (sample + offset).clamp(0, max_val) as u16;
            }
        }
    }
}

/// Apply SAO edge offset (type 2). Reads from pre-cloned src, writes to dst.
#[allow(clippy::too_many_arguments)]
fn apply_sao_edge(
    src: &[u16],
    dst: &mut [u16],
    stride: u32,
    plane_w: u32,
    plane_h: u32,
    x_start: u32,
    y_start: u32,
    x_end: u32,
    y_end: u32,
    eo_class: u8,
    offsets: &[i16; 4],
    bit_depth: u8,
) {
    let max_val = (1i32 << bit_depth) - 1;
    let (dx0, dy0, dx1, dy1) = EO_OFFSETS[eo_class as usize & 3];

    let offset_table: [i32; 5] = [
        offsets[0] as i32,
        offsets[1] as i32,
        0,
        -(offsets[2] as i32),
        -(offsets[3] as i32),
    ];

    let stride_u = stride as usize;
    if stride_u == 0 {
        return;
    }
    // Defensive: a malformed SPS can pass plane_w/plane_h that exceed the
    // actual buffer; clamp to what src/dst hold so neighbor indexing can't go
    // out of bounds. No-op for valid images (plane_w <= stride, buffer ==
    // stride*plane_h). `saturating_sub` guards the tiny-plane underflow.
    let plane_w = plane_w.min(stride);
    let plane_h = plane_h.min((src.len().min(dst.len()) / stride_u) as u32);

    // Compute safe interior bounds where neighbor access never goes out of frame.
    let safe_x_start = x_start.max((-dx0).max(-dx1).max(0) as u32);
    let safe_x_end = x_end.min(plane_w.saturating_sub(dx0.max(dx1).max(0) as u32));
    let safe_y_start = y_start.max((-dy0).max(-dy1).max(0) as u32);
    let safe_y_end = y_end.min(plane_h.saturating_sub(dy0.max(dy1).max(0) as u32));
    let len = safe_x_end.saturating_sub(safe_x_start) as usize;
    if len != 0 {
        let neighbors = [
            dy0 as isize * stride_u as isize + dx0 as isize,
            dy1 as isize * stride_u as isize + dx1 as isize,
        ];
        let rows = safe_y_start as usize..safe_y_end as usize;
        incant!(
            sao_edge_interior(
                src,
                dst,
                stride_u,
                rows,
                safe_x_start as usize,
                len,
                neighbors,
                &offset_table,
                max_val as u16
            ),
            [v3, v2, neon, wasm128, scalar]
        );
    }

    // Border rows/columns: with bounds checks
    for y in y_start..y_end {
        if y >= safe_y_start && y < safe_y_end {
            let row = y as usize * stride_u;
            for x in x_start..safe_x_start.min(x_end) {
                apply_sao_edge_pixel(
                    src,
                    dst,
                    row,
                    x,
                    dx0,
                    dy0,
                    dx1,
                    dy1,
                    stride,
                    plane_w,
                    plane_h,
                    max_val,
                    &offset_table,
                );
            }
            for x in safe_x_end.max(x_start)..x_end {
                apply_sao_edge_pixel(
                    src,
                    dst,
                    row,
                    x,
                    dx0,
                    dy0,
                    dx1,
                    dy1,
                    stride,
                    plane_w,
                    plane_h,
                    max_val,
                    &offset_table,
                );
            }
        } else {
            let row = y as usize * stride_u;
            for x in x_start..x_end {
                apply_sao_edge_pixel(
                    src,
                    dst,
                    row,
                    x,
                    dx0,
                    dy0,
                    dx1,
                    dy1,
                    stride,
                    plane_w,
                    plane_h,
                    max_val,
                    &offset_table,
                );
            }
        }
    }
}

#[cfg_attr(target_endian = "little", magetypes(v3, wasm128, scalar))]
#[cfg_attr(target_endian = "big", magetypes(v3, neon, wasm128, scalar))]
#[allow(clippy::too_many_arguments)]
fn sao_edge_interior(
    token: Token,
    src: &[u16],
    dst: &mut [u16],
    stride: usize,
    rows: core::ops::Range<usize>,
    x_start: usize,
    width: usize,
    neighbors: [isize; 2],
    offset_table: &[i32; 5],
    max_sample: u16,
) {
    let max = U16x8::splat_t(token, max_sample);
    let zero = U16x8::zero_t(token);
    let offsets = offset_table.map(|offset| U16x8::splat_t(token, offset.unsigned_abs() as u16));
    // The bitstream encodes unsigned edge offset magnitudes. Keep the scalar
    // interpretation for callers constructing their own signed values.
    let vector_width = if offset_table[0] >= 0
        && offset_table[1] >= 0
        && offset_table[3] <= 0
        && offset_table[4] <= 0
        && core::any::TypeId::of::<Token>() != core::any::TypeId::of::<ScalarToken>()
    {
        width / 8 * 8
    } else {
        0
    };
    for y in rows {
        let start = y * stride + x_start;
        let n0 = start.wrapping_add_signed(neighbors[0]);
        let n1 = start.wrapping_add_signed(neighbors[1]);
        let samples = &src[start..start + width];
        let before = &src[n0..n0 + width];
        let after = &src[n1..n1 + width];
        let dest = &mut dst[start..start + width];

        let samples_vec = samples[..vector_width].as_chunks::<8>().0;
        let before_vec = before[..vector_width].as_chunks::<8>().0;
        let after_vec = after[..vector_width].as_chunks::<8>().0;
        let dest_vec = dest[..vector_width].as_chunks_mut::<8>().0;
        for (((s, l), r), d) in samples_vec
            .iter()
            .zip(before_vec)
            .zip(after_vec)
            .zip(dest_vec)
        {
            let sample = U16x8::load_t(token, s);
            let left = U16x8::load_t(token, l);
            let right = U16x8::load_t(token, r);
            let lt_l = sample.simd_lt(left);
            let lt_r = sample.simd_lt(right);
            let gt_l = sample.simd_gt(left);
            let gt_r = sample.simd_gt(right);
            let below = ((lt_l & lt_r) & offsets[0])
                | (((lt_l ^ lt_r) & (gt_l | gt_r).simd_eq(zero)) & offsets[1]);
            let above = ((gt_l & gt_r) & offsets[4])
                | (((gt_l ^ gt_r) & (lt_l | lt_r).simd_eq(zero)) & offsets[3]);
            let filtered = sample.saturating_add(below).saturating_sub(above).min(max);
            U16x8::blend((below | above).simd_ne(zero), filtered, sample).store(d);
        }
        sao_edge_scalar_row(
            &samples[vector_width..],
            &before[vector_width..],
            &after[vector_width..],
            &mut dest[vector_width..],
            offset_table,
            max_sample,
        );
    }
}

#[inline]
fn sao_edge_scalar_row(
    samples: &[u16],
    before: &[u16],
    after: &[u16],
    dest: &mut [u16],
    offset_table: &[i32; 5],
    max_sample: u16,
) {
    for (((&sample, &left), &right), dest) in samples.iter().zip(before).zip(after).zip(dest) {
        let sample = i32::from(sample);
        let sign0 = (sample - i32::from(left)).signum();
        let sign1 = (sample - i32::from(right)).signum();
        let offset = offset_table[(2 + sign0 + sign1) as usize];
        if offset != 0 {
            *dest = (sample + offset).clamp(0, i32::from(max_sample)) as u16;
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[attune(wrap)]
#[allow(clippy::too_many_arguments)]
fn sao_edge_interior_neon(
    token: NeonToken,
    src: &[u16],
    dst: &mut [u16],
    stride: usize,
    rows: core::ops::Range<usize>,
    x_start: usize,
    width: usize,
    neighbors: [isize; 2],
    offset_table: &[i32; 5],
    max_sample: u16,
) {
    use core::arch::aarch64::*;

    let [Ok(a), Ok(b), Ok(c), Ok(d), Ok(e)] = offset_table.map(i16::try_from) else {
        return sao_edge_interior_scalar(
            ScalarToken::summon().unwrap(),
            src,
            dst,
            stride,
            rows,
            x_start,
            width,
            neighbors,
            offset_table,
            max_sample,
        );
    };
    let offsets = vreinterpretq_u8_u16(
        U16x8::from_array_t(
            token,
            [a as u16, b as u16, c as u16, d as u16, e as u16, 0, 0, 0],
        )
        .raw(),
    );
    let bias = vdupq_n_u16(0x8000);
    let max = vdupq_n_u16(max_sample);
    let zero = vdupq_n_u16(0);
    let middle = vdupq_n_u16(2);
    let byte_pair = vdupq_n_u16(0x0202);
    let high_byte = vdupq_n_u16(0x0100);
    let vector_width = width / 8 * 8;
    for y in rows {
        let start = y * stride + x_start;
        let n0 = start.wrapping_add_signed(neighbors[0]);
        let n1 = start.wrapping_add_signed(neighbors[1]);
        let samples = &src[start..start + width];
        let before = &src[n0..n0 + width];
        let after = &src[n1..n1 + width];
        let dest = &mut dst[start..start + width];
        for (((s, l), r), d) in samples
            .as_chunks::<8>()
            .0
            .iter()
            .zip(before.as_chunks::<8>().0)
            .zip(after.as_chunks::<8>().0)
            .zip(dest.as_chunks_mut::<8>().0)
        {
            let sample = U16x8::load_t(token, s).raw();
            let left = U16x8::load_t(token, l).raw();
            let right = U16x8::load_t(token, r).raw();
            // A true comparison is all ones, which gives a signed -1.
            let left_sign = vsubq_u16(vcltq_u16(sample, left), vcgtq_u16(sample, left));
            let right_sign = vsubq_u16(vcltq_u16(sample, right), vcgtq_u16(sample, right));
            let edge = vaddq_u16(vaddq_u16(left_sign, right_sign), middle);
            // Each category selects two adjacent bytes from the offset table.
            let indices = vaddq_u16(vmulq_u16(edge, byte_pair), high_byte);
            let adjustment =
                vreinterpretq_u16_u8(vqtbl1q_u8(offsets, vreinterpretq_u8_u16(indices)));
            // Bias the unsigned sample for signed saturating addition.
            let biased = vreinterpretq_s16_u16(veorq_u16(sample, bias));
            let sum = vreinterpretq_u16_s16(vqaddq_s16(biased, vreinterpretq_s16_u16(adjustment)));
            let filtered = vminq_u16(veorq_u16(sum, bias), max);
            let result = vbslq_u16(vceqq_u16(adjustment, zero), sample, filtered);
            U16x8::from_raw_t(token, result).store(d);
        }
        sao_edge_scalar_row(
            &samples[vector_width..],
            &before[vector_width..],
            &after[vector_width..],
            &mut dest[vector_width..],
            offset_table,
            max_sample,
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane(import_intrinsics)]
#[allow(clippy::too_many_arguments)]
fn sao_edge_interior_v2(
    _token: X64V2Token,
    src: &[u16],
    dst: &mut [u16],
    stride: usize,
    rows: core::ops::Range<usize>,
    x_start: usize,
    width: usize,
    neighbors: [isize; 2],
    offset_table: &[i32; 5],
    max_sample: u16,
) {
    let [a, b, c, d, e] = offset_table.map(|x| x as i16);
    if offset_table[3] > i32::from(i16::MAX) || offset_table[4] > i32::from(i16::MAX) {
        return sao_edge_interior_scalar(
            ScalarToken::summon().unwrap(),
            src,
            dst,
            stride,
            rows,
            x_start,
            width,
            neighbors,
            offset_table,
            max_sample,
        );
    }
    let offsets = _mm_setr_epi16(a, b, c, d, e, 0, 0, 0);
    let zero = _mm_setzero_si128();
    let bias = _mm_set1_epi16(i16::MIN);
    let max = _mm_set1_epi16(max_sample as i16);
    let middle = _mm_set1_epi16(2);
    let byte_pair = _mm_set1_epi16(0x0202);
    let high_byte = _mm_set1_epi16(0x0100);
    let vector_width = width / 8 * 8;
    for y in rows {
        let start = y * stride + x_start;
        let n0 = start.wrapping_add_signed(neighbors[0]);
        let n1 = start.wrapping_add_signed(neighbors[1]);
        let samples = &src[start..start + width];
        let before = &src[n0..n0 + width];
        let after = &src[n1..n1 + width];
        let dest = &mut dst[start..start + width];
        for (((s, l), r), dest) in samples
            .as_chunks::<8>()
            .0
            .iter()
            .zip(before.as_chunks::<8>().0)
            .zip(after.as_chunks::<8>().0)
            .zip(dest.as_chunks_mut::<8>().0)
        {
            let sample = _mm_loadu_si128(s);
            let signed = _mm_xor_si128(sample, bias);
            let left = _mm_xor_si128(_mm_loadu_si128(l), bias);
            let right = _mm_xor_si128(_mm_loadu_si128(r), bias);
            // SIMD comparisons return -1 for true. Subtract the masks to
            // obtain each neighbor's signed classification.
            let left_sign =
                _mm_sub_epi16(_mm_cmpgt_epi16(left, signed), _mm_cmpgt_epi16(signed, left));
            let right_sign = _mm_sub_epi16(
                _mm_cmpgt_epi16(right, signed),
                _mm_cmpgt_epi16(signed, right),
            );
            let edge = _mm_add_epi16(_mm_add_epi16(left_sign, right_sign), middle);
            let indices = _mm_add_epi16(_mm_mullo_epi16(edge, byte_pair), high_byte);
            let adjustment = _mm_shuffle_epi8(offsets, indices);
            let clamped =
                _mm_min_epu16(_mm_xor_si128(_mm_adds_epi16(signed, adjustment), bias), max);
            let unchanged = _mm_cmpeq_epi16(adjustment, zero);
            _mm_storeu_si128(dest, _mm_blendv_epi8(clamped, sample, unchanged));
        }
        sao_edge_scalar_row(
            &samples[vector_width..],
            &before[vector_width..],
            &after[vector_width..],
            &mut dest[vector_width..],
            offset_table,
            max_sample,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_endian = "little")
    ))]
    #[test]
    fn sao_edge_simd_matches_scalar_with_tail_and_extreme_offsets() {
        #[cfg(target_arch = "x86_64")]
        let Some(token) = X64V2Token::summon() else {
            return;
        };
        #[cfg(target_arch = "x86_64")]
        let vector_filter = sao_edge_interior_v2;
        #[cfg(target_arch = "aarch64")]
        let token = NeonToken::summon().expect("aarch64 NEON");
        #[cfg(target_arch = "aarch64")]
        let vector_filter = sao_edge_interior_neon;
        let stride = 48;
        for max in [255, 1023, 4095, u16::MAX] {
            let src: Vec<u16> = (0..stride * 6)
                .map(|i| match (i + i / stride) % 9 {
                    0 | 1 => 0,
                    2 | 3 => max,
                    4 => 1,
                    5 => max - 1,
                    6 => max / 2,
                    7 => u16::MAX,
                    _ => (i as u16).wrapping_mul(7927) & max,
                })
                .collect();
            for neighbors in [[-1, 1], [-48, 48], [-49, 49], [-47, 47]] {
                for offsets in [
                    [7, 2, 0, -3, -13],
                    [0, 2, 0, -3, 0],
                    [-32768, 32767, 0, 0, -32767],
                    [-32768, 32767, 0, 32768, -32767],
                ] {
                    let mut expected = src.clone();
                    let mut actual = src.clone();
                    sao_edge_interior_scalar(
                        ScalarToken::summon().unwrap(),
                        &src,
                        &mut expected,
                        stride,
                        1..5,
                        2,
                        39,
                        neighbors,
                        &offsets,
                        max,
                    );
                    vector_filter(
                        token,
                        &src,
                        &mut actual,
                        stride,
                        1..5,
                        2,
                        39,
                        neighbors,
                        &offsets,
                        max,
                    );
                    assert_eq!(actual, expected, "{max}, {neighbors:?}, {offsets:?}");
                }
            }
        }
    }

    #[test]
    fn sao_edge_interior_matches_per_pixel_filter_for_all_edge_classes() {
        let (width, height, stride) = (39, 13, 48);
        let offsets = [7, 2, 3, 13];
        let offset_table = [7, 2, 0, -3, -13];
        for depth in [8, 10, 12, 16] {
            let max = (1i32 << depth) - 1;
            let src: Vec<u16> = (0..stride * height)
                .map(|i| match (i + i / stride) % 7 {
                    0 | 1 => 0,
                    2 | 3 => max as u16,
                    4 => 1,
                    5 => max as u16 - 1,
                    _ => (max / 2) as u16,
                })
                .collect();
            for (class, &(dx0, dy0, dx1, dy1)) in EO_OFFSETS.iter().enumerate() {
                let mut expected = src.clone();
                let mut output = src.clone();
                for y in 0..height {
                    for x in 0..width {
                        apply_sao_edge_pixel(
                            &src,
                            &mut expected,
                            (y * stride) as usize,
                            x,
                            dx0,
                            dy0,
                            dx1,
                            dy1,
                            stride,
                            width,
                            height,
                            max,
                            &offset_table,
                        );
                    }
                }
                apply_sao_edge(
                    &src,
                    &mut output,
                    stride,
                    width,
                    height,
                    0,
                    0,
                    width,
                    height,
                    class as u8,
                    &offsets,
                    depth,
                );
                assert_eq!(output, expected, "depth {depth}, edge class {class}");
            }
        }
    }
}
