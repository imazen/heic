//! Deblocking filter (H.265 Section 8.7.2)
//!
//! Applies strong/weak filtering at CU and TU boundaries to reduce blocking artifacts.
//! For I-slices, all boundaries have bS=2. For P/B slices, bS depends on
//! prediction mode, reference pictures, and motion vector differences.

use super::inter::PbMotion;
use super::picture::{
    DEBLOCK_FLAG_HORIZ, DEBLOCK_FLAG_VERT, DEBLOCK_PB_EDGE_HORIZ, DEBLOCK_PB_EDGE_VERT,
    DecodedFrame,
};
use super::slice::PredMode;
#[cfg(any(
    all(
        target_arch = "aarch64",
        any(target_vendor = "apple", target_os = "android")
    ),
    target_arch = "wasm32",
    all(target_arch = "x86_64", target_os = "android")
))]
use archmage::SimdToken;

#[cfg(feature = "std")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "std")]
static DEBLOCK_TRACE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable deblocking trace output (writes to /tmp/our_deblock_trace.txt)
#[cfg(feature = "std")]
pub fn enable_deblock_trace() {
    DEBLOCK_TRACE_ENABLED.store(true, Ordering::Relaxed);
}

#[cfg(feature = "std")]
fn deblock_trace_active() -> bool {
    DEBLOCK_TRACE_ENABLED.load(Ordering::Relaxed)
}

#[cfg(feature = "std")]
#[allow(clippy::too_many_arguments)]
fn trace_edge(
    vertical: bool,
    x: u32,
    y: u32,
    bs: i32,
    qp_p: i32,
    qp_q: i32,
    beta: i32,
    tc: i32,
    de: i32,
    dep: i32,
    deq: i32,
    d: i32,
    p0_0: i32,
    p1_0: i32,
    p2_0: i32,
    p3_0: i32,
    q0_0: i32,
    q1_0: i32,
    q2_0: i32,
    q3_0: i32,
    p0_3: i32,
    p1_3: i32,
    p2_3: i32,
    p3_3: i32,
    q0_3: i32,
    q1_3: i32,
    q2_3: i32,
    q3_3: i32,
) {
    use std::io::Write;
    use std::sync::LazyLock;
    use std::sync::Mutex;
    // Trace file is best-effort: if /tmp/ is read-only or full, the
    // LazyLock holds an `Option<File>` that's None — every write
    // silently no-ops instead of panicking. This keeps the trace
    // helper safe to call from production code with the trace
    // toggle accidentally left on (server boxes with restricted
    // tmpfs would otherwise crash on the first deblock edge).
    static TRACE_FILE: LazyLock<Mutex<Option<std::fs::File>>> = LazyLock::new(|| {
        Mutex::new(
            std::fs::File::create(
                std::env::var_os("HEIC_DEBLOCK_TRACE_PATH")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| std::env::temp_dir().join("our_deblock_trace.txt")),
            )
            .ok(),
        )
    });
    let mut guard = match TRACE_FILE.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Some(f) = guard.as_mut() else { return };
    let _ = writeln!(
        f,
        "EDGE {} x={} y={} bS={} QP_P={} QP_Q={} qP_L={} beta={} tc={} dE={} dEp={} dEq={} d={} \
        p[0]={{{},{},{},{}}} q[0]={{{},{},{},{}}} p[3]={{{},{},{},{}}} q[3]={{{},{},{},{}}}",
        if vertical { 'V' } else { 'H' },
        x,
        y,
        bs,
        qp_p,
        qp_q,
        (qp_q + qp_p + 1) >> 1,
        beta,
        tc,
        de,
        dep,
        deq,
        d,
        p0_0,
        p1_0,
        p2_0,
        p3_0,
        q0_0,
        q1_0,
        q2_0,
        q3_0,
        p0_3,
        p1_3,
        p2_3,
        p3_3,
        q0_3,
        q1_3,
        q2_3,
        q3_3
    );
}

/// Beta prime values for deblocking filter (Table 8-12)
/// Index 0-51 maps QP to beta prime threshold
#[rustfmt::skip]
static BETA_PRIME: [u16; 52] = [
     0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
     6,  7,  8,  9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24,
    26, 28, 30, 32, 34, 36, 38, 40, 42, 44, 46, 48, 50, 52, 54, 56,
    58, 60, 62, 64,
];

/// tC prime values for deblocking filter (Table 8-23)
/// Index 0-53 maps to tC prime threshold
#[rustfmt::skip]
static TC_PRIME: [u16; 54] = [
     0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
     0,  0,  1,  1,  1,  1,  1,  1,  1,  1,  1,  2,  2,  2,  2,  3,
     3,  3,  3,  4,  4,  4,  5,  5,  6,  6,  7,  8,  9, 10, 11, 13,
    14, 16, 18, 20, 22, 24,
];

/// Compute boundary strength for an edge (H.265 8.7.2.4)
///
/// For I-slices (inter_ctx is None), bS=2 always.
/// For P/B slices, bS depends on prediction mode, ref pics, and MVs.
///
/// `is_transform_edge`: true if this edge is a transform block boundary (not just PB).
/// The CBF check (bS=1 for non-zero coefficients) only applies at transform block edges.
fn compute_bs(
    x: u32,
    y: u32,
    vertical: bool,
    is_transform_edge: bool,
    inter_ctx: &Option<&InterDeblockCtx<'_>>,
) -> i32 {
    let ctx = match inter_ctx {
        Some(c) => c,
        None => return 2, // I-slice: always bS=2
    };

    // Get positions on P side (before boundary) and Q side (at boundary)
    let (px, py, qx, qy) = if vertical {
        (x.wrapping_sub(1), y, x, y)
    } else {
        (x, y.wrapping_sub(1), x, y)
    };

    // Get prediction modes
    let get_pred = |sx: u32, sy: u32| -> PredMode {
        let idx = (sy / ctx.min_pu_size * ctx.pu_stride + sx / ctx.min_pu_size) as usize;
        if idx < ctx.pred_mode.len() {
            ctx.pred_mode[idx]
        } else {
            PredMode::Intra
        }
    };

    let pred_p = get_pred(px, py);
    let pred_q = get_pred(qx, qy);

    // bS=2: either side is intra
    if pred_p == PredMode::Intra || pred_q == PredMode::Intra {
        return 2;
    }

    // bS=1: CBF check — only at transform block edges (H.265 8.7.2.4)
    // "if the block edge is also a transform block edge and the sample p0 or q0
    //  is in a luma transform block which contains one or more non-zero transform
    //  coefficient levels, bS is set equal to 1"
    if is_transform_edge {
        let get_cbf = |sx: u32, sy: u32| -> bool {
            let idx = (sy / 4 * ctx.cbf_map_stride + sx / 4) as usize;
            if idx < ctx.cbf_map.len() {
                ctx.cbf_map[idx]
            } else {
                false
            }
        };

        if get_cbf(px, py) || get_cbf(qx, qy) {
            return 1;
        }
    }

    // bS=1: different reference pictures or MV difference >= 1 integer pel (4 quarter-pel)
    let get_mv = |sx: u32, sy: u32| -> PbMotion {
        let idx = (sy / ctx.min_pu_size * ctx.pu_stride + sx / ctx.min_pu_size) as usize;
        if idx < ctx.mv_info.len() {
            ctx.mv_info[idx]
        } else {
            PbMotion::UNAVAILABLE
        }
    };

    let mv_p = get_mv(px, py);
    let mv_q = get_mv(qx, qy);

    // H.265 8.7.2.4.5: resolve ref_idx to reference picture (POC)
    // The spec compares actual reference pictures, not raw indices.
    // Two blocks may have different ref_idx values that refer to the same picture.
    let ref_poc = &ctx.ref_poc;
    let resolve_ref = |pred_flag: bool, list: usize, ref_idx: i8| -> Option<i32> {
        if !pred_flag || ref_idx < 0 {
            return None; // No reference in this list
        }
        let idx = ref_idx as usize;
        if idx < super::inter::MAX_NUM_REF_PICS {
            Some(ref_poc[list][idx])
        } else {
            None
        }
    };

    let ref_pic_p0 = resolve_ref(mv_p.pred_flag[0], 0, mv_p.ref_idx[0]);
    let ref_pic_p1 = resolve_ref(mv_p.pred_flag[1], 1, mv_p.ref_idx[1]);
    let ref_pic_q0 = resolve_ref(mv_q.pred_flag[0], 0, mv_q.ref_idx[0]);
    let ref_pic_q1 = resolve_ref(mv_q.pred_flag[1], 1, mv_q.ref_idx[1]);

    let count_p = mv_p.pred_flag[0] as u8 + mv_p.pred_flag[1] as u8;
    let count_q = mv_q.pred_flag[0] as u8 + mv_q.pred_flag[1] as u8;

    // Different number of motion vectors
    if count_p != count_q {
        return 1;
    }

    // Check if both blocks reference the same set of pictures
    let same_pics = (ref_pic_p0 == ref_pic_q0 && ref_pic_p1 == ref_pic_q1)
        || (ref_pic_p0 == ref_pic_q1 && ref_pic_p1 == ref_pic_q0);

    if !same_pics {
        return 1;
    }

    // Same reference pictures — now check MV differences
    // Get MVs (zero if pred_flag is false, matching libde265 behavior)
    let mv_p0 = if mv_p.pred_flag[0] {
        mv_p.mv[0]
    } else {
        super::inter::MotionVector::ZERO
    };
    let mv_p1 = if mv_p.pred_flag[1] {
        mv_p.mv[1]
    } else {
        super::inter::MotionVector::ZERO
    };
    let mv_q0 = if mv_q.pred_flag[0] {
        mv_q.mv[0]
    } else {
        super::inter::MotionVector::ZERO
    };
    let mv_q1 = if mv_q.pred_flag[1] {
        mv_q.mv[1]
    } else {
        super::inter::MotionVector::ZERO
    };

    // Helper: check if MV difference >= 4 quarter-pel (1 integer sample)
    let mv_diff_ge4 = |a: super::inter::MotionVector, b: super::inter::MotionVector| -> bool {
        let dx = (a.x as i32 - b.x as i32).abs();
        let dy = (a.y as i32 - b.y as i32).abs();
        dx >= 4 || dy >= 4
    };

    if ref_pic_p0 != ref_pic_p1 {
        // Two different reference pictures
        if ref_pic_p0 == ref_pic_q0 {
            // Same order: P0↔Q0, P1↔Q1
            if mv_diff_ge4(mv_p0, mv_q0) || mv_diff_ge4(mv_p1, mv_q1) {
                return 1;
            }
        } else {
            // Cross order: P0↔Q1, P1↔Q0
            if mv_diff_ge4(mv_p0, mv_q1) || mv_diff_ge4(mv_p1, mv_q0) {
                return 1;
            }
        }
    } else {
        // Same reference picture for both lists (refPicP0 == refPicP1)
        // Must check BOTH orderings — bS=1 only if BOTH give MV difference
        let same_order_diff = mv_diff_ge4(mv_p0, mv_q0) || mv_diff_ge4(mv_p1, mv_q1);
        let cross_order_diff = mv_diff_ge4(mv_p0, mv_q1) || mv_diff_ge4(mv_p1, mv_q0);
        if same_order_diff && cross_order_diff {
            return 1;
        }
    }

    0 // bS=0: no filtering needed
}

/// Chroma QP mapping table (Table 8-10) for indices 30-42
#[rustfmt::skip]
static CHROMA_QP_TABLE: [i32; 13] = [
    29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37,
];

/// Map intermediate chroma QP to actual chroma QP (4:2:0)
fn chroma_qp_mapping(qp_i: i32) -> i32 {
    if qp_i < 30 {
        qp_i
    } else if qp_i >= 43 {
        qp_i - 6
    } else {
        CHROMA_QP_TABLE[(qp_i - 30) as usize]
    }
}

/// Optional inter prediction context for boundary strength derivation
pub struct InterDeblockCtx<'a> {
    /// Prediction mode map (min_pu granularity)
    pub pred_mode: &'a [PredMode],
    /// Motion vector info (min_pu granularity)
    pub mv_info: &'a [PbMotion],
    /// PU map stride
    pub pu_stride: u32,
    /// Minimum PU size in luma samples
    pub min_pu_size: u32,
    /// CBF map at 4x4 granularity (true = has non-zero coefficients)
    pub cbf_map: &'a [bool],
    /// CBF map stride (width / 4)
    pub cbf_map_stride: u32,
    /// Reference picture POCs per list [L0/L1][ref_idx] — needed to resolve
    /// ref_idx to actual reference picture for bS derivation (H.265 8.7.2.4.5)
    pub ref_poc: [[i32; super::inter::MAX_NUM_REF_PICS]; 2],
}

/// Apply the deblocking filter to a decoded frame.
///
/// `beta_offset` and `tc_offset` come from slice header (slice_beta_offset_div2 * 2
/// and slice_tc_offset_div2 * 2).
/// `cb_qp_offset` and `cr_qp_offset` come from PPS (pps_cb_qp_offset / pps_cr_qp_offset).
/// `inter_ctx` is None for I-slices (all bS=2) and Some for P/B slices.
pub fn apply_deblocking_filter(
    frame: &mut DecodedFrame,
    beta_offset: i32,
    tc_offset: i32,
    cb_qp_offset: i32,
    cr_qp_offset: i32,
    inter_ctx: Option<&InterDeblockCtx<'_>>,
    _workers: usize,
) {
    #[cfg(all(
        feature = "parallel",
        any(not(target_family = "wasm"), heic_wasi_threads)
    ))]
    let luma_done = inter_ctx.is_none()
        && _workers >= 2
        && !deblock_trace_active()
        && apply_parallel_luma(frame, beta_offset, tc_offset, _workers);
    #[cfg(not(all(
        feature = "parallel",
        any(not(target_family = "wasm"), heic_wasi_threads)
    )))]
    let luma_done = false;
    if !luma_done {
        apply_luma_deblocking(frame, beta_offset, tc_offset, inter_ctx);
    }
    if frame.chroma_format > 0 {
        apply_chroma_deblocking(frame, tc_offset, cb_qp_offset, cr_qp_offset, &inter_ctx);
    }
}

fn apply_luma_deblocking(
    frame: &mut DecodedFrame,
    beta_offset: i32,
    tc_offset: i32,
    inter_ctx: Option<&InterDeblockCtx<'_>>,
) {
    let width = frame.width;
    let height = frame.height;

    // Edge masks: check both transform block edges and prediction block edges
    let vert_edge_mask = DEBLOCK_FLAG_VERT | DEBLOCK_PB_EDGE_VERT;
    let horiz_edge_mask = DEBLOCK_FLAG_HORIZ | DEBLOCK_PB_EDGE_HORIZ;

    // Pass 1: Vertical edges
    // Process at 8-sample intervals in x, 4-sample intervals in y
    let mut x = 8u32;
    while x < width {
        let mut y = 0u32;
        while y < height {
            let bx = x / 4;
            let by = y / 4;
            let idx = (by * frame.deblock_stride + bx) as usize;
            if idx < frame.deblock_flags.len() {
                let flags = frame.deblock_flags[idx];
                if (flags & vert_edge_mask) != 0 {
                    // Is this a transform block edge? (affects CBF check in bS derivation)
                    let is_tb_edge = (flags & DEBLOCK_FLAG_VERT) != 0;

                    // Get QP on both sides
                    let qp_q = frame.qp_map[idx] as i32;
                    let qp_p = if bx > 0 {
                        frame.qp_map[(by * frame.deblock_stride + bx - 1) as usize] as i32
                    } else {
                        qp_q
                    };

                    let bs = compute_bs(x, y, true, is_tb_edge, &inter_ctx);
                    if bs > 0 {
                        filter_edge_luma::<true>(
                            frame,
                            x,
                            y,
                            true,
                            qp_p,
                            qp_q,
                            beta_offset,
                            tc_offset,
                            bs,
                        );
                    }
                }
            }
            y += 4;
        }
        x += 8;
    }

    // Pass 2: Horizontal edges
    // Process at 4-sample intervals in x, 8-sample intervals in y
    let mut y = 8u32;
    while y < height {
        let mut x = 0u32;
        while x < width {
            let bx = x / 4;
            let by = y / 4;
            let idx = (by * frame.deblock_stride + bx) as usize;
            if idx < frame.deblock_flags.len() {
                let flags = frame.deblock_flags[idx];
                if (flags & horiz_edge_mask) != 0 {
                    let is_tb_edge = (flags & DEBLOCK_FLAG_HORIZ) != 0;

                    let qp_q = frame.qp_map[idx] as i32;
                    let qp_p = if by > 0 {
                        frame.qp_map[((by - 1) * frame.deblock_stride + bx) as usize] as i32
                    } else {
                        qp_q
                    };

                    let bs = compute_bs(x, y, false, is_tb_edge, &inter_ctx);
                    if bs > 0 {
                        filter_edge_luma::<true>(
                            frame,
                            x,
                            y,
                            false,
                            qp_p,
                            qp_q,
                            beta_offset,
                            tc_offset,
                            bs,
                        );
                    }
                }
            }
            x += 4;
        }
        y += 8;
    }
}

#[cfg(all(
    feature = "parallel",
    any(not(target_family = "wasm"), heic_wasi_threads)
))]
fn apply_parallel_luma(
    frame: &mut DecodedFrame,
    beta_offset: i32,
    tc_offset: i32,
    workers: usize,
) -> bool {
    use rayon::prelude::*;

    let width = frame.width as usize;
    let height = frame.height as usize;
    let stride = frame.deblock_stride as usize;
    let Some(area) = width.checked_mul(height) else {
        return false;
    };
    let Some(map_len) = stride.checked_mul(height / 4) else {
        return false;
    };
    let band_rows = height.div_ceil(workers).next_multiple_of(8).max(32);
    if area < 512 * 1024
        || band_rows >= height
        || !width.is_multiple_of(8)
        || !height.is_multiple_of(8)
        || stride < width / 4
        || frame.y_plane.len() != area
        || frame.deblock_flags.len() < map_len
        || frame.qp_map.len() < map_len
    {
        return false;
    }

    let flags = &frame.deblock_flags;
    let qp = &frame.qp_map;
    let depth = frame.bit_depth;
    let band_samples = band_rows * width;
    // Each luma edge reads four samples on either side. Edges in a pass
    // are eight samples apart, so their footprints can be updated in parallel.
    let apply_band = |(i, plane): (usize, &mut [u16]), vertical: bool| {
        // The horizontal filter reaches four rows on each side of an edge.
        // Starting those bands at row 4 keeps each footprint in one band.
        let origin = i * band_rows + if vertical { 0 } else { 4 };
        let mask = if vertical {
            DEBLOCK_FLAG_VERT | DEBLOCK_PB_EDGE_VERT
        } else {
            DEBLOCK_FLAG_HORIZ | DEBLOCK_PB_EDGE_HORIZ
        };
        let (first_y, step_y, first_x, step_x, p_offset) = if vertical {
            (origin, 4, 8, 8, 1)
        } else {
            (origin + 4, 8, 0, 4, stride)
        };
        for y in (first_y..(origin + band_rows).min(height)).step_by(step_y) {
            let row = y / 4 * stride;
            for x in (first_x..width).step_by(step_x) {
                let index = row + x / 4;
                if flags[index] & mask != 0 {
                    filter_luma_samples::<true>(
                        plane,
                        width,
                        depth,
                        origin as u32,
                        x as u32,
                        y as u32,
                        vertical,
                        i32::from(qp[index - p_offset]),
                        i32::from(qp[index]),
                        beta_offset,
                        tc_offset,
                        2,
                    );
                }
            }
        }
    };
    frame
        .y_plane
        .par_chunks_mut(band_samples)
        .enumerate()
        .for_each(|band| apply_band(band, true));
    frame.y_plane[4 * width..]
        .par_chunks_mut(band_samples)
        .enumerate()
        .for_each(|band| apply_band(band, false));
    true
}

/// Filter a single luma edge (4 samples along the edge)
///
/// For vertical edges: x is the boundary position, filtering samples at x-1..x-4 and x..x+3
/// For horizontal edges: y is the boundary position, filtering samples at y-1..y-4 and y..y+3
///
/// Uses direct plane access with stride-based indexing to avoid per-sample bounds checks.
#[allow(clippy::too_many_arguments)]
fn filter_edge_luma<const SIMD: bool>(
    frame: &mut DecodedFrame,
    x: u32,
    y: u32,
    vertical: bool,
    qp_p: i32,
    qp_q: i32,
    beta_offset: i32,
    tc_offset: i32,
    bs: i32,
) {
    let width = frame.y_stride();
    filter_luma_samples::<SIMD>(
        &mut frame.y_plane,
        width,
        frame.bit_depth,
        0,
        x,
        y,
        vertical,
        qp_p,
        qp_q,
        beta_offset,
        tc_offset,
        bs,
    );
}

#[allow(clippy::too_many_arguments)]
fn filter_luma_samples<const SIMD: bool>(
    plane: &mut [u16],
    stride: usize,
    bit_depth: u8,
    origin_y: u32,
    x: u32,
    y: u32,
    vertical: bool,
    qp_p: i32,
    qp_q: i32,
    beta_offset: i32,
    tc_offset: i32,
    bs: i32,
) {
    let bit_depth = i32::from(bit_depth);
    let max_val = (1i32 << bit_depth) - 1;

    // Compute thresholds
    let qp_l = (qp_q + qp_p + 1) >> 1;
    let q_beta = (qp_l + beta_offset).clamp(0, 51);
    let beta = (BETA_PRIME[q_beta as usize] as i32) << (bit_depth - 8);
    let q_tc = (qp_l + 2 * (bs - 1) + tc_offset).clamp(0, 53);
    let tc = (TC_PRIME[q_tc as usize] as i32) << (bit_depth - 8);

    if tc == 0 {
        return;
    }

    let local_y = (y - origin_y) as usize;

    // Compute stride-based addressing:
    // - step_along: stride between adjacent samples along the edge (k direction)
    // - step_across: stride between adjacent samples perpendicular to edge (p/q direction)
    // - base_q: offset of q[0][0] in plane
    let (step_along, step_across, base_q) = if vertical {
        // Vertical edge: k steps in y (stride), p/q steps in x (1)
        (stride, 1usize, local_y * stride + x as usize)
    } else {
        // Horizontal edge: k steps in x (1), p/q steps in y (stride)
        (1usize, stride, local_y * stride + x as usize)
    };
    // base_p = one step before the boundary on the p side
    let base_p = base_q - step_across;

    // Bounds check: ensure all 4 samples on both sides are in-bounds
    // q side extends 3 steps across from base_q, plus 3 steps along
    // p side extends 3 steps across back from base_p (= base_q - step_across)
    if base_p < 3 * step_across {
        return;
    }
    let last_q = base_q + 3 * step_along + 3 * step_across;
    if last_q >= plane.len() {
        return;
    }

    #[cfg(all(
        target_arch = "aarch64",
        any(target_vendor = "apple", target_os = "android")
    ))]
    if SIMD
        && bit_depth <= 10
        && {
            #[cfg(feature = "std")]
            {
                !deblock_trace_active()
            }
            #[cfg(not(feature = "std"))]
            {
                true
            }
        }
        && let Some(token) = archmage::NeonToken::summon()
        && super::deblock_neon::filter_luma_neon(
            token,
            plane,
            base_q - 4 * step_across,
            stride,
            vertical,
            beta as i16,
            tc as i16,
            max_val as i16,
        )
    {
        return;
    }

    #[cfg(all(target_arch = "x86_64", target_os = "android"))]
    if SIMD
        && bit_depth <= 10
        && {
            #[cfg(feature = "std")]
            {
                !deblock_trace_active()
            }
            #[cfg(not(feature = "std"))]
            {
                true
            }
        }
        && let Some(token) = archmage::X64V2Token::summon()
        && super::deblock_x86::filter_luma(
            token,
            plane,
            base_q - 4 * step_across,
            stride,
            vertical,
            beta as i16,
            tc as i16,
            max_val as i16,
        )
    {
        return;
    }

    #[cfg(target_arch = "wasm32")]
    if SIMD
        && bit_depth <= 10
        && x as usize + 4 <= stride
        && {
            #[cfg(feature = "std")]
            {
                !deblock_trace_active()
            }
            #[cfg(not(feature = "std"))]
            {
                true
            }
        }
        && let Some(token) = archmage::Wasm128Token::summon()
        && super::deblock_wasm::filter_luma(
            token,
            plane,
            base_q - 4 * step_across,
            stride,
            vertical,
            beta as i16,
            tc as i16,
            max_val as i16,
        )
    {
        return;
    }

    // Read samples for edge decision at k=0 and k=3
    let k3 = 3 * step_along;
    let p0_0 = plane[base_p] as i32;
    let p1_0 = plane[base_p - step_across] as i32;
    let p2_0 = plane[base_p - 2 * step_across] as i32;
    let p3_0 = plane[base_p - 3 * step_across] as i32;
    let q0_0 = plane[base_q] as i32;
    let q1_0 = plane[base_q + step_across] as i32;
    let q2_0 = plane[base_q + 2 * step_across] as i32;
    let q3_0 = plane[base_q + 3 * step_across] as i32;

    let p0_3 = plane[base_p + k3] as i32;
    let p1_3 = plane[base_p + k3 - step_across] as i32;
    let p2_3 = plane[base_p + k3 - 2 * step_across] as i32;
    let p3_3 = plane[base_p + k3 - 3 * step_across] as i32;
    let q0_3 = plane[base_q + k3] as i32;
    let q1_3 = plane[base_q + k3 + step_across] as i32;
    let q2_3 = plane[base_q + k3 + 2 * step_across] as i32;
    let q3_3 = plane[base_q + k3 + 3 * step_across] as i32;

    // Edge decision (H.265 8.7.2.5.3)
    let dp0 = (p2_0 - 2 * p1_0 + p0_0).abs();
    let dp3 = (p2_3 - 2 * p1_3 + p0_3).abs();
    let dq0 = (q2_0 - 2 * q1_0 + q0_0).abs();
    let dq3 = (q2_3 - 2 * q1_3 + q0_3).abs();

    let dpq0 = dp0 + dq0;
    let dpq3 = dp3 + dq3;
    let dp = dp0 + dp3;
    let dq = dq0 + dq3;
    let d = dpq0 + dpq3;

    if d >= beta {
        #[cfg(feature = "std")]
        if deblock_trace_active() {
            trace_edge(
                vertical, x, y, bs, qp_p, qp_q, beta, tc, 0, 0, 0, d, p0_0, p1_0, p2_0, p3_0, q0_0,
                q1_0, q2_0, q3_0, p0_3, p1_3, p2_3, p3_3, q0_3, q1_3, q2_3, q3_3,
            );
        }
        return;
    }

    // Determine filter strength
    let d_sam0 = 2 * dpq0 < (beta >> 2)
        && (p3_0 - p0_0).abs() + (q0_0 - q3_0).abs() < (beta >> 3)
        && (p0_0 - q0_0).abs() < ((5 * tc + 1) >> 1);

    let d_sam3 = 2 * dpq3 < (beta >> 2)
        && (p3_3 - p0_3).abs() + (q0_3 - q3_3).abs() < (beta >> 3)
        && (p0_3 - q0_3).abs() < ((5 * tc + 1) >> 1);

    let strong = d_sam0 && d_sam3;
    let d_ep = dp < ((beta + (beta >> 1)) >> 3);
    let d_eq = dq < ((beta + (beta >> 1)) >> 3);

    #[allow(unused_variables)]
    let de = if strong { 2 } else { 1 };

    #[cfg(feature = "std")]
    if deblock_trace_active() {
        trace_edge(
            vertical,
            x,
            y,
            bs,
            qp_p,
            qp_q,
            beta,
            tc,
            de,
            d_ep as i32,
            d_eq as i32,
            d,
            p0_0,
            p1_0,
            p2_0,
            p3_0,
            q0_0,
            q1_0,
            q2_0,
            q3_0,
            p0_3,
            p1_3,
            p2_3,
            p3_3,
            q0_3,
            q1_3,
            q2_3,
            q3_3,
        );
    }

    // Apply filter for all 4 samples along the edge
    for k in 0..4usize {
        let k_off = k * step_along;

        // Read p[0..3] and q[0..3] for this sample
        let p0 = plane[base_p + k_off] as i32;
        let p1 = plane[base_p + k_off - step_across] as i32;
        let p2 = plane[base_p + k_off - 2 * step_across] as i32;
        let q0 = plane[base_q + k_off] as i32;
        let q1 = plane[base_q + k_off + step_across] as i32;
        let q2 = plane[base_q + k_off + 2 * step_across] as i32;

        if strong {
            let p3 = plane[base_p + k_off - 3 * step_across] as i32;
            let q3 = plane[base_q + k_off + 3 * step_across] as i32;
            let tc2 = 2 * tc;

            // Strong filter (H.265 8.7.2.5.7)
            let p0_f = ((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3)
                .clamp(p0 - tc2, p0 + tc2)
                .clamp(0, max_val);
            let p1_f = ((p2 + p1 + p0 + q0 + 2) >> 2)
                .clamp(p1 - tc2, p1 + tc2)
                .clamp(0, max_val);
            let p2_f = ((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3)
                .clamp(p2 - tc2, p2 + tc2)
                .clamp(0, max_val);
            let q0_f = ((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3)
                .clamp(q0 - tc2, q0 + tc2)
                .clamp(0, max_val);
            let q1_f = ((p0 + q0 + q1 + q2 + 2) >> 2)
                .clamp(q1 - tc2, q1 + tc2)
                .clamp(0, max_val);
            let q2_f = ((p0 + q0 + q1 + 3 * q2 + 2 * q3 + 4) >> 3)
                .clamp(q2 - tc2, q2 + tc2)
                .clamp(0, max_val);

            plane[base_p + k_off] = p0_f as u16;
            plane[base_p + k_off - step_across] = p1_f as u16;
            plane[base_p + k_off - 2 * step_across] = p2_f as u16;
            plane[base_q + k_off] = q0_f as u16;
            plane[base_q + k_off + step_across] = q1_f as u16;
            plane[base_q + k_off + 2 * step_across] = q2_f as u16;
        } else {
            // Weak filter
            let delta = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;

            if delta.abs() < 10 * tc {
                let delta = delta.clamp(-tc, tc);

                plane[base_p + k_off] = (p0 + delta).clamp(0, max_val) as u16;
                plane[base_q + k_off] = (q0 - delta).clamp(0, max_val) as u16;

                if d_ep {
                    let delta_p =
                        ((((p2 + p0 + 1) >> 1) - p1 + delta) >> 1).clamp(-(tc >> 1), tc >> 1);
                    plane[base_p + k_off - step_across] = (p1 + delta_p).clamp(0, max_val) as u16;
                }
                if d_eq {
                    let delta_q =
                        ((((q2 + q0 + 1) >> 1) - q1 - delta) >> 1).clamp(-(tc >> 1), tc >> 1);
                    plane[base_q + k_off + step_across] = (q1 + delta_q).clamp(0, max_val) as u16;
                }
            }
        }
    }
}

/// Apply chroma deblocking filter
///
/// For I-slices, all edges have bS=2, so chroma deblocking applies everywhere.
/// Chroma deblocking only modifies p0 and q0 (one sample on each side).
fn apply_chroma_deblocking(
    frame: &mut DecodedFrame,
    tc_offset: i32,
    cb_qp_offset: i32,
    cr_qp_offset: i32,
    inter_ctx: &Option<&InterDeblockCtx<'_>>,
) {
    let width = frame.width;
    let height = frame.height;
    let bit_depth_c = frame.bit_depth as i32; // Same as luma for typical HEIC
    let max_val = (1i32 << bit_depth_c) - 1;

    // Chroma subsampling factors
    let (sub_x, sub_y) = match frame.chroma_format {
        1 => (2u32, 2u32),
        2 => (2, 1),
        3 => (1, 1),
        _ => return,
    };

    let c_stride = frame.c_stride();
    let c_height = height / sub_y;
    let c_width = width / sub_x;

    // For 4:2:0: chroma edges are at 8-chroma-pixel intervals (16 luma pixels).
    // Per H.265 8.7.2, chroma deblocking requires both sides to have width/height >= 8
    // in chroma samples. The edge processing unit is 4 chroma samples along the edge.
    //
    // Matching libde265: xIncr = 2*SubWidthC (in 4-luma-pixel deblock grid units),
    // yIncr = SubHeightC for vertical, yIncr = 2*SubHeightC for horizontal.
    let x_step_vert = 8 * sub_x; // luma x step for vertical edges (16 for 4:2:0)
    let y_step_vert = 4 * sub_y; // luma y step for vertical edges (8 for 4:2:0)
    let x_step_horiz = 4 * sub_x; // luma x step for horizontal edges (8 for 4:2:0)
    let y_step_horiz = 8 * sub_y; // luma y step for horizontal edges (16 for 4:2:0)

    let vert_edge_mask = DEBLOCK_FLAG_VERT | DEBLOCK_PB_EDGE_VERT;
    let horiz_edge_mask = DEBLOCK_FLAG_HORIZ | DEBLOCK_PB_EDGE_HORIZ;

    // Pass 1: Vertical edges
    let mut x = x_step_vert;
    while x < width {
        let mut y = 0u32;
        while y < height {
            let bx = x / 4;
            let by = y / 4;
            let idx = (by * frame.deblock_stride + bx) as usize;
            if idx < frame.deblock_flags.len() && (frame.deblock_flags[idx] & vert_edge_mask) != 0 {
                let is_tb_edge = (frame.deblock_flags[idx] & DEBLOCK_FLAG_VERT) != 0;
                // Chroma only filters at bS=2
                let bs = compute_bs(x, y, true, is_tb_edge, inter_ctx);
                if bs < 2 {
                    y += y_step_vert;
                    continue;
                }

                let qp_q = frame.qp_map[idx] as i32;
                let qp_p = if bx > 0 {
                    frame.qp_map[(by * frame.deblock_stride + bx - 1) as usize] as i32
                } else {
                    qp_q
                };

                let cx = x / sub_x;
                let cy = y / sub_y;

                for c_idx in 0..2 {
                    let qp_offset = if c_idx == 0 {
                        cb_qp_offset
                    } else {
                        cr_qp_offset
                    };
                    let qp_i = ((qp_q + qp_p + 1) >> 1) + qp_offset;
                    // H.265 8.7.2.5.5: Table 8-10 only for ChromaArrayType == 1;
                    // 4:2:2 / 4:4:4 use QpC = Min(qPi, 51).
                    let qp_c = if frame.chroma_format == 1 {
                        chroma_qp_mapping(qp_i)
                    } else {
                        qp_i.min(51)
                    };
                    let q_tc = (qp_c + 2 + tc_offset).clamp(0, 53);
                    let tc = (TC_PRIME[q_tc as usize] as i32) << (bit_depth_c - 8);

                    if tc == 0 {
                        continue;
                    }

                    let plane = if c_idx == 0 {
                        &mut frame.cb_plane
                    } else {
                        &mut frame.cr_plane
                    };

                    // Process 4 chroma samples along the edge
                    let num_samples = 4u32.min(c_height.saturating_sub(cy));
                    for k in 0..num_samples {
                        let row = (cy + k) as usize;
                        if cx < 2 || cx as usize >= c_stride || row >= plane.len() / c_stride {
                            continue;
                        }
                        let base = row * c_stride;
                        let ci = cx as usize;
                        if ci + 1 >= c_stride {
                            continue;
                        }
                        let p1 = plane[base + ci - 2] as i32;
                        let p0 = plane[base + ci - 1] as i32;
                        let q0 = plane[base + ci] as i32;
                        let q1 = plane[base + ci + 1] as i32;

                        let delta = (((q0 - p0) * 4 + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                        plane[base + ci - 1] = (p0 + delta).clamp(0, max_val) as u16;
                        plane[base + ci] = (q0 - delta).clamp(0, max_val) as u16;
                    }
                }
            }
            y += y_step_vert;
        }
        x += x_step_vert;
    }

    // Pass 2: Horizontal edges
    let mut y = y_step_horiz;
    while y < height {
        let mut x = 0u32;
        while x < width {
            let bx = x / 4;
            let by = y / 4;
            let idx = (by * frame.deblock_stride + bx) as usize;
            if idx < frame.deblock_flags.len() && (frame.deblock_flags[idx] & horiz_edge_mask) != 0
            {
                let is_tb_edge = (frame.deblock_flags[idx] & DEBLOCK_FLAG_HORIZ) != 0;
                let bs = compute_bs(x, y, false, is_tb_edge, inter_ctx);
                if bs < 2 {
                    x += x_step_horiz;
                    continue;
                }

                let qp_q = frame.qp_map[idx] as i32;
                let qp_p = if by > 0 {
                    frame.qp_map[((by - 1) * frame.deblock_stride + bx) as usize] as i32
                } else {
                    qp_q
                };

                let cx = x / sub_x;
                let cy = y / sub_y;

                for c_idx in 0..2 {
                    let qp_offset = if c_idx == 0 {
                        cb_qp_offset
                    } else {
                        cr_qp_offset
                    };
                    let qp_i = ((qp_q + qp_p + 1) >> 1) + qp_offset;
                    // H.265 8.7.2.5.5: Table 8-10 only for ChromaArrayType == 1;
                    // 4:2:2 / 4:4:4 use QpC = Min(qPi, 51).
                    let qp_c = if frame.chroma_format == 1 {
                        chroma_qp_mapping(qp_i)
                    } else {
                        qp_i.min(51)
                    };
                    let q_tc = (qp_c + 2 + tc_offset).clamp(0, 53);
                    let tc = (TC_PRIME[q_tc as usize] as i32) << (bit_depth_c - 8);

                    if tc == 0 {
                        continue;
                    }

                    let plane = if c_idx == 0 {
                        &mut frame.cb_plane
                    } else {
                        &mut frame.cr_plane
                    };

                    // Process 4 chroma samples along the edge
                    let num_samples = 4u32.min(c_width.saturating_sub(cx));
                    for k in 0..num_samples {
                        let col = (cx + k) as usize;
                        if cy < 2 || col >= c_stride {
                            continue;
                        }
                        let row_q = cy as usize;
                        let row_p = row_q - 1;
                        if row_q + 1 >= plane.len() / c_stride || row_p < 1 {
                            continue;
                        }

                        let p1 = plane[(row_p - 1) * c_stride + col] as i32;
                        let p0 = plane[row_p * c_stride + col] as i32;
                        let q0 = plane[row_q * c_stride + col] as i32;
                        let q1 = plane[(row_q + 1) * c_stride + col] as i32;

                        let delta = (((q0 - p0) * 4 + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                        plane[row_p * c_stride + col] = (p0 + delta).clamp(0, max_val) as u16;
                        plane[row_q * c_stride + col] = (q0 - delta).clamp(0, max_val) as u16;
                    }
                }
            }
            x += x_step_horiz;
        }
        y += y_step_horiz;
    }
}

#[cfg(all(
    test,
    feature = "parallel",
    any(not(target_family = "wasm"), heic_wasi_threads)
))]
#[test]
fn parallel_luma_bands_match_ordered_edges() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .build()
        .unwrap();
    for depth in [8, 10, 16] {
        let mut frame = DecodedFrame::with_params(1024, 536, depth, 0).unwrap();
        let width = frame.width as usize;
        for (index, sample) in frame.y_plane.iter_mut().enumerate() {
            let (x, y) = (index % width, index / width);
            let value = 100 + (x / 8 * 3 + y / 8 * 5 + x % 3 + y % 3) % 79;
            *sample = (value as u16) << (depth - 8);
        }
        for (index, (flags, qp)) in frame
            .deblock_flags
            .iter_mut()
            .zip(&mut frame.qp_map)
            .enumerate()
        {
            *flags = match index % 5 {
                0 => 0,
                1 => DEBLOCK_FLAG_VERT,
                2 => DEBLOCK_FLAG_HORIZ,
                3 => DEBLOCK_PB_EDGE_VERT | DEBLOCK_PB_EDGE_HORIZ,
                _ => DEBLOCK_FLAG_VERT | DEBLOCK_FLAG_HORIZ,
            };
            *qp = 35 + (index % 15) as i8;
        }
        let mut ordered = frame.clone();
        apply_luma_deblocking(&mut ordered, 2, -2, None);
        assert!(ordered.y_plane != frame.y_plane);
        for workers in [2, 3, 4, 7, 8] {
            let mut actual = frame.clone();
            assert!(pool.install(|| apply_parallel_luma(&mut actual, 2, -2, workers)));
            assert!(
                actual.y_plane == ordered.y_plane,
                "depth={depth}, workers={workers}"
            );
        }
    }
}

#[cfg(all(
    test,
    target_arch = "aarch64",
    any(target_vendor = "apple", target_os = "android")
))]
#[test]
fn neon_luma_edges_match_scalar() {
    let token = archmage::NeonToken::summon().expect("AArch64 NEON");
    const WIDTH: usize = 21;
    const HEIGHT: usize = 17;
    const EDGE: usize = 8;

    for bit_depth in 8..=10 {
        let scale = 1 << (bit_depth - 8);
        for vertical in [false, true] {
            let mut changed_edges = [0; 2];
            let mut reference =
                DecodedFrame::with_params(WIDTH as u32, HEIGHT as u32, bit_depth, 0).unwrap();
            let mut candidate =
                DecodedFrame::with_params(WIDTH as u32, HEIGHT as u32, bit_depth, 0).unwrap();
            for smooth in [false, true] {
                for seed in 0..100usize {
                    let middle = (seed * 47 + 19) % 240;
                    for (index, sample) in reference.y_plane.iter_mut().enumerate() {
                        let (x, y) = (index % WIDTH, index / WIDTH);
                        let across = if vertical { x } else { y };
                        let along = if vertical { y } else { x };
                        let variation = if smooth { 3 } else { 7 + seed % 16 };
                        let noise = (across * 73 + along * 31 + seed * 43) % variation;
                        let boundary_step = usize::from(across >= EDGE) * (seed % 33);
                        *sample = ((middle + noise + boundary_step).min(255) * scale) as u16;
                    }
                    candidate.y_plane.copy_from_slice(&reference.y_plane);
                    let max = (1_i16 << bit_depth) - 1;
                    let qp: i32 = 37 + (seed % 15) as i32;
                    let beta = BETA_PRIME[qp as usize] as i16 * scale as i16;
                    let tc = TC_PRIME[(qp + 2) as usize] as i16 * scale as i16;
                    let base = EDGE * WIDTH + EDGE - if vertical { 4 } else { 4 * WIDTH };
                    assert!(super::deblock_neon::filter_luma_neon(
                        token,
                        &mut candidate.y_plane,
                        base,
                        WIDTH,
                        vertical,
                        beta,
                        tc,
                        max,
                    ));
                    if candidate.y_plane != reference.y_plane {
                        changed_edges[usize::from(smooth)] += 1;
                    }
                    filter_edge_luma::<false>(
                        &mut reference,
                        EDGE as u32,
                        EDGE as u32,
                        vertical,
                        qp,
                        qp,
                        0,
                        0,
                        2,
                    );
                    assert_eq!(
                        candidate.y_plane, reference.y_plane,
                        "depth {bit_depth}, vertical {vertical}, smooth {smooth}, seed {seed}"
                    );
                }
            }
            assert!(changed_edges.into_iter().all(|count| count > 0));
            let base = EDGE * WIDTH + EDGE - if vertical { 4 } else { 4 * WIDTH };
            candidate.y_plane[base] = u16::MAX;
            let previous = candidate.y_plane.clone();
            assert!(!super::deblock_neon::filter_luma_neon(
                token,
                &mut candidate.y_plane,
                base,
                WIDTH,
                vertical,
                64,
                24,
                (1_i16 << bit_depth) - 1,
            ));
            assert_eq!(
                candidate.y_plane, previous,
                "out-of-range sample leaves the fallback intact"
            );
        }
    }
}

#[cfg(all(test, target_arch = "x86_64", target_os = "android"))]
#[test]
fn x86_luma_edges_match_scalar() {
    let token =
        archmage::X64V2Token::summon().expect("SSE4.1 deblocking requires an x86-64-v2 CPU");
    paired_luma_edges_match_scalar(|plane, base, stride, vertical, beta, tc, max| {
        super::deblock_x86::filter_luma(token, plane, base, stride, vertical, beta, tc, max)
    });
}

#[cfg(all(test, target_arch = "wasm32", target_feature = "simd128"))]
#[test]
fn wasm_luma_edges_match_scalar() {
    let token = archmage::Wasm128Token::summon().expect("Wasm SIMD128 deblocking");
    paired_luma_edges_match_scalar(|plane, base, stride, vertical, beta, tc, max| {
        super::deblock_wasm::filter_luma(token, plane, base, stride, vertical, beta, tc, max)
    });
}

#[cfg(all(
    test,
    any(
        all(target_arch = "x86_64", target_os = "android"),
        all(target_arch = "wasm32", target_feature = "simd128")
    )
))]
fn paired_luma_edges_match_scalar(
    filter: impl Fn(&mut [u16], usize, usize, bool, i16, i16, i16) -> bool,
) {
    const WIDTH: usize = 21;
    const HEIGHT: usize = 17;
    const EDGE: usize = 8;

    for bit_depth in 8..=10 {
        let scale = 1 << (bit_depth - 8);
        for vertical in [false, true] {
            let base = EDGE * WIDTH + EDGE - if vertical { 4 } else { 4 * WIDTH };
            let max = (1_i16 << bit_depth) - 1;
            let mut reference =
                DecodedFrame::with_params(WIDTH as u32, HEIGHT as u32, bit_depth, 0).unwrap();
            let mut candidate = reference.clone();
            let mut changed = 0;
            for seed in 0..180 {
                let middle = (seed * 47 + 19) % 240;
                for (index, sample) in reference.y_plane.iter_mut().enumerate() {
                    let (x, y) = (index % WIDTH, index / WIDTH);
                    let (along, across) = if vertical { (y, x) } else { (x, y) };
                    let noise = (across * 73 + along * 31 + seed * 43) % (3 + seed % 18);
                    let step = usize::from(across >= EDGE) * (seed % 33);
                    *sample =
                        ((middle + noise + step).min(255) * scale + (index + seed) % scale) as u16;
                }
                candidate.y_plane.copy_from_slice(&reference.y_plane);
                let qp = 31 + (seed % 21) as i32;
                filter_edge_luma::<false>(
                    &mut reference,
                    EDGE as u32,
                    EDGE as u32,
                    vertical,
                    qp,
                    qp,
                    0,
                    0,
                    2,
                );
                changed += usize::from(candidate.y_plane != reference.y_plane);
                let beta = BETA_PRIME[qp as usize] as i16 * scale as i16;
                let tc = TC_PRIME[(qp + 2) as usize] as i16 * scale as i16;
                assert!(filter(
                    &mut candidate.y_plane,
                    base,
                    WIDTH,
                    vertical,
                    beta,
                    tc,
                    max,
                ));
                assert_eq!(
                    candidate.y_plane, reference.y_plane,
                    "depth {bit_depth}, vertical {vertical}, seed {seed}"
                );
            }
            assert!(changed > 0);
            candidate.y_plane[base] = u16::MAX;
            let previous = candidate.y_plane.clone();
            assert!(!filter(
                &mut candidate.y_plane,
                base,
                WIDTH,
                vertical,
                64,
                24,
                max,
            ));
            assert_eq!(
                candidate.y_plane, previous,
                "leave invalid samples for scalar filtering"
            );
        }
    }
}
