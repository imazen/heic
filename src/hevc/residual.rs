//! Residual (transform coefficient) decoding
//!
//! This module handles parsing of transform coefficients via CABAC
//! and applying inverse transforms to residuals.

use super::cabac::{CabacDecoder, ContextModel, context};
use super::debug;
use super::transform::MAX_COEFF;
use crate::error::HevcError;

/// Residual trace output, only available with std feature
macro_rules! rc_eprintln {
    ($($arg:tt)*) => {
        #[cfg(feature = "std")]
        eprintln!($($arg)*);
    };
}

use super::Result;
use whereat::at;

/// Scan order types for coefficient scanning
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanOrder {
    /// Diagonal scan (default)
    Diagonal = 0,
    /// Horizontal scan (for horizontal intra modes)
    Horizontal = 1,
    /// Vertical scan (for vertical intra modes)
    Vertical = 2,
}

/// Get scan order based on intra prediction mode and component index.
///
/// Per H.265 7.3.8.11:
/// - Luma: directional scan at log2_size 2 (4x4) and 3 (8x8)
/// - Chroma: directional scan at log2_size 2, and also at 3 when ChromaArrayType == 3
pub fn get_scan_order(log2_size: u8, intra_mode: u8, c_idx: u8, chroma_444: bool) -> ScanOrder {
    // H.265 7.3.8.11: the mode-dependent scan applies when
    //   log2TrafoSize == 2, OR (log2TrafoSize == 3 && cIdx == 0),
    //   OR (log2TrafoSize == 3 && ChromaArrayType == 3).
    // The last clause was missing: 4:4:4 chroma at 8x8 got the diagonal scan, which
    // reads the significance map in the wrong order and desyncs CABAC.
    let use_directional = if c_idx == 0 {
        log2_size == 2 || log2_size == 3
    } else {
        log2_size == 2 || (log2_size == 3 && chroma_444)
    };

    if use_directional {
        if (6..=14).contains(&intra_mode) {
            ScanOrder::Vertical
        } else if (22..=30).contains(&intra_mode) {
            ScanOrder::Horizontal
        } else {
            ScanOrder::Diagonal
        }
    } else {
        ScanOrder::Diagonal
    }
}

/// 4x4 diagonal scan order (indexed by position 0-15)
/// Per H.265 Table 6-7: within each anti-diagonal, (x increases, y decreases)
/// i.e., bottom-left to top-right within each diagonal
pub static SCAN_ORDER_4X4_DIAG: [(u8, u8); 16] = [
    (0, 0),
    (0, 1),
    (1, 0),
    (0, 2),
    (1, 1),
    (2, 0),
    (0, 3),
    (1, 2),
    (2, 1),
    (3, 0),
    (1, 3),
    (2, 2),
    (3, 1),
    (2, 3),
    (3, 2),
    (3, 3),
];

/// 4x4 horizontal scan order
pub static SCAN_ORDER_4X4_HORIZ: [(u8, u8); 16] = [
    (0, 0),
    (1, 0),
    (2, 0),
    (3, 0),
    (0, 1),
    (1, 1),
    (2, 1),
    (3, 1),
    (0, 2),
    (1, 2),
    (2, 2),
    (3, 2),
    (0, 3),
    (1, 3),
    (2, 3),
    (3, 3),
];

/// 4x4 vertical scan order
pub static SCAN_ORDER_4X4_VERT: [(u8, u8); 16] = [
    (0, 0),
    (0, 1),
    (0, 2),
    (0, 3),
    (1, 0),
    (1, 1),
    (1, 2),
    (1, 3),
    (2, 0),
    (2, 1),
    (2, 2),
    (2, 3),
    (3, 0),
    (3, 1),
    (3, 2),
    (3, 3),
];

/// Get scan order table for 4x4 sub-blocks
pub const fn get_scan_4x4(order: ScanOrder) -> &'static [(u8, u8); 16] {
    match order {
        ScanOrder::Diagonal => &SCAN_ORDER_4X4_DIAG,
        ScanOrder::Horizontal => &SCAN_ORDER_4X4_HORIZ,
        ScanOrder::Vertical => &SCAN_ORDER_4X4_VERT,
    }
}

/// Coefficient buffer for a transform unit
#[derive(Clone)]
pub struct CoeffBuffer {
    /// Coefficients for this TU
    pub coeffs: [i16; MAX_COEFF],
    /// Transform size (log2)
    pub log2_size: u8,
    /// Number of non-zero coefficients
    pub num_nonzero: u16,
    #[cfg(target_arch = "wasm32")]
    active_end: usize,
    #[cfg(target_arch = "wasm32")]
    pub(super) active_sub_block_columns: u32,
}

impl Default for CoeffBuffer {
    fn default() -> Self {
        Self {
            coeffs: [0; MAX_COEFF],
            log2_size: 2,
            num_nonzero: 0,
            #[cfg(target_arch = "wasm32")]
            active_end: 0,
            #[cfg(target_arch = "wasm32")]
            active_sub_block_columns: 0,
        }
    }
}

impl CoeffBuffer {
    /// Clear the coefficients for the next transform unit.
    #[inline]
    pub fn reset(&mut self, log2_size: u8) {
        self.log2_size = log2_size;
        self.num_nonzero = 0;
        #[cfg(target_arch = "wasm32")]
        {
            self.coeffs[..self.active_end].fill(0);
            self.active_end = 0;
            self.active_sub_block_columns = 0;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.coeffs[..1 << (2 * log2_size)].fill(0);
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn dequantization_len(&self) -> usize {
        // Round up to a SIMD vector. The unused tail remains zero.
        self.active_end.next_multiple_of(8)
    }

    /// Get the transform size
    #[inline]
    pub fn size(&self) -> usize {
        1 << self.log2_size
    }

    /// Get coefficient at position
    #[allow(dead_code)]
    #[inline]
    pub fn get(&self, x: usize, y: usize) -> i16 {
        let stride = self.size();
        self.coeffs[y * stride + x]
    }

    /// Set coefficient at position
    #[inline]
    pub fn set(&mut self, x: usize, y: usize, value: i16) {
        let stride = self.size();
        self.coeffs[y * stride + x] = value;
        if value != 0 {
            self.num_nonzero = self.num_nonzero.saturating_add(1);
        }
    }

    /// Check if all coefficients are zero
    pub fn is_zero(&self) -> bool {
        self.num_nonzero == 0
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
#[test]
fn coefficient_reset_clears_the_previous_transform_prefix() {
    let mut buffer = CoeffBuffer::default();
    buffer.reset(5);
    buffer.coeffs[99] = 7;
    buffer.active_end = 100;
    assert_eq!(buffer.dequantization_len(), 104);

    buffer.reset(2);
    assert_eq!(buffer.dequantization_len(), 0);
    assert!(buffer.coeffs.iter().all(|&coefficient| coefficient == 0));
}

/// Decode residual coefficients into a freshly zeroed buffer for this transform unit.
/// Returns whether transform skip is enabled.
#[allow(clippy::too_many_arguments)]
pub fn decode_residual(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut [ContextModel],
    log2_size: u8,
    c_idx: u8, // 0=Y, 1=Cb, 2=Cr
    scan_order: ScanOrder,
    sign_data_hiding_enabled: bool,
    cu_transquant_bypass: bool,
    transform_skip_enabled: bool,
    max_transform_skip_log2_size: u8,
    _x0: u32,
    _y0: u32,
    buffer: &mut CoeffBuffer,
) -> Result<bool> {
    #[cfg(feature = "std")]
    if let Some(se_num) = super::ctu::next_se_trace_number(super::ctu::SE_TRACE_LIMIT) {
        let (range, _, _) = cabac.get_state_extended();
        let (byte_pos, _, _) = cabac.get_position();
        eprintln!(
            "SE#{se_num} residual_coding c_idx={c_idx} log2={log2_size} range={range} byte={byte_pos}"
        );
    }

    // Trace disabled (enable for debugging via HEIC_RC_DBG)
    #[cfg(feature = "std")]
    let rc_trace = false;
    #[cfg(not(feature = "std"))]
    let rc_trace = false;
    let _rcp = "RCX";

    let size = 1u32 << log2_size;

    // Decode transform_skip_flag (H.265 7.3.8.11)
    // Per spec: if transform_skip_enabled_flag && !cu_transquant_bypass_flag
    //           && log2TrafoSize <= Log2MaxTransformSkipSize
    let transform_skip = if transform_skip_enabled
        && !cu_transquant_bypass
        && log2_size <= max_transform_skip_log2_size
    {
        let ctx_idx = context::TRANSFORM_SKIP_FLAG + if c_idx > 0 { 1 } else { 0 };
        let flag = cabac.decode_bin(&mut ctx[ctx_idx])? != 0;
        if rc_trace {
            let (_range, _, _) = cabac.get_state_extended();
            let (_byte_pos, _, _) = cabac.get_position();
            rc_eprintln!(
                "{_rcp}_TSKIP c_idx={} val={} range={} byte={}",
                c_idx,
                flag as u8,
                _range,
                _byte_pos
            );
        }
        flag
    } else {
        false
    };

    // Decode last significant coefficient position
    let (last_x, last_y) = decode_last_sig_coeff_pos(cabac, ctx, log2_size, c_idx)?;
    if rc_trace {
        let (_range, _, _) = cabac.get_state_extended();
        let (_byte_pos, _, _) = cabac.get_position();
        rc_eprintln!(
            "{_rcp}_LAST lastX={} lastY={} range={} byte={}",
            last_x,
            last_y,
            _range,
            _byte_pos
        );
    }

    // Swap coordinates for vertical scan
    let (last_x, last_y) = if scan_order == ScanOrder::Vertical {
        (last_y, last_x)
    } else {
        (last_x, last_y)
    };

    if last_x >= size || last_y >= size {
        return Err(at!(HevcError::InvalidBitstream(
            "invalid last coeff position"
        )));
    }

    // Get scan tables
    let (scan_sub, inverse_sub) = get_scan_sub_block(log2_size, scan_order);
    let scan_pos = get_scan_4x4(scan_order);

    let scan_idx = scan_order as usize;
    let significance_contexts =
        &SIGNIFICANCE_CONTEXTS[(log2_size - 2) as usize][usize::from(c_idx != 0)][scan_idx];

    // Find last sub-block
    let sb_width = (size / 4) as usize;
    let last_sb_x = last_x / 4;
    let last_sb_y = last_y / 4;
    let last_sb_idx = u32::from(inverse_sub[last_sb_y as usize * sb_width + last_sb_x as usize]);

    // Find last position within sub-block
    let local_x = (last_x % 4) as u8;
    let local_y = (last_y % 4) as u8;
    let last_pos_in_sb =
        INVERSE_SCAN_4X4[scan_idx][usize::from(local_y) * 4 + usize::from(local_x)];

    if rc_trace {
        rc_eprintln!(
            "{_rcp}_SCAN scanIdx={} lastSB={} lastPos={} sb=({},{}) local=({},{})",
            scan_idx,
            last_sb_idx,
            last_pos_in_sb,
            last_sb_x,
            last_sb_y,
            local_x,
            local_y
        );
    }

    // Track coded_sub_block_flag for prevCsbf calculation
    // Max sub-block grid is 8x8 for 32x32 TU
    #[cfg(not(target_arch = "wasm32"))]
    let mut coded_sb_flags = [[false; 8]; 8];
    #[cfg(target_arch = "wasm32")]
    let mut coded_sb_flags = 0u64;

    // Track whether the previously-processed subblock had any greater1_flag == 1
    // This is used for ctx_set derivation per H.265 section 9.3.4.2.6
    // "Previous" means the one already processed (higher scan index since we process high to low)
    let mut prev_subblock_had_gt1 = false;

    // Decode coefficients
    for sb_idx in (0..=last_sb_idx).rev() {
        let (sb_x, sb_y) = scan_sub[sb_idx as usize];

        // Calculate neighbor flags BEFORE decoding coded_sub_block_flag
        // These are used for both coded_sub_block_flag and sig_coeff_flag contexts
        // Per H.265: bit 0 = right neighbor coded, bit 1 = below neighbor coded
        #[cfg(not(target_arch = "wasm32"))]
        let csbf_neighbors = {
            let right_coded = if (sb_x as usize + 1) < sb_width {
                coded_sb_flags[sb_y as usize][sb_x as usize + 1]
            } else {
                false
            };
            let below_coded = if (sb_y as usize + 1) < sb_width {
                coded_sb_flags[sb_y as usize + 1][sb_x as usize]
            } else {
                false
            };
            (if right_coded { 1 } else { 0 }) | (if below_coded { 2 } else { 0 })
        };
        #[cfg(target_arch = "wasm32")]
        let block_bit = u32::from(sb_y) * 8 + u32::from(sb_x);
        #[cfg(target_arch = "wasm32")]
        let csbf_neighbors = {
            let flags = coded_sb_flags >> block_bit;
            let right = (flags >> 1) as u8 & u8::from(sb_x != 7);
            let below = (flags >> 7) as u8 & 2;
            right | below
        };

        // Check if sub-block is coded
        // Middle sub-blocks need coded_sub_block_flag decoded
        // First (i=0) and last sub-blocks are always considered coded
        let (sb_coded, infer_sb_dc_sig) = if sb_idx > 0 && sb_idx < last_sb_idx {
            // Use proper context derivation with neighbor info
            let coded = decode_coded_sub_block_flag(cabac, ctx, c_idx, csbf_neighbors)?;
            // If sub-block is coded, we may need to infer DC later
            (coded, coded)
        } else {
            (true, false) // First and last sub-blocks don't use DC inference
        };

        // Track coded sub-block flag
        if sb_coded {
            #[cfg(not(target_arch = "wasm32"))]
            {
                coded_sb_flags[sb_y as usize][sb_x as usize] = true;
            }
            #[cfg(target_arch = "wasm32")]
            {
                coded_sb_flags |= 1 << block_bit;
            }
        }

        if !sb_coded {
            continue;
        }
        let sig_contexts =
            &significance_contexts[usize::from(sb_idx != 0)][csbf_neighbors as usize];

        // Decode coefficients in this sub-block
        let start_pos = if sb_idx == last_sb_idx {
            last_pos_in_sb
        } else {
            15
        };

        // CABAC visits significant coefficients from high to low scan
        // position. Keep their positions in that order for the later passes.
        let mut sig_positions = [0u8; 16];
        let mut num_coeffs = 0usize;

        // Determine the last position to check
        // For last sub-block: start from last_pos_in_sb (the known last significant coeff)
        // For other sub-blocks: start from position 15
        let last_coeff = if sb_idx == last_sb_idx {
            // Set the known last significant coefficient (no need to decode sig_coeff_flag)
            sig_positions[0] = start_pos;
            num_coeffs = 1;
            // Then check positions from start_pos-1 down to 1
            start_pos.saturating_sub(1)
        } else {
            // For non-last sub-blocks, check all positions from 15 down to 1
            15
        };

        // Calculate ctx_set per H.265 section 9.3.4.2.6
        // base = 0 for DC subblock (sb_idx==0) or chroma (c_idx!=0)
        // base = 2 for luma non-DC subblock
        // ctx_set = base + (prev_gt1 ? 1 : 0)
        let coefficient_context_set = || {
            let base = if sb_idx == 0 || c_idx > 0 { 0 } else { 2 };
            base + if prev_subblock_had_gt1 { 1 } else { 0 }
        };
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let ctx_set = coefficient_context_set();

        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let grouped = if !rc_trace && last_coeff >= 3 {
            let greater_one_base = context::COEFF_ABS_LEVEL_GREATER1_FLAG
                + usize::from(c_idx != 0) * 16
                + usize::from(ctx_set) * 4;
            let greater_two_index = context::COEFF_ABS_LEVEL_GREATER2_FLAG
                + usize::from(c_idx != 0) * 4
                + usize::from(ctx_set);
            cabac.try_decode_residual_flags(
                ctx,
                &sig_contexts[..=usize::from(last_coeff)],
                sb_idx == last_sb_idx,
                infer_sb_dc_sig,
                greater_one_base,
                greater_two_index,
                sign_data_hiding_enabled && !cu_transquant_bypass,
            )
        } else {
            None
        };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let grouped: Option<(u16, u16, bool, u32)> = None;

        if let Some((mut mask, ..)) = grouped {
            num_coeffs = 0;
            while mask != 0 {
                let position = 15 - mask.leading_zeros();
                sig_positions[num_coeffs] = position as u8;
                num_coeffs += 1;
                mask ^= 1 << position;
            }
        } else {
            // Decode significant_coeff_flags for positions last_coeff down to 1
            // (DC at position 0 is handled separately for inference)
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            let batched = if !rc_trace && last_coeff >= 3 {
                let mut mask =
                    cabac.decode_context_mask(ctx, &sig_contexts[1..=usize::from(last_coeff)])?;
                while mask != 0 {
                    let position = 16 - mask.leading_zeros();
                    sig_positions[num_coeffs] = position as u8;
                    num_coeffs += 1;
                    mask ^= 1 << (position - 1);
                }
                true
            } else {
                false
            };
            #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
            let batched = false;
            if !batched {
                for n in (1..=last_coeff).rev() {
                    let ctx_idx = usize::from(sig_contexts[n as usize]);
                    let sig = cabac.decode_bin(&mut ctx[ctx_idx])? != 0;
                    if rc_trace {
                        let (_range, _, _) = cabac.get_state_extended();
                        let (_byte_pos, _, _) = cabac.get_position();
                        let (x_in_sb, y_in_sb) = scan_pos[n as usize];
                        let _xc = sb_x * 4 + x_in_sb;
                        let _yc = sb_y * 4 + y_in_sb;
                        rc_eprintln!(
                            "{_rcp}_SIG n={} pos=({},{}) ctx={} val={} range={} byte={}",
                            n,
                            _xc,
                            _yc,
                            ctx_idx,
                            if sig { 1 } else { 0 },
                            _range,
                            _byte_pos
                        );
                    }
                    // A zero flag leaves this slot free for the next position.
                    sig_positions[num_coeffs] = n;
                    num_coeffs += usize::from(sig);
                }
            }

            // Handle DC coefficient (position 0)
            // Per H.265: if sub-block is coded but no other coefficients found,
            // DC is inferred to be significant (otherwise the sub-block would be all zeros)
            if start_pos > 0 {
                if infer_sb_dc_sig && num_coeffs == 0 {
                    sig_positions[num_coeffs] = 0;
                    num_coeffs += 1;
                    if rc_trace {
                        rc_eprintln!("{_rcp}_SIG n=0 DC_INFERRED");
                    }
                } else {
                    let ctx_idx = usize::from(sig_contexts[0]);
                    let sig = cabac.decode_bin(&mut ctx[ctx_idx])? != 0;
                    if rc_trace {
                        let (_range, _, _) = cabac.get_state_extended();
                        let (_byte_pos, _, _) = cabac.get_position();
                        rc_eprintln!(
                            "{_rcp}_SIG n=0 pos=({},{}) ctx={} val={} range={} byte={}",
                            sb_x * 4,
                            sb_y * 4,
                            ctx_idx,
                            if sig { 1 } else { 0 },
                            _range,
                            _byte_pos
                        );
                    }
                    if sig {
                        sig_positions[num_coeffs] = 0;
                        num_coeffs += 1;
                    }
                }
            }
        }

        if num_coeffs == 0 {
            continue;
        }

        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let ctx_set = coefficient_context_set();

        if rc_trace {
            rc_eprintln!(
                "{_rcp}_COEFF sb_idx={} num_coeffs={} ctx_set={}",
                sb_idx,
                num_coeffs,
                ctx_set
            );
        }

        // greater1Ctx: context index component, reset to 1 each subblock
        let mut greater1_ctx = 1u8;

        // Decode greater-1 flags (up to 8)
        let mut first_g1_idx = None;
        let max_g1 = num_coeffs.min(8);
        let mut coeff_values = [1i16; 16];
        // Coefficients beyond the first eight always have a remaining level.
        let mut needs_remaining = u16::MAX << max_g1;

        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let decoded_greater_one = if let Some(flags) = grouped {
            Some(flags.1)
        } else if !rc_trace && max_g1 >= 3 {
            let offset = context::COEFF_ABS_LEVEL_GREATER1_FLAG
                + usize::from(c_idx != 0) * 16
                + usize::from(ctx_set) * 4;
            cabac
                .try_decode_greater_one_flags(
                    (&mut ctx[offset..offset + 4]).try_into().unwrap(),
                    max_g1,
                )
                .map(|flags| flags.reverse_bits() >> (16 - max_g1))
        } else {
            None
        };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let decoded_greater_one = grouped.map(|flags| flags.1);

        if let Some(mut positions) = decoded_greater_one {
            if positions != 0 {
                first_g1_idx = Some(positions.trailing_zeros() as usize);
                needs_remaining |= positions & (positions - 1);
                while positions != 0 {
                    coeff_values[positions.trailing_zeros() as usize] = 2;
                    positions &= positions - 1;
                }
            }
        } else {
            for (g1_count, level) in coeff_values[..max_g1].iter_mut().enumerate() {
                // Use ctx_set (captured at subblock start) for ALL greater1_flags
                let g1 = decode_coeff_greater1_flag(cabac, ctx, c_idx, ctx_set, greater1_ctx)?;
                if rc_trace {
                    let (_range, _, _) = cabac.get_state_extended();
                    let (_byte_pos, _, _) = cabac.get_position();
                    let _full_ctx = context::COEFF_ABS_LEVEL_GREATER1_FLAG
                        + if c_idx > 0 { 16 } else { 0 }
                        + (ctx_set as usize) * 4
                        + (greater1_ctx as usize).min(3);
                    rc_eprintln!(
                        "{_rcp}_G1 c={} ctxSet={} g1ctx={} fullCtx={} val={} range={} byte={}",
                        g1_count,
                        ctx_set,
                        greater1_ctx,
                        _full_ctx,
                        if g1 { 1 } else { 0 },
                        _range,
                        _byte_pos
                    );
                }
                if g1 {
                    *level = 2;
                    greater1_ctx = 0;
                    if first_g1_idx.is_none() {
                        first_g1_idx = Some(g1_count);
                    } else {
                        // Non-first g1=1: base=2, needs remaining for values > 2
                        needs_remaining |= 1 << g1_count;
                    }
                } else if greater1_ctx != 0 {
                    greater1_ctx += 1;
                }
            }
        }

        // Decode greater-2 flag (only for first coefficient with greater-1)
        // Uses same ctx_set as greater1_flags (captured at subblock start)
        if let Some(g1_idx) = first_g1_idx {
            let g2 = if let Some(flags) = grouped {
                flags.2
            } else {
                decode_coeff_greater2_flag(cabac, ctx, c_idx, ctx_set)?
            };
            if rc_trace {
                let (_range, _, _) = cabac.get_state_extended();
                let (_byte_pos, _, _) = cabac.get_position();
                rc_eprintln!(
                    "{_rcp}_G2 ctxSet={} val={} range={} byte={}",
                    ctx_set,
                    if g2 { 1 } else { 0 },
                    _range,
                    _byte_pos
                );
            }
            if g2 {
                coeff_values[g1_idx] = 3;
                needs_remaining |= 1 << g1_idx;
            }
        }
        let sig_positions = &sig_positions[..num_coeffs];
        let first_sig_pos = sig_positions[num_coeffs - 1];
        let last_sig_pos = sig_positions[0];

        // Determine if sign is hidden for this sub-block
        // Per H.265 9.3.4.3: sign is hidden if:
        // - sign_data_hiding_enabled_flag is true
        // - cu_transquant_bypass_flag is false
        // - lastScanPos - firstScanPos > 3
        // Note: also disabled for RDPCM modes (not implemented here)
        let sign_hidden =
            sign_data_hiding_enabled && !cu_transquant_bypass && (last_sig_pos - first_sig_pos) > 3;

        // Decode high-to-low. The lowest significant position uses parity
        // inference when sign hiding applies.
        let sign_count = num_coeffs - usize::from(sign_hidden);
        let mut signs = if let Some(flags) = grouped {
            flags.3
        } else {
            cabac.decode_bypass_bits(sign_count as u8)? << usize::from(sign_hidden)
        };
        if rc_trace {
            let mut coeff_signs = [0u8; 16];
            for (i, sign) in coeff_signs[..num_coeffs].iter_mut().enumerate() {
                *sign = ((signs >> (num_coeffs - 1 - i)) & 1) as u8;
            }
            let (_range, _, _) = cabac.get_state_extended();
            let (_byte_pos, _, _) = cabac.get_position();
            rc_eprintln!(
                "{_rcp}_SIGNS n_sig={} hidden={} signs={:?} range={} byte={}",
                num_coeffs,
                sign_hidden,
                &coeff_signs[..num_coeffs],
                _range,
                _byte_pos
            );
        }

        // Decode remaining levels for all coefficients that need it
        // Rice parameter starts at 0 and is updated adaptively
        let mut rice_param = 0u8;

        let coeff_values = &mut coeff_values[..num_coeffs];
        // Discard bits beyond the significant coefficients, then visit the
        // set bits in scan order so the Rice parameter follows the stream.
        needs_remaining &= u16::MAX >> (u16::BITS as usize - num_coeffs);
        while needs_remaining != 0 {
            let i = needs_remaining.trailing_zeros() as usize;
            needs_remaining &= needs_remaining - 1;
            let level = &mut coeff_values[i];
            let base = *level;
            let (remaining, new_rice) = decode_coeff_abs_level_remaining(cabac, rice_param, base)?;
            if rc_trace {
                let (_range, _, _) = cabac.get_state_extended();
                let (_byte_pos, _, _) = cabac.get_position();
                rc_eprintln!(
                    "{_rcp}_REM n={} base={} rice={} rem={} final={} range={} byte={}",
                    sig_positions[i],
                    base,
                    rice_param,
                    remaining,
                    base + remaining,
                    _range,
                    _byte_pos
                );
            }
            rice_param = new_rice;
            *level = base.saturating_add(remaining);
        }

        if sign_hidden {
            // The sign of a level does not change its parity.
            let parity = coeff_values.iter().fold(0, |parity, &level| parity ^ level);
            signs |= (parity & 1) as u32;
        }

        for (&pos, &level) in sig_positions.iter().zip(coeff_values.iter()).rev() {
            let (px, py) = scan_pos[pos as usize];
            let x = sb_x as usize * 4 + px as usize;
            let y = sb_y as usize * 4 + py as usize;
            let level = if signs & 1 == 0 { level } else { -level };
            signs >>= 1;
            buffer.set(x, y, level);

            // Track large coefficients (indicates CABAC desync).
            if debug::DEBUG_TRACE && level.abs() > 500 {
                let (_byte_pos, _, _) = cabac.get_position();
                debug::track_large_coeff(_byte_pos);
            }
        }

        #[cfg(target_arch = "wasm32")]
        {
            // The bottom row bounds every write from this sub-block.
            let block_end = (usize::from(sb_y) * 4 + 3) * size as usize + usize::from(sb_x) * 4 + 4;
            buffer.active_end = buffer.active_end.max(block_end);
        }

        // Update prev_subblock_had_gt1 for the next subblock (lower scan index)
        prev_subblock_had_gt1 = first_g1_idx.is_some();
    }

    #[cfg(target_arch = "wasm32")]
    if log2_size == 5 {
        // Fold the eight sub-block rows into one column mask. The last
        // occupied group bounds the input after inverse quantization, too.
        let columns = coded_sb_flags | (coded_sb_flags >> 32);
        let columns = columns | (columns >> 16);
        let columns = (columns | (columns >> 8)) as u8;
        buffer.active_sub_block_columns = u8::BITS - columns.leading_zeros();
    }

    if rc_trace {
        let (_range, _, _) = cabac.get_state_extended();
        let (_byte_pos, _, _) = cabac.get_position();
        rc_eprintln!("{_rcp}_END range={} byte={}", _range, _byte_pos);
    }
    Ok(transform_skip)
}

/// Get sub-block scan order
/// For TU of size 2^log2_size, sub-blocks are arranged in a grid of size 2^(log2_size-2)
/// Returns scan coordinates and their inverse raster-to-scan mapping.
fn get_scan_sub_block(log2_size: u8, order: ScanOrder) -> (&'static [(u8, u8)], &'static [u8]) {
    // Sub-block scan tables
    // Note: The order here must match how coefficients are accessed in the decoder
    static SCAN_1X1: [(u8, u8); 1] = [(0, 0)];
    static SCAN_2X2_DIAG: [(u8, u8); 4] = [(0, 0), (0, 1), (1, 0), (1, 1)];
    // Per libde265 init_scan_h: (0,0),(1,0),(0,1),(1,1) — row by row
    static SCAN_2X2_HORIZ: [(u8, u8); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];
    // Per libde265 init_scan_d(blkSize=4): verified against C++ trace
    static SCAN_4X4_DIAG: [(u8, u8); 16] = [
        (0, 0),
        (0, 1),
        (1, 0),
        (0, 2),
        (1, 1),
        (2, 0),
        (0, 3),
        (1, 2),
        (2, 1),
        (3, 0),
        (1, 3),
        (2, 2),
        (3, 1),
        (2, 3),
        (3, 2),
        (3, 3),
    ];
    // Per libde265 init_scan_d(blkSize=8): verified against C++ trace
    static SCAN_8X8_DIAG: [(u8, u8); 64] = [
        (0, 0),
        (0, 1),
        (1, 0),
        (0, 2),
        (1, 1),
        (2, 0),
        (0, 3),
        (1, 2),
        (2, 1),
        (3, 0),
        (0, 4),
        (1, 3),
        (2, 2),
        (3, 1),
        (4, 0),
        (0, 5),
        (1, 4),
        (2, 3),
        (3, 2),
        (4, 1),
        (5, 0),
        (0, 6),
        (1, 5),
        (2, 4),
        (3, 3),
        (4, 2),
        (5, 1),
        (6, 0),
        (0, 7),
        (1, 6),
        (2, 5),
        (3, 4),
        (4, 3),
        (5, 2),
        (6, 1),
        (7, 0),
        (1, 7),
        (2, 6),
        (3, 5),
        (4, 4),
        (5, 3),
        (6, 2),
        (7, 1),
        (2, 7),
        (3, 6),
        (4, 5),
        (5, 4),
        (6, 3),
        (7, 2),
        (3, 7),
        (4, 6),
        (5, 5),
        (6, 4),
        (7, 3),
        (4, 7),
        (5, 6),
        (6, 5),
        (7, 4),
        (5, 7),
        (6, 6),
        (7, 5),
        (6, 7),
        (7, 6),
        (7, 7),
    ];

    static INVERSE_2X2_DIAG: [u8; 4] = invert_scan(&SCAN_2X2_DIAG, 2);
    static INVERSE_2X2_HORIZ: [u8; 4] = invert_scan(&SCAN_2X2_HORIZ, 2);
    static INVERSE_4X4_DIAG: [u8; 16] = invert_scan(&SCAN_4X4_DIAG, 4);
    static INVERSE_8X8_DIAG: [u8; 64] = invert_scan(&SCAN_8X8_DIAG, 8);
    match (log2_size, order) {
        (3, ScanOrder::Horizontal) => (&SCAN_2X2_HORIZ, &INVERSE_2X2_HORIZ),
        (3, _) => (&SCAN_2X2_DIAG, &INVERSE_2X2_DIAG), // identical diagonal and vertical
        // For 16x16 and larger, scan is always diagonal per H.265
        (4, _) => (&SCAN_4X4_DIAG, &INVERSE_4X4_DIAG),
        (5, _) => (&SCAN_8X8_DIAG, &INVERSE_8X8_DIAG),
        _ => (&SCAN_1X1, &[0]),
    }
}

const fn invert_scan<const N: usize>(scan: &[(u8, u8); N], width: usize) -> [u8; N] {
    let mut inverse = [0; N];
    let mut i = 0;
    while i < N {
        let (x, y) = scan[i];
        inverse[y as usize * width + x as usize] = i as u8;
        i += 1;
    }
    inverse
}

static INVERSE_SCAN_4X4: [[u8; 16]; 3] = [
    invert_scan(get_scan_4x4(ScanOrder::Diagonal), 4),
    invert_scan(get_scan_4x4(ScanOrder::Horizontal), 4),
    invert_scan(get_scan_4x4(ScanOrder::Vertical), 4),
];

#[cfg(test)]
#[test]
fn inverse_scans_cover_every_raster_position() {
    for order in [
        ScanOrder::Diagonal,
        ScanOrder::Horizontal,
        ScanOrder::Vertical,
    ] {
        for (i, &(x, y)) in get_scan_4x4(order).iter().enumerate() {
            assert_eq!(
                usize::from(INVERSE_SCAN_4X4[order as usize][usize::from(y) * 4 + usize::from(x)]),
                i
            );
        }
        for log2_size in 2..=5 {
            let width = 1usize << (log2_size - 2);
            let (forward, inverse) = get_scan_sub_block(log2_size, order);
            assert_eq!(forward.len(), width * width);
            for (i, &(x, y)) in forward.iter().enumerate() {
                assert_eq!(
                    usize::from(inverse[usize::from(y) * width + usize::from(x)]),
                    i
                );
            }
        }
    }
}

/// Decode last significant coefficient position
fn decode_last_sig_coeff_pos(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut [ContextModel],
    log2_size: u8,
    c_idx: u8,
) -> Result<(u32, u32)> {
    // Decode prefix
    let x_prefix = decode_last_sig_coeff_prefix(cabac, ctx, log2_size, c_idx, true)?;
    let y_prefix = decode_last_sig_coeff_prefix(cabac, ctx, log2_size, c_idx, false)?;

    // Decode suffix if needed
    let x = if x_prefix > 3 {
        let n_bits = (x_prefix >> 1) - 1;
        let suffix = cabac.decode_bypass_bits(n_bits as u8)?;
        ((2 + (x_prefix & 1)) << n_bits) + suffix
    } else {
        x_prefix
    };

    let y = if y_prefix > 3 {
        let n_bits = (y_prefix >> 1) - 1;
        let suffix = cabac.decode_bypass_bits(n_bits as u8)?;
        ((2 + (y_prefix & 1)) << n_bits) + suffix
    } else {
        y_prefix
    };

    Ok((x, y))
}

/// Decode last_significant_coeff prefix
fn decode_last_sig_coeff_prefix(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut [ContextModel],
    log2_size: u8,
    c_idx: u8,
    is_x: bool,
) -> Result<u32> {
    let ctx_base = if is_x {
        context::LAST_SIG_COEFF_X_PREFIX
    } else {
        context::LAST_SIG_COEFF_Y_PREFIX
    };

    // Context offset and shift based on component and size
    // Per H.265 spec (matches libde265):
    // Luma: ctxOffset = 3*(log2Size-2) + ((log2Size-1)>>2), ctxShift = (log2Size+1)>>2
    // Chroma: ctxOffset = 15, ctxShift = log2Size-2
    let (ctx_offset, ctx_shift) = if c_idx == 0 {
        // Luma
        let offset = 3 * (log2_size as usize - 2) + ((log2_size as usize - 1) >> 2);
        let shift = (log2_size + 1) >> 2;
        (offset, shift)
    } else {
        // Chroma
        (15, log2_size - 2)
    };

    let max_prefix = (log2_size << 1) - 1;

    let mut prefix = 0u32;
    while prefix < max_prefix as u32 {
        let ctx_idx = ctx_base + ctx_offset + (prefix as usize >> ctx_shift as usize);
        let bin = cabac.decode_bin(&mut ctx[ctx_idx])?;
        if bin == 0 {
            break;
        }
        prefix += 1;
    }

    Ok(prefix)
}

/// Decode coded_sub_block_flag
/// Per H.265 section 9.3.4.2.4, context depends on neighbor coded_sub_block_flags:
/// - csbfCtx = (csbf_right | csbf_below) ? 1 : 0
/// - ctx_idx = base + csbfCtx + c_idx_offset
fn decode_coded_sub_block_flag(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut [ContextModel],
    c_idx: u8,
    csbf_neighbors: u8, // bit 0 = right, bit 1 = below
) -> Result<bool> {
    // Context offset: 0-1 for luma, 2-3 for chroma
    // csbfCtx = 1 if either neighbor is coded, else 0
    let csbf_ctx = if csbf_neighbors != 0 { 1 } else { 0 };
    let ctx_idx = context::CODED_SUB_BLOCK_FLAG + csbf_ctx + if c_idx > 0 { 2 } else { 0 };
    Ok(cabac.decode_bin(&mut ctx[ctx_idx])? != 0)
}

/// Context index map for 4x4 TU sig_coeff_flag (H.265 Table 9-41)
/// Maps position (y*4 + x) to context index
static CTX_IDX_MAP_4X4: [u8; 16] = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8];

/// Calculate sig_coeff_flag context index
///
/// Per H.265 section 9.3.4.2.5, the context depends on:
/// - Position within sub-block (xP, yP)
/// - Sub-block position within TU (xS, yS)
/// - coded_sub_block_flag of neighbors (prevCsbf)
/// - Component (luma/chroma)
/// - TU size and scan order
///
/// Parameters:
/// - x_c, y_c: coefficient position within TU
/// - log2_size: TU size (2=4x4, 3=8x8, 4=16x16, 5=32x32)
/// - c_idx: component (0=Y, 1=Cb, 2=Cr)
/// - scan_idx: scan order (0=diagonal, 1=horizontal, 2=vertical)
/// - prev_csbf: coded_sub_block_flag of neighbors (bit0=right, bit1=below per H.265/libde265)
const fn calc_sig_coeff_flag_ctx(
    x_c: u8,
    y_c: u8,
    log2_size: u8,
    c_idx: u8,
    scan_idx: u8,
    prev_csbf: u8,
) -> usize {
    let sb_width = 1u8 << (log2_size - 2);

    let sig_ctx = if sb_width == 1 {
        // 4x4 TU: use lookup table
        CTX_IDX_MAP_4X4[y_c as usize * 4 + x_c as usize]
    } else if x_c == 0 && y_c == 0 {
        // DC coefficient
        0
    } else {
        // Sub-block and position within sub-block
        let x_s = x_c >> 2;
        let y_s = y_c >> 2;
        let x_p = x_c & 3;
        let y_p = y_c & 3;

        // Base context from position and neighbor flags
        // Per libde265: prevCsbf bit0=right, bit1=below
        let mut ctx = match prev_csbf {
            0 => {
                // No coded neighbors: context based on position sum
                if x_p + y_p >= 3 {
                    0
                } else if x_p + y_p > 0 {
                    1
                } else {
                    2
                }
            }
            1 => {
                // Right neighbor coded (bit0=1): context based on y position
                if y_p == 0 {
                    2
                } else if y_p == 1 {
                    1
                } else {
                    0
                }
            }
            2 => {
                // Below neighbor coded (bit1=1): context based on x position
                if x_p == 0 {
                    2
                } else if x_p == 1 {
                    1
                } else {
                    0
                }
            }
            _ => {
                // Both neighbors coded
                2
            }
        };

        if c_idx == 0 {
            // Luma
            if x_s + y_s > 0 {
                ctx += 3; // Not first sub-block
            }

            // Size-dependent offset
            if sb_width == 2 {
                // 8x8 TU
                ctx += if scan_idx == 0 { 9 } else { 15 };
            } else {
                // 16x16 or 32x32 TU
                ctx += 21;
            }
        } else {
            // Chroma
            if sb_width == 2 {
                // 8x8 TU
                ctx += 9;
            } else {
                // 16x16 or larger TU
                ctx += 12;
            }
        }

        ctx
    };

    // Final context index
    context::SIG_COEFF_FLAG + if c_idx > 0 { 27 } else { 0 } + sig_ctx as usize
}

// Indexed by transform size, component (luma/chroma), scan order,
// origin/non-origin sub-block, and coded-neighbor bits. Each row
// contains the sixteen context indices in scan order.
type SignificanceContexts = [[[[[[u8; 16]; 4]; 2]; 3]; 2]; 4];
static SIGNIFICANCE_CONTEXTS: SignificanceContexts = build_significance_contexts();

const fn build_significance_contexts() -> SignificanceContexts {
    let scans = [
        ScanOrder::Diagonal,
        ScanOrder::Horizontal,
        ScanOrder::Vertical,
    ];
    let mut table: SignificanceContexts = [[[[[[0; 16]; 4]; 2]; 3]; 2]; 4];
    let mut size = 0;
    while size < 4 {
        let mut component = 0;
        while component < 2 {
            let mut order = 0;
            while order < scans.len() {
                let scan = get_scan_4x4(scans[order]);
                let mut outside_origin = 0;
                while outside_origin < 2 {
                    // 4x4 transforms only have an origin sub-block. For
                    // larger transforms x=4 represents any non-origin
                    // block, whose exact coordinates do not affect context.
                    let block_x = if size > 0 {
                        4 * outside_origin as u8
                    } else {
                        0
                    };
                    let mut neighbors = 0;
                    while neighbors < 4 {
                        let mut position = 0;
                        while position < scan.len() {
                            let (x, y) = scan[position];
                            table[size][component][order][outside_origin][neighbors][position] =
                                calc_sig_coeff_flag_ctx(
                                    block_x + x,
                                    y,
                                    size as u8 + 2,
                                    component as u8,
                                    order as u8,
                                    neighbors as u8,
                                ) as u8;
                            position += 1;
                        }
                        neighbors += 1;
                    }
                    outside_origin += 1;
                }
                order += 1;
            }
            component += 1;
        }
        size += 1;
    }
    table
}

#[cfg(test)]
#[test]
fn significance_contexts_match_derivation_for_every_sub_block() {
    for log2_size in 2..=5 {
        let side = 1 << (log2_size - 2);
        for component in [0, 1, 2] {
            for order in [
                ScanOrder::Diagonal,
                ScanOrder::Horizontal,
                ScanOrder::Vertical,
            ] {
                for y in 0..side {
                    for x in 0..side {
                        for neighbors in 0..4 {
                            let row = &SIGNIFICANCE_CONTEXTS[(log2_size - 2) as usize]
                                [usize::from(component != 0)][order as usize]
                                [usize::from(x != 0 || y != 0)]
                                [neighbors as usize];
                            for (&actual, &(px, py)) in row.iter().zip(get_scan_4x4(order)) {
                                assert_eq!(
                                    usize::from(actual),
                                    calc_sig_coeff_flag_ctx(
                                        x * 4 + px,
                                        y * 4 + py,
                                        log2_size,
                                        component,
                                        order as u8,
                                        neighbors,
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Decode coeff_abs_level_greater1_flag
/// Per H.265 9.3.4.2.6: context index = ctxSet * 4 + min(greater1Ctx, 3)
/// Plus 16 for chroma (c_idx > 0)
fn decode_coeff_greater1_flag(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut [ContextModel],
    c_idx: u8,
    ctx_set: u8,
    greater1_ctx: u8,
) -> Result<bool> {
    let ctx_idx = context::COEFF_ABS_LEVEL_GREATER1_FLAG
        + if c_idx > 0 { 16 } else { 0 }
        + (ctx_set as usize) * 4
        + (greater1_ctx as usize).min(3);
    Ok(cabac.decode_bin(&mut ctx[ctx_idx])? != 0)
}

/// Decode coeff_abs_level_greater2_flag
/// Per H.265: context index = ctxSet + (c_idx > 0 ? 4 : 0)
fn decode_coeff_greater2_flag(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut [ContextModel],
    c_idx: u8,
    ctx_set: u8,
) -> Result<bool> {
    let ctx_idx =
        context::COEFF_ABS_LEVEL_GREATER2_FLAG + if c_idx > 0 { 4 } else { 0 } + ctx_set as usize;
    Ok(cabac.decode_bin(&mut ctx[ctx_idx])? != 0)
}

/// Decode coeff_abs_level_remaining (Golomb-Rice with adaptive rice parameter)
/// Returns (value, updated_rice_param)
fn decode_coeff_abs_level_remaining(
    cabac: &mut CabacDecoder<'_>,
    rice_param: u8,
    base_level: i16,
) -> Result<(i16, u8)> {
    // Decode prefix (unary part). HEVC limits prefix to ~20 for coefficients;
    // cap at 24 to prevent overflow in EGk while allowing valid extended values.
    let prefix = cabac.decode_bypass_ones(24)?;

    let value = if prefix <= 3 {
        // TR part only: value = (prefix << rice_param) + suffix
        let suffix = if rice_param > 0 {
            cabac.decode_bypass_bits(rice_param)?
        } else {
            0
        };
        ((prefix << rice_param) + suffix) as i16
    } else {
        // EGk part: suffix bits = prefix - 3 + rice_param
        let suffix_bits = (prefix - 3 + rice_param as u32) as u8;
        let suffix = cabac.decode_bypass_bits(suffix_bits)?;
        // value = (((1 << (prefix-3)) + 3 - 1) << rice_param) + suffix
        // With prefix max 24 and rice_param max 4: (1<<21 + 2) << 4 = ~33M, fits u32.
        let base = ((1u32 << (prefix - 3)) + 2) << rice_param;
        (base + suffix) as i16
    };

    // Update rice parameter: if baseLevel + value > 3 * (1 << rice_param), increase
    let threshold = 3 * (1 << rice_param);
    let new_rice_param = if (base_level.unsigned_abs() as u32)
        .saturating_add(value.unsigned_abs() as u32)
        > threshold
    {
        (rice_param + 1).min(4)
    } else {
        rice_param
    };

    Ok((value, new_rice_param))
}
