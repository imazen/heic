//! Intra prediction for HEVC
//!
//! Implements the 35 intra prediction modes:
//! - Mode 0: Planar (smooth bilinear interpolation)
//! - Mode 1: DC (average of reference samples)
//! - Modes 2-34: Angular (directional prediction)

use super::picture::{DecodedFrame, UNINIT_SAMPLE};
use super::slice::IntraPredMode;
use archmage::prelude::*;
use whereat::at;

/// Maximum block size for intra prediction (HEVC max intra TU = 32)
const MAX_INTRA_PRED_BLOCK_SIZE: usize = 32;
const UNAVAILABLE_REFERENCE: i32 = UNINIT_SAMPLE as i32;

/// Intra prediction angle table (H.265 Table 8-4)
/// Index 0-1 are placeholders, modes 2-34 have actual angles
pub static INTRA_PRED_ANGLE: [i16; 35] = [
    0, 0, // modes 0, 1 (planar, DC)
    32, 26, 21, 17, 13, 9, 5, 2, // modes 2-9
    0, // mode 10 (horizontal)
    -2, -5, -9, -13, -17, -21, -26, // modes 11-17
    -32, // mode 18 (diagonal down-left)
    -26, -21, -17, -13, -9, -5, -2, // modes 19-25
    0,  // mode 26 (vertical)
    2, 5, 9, 13, 17, 21, 26, // modes 27-33
    32, // mode 34 (diagonal down-right)
];

/// Inverse angle table for negative angles (modes 11-17 and 19-25)
/// Used to extend reference samples for negative angle prediction
pub static INV_ANGLE: [i32; 15] = [
    -4096, -1638, -910, -630, -482, -390, -315, // modes 11-17
    -256, // mode 18
    -315, -390, -482, -630, -910, -1638, -4096, // modes 19-25
];

/// Get inverse angle for a mode (for negative angle modes only)
fn get_inv_angle(mode: u8) -> i32 {
    if (11..=25).contains(&mode) {
        INV_ANGLE[(mode - 11) as usize]
    } else {
        0
    }
}

/// Perform intra prediction for a block
#[allow(clippy::too_many_arguments)]
pub fn predict_intra(
    frame: &mut DecodedFrame,
    (x, y): (u32, u32),
    log2_size: u8,
    mode: IntraPredMode,
    c_idx: u8, // 0=Y, 1=Cb, 2=Cr
    strong_intra_smoothing_enabled: bool,
    intra_smoothing_disabled: bool,
    slice_top_luma: u32,
) -> super::Result<()> {
    if log2_size > 5 {
        return Err(at!(crate::error::HevcError::DecodingError(
            "log2_size > 5 in intra prediction",
        )));
    }
    let size = 1u32 << log2_size;
    let bit_depth = frame.bit_depth;

    // Bounds guard: verify block fits in the allocated plane.
    // Check against plane length — edge CTUs in real HEVC may extend past
    // the conformance window (cropping happens later).
    // For monochrome (chroma_format=0), chroma planes are empty — skip check
    // since write_sample already guards against OOB.
    {
        let (p, s) = frame.plane(c_idx);
        if !p.is_empty() {
            let last_row_end =
                (y as usize + size as usize).saturating_sub(1) * s + x as usize + size as usize;
            if last_row_end > p.len() {
                return Err(at!(crate::error::HevcError::DecodingError(
                    "intra prediction block extends past plane allocation",
                )));
            }
        }
    }
    let chroma_format = frame.chroma_format;

    // Get reference samples (border pixels)
    let mut border = [UNAVAILABLE_REFERENCE; 4 * MAX_INTRA_PRED_BLOCK_SIZE + 1];
    let border_center = 2 * MAX_INTRA_PRED_BLOCK_SIZE;

    // A 4:2:0 chroma row spans two luma rows.
    let slice_top = slice_top_luma >> u32::from(c_idx != 0 && chroma_format == 1);
    fill_border_samples(
        frame,
        (x, y),
        size,
        c_idx,
        &mut border,
        border_center,
        y > slice_top,
    );

    // Reference sample filtering (H.265 8.4.4.2.3)
    // Only applied for luma, or for chroma in 4:4:4 format, and suppressed
    // when SPS RExt `intra_smoothing_disabled_flag` is set.
    if !intra_smoothing_disabled && (c_idx == 0 || chroma_format == 3) {
        intra_prediction_sample_filtering(
            &mut border,
            border_center,
            size as usize,
            c_idx,
            mode.as_u8(),
            strong_intra_smoothing_enabled,
            bit_depth as usize,
        );
    }

    // Resolve plane once to avoid per-pixel match on c_idx
    let (plane, stride) = frame.plane_mut(c_idx);
    let max_val = (1i32 << bit_depth) - 1;

    // Apply prediction based on mode
    match mode {
        IntraPredMode::Planar => {
            predict_planar(
                plane,
                stride,
                x,
                y,
                size,
                log2_size,
                max_val,
                &border,
                border_center,
            );
        }
        IntraPredMode::Dc => {
            predict_dc(
                plane,
                stride,
                x,
                y,
                size,
                log2_size,
                c_idx,
                max_val,
                &border,
                border_center,
            );
        }
        _ => {
            let mode_val = mode.as_u8();
            predict_angular(
                plane,
                stride,
                x,
                y,
                size,
                c_idx,
                mode_val,
                max_val,
                &border,
                border_center,
            );
        }
    }

    Ok(())
}

/// Intra prediction reference sample filtering (H.265 8.4.4.2.3)
///
/// Applies [1,2,1]/4 low-pass filter to reference samples before prediction.
/// For 32x32 luma blocks with strong_intra_smoothing, uses bilinear interpolation instead.
fn intra_prediction_sample_filtering(
    border: &mut [i32],
    center: usize,
    n_t: usize, // block size (4, 8, 16, 32)
    c_idx: u8,  // 0=luma, 1/2=chroma
    intra_pred_mode: u8,
    strong_intra_smoothing_enabled: bool,
    bit_depth: usize,
) {
    // Determine filterFlag
    let filter_flag = if intra_pred_mode == 1 || n_t == 4 {
        // DC mode or 4x4: no filtering
        false
    } else {
        let min_dist_ver_hor = (intra_pred_mode as i32 - 26)
            .abs()
            .min((intra_pred_mode as i32 - 10).abs());

        match n_t {
            8 => min_dist_ver_hor > 7,
            16 => min_dist_ver_hor > 1,
            32 => min_dist_ver_hor > 0,
            _ => false, // 64 or other sizes: no filtering
        }
    };

    if !filter_flag {
        return;
    }

    // Check for strong intra smoothing (bilinear interpolation for 32x32 luma)
    let bi_int_flag = strong_intra_smoothing_enabled
        && c_idx == 0
        && n_t == 32
        && (border[center] + border[center + 64] - 2 * border[center + 32]).abs()
            < (1 << (bit_depth - 5))
        && (border[center] + border[center.wrapping_sub(64)] - 2 * border[center.wrapping_sub(32)])
            .abs()
            < (1 << (bit_depth - 5));

    // Temporary filtered array
    let mut pf = [0i32; 4 * MAX_INTRA_PRED_BLOCK_SIZE + 1];
    let pf_center = 2 * MAX_INTRA_PRED_BLOCK_SIZE;

    if bi_int_flag {
        // Strong intra smoothing: bilinear interpolation from corner samples
        pf[pf_center - 2 * n_t] = border[center - 2 * n_t]; // bottom-left
        pf[pf_center + 2 * n_t] = border[center + 2 * n_t]; // top-right
        pf[pf_center] = border[center]; // top-left

        let p0 = border[center];
        let p_neg64 = border[center - 64];
        let p_pos64 = border[center + 64];

        for i in 1..64i32 {
            pf[(pf_center as i32 - i) as usize] = p0 + ((i * (p_neg64 - p0) + 32) >> 6);
            pf[(pf_center as i32 + i) as usize] = p0 + ((i * (p_pos64 - p0) + 32) >> 6);
        }
    } else {
        // Normal [1,2,1]/4 filter
        // Keep endpoints unfiltered
        pf[pf_center - 2 * n_t] = border[center - 2 * n_t];
        pf[pf_center + 2 * n_t] = border[center + 2 * n_t];

        // Filter all samples from -(2*nT-1) to (2*nT-1)
        for i in -(2 * n_t as i32 - 1)..=(2 * n_t as i32 - 1) {
            let idx = (center as i32 + i) as usize;
            pf[(pf_center as i32 + i) as usize] =
                (border[idx + 1] + 2 * border[idx] + border[idx - 1] + 2) >> 2;
        }
    }

    // Copy filtered values back
    for i in 0..=(4 * n_t) {
        border[center - 2 * n_t + i] = pf[pf_center - 2 * n_t + i];
    }
}

/// Write a sample directly to a plane slice
#[inline(always)]
fn write_sample(plane: &mut [u16], stride: usize, x: u32, y: u32, value: u16) {
    let idx = y as usize * stride + x as usize;
    if idx < plane.len() {
        plane[idx] = value;
    }
}

/// Read a sample directly from a plane slice
#[inline(always)]
fn read_plane(plane: &[u16], stride: usize, x: u32, y: u32) -> u16 {
    let idx = y as usize * stride + x as usize;
    if idx < plane.len() { plane[idx] } else { 0 }
}

/// Fill border samples from neighboring pixels
fn fill_border_samples(
    frame: &DecodedFrame,
    (x, y): (u32, u32),
    size: u32,
    c_idx: u8,
    border: &mut [i32],
    center: usize,
    top_available: bool,
) {
    // The active border is left samples (bottom to top), corner, then top
    // samples (left to right). Unavailable entries retain the plane sentinel.
    let reach = (2 * size) as usize;
    let (left, rest) = border[center - reach..=center + reach].split_at_mut(reach);
    let (corner, top) = rest.split_first_mut().unwrap();
    let (plane, stride) = frame.plane(c_idx);
    let (frame_w, frame_h) = if c_idx == 0 {
        (frame.width, frame.height)
    } else {
        match frame.chroma_format {
            3 => (frame.width, frame.height),         // 4:4:4
            2 => (frame.width / 2, frame.height),     // 4:2:2
            _ => (frame.width / 2, frame.height / 2), // 4:2:0
        }
    };

    let mut corner_sample = UNINIT_SAMPLE;
    if x > 0 && top_available {
        corner_sample = read_plane(plane, stride, x - 1, y - 1);
    }
    if top_available && corner_sample == UNINIT_SAMPLE {
        corner_sample = read_plane(plane, stride, x, y - 1);
    }
    if x > 0 && corner_sample == UNINIT_SAMPLE {
        corner_sample = read_plane(plane, stride, x - 1, y);
    }
    *corner = i32::from(corner_sample);
    let mut missing = corner_sample == UNINIT_SAMPLE;

    if top_available {
        let start = (y - 1) as usize * stride + x as usize;
        let row = plane.get(start..).unwrap_or_default();
        let count = reach.min(frame_w.saturating_sub(x) as usize).min(row.len());
        missing |= count < reach;
        for (out, &raw) in top.iter_mut().zip(&row[..count]) {
            *out = i32::from(raw);
            missing |= raw == UNINIT_SAMPLE;
        }
    } else {
        missing = true;
    }

    if x > 0 {
        let start = y as usize * stride + (x - 1) as usize;
        let count = reach.min(frame_h.saturating_sub(y) as usize);
        let column = plane
            .get(start..)
            .unwrap_or_default()
            .iter()
            .step_by(stride.max(1))
            .take(count);
        missing |= column.len() < reach;
        for (out, &raw) in left.iter_mut().rev().zip(column) {
            *out = i32::from(raw);
            missing |= raw == UNINIT_SAMPLE;
        }
    } else {
        missing = true;
    }

    if missing {
        let default_val = 1i32 << (frame.bit_depth - 1);
        reference_sample_substitution(&mut border[center - reach..=center + reach], default_val);
    }
}

/// Propagate available reference samples from bottom-left to top-right
/// (H.265 8.4.4.2.2). Initial gaps take the first available value.
fn reference_sample_substitution(border: &mut [i32], default_val: i32) {
    let Some(first) = border
        .iter()
        .position(|&sample| sample != UNAVAILABLE_REFERENCE)
    else {
        border.fill(default_val);
        return;
    };
    let mut previous = border[first];
    let (prefix, rest) = border.split_at_mut(first);
    prefix.fill(previous);
    for sample in &mut rest[1..] {
        if *sample == UNAVAILABLE_REFERENCE {
            *sample = previous;
        } else {
            previous = *sample;
        }
    }
}

/// Planar prediction (mode 0) - H.265 8.4.4.2.4
#[allow(clippy::too_many_arguments)]
fn predict_planar(
    plane: &mut [u16],
    stride: usize,
    x: u32,
    y: u32,
    size: u32,
    log2_size: u8,
    max_val: i32,
    border: &[i32],
    center: usize,
) {
    let n = size as usize;
    let n_i = size as i32;
    let right = border[center + 1 + n]; // border[nT+1]
    let bottom = border[center - 1 - n]; // border[-1-nT]

    // Check if entire block fits in plane for unchecked inner loop
    let last_row_end = (y as usize + n - 1) * stride + x as usize + n;
    let block_fits = last_row_end <= plane.len();

    for py in 0..n {
        let py_i = py as i32;
        let left = border[center - 1 - py];
        let row_start = (y as usize + py) * stride + x as usize;

        if block_fits {
            // Per-row form: pred[px] = (row_base + (n-1-px)*left + (px+1)*right
            // + a*top[px]) >> shift. `tops` is a contiguous slice and the trip
            // count is fixed, so this auto-vectorizes (mul/shift/clamp/pack) on
            // AVX2 and NEON without a hand-written kernel.
            let row = &mut plane[row_start..row_start + n];
            let tops = &border[center + 1..center + 1 + n];
            let a = n_i - 1 - py_i;
            let row_base = (py_i + 1) * bottom + n_i;
            let shift = log2_size + 1;
            for (px, (out, &top)) in row.iter_mut().zip(tops).enumerate() {
                let px_i = px as i32;
                let pred =
                    (row_base + (n_i - 1 - px_i) * left + (px_i + 1) * right + a * top) >> shift;
                *out = pred.clamp(0, max_val) as u16;
            }
        } else {
            for px in 0..n {
                let idx = row_start + px;
                if idx < plane.len() {
                    let px_i = px as i32;
                    let top = border[center + 1 + px];
                    let pred = ((n_i - 1 - px_i) * left
                        + (px_i + 1) * right
                        + (n_i - 1 - py_i) * top
                        + (py_i + 1) * bottom
                        + n_i)
                        >> (log2_size + 1);
                    plane[idx] = pred.clamp(0, max_val) as u16;
                }
            }
        }
    }
}

/// DC prediction (mode 1) - H.265 8.4.4.2.5
#[allow(clippy::too_many_arguments)]
fn predict_dc(
    plane: &mut [u16],
    stride: usize,
    x: u32,
    y: u32,
    size: u32,
    log2_size: u8,
    c_idx: u8,
    max_val: i32,
    border: &[i32],
    center: usize,
) {
    let n = size as i32;

    // Calculate DC value as average of top and left samples
    let mut dc_val = 0i32;
    for i in 0..size {
        dc_val += border[center + 1 + i as usize]; // top
        dc_val += border[center - 1 - i as usize]; // left
    }
    dc_val = (dc_val + n) >> (log2_size + 1);

    // Apply DC filtering for luma and small blocks
    if c_idx == 0 && size < 32 {
        // Corner pixel: average of corner neighbors and 2*DC
        let corner = (border[center - 1] + 2 * dc_val + border[center + 1] + 2) >> 2;
        write_sample(plane, stride, x, y, corner.clamp(0, max_val) as u16);

        // Top edge: blend top border with DC
        let row_start = y as usize * stride + x as usize;
        let top_row = &mut plane[row_start + 1..row_start + size as usize];
        for px in 1..size as usize {
            let pred = (border[center + 1 + px] + 3 * dc_val + 2) >> 2;
            top_row[px - 1] = pred.clamp(0, max_val) as u16;
        }

        // Left edge: blend left border with DC
        for py in 1..size {
            let pred = (border[center - 1 - py as usize] + 3 * dc_val + 2) >> 2;
            write_sample(plane, stride, x, y + py, pred.clamp(0, max_val) as u16);
        }

        // Interior: pure DC — fill rows directly
        let dc_u16 = dc_val.clamp(0, max_val) as u16;
        for py in 1..size {
            let row_start = (y + py) as usize * stride + (x as usize + 1);
            let row_end = row_start + (size as usize - 1);
            if row_end <= plane.len() {
                plane[row_start..row_end].fill(dc_u16);
            }
        }
    } else {
        // No filtering: fill entire block with DC value using row fills
        let dc_u16 = dc_val.clamp(0, max_val) as u16;
        for py in 0..size {
            let row_start = (y + py) as usize * stride + x as usize;
            let row_end = row_start + size as usize;
            if row_end <= plane.len() {
                plane[row_start..row_end].fill(dc_u16);
            }
        }
    }
}

/// Angular prediction (modes 2-34) - H.265 8.4.4.2.6
#[allow(clippy::too_many_arguments)]
fn predict_angular(
    plane: &mut [u16],
    stride: usize,
    x: u32,
    y: u32,
    size: u32,
    c_idx: u8,
    mode: u8,
    max_val: i32,
    border: &[i32],
    center: usize,
) {
    let n = size as i32;
    let n_u = n as usize;
    let intra_pred_angle = INTRA_PRED_ANGLE[mode as usize] as i32;

    // Check if entire block fits in plane for unchecked inner loop
    let last_row_end = (y as usize + n_u - 1) * stride + x as usize + n_u;
    let block_fits = last_row_end <= plane.len();

    // Build reference array
    let mut ref_arr = [0i32; 4 * MAX_INTRA_PRED_BLOCK_SIZE + 1];
    let ref_center = ANGULAR_REF_CENTER;

    if mode >= 18 {
        // Horizontal-ish modes (18-34)
        // Reference is top samples

        // Copy top samples to ref[0..nT]
        ref_arr[ref_center..ref_center + n as usize + 1]
            .copy_from_slice(&border[center..center + n as usize + 1]);

        if intra_pred_angle < 0 {
            // Negative angle: need to extend reference to the left
            let inv_angle = get_inv_angle(mode);
            let ext = (n * intra_pred_angle) >> 5;

            if ext < -1 {
                for xx in ext..=-1 {
                    let idx = (xx * inv_angle + 128) >> 8;
                    if idx >= 0 && idx <= (2 * n) {
                        ref_arr[(ref_center as i32 + xx) as usize] =
                            border[(center as i32 - idx) as usize];
                    }
                }
            }
        } else {
            // Positive angle: extend reference to the right
            let src_start = center + n as usize + 1;
            let dst_start = ref_center + n as usize + 1;
            let count = n as usize;
            ref_arr[dst_start..dst_start + count]
                .copy_from_slice(&border[src_start..src_start + count]);
        }

        if block_fits && stride >= n_u {
            let start = y as usize * stride + x as usize;
            let block = &mut plane[start..last_row_end];
            if n_u >= 8 {
                incant!(
                    predict_angular_top(block, stride, n_u, intra_pred_angle, max_val, &ref_arr),
                    [v3, neon, scalar]
                );
            } else {
                predict_angular_top_scalar(
                    ScalarToken::summon().unwrap(),
                    block,
                    stride,
                    n_u,
                    intra_pred_angle,
                    max_val,
                    &ref_arr,
                );
            }
        } else {
            // Partial blocks use the same reference positions, clipped to storage.
            for py in 0..n {
                let (base, fraction) = angular_reference_position(py as usize, intra_pred_angle);
                let start = (y as i32 + py) as usize * stride + x as usize;
                let row = plane.get_mut(start..).unwrap_or_default();
                let count = n_u.min(row.len());
                interpolate_angular_top(&mut row[..count], &ref_arr[base..], fraction, max_val);
            }
        }

        // Boundary filter for mode 26 (vertical)
        if mode == 26 && c_idx == 0 && size < 32 {
            for py in 0..n {
                let pred =
                    border[center + 1] + ((border[center - 1 - py as usize] - border[center]) >> 1);
                write_sample(
                    plane,
                    stride,
                    x,
                    y + py as u32,
                    pred.clamp(0, max_val) as u16,
                );
            }
        }
    } else {
        // Vertical-ish modes (2-17)
        // Reference is left samples (mirrored)

        // Copy left samples (negated indices) to ref[0..nT]
        for i in 0..=n {
            ref_arr[ref_center + i as usize] = border[center - i as usize];
        }

        if intra_pred_angle < 0 {
            // Negative angle: extend reference
            let inv_angle = get_inv_angle(mode);
            let ext = (n * intra_pred_angle) >> 5;

            if ext < -1 {
                for xx in ext..=-1 {
                    let idx = (xx * inv_angle + 128) >> 8;
                    if idx >= 0 && idx <= (2 * n) {
                        ref_arr[(ref_center as i32 + xx) as usize] =
                            border[(center as i32 + idx) as usize];
                    }
                }
            }
        } else {
            // Positive angle: extend reference
            for xx in (n + 1)..=(2 * n) {
                ref_arr[ref_center + xx as usize] = border[center - xx as usize];
            }
        }

        #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
        let vectorized = if n_u >= 8
            && mode != 10
            && block_fits
            && stride >= n_u
            && let Some(token) = NeonToken::summon()
        {
            let start = y as usize * stride + x as usize;
            predict_angular_left_neon(
                token,
                &mut plane[start..last_row_end],
                stride,
                n_u,
                intra_pred_angle,
                max_val,
                &ref_arr,
            );
            true
        } else {
            false
        };
        #[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
        let vectorized = false;
        if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) && mode == 10 {
            for py in 0..n_u {
                let start = (y as usize + py) * stride + x as usize;
                let row = plane.get_mut(start..).unwrap_or_default();
                let count = n_u.min(row.len());
                let sample = border[center - 1 - py].clamp(0, max_val) as u16;
                row[..count].fill(sample);
            }
        } else if !vectorized {
            // For left references the projected offset and fraction are constant down each column.
            let mut projections = [(0usize, 0i32); MAX_INTRA_PRED_BLOCK_SIZE];
            for (x, (base, fraction)) in projections[..n_u].iter_mut().enumerate() {
                (*base, *fraction) = angular_reference_position(x, intra_pred_angle);
            }

            for py in 0..n_u {
                let start = (y as usize + py) * stride + x as usize;
                let row = plane.get_mut(start..).unwrap_or_default();
                let count = n_u.min(row.len());
                for (out, &(base, fraction)) in row[..count].iter_mut().zip(&projections[..n_u]) {
                    let idx = base + py;
                    let pred = if fraction == 0 {
                        ref_arr[idx]
                    } else {
                        interpolate_angular_sample(ref_arr[idx], ref_arr[idx + 1], fraction)
                    };
                    *out = pred.clamp(0, max_val) as u16;
                }
            }
        }

        // Boundary filter for mode 10 (horizontal)
        if mode == 10 && c_idx == 0 && size < 32 {
            for px in 0..n {
                let pred =
                    border[center - 1] + ((border[center + 1 + px as usize] - border[center]) >> 1);
                write_sample(
                    plane,
                    stride,
                    x + px as u32,
                    y,
                    pred.clamp(0, max_val) as u16,
                );
            }
        }
    }
}

const ANGULAR_REF_CENTER: usize = 2 * MAX_INTRA_PRED_BLOCK_SIZE;

#[inline]
fn angular_reference_position(row: usize, angle: i32) -> (usize, i32) {
    let displacement = (row as i32 + 1) * angle;
    let base = ANGULAR_REF_CENTER as i32 + (displacement >> 5) + 1;
    (base as usize, displacement & 31)
}

#[inline]
fn interpolate_angular_sample(a: i32, b: i32, fraction: i32) -> i32 {
    if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
        // Separate the integer base from the fractional contribution.
        a + ((fraction * (b - a) + 16) >> 5)
    } else {
        ((32 - fraction) * a + fraction * b + 16) >> 5
    }
}

#[inline]
fn interpolate_angular_top(row: &mut [u16], refs: &[i32], fraction: i32, max_val: i32) {
    if fraction == 0 {
        for (out, &a) in row.iter_mut().zip(refs) {
            *out = a.clamp(0, max_val) as u16;
        }
    } else {
        for ((out, &a), &b) in row.iter_mut().zip(refs).zip(&refs[1..]) {
            let pred = interpolate_angular_sample(a, b, fraction);
            *out = pred.clamp(0, max_val) as u16;
        }
    }
}

fn predict_angular_top_scalar(
    _token: ScalarToken,
    block: &mut [u16],
    stride: usize,
    size: usize,
    angle: i32,
    max_val: i32,
    refs: &[i32],
) {
    for (y, row) in block.chunks_mut(stride).take(size).enumerate() {
        let (base, fraction) = angular_reference_position(y, angle);
        interpolate_angular_top(&mut row[..size], &refs[base..], fraction, max_val);
    }
}

#[cfg(target_arch = "x86_64")]
#[arcane]
fn predict_angular_top_v3(
    _token: X64V3Token,
    block: &mut [u16],
    stride: usize,
    size: usize,
    angle: i32,
    max_val: i32,
    refs: &[i32],
) {
    use safe_unaligned_simd::x86_64::{_mm_storeu_si128, _mm256_loadu_si256};
    let max = _mm256_set1_epi32(max_val);
    let round = _mm256_set1_epi32(16);
    for (y, row) in block.chunks_mut(stride).take(size).enumerate() {
        let (base, fraction) = angular_reference_position(y, angle);
        let w0 = _mm256_set1_epi32(32 - fraction);
        let w1 = _mm256_set1_epi32(fraction);
        for (x, out) in row[..size].as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let idx = base + x * 8;
            let a = _mm256_loadu_si256::<[i32; 8]>(refs[idx..idx + 8].try_into().unwrap());
            let pred = if fraction != 0 {
                let b = _mm256_loadu_si256::<[i32; 8]>(refs[idx + 1..idx + 9].try_into().unwrap());
                _mm256_srai_epi32::<5>(_mm256_add_epi32(
                    _mm256_add_epi32(_mm256_mullo_epi32(w0, a), _mm256_mullo_epi32(w1, b)),
                    round,
                ))
            } else {
                a
            };
            let clamped = _mm256_min_epi32(pred, max);
            let packed = _mm_packus_epi32(
                _mm256_castsi256_si128(clamped),
                _mm256_extracti128_si256::<1>(clamped),
            );
            _mm_storeu_si128(out, packed);
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[arcane]
fn predict_angular_top_neon(
    _token: NeonToken,
    block: &mut [u16],
    stride: usize,
    size: usize,
    angle: i32,
    max_val: i32,
    refs: &[i32],
) {
    use safe_unaligned_simd::aarch64::{vld1q_s32, vst1_u16};
    let max = vdupq_n_s32(max_val);
    let round = vdupq_n_s32(16);
    for (y, row) in block.chunks_mut(stride).take(size).enumerate() {
        let (base, fraction) = angular_reference_position(y, angle);
        for (x, out) in row[..size].as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let idx = base + x * 4;
            let a = vld1q_s32(refs[idx..idx + 4].try_into().unwrap());
            let pred = if fraction != 0 {
                let b = vld1q_s32(refs[idx + 1..idx + 5].try_into().unwrap());
                if cfg!(target_vendor = "apple") {
                    vaddq_s32(
                        a,
                        vshrq_n_s32::<5>(vmlaq_n_s32(round, vsubq_s32(b, a), fraction)),
                    )
                } else {
                    let weighted = vmlaq_n_s32(round, a, 32 - fraction);
                    vshrq_n_s32::<5>(vmlaq_n_s32(weighted, b, fraction))
                }
            } else {
                a
            };
            vst1_u16(out, vqmovun_s32(vminq_s32(pred, max)));
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
#[arcane]
fn predict_angular_left_neon(
    token: NeonToken,
    block: &mut [u16],
    stride: usize,
    size: usize,
    angle: i32,
    max_val: i32,
    refs: &[i32],
) {
    use safe_unaligned_simd::aarch64::{vld1q_s32, vst1q_u16};
    let max = vdupq_n_s32(max_val);
    let round = vdupq_n_s32(16);
    // Vectorize along the columns, where the references are consecutive,
    // then transpose each block back to the destination's row order.
    for tile_x in (0..size).step_by(8) {
        let projections: [(usize, i32); 8] =
            core::array::from_fn(|x| angular_reference_position(tile_x + x, angle));
        for tile_y in (0..size).step_by(8) {
            let mut columns = [vdupq_n_s16(0); 8];
            for (column, (base, fraction)) in columns.iter_mut().zip(projections) {
                let start = base + tile_y;
                let a0 = vld1q_s32(refs[start..start + 4].try_into().unwrap());
                let a1 = vld1q_s32(refs[start + 4..start + 8].try_into().unwrap());
                let (p0, p1) = if fraction == 0 {
                    (a0, a1)
                } else {
                    let b0 = vld1q_s32(refs[start + 1..start + 5].try_into().unwrap());
                    let b1 = vld1q_s32(refs[start + 5..start + 9].try_into().unwrap());
                    (
                        vaddq_s32(
                            a0,
                            vshrq_n_s32::<5>(vmlaq_n_s32(round, vsubq_s32(b0, a0), fraction)),
                        ),
                        vaddq_s32(
                            a1,
                            vshrq_n_s32::<5>(vmlaq_n_s32(round, vsubq_s32(b1, a1), fraction)),
                        ),
                    )
                };
                *column = vreinterpretq_s16_u16(vcombine_u16(
                    vqmovun_s32(vminq_s32(p0, max)),
                    vqmovun_s32(vminq_s32(p1, max)),
                ));
            }
            let [c0, c1, c2, c3, c4, c5, c6, c7] = columns;
            let (r0, r1, r2, r3, r4, r5, r6, r7) = super::transform_simd_neon::transpose_8x8_neon(
                token, c0, c1, c2, c3, c4, c5, c6, c7,
            );
            for (y, row) in [r0, r1, r2, r3, r4, r5, r6, r7].into_iter().enumerate() {
                let offset = (tile_y + y) * stride + tile_x;
                vst1q_u16(
                    (&mut block[offset..offset + 8]).try_into().unwrap(),
                    vreinterpretq_u16_s16(row),
                );
            }
        }
    }
}

/// Fill MPM (Most Probable Mode) candidate list
pub fn fill_mpm_candidates(
    cand_a: IntraPredMode, // left neighbor mode
    cand_b: IntraPredMode, // above neighbor mode
) -> [IntraPredMode; 3] {
    if cand_a == cand_b {
        if cand_a.as_u8() < 2 {
            // DC or Planar
            [
                IntraPredMode::Planar,
                IntraPredMode::Dc,
                IntraPredMode::Angular26, // Vertical
            ]
        } else {
            // Angular mode
            let mode = cand_a.as_u8();
            let left = 2 + ((mode - 2).wrapping_sub(1) % 32);
            let right = 2 + ((mode - 2) + 1) % 32;
            [
                cand_a,
                IntraPredMode::from_u8(left).unwrap_or(IntraPredMode::Dc),
                IntraPredMode::from_u8(right).unwrap_or(IntraPredMode::Dc),
            ]
        }
    } else {
        // Different modes
        let third = if cand_a != IntraPredMode::Planar && cand_b != IntraPredMode::Planar {
            IntraPredMode::Planar
        } else if cand_a != IntraPredMode::Dc && cand_b != IntraPredMode::Dc {
            IntraPredMode::Dc
        } else {
            IntraPredMode::Angular26
        };
        [cand_a, cand_b, third]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_angular_simd_matches_scalar_at_all_supported_depths_and_angles() {
        let mut refs = [0i32; ANGULAR_REF_CENTER * 2 + 1];
        for (i, r) in refs.iter_mut().enumerate() {
            *r = ((i * 49157) & 0xffff) as i32;
        }

        for depth in [8, 10, 12, 16] {
            let max_val = (1i32 << depth) - 1;
            for size in [8, 16, 32] {
                let stride = size + 5;
                for &angle in &INTRA_PRED_ANGLE[18..] {
                    let angle = i32::from(angle);
                    let mut expected = [u16::MAX; 37 * 32];
                    let mut actual = expected;
                    predict_angular_top_scalar(
                        ScalarToken::summon().unwrap(),
                        &mut expected,
                        stride,
                        size,
                        angle,
                        max_val,
                        &refs,
                    );
                    incant!(
                        predict_angular_top(&mut actual, stride, size, angle, max_val, &refs),
                        [v3, neon, scalar]
                    );
                    assert_eq!(actual, expected, "depth={depth} size={size} angle={angle}");
                }
            }
        }
    }

    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    #[test]
    fn left_angular_neon_matches_scalar_with_padded_rows() {
        let token = NeonToken::summon().unwrap();
        let refs: [i32; ANGULAR_REF_CENTER * 2 + 1] =
            core::array::from_fn(|i| ((i * 49157) & 0xffff) as i32);

        for depth in [8, 10, 12, 16] {
            let max_val = (1i32 << depth) - 1;
            for size in [8, 16, 32] {
                let stride = size + 5;
                for &angle in &INTRA_PRED_ANGLE[2..18] {
                    let angle = i32::from(angle);
                    let mut expected = [u16::MAX; 37 * 32];
                    let mut actual = expected;
                    for y in 0..size {
                        for x in 0..size {
                            let (base, fraction) = angular_reference_position(x, angle);
                            let a = refs[base + y];
                            let predicted = if fraction == 0 {
                                a
                            } else {
                                let b = refs[base + y + 1];
                                ((32 - fraction) * a + fraction * b + 16) >> 5
                            };
                            expected[y * stride + x] = predicted.clamp(0, max_val) as u16;
                        }
                    }
                    predict_angular_left_neon(
                        token,
                        &mut actual,
                        stride,
                        size,
                        angle,
                        max_val,
                        &refs,
                    );
                    assert_eq!(actual, expected, "depth={depth} size={size} angle={angle}");
                }
            }
        }
    }

    #[test]
    fn border_substitution_propagates_from_the_bottom_left() {
        let missing = UNAVAILABLE_REFERENCE;
        let mut border = [missing, missing, 48, missing, 99, missing, missing, 100];
        reference_sample_substitution(&mut border, 128);
        assert_eq!(border, [48, 48, 48, 48, 99, 99, 99, 100]);

        let mut border = [missing; 9];
        reference_sample_substitution(&mut border, 512);
        assert_eq!(border, [512; 9]);
    }

    #[test]
    fn test_mpm_candidates_same_dc() {
        let mpm = fill_mpm_candidates(IntraPredMode::Dc, IntraPredMode::Dc);
        assert_eq!(mpm[0], IntraPredMode::Planar);
        assert_eq!(mpm[1], IntraPredMode::Dc);
        assert_eq!(mpm[2], IntraPredMode::Angular26);
    }

    #[test]
    fn test_mpm_candidates_different() {
        let mpm = fill_mpm_candidates(IntraPredMode::Dc, IntraPredMode::Planar);
        assert_eq!(mpm[0], IntraPredMode::Dc);
        assert_eq!(mpm[1], IntraPredMode::Planar);
        assert_eq!(mpm[2], IntraPredMode::Angular26);
    }

    #[test]
    fn test_intra_angles() {
        // Mode 10 should be horizontal (angle 0)
        assert_eq!(INTRA_PRED_ANGLE[10], 0);
        // Mode 26 should be vertical (angle 0)
        assert_eq!(INTRA_PRED_ANGLE[26], 0);
        // Mode 2 should have positive angle
        assert_eq!(INTRA_PRED_ANGLE[2], 32);
        // Mode 34 should have positive angle
        assert_eq!(INTRA_PRED_ANGLE[34], 32);
    }

    #[test]
    fn intra_smoothing_disabled_skips_reference_filter() {
        // Construct an 8x8 block at (8, 8) with a sharp step in top/left
        // reference samples; Planar mode (mode 0) filters reference samples on
        // 8x8 blocks when intra_smoothing_disabled == false and skips filtering
        // when intra_smoothing_disabled == true (H.265 8.4.4.2.3).
        let make_frame = || {
            let mut f = DecodedFrame::with_params(16, 16, 8, 3).unwrap();
            let stride = f.y_stride();
            for x in 0..16 {
                f.y_plane[7 * stride + x] = if x == 8 { 240 } else { 16 };
            }
            for y in 0..16 {
                f.y_plane[y * stride + 7] = if y == 8 { 240 } else { 16 };
            }
            f
        };

        let mut smoothed = make_frame();
        predict_intra(
            &mut smoothed,
            (8, 8),
            3,
            IntraPredMode::Planar,
            0,
            false,
            false,
            0,
        )
        .unwrap();

        let mut unsmoothed = make_frame();
        predict_intra(
            &mut unsmoothed,
            (8, 8),
            3,
            IntraPredMode::Planar,
            0,
            false,
            true,
            0,
        )
        .unwrap();

        let stride = smoothed.y_stride();
        // Top-left sample (8, 8) reflects the unfiltered sharp spike (240) when
        // smoothing is disabled, vs the [1,2,1]/4 smoothed value when enabled.
        assert!(
            unsmoothed.y_plane[8 * stride + 8] > smoothed.y_plane[8 * stride + 8],
            "intra_smoothing_disabled must skip [1,2,1]/4 reference filtering"
        );
    }
}
