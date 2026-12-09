//! CABAC (Context-Adaptive Binary Arithmetic Coding) decoder
//!
//! CABAC is the entropy coding method used in HEVC. It uses arithmetic coding
//! with context models that adapt based on previously coded symbols.

use crate::error::HevcError;
use whereat::{At, at};

/// Failure of the arithmetic decoder itself.
///
/// Kept as a 1-byte enum so the per-bin hot path returns a register-sized
/// `Result<u8, CabacError>` — `At<HevcError>` is 40 bytes and returning it
/// from every `decode_bin` measured +3-4 % on a whole decode. The
/// `#[track_caller]` `From` impl below runs at the caller's `?`, so the
/// located `HevcError` records the syntax element that was being decoded
/// (`ctu.rs` / `residual.rs` / `slice.rs`), which is the more useful origin
/// anyway (#25).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CabacError {
    /// Slice data ended before the arithmetic decoder could be initialised.
    DataTooShort,
    /// `decode_egk_bypass` prefix exceeded the 32-bit limit.
    EgkPrefixTooLong,
    /// Renormalisation could not restore `range >= 256` (corrupt state).
    RenormalizationDiverged,
    /// Exp-Golomb value exceeded `u32`.
    ExpGolombOverflow,
}

impl From<CabacError> for HevcError {
    fn from(e: CabacError) -> Self {
        match e {
            CabacError::DataTooShort => HevcError::CabacError("data too short"),
            CabacError::EgkPrefixTooLong => HevcError::InvalidBitstream("EGk prefix too long"),
            CabacError::RenormalizationDiverged => {
                HevcError::CabacError("renormalization diverged")
            }
            CabacError::ExpGolombOverflow => HevcError::CabacError("exp-golomb overflow"),
        }
    }
}

impl From<CabacError> for At<HevcError> {
    #[track_caller]
    fn from(e: CabacError) -> Self {
        at!(HevcError::from(e))
    }
}

type Result<T> = core::result::Result<T, CabacError>;

/// CABAC state tables from H.265 spec Table 9-43
static LPS_TABLE: [[u8; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

/// Renormalization table
#[allow(dead_code)]
static RENORM_TABLE: [u8; 32] = [
    6, 5, 4, 4, 3, 3, 3, 3, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
];

/// State transition for MPS
const STATE_TRANS_MPS: [u8; 64] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50,
    51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 62, 63,
];

/// State transition for LPS
const STATE_TRANS_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

// Bits 0–6 select the old context. Bit 7 selects an LPS transition.
static CONTEXT_TRANSITION: [u8; 256] = {
    let mut table = [0; 256];
    let mut state = 0;
    while state < 64 {
        let mps = STATE_TRANS_MPS[state] << 1;
        let lps = (STATE_TRANS_LPS[state] << 1) | (state == 0) as u8;
        table[state * 2] = mps;
        table[state * 2 + 1] = mps ^ 1;
        table[state * 2 + 128] = lps;
        table[state * 2 + 129] = lps ^ 1;
        state += 1;
    }
    table
};

const COMBINE_BIN_TABLES: bool = cfg!(all(target_arch = "x86_64", target_os = "linux"));

#[inline(always)]
fn select_bin(is_lps: bool, lps: u32, mps: u32) -> u32 {
    if COMBINE_BIN_TABLES {
        core::hint::select_unpredictable(is_lps, lps, mps)
    } else if is_lps {
        lps
    } else {
        mps
    }
}

// Low to high bytes hold the LPS range, its normalization shift, the MPS
// transition, and the LPS transition. One lookup serves both outcomes.
static BIN_TABLE: [u32; 512] = {
    let mut table = [0; 512];
    let mut index = 0;
    while index < table.len() {
        let context = index / 4;
        let lps = LPS_TABLE[context / 2][index % 4] as u32;
        let shift = lps.leading_zeros() - 23;
        let mps_context = CONTEXT_TRANSITION[context] as u32;
        let lps_context = CONTEXT_TRANSITION[context + 128] as u32;
        table[index] = lps | (shift << 8) | (mps_context << 16) | (lps_context << 24);
        index += 1;
    }
    table
};

/// CABAC context model. The six-bit state index sits above the MPS bit.
#[derive(Clone, Copy)]
pub struct ContextModel(u8);

// A batch of up to eight bypass bins has an unscaled numerator below 131,072.
// With a range of 256 through 510, rounding the reciprocal up introduces less
// than 1 / range of error in the multiplied quotient.
static BYPASS_RECIPROCAL: [u32; 255] = {
    let mut table = [0; 255];
    let mut i = 0;
    while i < table.len() {
        table[i] = (1u64 << 32).div_ceil((i + 256) as u64) as u32;
        i += 1;
    }
    table
};

#[allow(dead_code)]
impl ContextModel {
    /// Create a new context model with initial values
    pub fn new(init_value: u8) -> Self {
        // Convert init_value to state and mps
        let slope = (init_value >> 4) as i32 * 5 - 45;
        let offset = ((init_value & 15) << 3) as i32 - 16;
        let qp = 26; // Default QP for initialization

        let init_state = ((slope * (qp - 16)) >> 4) + offset;
        let init_state = init_state.clamp(1, 126);

        let (state, mps) = if init_state >= 64 {
            ((init_state - 64) as u8, 1)
        } else {
            ((63 - init_state) as u8, 0)
        };

        Self((state << 1) | mps)
    }

    /// Get the current context state and MPS
    pub fn get_state(&self) -> (u8, u8) {
        (self.0 >> 1, self.0 & 1)
    }

    /// Initialize context for a given slice QP
    /// Per H.265 Table 9-5: preCtxState = Clip3(1,126, ((m * Clip3(0,51,SliceQPY))>>4) + n)
    pub fn init(&mut self, init_value: u8, slice_qp: i32) {
        let slope_idx = (init_value >> 4) as i32;
        let offset_idx = (init_value & 15) as i32;
        let m = slope_idx * 5 - 45;
        let n = (offset_idx << 3) - 16;

        let init_state = ((m * slice_qp.clamp(0, 51)) >> 4) + n;
        let init_state = init_state.clamp(1, 126);

        self.0 = if init_state >= 64 {
            ((init_state - 64) as u8) << 1 | 1
        } else {
            ((63 - init_state) as u8) << 1
        };
    }
}

/// Per-bin trace counter (reset per frame, trace when > 0)
#[cfg(feature = "std")]
pub static BIN_TRACE_COUNTER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Per-bin trace limit (0 = disabled)
#[cfg(feature = "std")]
pub static BIN_TRACE_LIMIT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// CABAC decoder (libde265-compatible implementation)
///
/// This uses the same byte-at-a-time approach as libde265, with a 32-bit value
/// register and scaled comparisons for bypass decoding.
pub struct CabacDecoder<'a> {
    /// Input data
    data: &'a [u8],
    /// Current byte position
    byte_pos: usize,
    /// Range register (9 bits, 256-510)
    range: u32,
    /// Value register (holds ~16 bits of precision)
    value: u32,
    /// Bits needed before next byte read (negative means bits available)
    bits_needed: i32,
    /// Count of synthetic zero-bytes fed after the real bitstream was exhausted.
    /// A conformant slice's `end_of_slice_segment_flag` terminates decoding
    /// before the data runs out (reference decoders only ever pad a few bytes
    /// for the final renorm look-ahead). A malformed/truncated slice that
    /// declares a huge picture keeps decoding garbage residuals past the end;
    /// this counter lets the CTU loop detect that and bail with a decode error
    /// instead of grinding through ~1M CTUs of fabricated data (fuzz #34).
    overread_bytes: u32,
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
struct WideContextState {
    value: u32,
    range: u32,
    input: usize,
    bits_until_load: i32,
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
impl WideContextState {
    #[inline(always)]
    fn refill(&mut self, data: &[u8]) {
        if self.bits_until_load >= 0 {
            let next = if let Some(pair) = data.get(self.input..self.input + 2) {
                u16::from_be_bytes([pair[0], pair[1]])
            } else {
                u16::from(data.get(self.input).copied().unwrap_or(0)) << 8
            };
            self.value |= u32::from(next) << (8 + self.bits_until_load);
            self.input += 2;
            self.bits_until_load -= 16;
        }
    }

    /// A sub-block has at most sixteen sign bins, so one refill suffices.
    #[inline(always)]
    fn decode_bypass_bits(&mut self, data: &[u8], count: u8) -> u32 {
        if count == 0 {
            return 0;
        }
        let reciprocal = BYPASS_RECIPROCAL[(self.range - 256) as usize];
        let mut expanded = u64::from(self.value) << count;
        self.bits_until_load += i32::from(count);
        if self.bits_until_load >= 0 {
            let next = if let Some(pair) = data.get(self.input..self.input + 2) {
                u16::from_be_bytes([pair[0], pair[1]])
            } else {
                u16::from(data.get(self.input).copied().unwrap_or(0)) << 8
            };
            expanded |= u64::from(next) << (8 + self.bits_until_load);
            self.input += 2;
            self.bits_until_load -= 16;
        }
        let numerator = (expanded >> 23) as u32;
        let estimated = ((u64::from(numerator) * u64::from(reciprocal)) >> 32) as u32;
        // A rounded-up reciprocal can overestimate by one for this wider batch.
        let bins = estimated - u32::from(estimated * self.range > numerator);
        self.value = (expanded as u32).wrapping_sub(bins.wrapping_mul(self.range << 23));
        bins
    }

    #[inline(always)]
    fn decode(&mut self, data: &[u8], context: &mut ContextModel) -> u8 {
        let mut value = self.value;
        let mut range = self.range;
        let packed = context.0;
        let q_range_idx = (range >> 6) & 3;
        let combined = BIN_TABLE[((usize::from(packed) & 127) << 2) | q_range_idx as usize];
        let lps = combined & 255;
        let mps = range - lps;
        let boundary = mps << 23;
        let is_lps = value >= boundary;
        range = select_bin(is_lps, lps, mps);
        value = select_bin(is_lps, value.wrapping_sub(boundary), value);
        context.0 = select_bin(is_lps, combined >> 24, combined >> 16) as u8;
        let shift = select_bin(is_lps, (combined >> 8) & 255, u32::from(mps < 256));
        range <<= shift;
        self.value = value << shift;
        self.range = range;
        self.bits_until_load += shift as i32;
        self.refill(data);
        (packed & 1) ^ u8::from(is_lps)
    }
}

#[allow(dead_code)]
impl<'a> CabacDecoder<'a> {
    /// Get current CABAC state (range, offset) for debugging
    /// Note: returns (range, value >> 7) for compatibility with old debugging
    pub fn get_state(&self) -> (u16, u16) {
        (self.range as u16, (self.value >> 7) as u16)
    }

    /// Get extended CABAC state including bits_needed
    pub fn get_state_extended(&self) -> (u32, u32, i32) {
        (self.range, self.value, self.bits_needed)
    }

    /// Get current bitstream position for debugging
    pub fn get_position(&self) -> (usize, usize, u32) {
        (self.byte_pos, self.data.len(), self.byte_pos as u32 * 8)
    }

    /// True once the decoder has fabricated more zero-bytes past the end of its
    /// data than the data itself contained (plus a small slack for the final
    /// renorm look-ahead a conformant stream legitimately performs).
    ///
    /// A valid slice terminates via `end_of_slice_segment_flag` before its CABAC
    /// data runs out, so this never trips on conformant input; it only fires for
    /// a truncated / over-declaring slice that keeps decoding past the end.
    pub fn overread_past_data(&self) -> bool {
        // `data.len()` is the slice (or substream) byte length. Fabricating more
        // than that many zero-bytes means we have produced more output than the
        // entire (sub)stream could legitimately encode.
        let slack = self.data.len().saturating_add(256);
        self.overread_bytes as usize > slack
    }

    /// Access the raw underlying data slice (for PCM sample reading)
    pub fn raw_data(&self) -> &'a [u8] {
        self.data
    }

    /// Create a new CABAC decoder
    pub fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() < 2 {
            return Err(CabacError::DataTooShort);
        }

        let mut decoder = Self {
            data,
            byte_pos: 0,
            range: 510,
            value: 0,
            bits_needed: 8,
            overread_bytes: 0,
        };

        // Initialize value (matching libde265 exactly)
        decoder.bits_needed = -8;
        if decoder.byte_pos < decoder.data.len() {
            decoder.value = decoder.data[decoder.byte_pos] as u32;
            decoder.byte_pos += 1;
        }
        decoder.value <<= 8;
        decoder.bits_needed = 0;
        if decoder.byte_pos < decoder.data.len() {
            decoder.value |= decoder.data[decoder.byte_pos] as u32;
            decoder.byte_pos += 1;
            decoder.bits_needed = -8;
        }

        Ok(decoder)
    }

    /// Seek to a specific byte position in the data (for WPP substream boundaries)
    pub fn seek_to(&mut self, byte_pos: usize) {
        self.byte_pos = byte_pos.min(self.data.len());
        // A seek begins reading a fresh substream (tile/WPP entry point), so the
        // past-end over-read budget restarts here.
        self.overread_bytes = 0;
    }

    /// Reinitialize CABAC decoder at current bitstream position (byte alignment).
    /// Used for WPP substream boundaries and tile boundaries.
    /// Equivalent to libde265's init_CABAC_decoder_2().
    pub fn reinit(&mut self) {
        self.range = 510;
        self.bits_needed = 8;
        self.value = 0;
        // Fresh substream restart — reset the past-end over-read budget.
        self.overread_bytes = 0;

        let remaining = self.data.len() - self.byte_pos;
        if remaining > 0 {
            self.value = (self.data[self.byte_pos] as u32) << 8;
            self.byte_pos += 1;
            self.bits_needed -= 8;
        }
        if remaining > 1 {
            self.value |= self.data[self.byte_pos] as u32;
            self.byte_pos += 1;
            self.bits_needed -= 8;
        }
    }

    /// Decode a single bin using context model
    pub fn decode_bin(&mut self, ctx: &mut ContextModel) -> Result<u8> {
        let packed = ctx.0;
        let q_range_idx = (self.range >> 6) & 3;
        let combined = if COMBINE_BIN_TABLES {
            BIN_TABLE[((usize::from(packed) & 127) << 2) | q_range_idx as usize]
        } else {
            0
        };
        let lps_range = if COMBINE_BIN_TABLES {
            combined & 255
        } else {
            u32::from(LPS_TABLE[usize::from((packed >> 1) & 63)][q_range_idx as usize])
        };
        let mps_range = self.range - lps_range;
        let scaled_range = mps_range << 7;

        let use_local_registers = COMBINE_BIN_TABLES
            || cfg!(any(
                target_arch = "wasm32",
                all(target_arch = "aarch64", target_vendor = "apple"),
                all(target_arch = "x86_64", target_os = "windows"),
            ));
        let is_lps = self.value >= scaled_range;
        let range = select_bin(is_lps, lps_range, mps_range);
        let value = if use_local_registers {
            select_bin(is_lps, self.value.wrapping_sub(scaled_range), self.value)
        } else {
            self.range = range;
            if is_lps {
                self.value -= scaled_range;
            }
            self.value
        };
        let bin_val = (packed & 1) ^ u8::from(is_lps);
        ctx.0 = if COMBINE_BIN_TABLES {
            select_bin(is_lps, combined >> 24, combined >> 16) as u8
        } else {
            CONTEXT_TRANSITION[usize::from(packed | (u8::from(is_lps) << 7))]
        };

        if use_local_registers && range != 0 {
            // Normalize into locals so the common path writes each register once.
            let shift = if COMBINE_BIN_TABLES {
                let mps_shift = if mps_range >= 128 {
                    u32::from(mps_range < 256)
                } else {
                    mps_range.leading_zeros().saturating_sub(23)
                };
                select_bin(is_lps, (combined >> 8) & 255, mps_shift)
            } else {
                range.leading_zeros().saturating_sub(23)
            };
            let shifted = value << shift;
            self.range = range << shift;
            let needed = self.bits_needed + shift as i32;
            self.value = if needed < 0 {
                self.bits_needed = needed;
                shifted
            } else if shift != 0 {
                // A substream without any initial bits refills at its first shift.
                self.refill_value(shifted, needed.min(shift as i32 - 1))
            } else {
                shifted
            };
        } else if use_local_registers {
            self.range = range;
            self.value = value;
            return Err(CabacError::RenormalizationDiverged);
        } else {
            self.renormalize()?;
        }

        #[cfg(feature = "std")]
        if BIN_TRACE_LIMIT.load(core::sync::atomic::Ordering::Relaxed) > 0 {
            self.trace_context_bin(packed, bin_val);
        }

        Ok(bin_val)
    }

    #[cfg(feature = "std")]
    #[cfg_attr(all(target_arch = "x86_64", target_os = "linux"), cold)]
    #[cfg_attr(all(target_arch = "x86_64", target_os = "linux"), inline(never))]
    #[cfg_attr(not(all(target_arch = "x86_64", target_os = "linux")), inline(always))]
    fn trace_context_bin(&self, packed: u8, bin: u8) {
        use core::sync::atomic::Ordering::Relaxed;
        let count = BIN_TRACE_COUNTER.fetch_add(1, Relaxed);
        if count < BIN_TRACE_LIMIT.load(Relaxed) {
            // Log the post-decode range and value to match dec265.
            eprintln!(
                "B{} c r={} v={} s={} m={} b={} bp={} bn={}",
                count,
                self.range,
                self.value,
                packed >> 1,
                packed & 1,
                bin,
                self.byte_pos,
                self.bits_needed
            );
        }
    }

    /// Decode a short sequence of context flags in reverse order.
    /// The first supplied context index corresponds to the low bit of the result.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[inline(never)]
    pub(super) fn decode_context_mask(
        &mut self,
        contexts: &mut [ContextModel],
        indices: &[u8],
    ) -> Result<u16> {
        debug_assert!(indices.len() <= 16);
        if !Self::bin_trace_enabled()
            && let Some(mask) =
                self.decode_context_mask_wide::<false>(contexts, indices, indices.len())
        {
            return Ok(mask);
        }
        let mut mask = 0u16;
        for &index in indices.iter().rev() {
            mask = (mask << 1) | u16::from(self.decode_bin(&mut contexts[usize::from(index)])?);
        }
        Ok(mask)
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[inline(never)]
    pub(super) fn try_decode_greater_one_flags(
        &mut self,
        contexts: &mut [ContextModel; 4],
        count: usize,
    ) -> Option<u16> {
        if Self::bin_trace_enabled() {
            return None;
        }
        debug_assert!((1..=8).contains(&count));
        self.decode_context_mask_wide::<true>(contexts, &[], count)
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[inline]
    fn decode_context_mask_wide<const GREATER_ONE: bool>(
        &mut self,
        contexts: &mut [ContextModel],
        indices: &[u8],
        count: usize,
    ) -> Option<u16> {
        let mut wide = self.begin_wide()?;
        let mut mask = 0u16;
        let mut greater_one_context = 1usize;
        for position in (0..count).rev() {
            let index = if GREATER_ONE {
                greater_one_context
            } else {
                usize::from(indices[position])
            };
            let bit = wide.decode(self.data, &mut contexts[index]);
            if GREATER_ONE {
                let advance = [0, 2, 3, 3][greater_one_context];
                greater_one_context = if bit == 0 { advance } else { 0 };
            }
            mask = (mask << 1) | u16::from(bit);
        }
        self.finish_wide(wide);
        Some(mask)
    }

    /// Decode a sub-block's significance and coefficient-level flags from
    /// one wide CABAC interval. Bit zero is DC in the significance mask and
    /// the first flag in the greater-one mask. The sign mask reserves its
    /// lowest bit for the inferred sign when sign hiding applies.
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(super) fn try_decode_residual_flags(
        &mut self,
        contexts: &mut [ContextModel],
        significance: &[u8],
        known_last: bool,
        infer_dc: bool,
        greater_one_base: usize,
        greater_two_index: usize,
        sign_hiding_allowed: bool,
    ) -> Option<(u16, u16, bool, u32)> {
        if Self::bin_trace_enabled() {
            return None;
        }
        let mut wide = self.begin_wide()?;
        // The known last coefficient sits directly after this sub-block's
        // coded flags and consumes no bin.
        let mut significant = u16::from(known_last);
        let mut count = u8::from(known_last);
        for &index in significance[1..].iter().rev() {
            let bit = wide.decode(self.data, &mut contexts[usize::from(index)]);
            significant = (significant << 1) | u16::from(bit);
            count += bit;
        }
        let dc = if infer_dc && significant == 0 {
            1
        } else {
            wide.decode(self.data, &mut contexts[usize::from(significance[0])])
        };
        significant = (significant << 1) | u16::from(dc);

        let significant_count = count + dc;
        let count = significant_count.min(8);
        let mut greater_one = 0u16;
        let mut index = 1usize;
        for position in 0..count {
            let bit = wide.decode(self.data, &mut contexts[greater_one_base + index]);
            if bit != 0 {
                greater_one |= 1 << position;
                let mut common = contexts[greater_one_base];
                for remaining in position + 1..count {
                    let bit = wide.decode(self.data, &mut common);
                    greater_one |= u16::from(bit) << remaining;
                }
                contexts[greater_one_base] = common;
                break;
            }
            index = (index + 1).min(3);
        }
        let greater_two =
            greater_one != 0 && wide.decode(self.data, &mut contexts[greater_two_index]) != 0;
        // First-to-last span is 15 minus unused bits at both ends.
        let hidden =
            sign_hiding_allowed && significant.leading_zeros() + significant.trailing_zeros() < 12;
        let signs = wide.decode_bypass_bits(self.data, significant_count - u8::from(hidden))
            << u32::from(hidden);
        self.finish_wide(wide);
        Some((significant, greater_one, greater_two, signs))
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[inline(always)]
    fn begin_wide(&self) -> Option<WideContextState> {
        // Shift future bits into otherwise unused low positions. In the
        // regular register these positions are zero until the next byte is
        // logically consumed, and the decision boundary is aligned to 128.
        let bits = self.bits_needed;
        if !(-8..=-1).contains(&bits)
            || !(256..=510).contains(&self.range)
            || self.value >= self.range << 7
            || self.value & ((1 << (8 + bits)) - 1) != 0
        {
            return None;
        }
        let mut input = self.byte_pos;
        let prefix: [u8; 2] = self.data.get(input..input + 2)?.try_into().ok()?;
        let value = (self.value << 16) | (u32::from(u16::from_be_bytes(prefix)) << (8 + bits));
        input += 2;
        let range = self.range;
        let bits_until_load = bits - 16;
        Some(WideContextState {
            value,
            range,
            input,
            bits_until_load,
        })
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[inline(always)]
    fn finish_wide(&mut self, wide: WideContextState) {
        let WideContextState {
            value,
            range,
            input,
            bits_until_load,
        } = wide;
        // The wide countdown has accounted for each two-byte refill. Add
        // those bytes back to recover the logical count at the group end.
        let logical_bits = bits_until_load + 8 * (input - self.byte_pos) as i32;
        let bytes_read = ((logical_bits + 8) >> 3) as usize;
        let actual_bytes = bytes_read.min(self.data.len() - self.byte_pos);
        let bits_needed = logical_bits - 8 * bytes_read as i32;
        self.byte_pos += actual_bytes;
        self.overread_bytes = self
            .overread_bytes
            .saturating_add((bytes_read - actual_bytes) as u32);
        self.value = (value >> 16) & (u32::MAX << (8 + bits_needed));
        self.range = range;
        self.bits_needed = bits_needed;
    }

    #[inline(never)]
    fn refill_value(&mut self, mut value: u32, needed: i32) -> u32 {
        if let Some(&byte) = self.data.get(self.byte_pos) {
            value |= u32::from(byte) << needed;
            self.byte_pos += 1;
        } else {
            self.overread_bytes = self.overread_bytes.saturating_add(1);
        }
        self.bits_needed = needed - 8;
        value
    }

    /// Decode a bypass bin (equal probability).
    #[inline]
    pub fn decode_bypass(&mut self) -> Result<u8> {
        let bin = self.decode_bypass_bin();
        if Self::bin_trace_enabled() {
            #[cfg(feature = "std")]
            self.trace_bypass_bin(bin);
        }
        Ok(bin)
    }

    #[inline]
    fn decode_bypass_bin(&mut self) -> u8 {
        self.value <<= 1;
        self.bits_needed += 1;

        if self.bits_needed >= 0 {
            self.bits_needed = -8;
            if let Some(&byte) = self.data.get(self.byte_pos) {
                self.value |= u32::from(byte);
                self.byte_pos += 1;
            } else {
                self.overread_bytes = self.overread_bytes.saturating_add(1);
            }
        }

        let scaled_range = self.range << 7;
        let is_one = self.value >= scaled_range;
        self.value -= if is_one { scaled_range } else { 0 };
        u8::from(is_one)
    }

    #[inline]
    fn bin_trace_enabled() -> bool {
        #[cfg(feature = "std")]
        return BIN_TRACE_LIMIT.load(core::sync::atomic::Ordering::Relaxed) > 0;
        #[cfg(not(feature = "std"))]
        false
    }

    #[cfg(feature = "std")]
    #[cold]
    fn trace_bypass_bin(&self, bin: u8) {
        use core::sync::atomic::Ordering::Relaxed;
        let count = BIN_TRACE_COUNTER.fetch_add(1, Relaxed);
        if count < BIN_TRACE_LIMIT.load(Relaxed) {
            eprintln!(
                "B{} x r={} b={} bp={} v={} bn={}",
                count, self.range, bin, self.byte_pos, self.value, self.bits_needed
            );
        }
    }

    /// How many bits can be decoded before the next byte refill?
    #[inline]
    fn bypass_run(&self, limit: u8) -> u8 {
        ((-1 - self.bits_needed).clamp(0, 7) as u8).min(limit)
    }

    /// Preview bypass bins from the current byte. The quotient gives the bins
    /// and its remainder is the next value register. An invalid interval can
    /// occur on malformed input, which must use the single-bin progression.
    #[inline]
    fn peek_bypass(&self, n: u8) -> Option<u32> {
        let reciprocal = *BYPASS_RECIPROCAL.get(self.range.wrapping_sub(256) as usize)?;
        if self.value >= self.range << 7 {
            return None;
        }
        let numerator = (self.value << n) >> 7;
        Some(((u64::from(numerator) * u64::from(reciprocal)) >> 32) as u32)
    }

    #[inline]
    fn consume_bypass(&mut self, n: u8, bins: u32) {
        self.value = (self.value << n) - bins * (self.range << 7);
        self.bits_needed += i32::from(n);
    }

    /// Decode multiple bypass bins, most significant bit first.
    pub fn decode_bypass_bits(&mut self, mut n: u8) -> Result<u32> {
        let mut bins = 0u32;
        if Self::bin_trace_enabled() {
            for _ in 0..n {
                bins = (bins << 1) | u32::from(self.decode_bypass()?);
            }
            return Ok(bins);
        }
        if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            // A batch of up to eight bins crosses at most one byte refill.
            // Renormalized interval subtractions are above the incoming byte.
            if n >= 3
                && let Some(&reciprocal) =
                    BYPASS_RECIPROCAL.get(self.range.wrapping_sub(256) as usize)
            {
                let threshold = self.range << 7;
                while n >= 3 && self.value < threshold && (-8..=-1).contains(&self.bits_needed) {
                    let run = n.min(8);
                    let mut needed = self.bits_needed + i32::from(run);
                    let mut value = self.value << run;
                    if needed >= 0 {
                        if let Some(&byte) = self.data.get(self.byte_pos) {
                            value |= u32::from(byte) << needed;
                            self.byte_pos += 1;
                        } else {
                            self.overread_bytes = self.overread_bytes.saturating_add(1);
                        }
                        needed -= 8;
                    }
                    let numerator = value >> 7;
                    let quotient = ((u64::from(numerator) * u64::from(reciprocal)) >> 32) as u32;
                    // A malformed state can still cross the range at refill.
                    let chunk = quotient.min((1 << run) - 1);
                    self.value = value - chunk * threshold;
                    self.bits_needed = needed;
                    bins = (bins << run) | chunk;
                    n -= run;
                }
            }
        } else {
            while n >= 3 {
                let run = self.bypass_run(n);
                if run >= 3
                    && let Some(bits) = self.peek_bypass(run)
                {
                    bins = (bins << run) | bits;
                    self.consume_bypass(run, bits);
                    n -= run;
                } else {
                    bins = (bins << 1) | u32::from(self.decode_bypass_bin());
                    n -= 1;
                }
            }
        }
        for _ in 0..n {
            bins = (bins << 1) | u32::from(self.decode_bypass_bin());
        }
        Ok(bins)
    }

    /// Decode a truncated unary prefix. Always read the bin after max_ones
    /// ones, matching the coefficient-level parser's bounded read.
    pub fn decode_bypass_ones(&mut self, max_ones: u8) -> Result<u32> {
        let mut ones = 0u32;
        if Self::bin_trace_enabled() {
            while self.decode_bypass()? != 0 && ones < u32::from(max_ones) {
                ones += 1;
            }
            return Ok(ones);
        }

        // A zero prefix is common, so check the first bin without a preview.
        if self.decode_bypass_bin() == 0 || max_ones == 0 {
            return Ok(0);
        }
        ones += 1;
        let mut left = max_ones;
        while left != 0 {
            let run = self.bypass_run(left);
            if run >= 3
                && let Some(bits) = self.peek_bypass(run)
            {
                let leading = ((bits << (32 - run)).leading_ones() as u8).min(run);
                let consumed = (leading + 1).min(run);
                self.consume_bypass(consumed, bits >> (run - consumed));
                ones += u32::from(leading);
                if leading < run {
                    break;
                }
                left -= consumed;
            } else {
                if self.decode_bypass_bin() == 0 {
                    break;
                }
                ones += 1;
                left -= 1;
            }
        }
        Ok(ones.min(u32::from(max_ones)))
    }

    /// Decode Exp-Golomb coded value (EGk) using bypass bins
    pub fn decode_egk_bypass(&mut self, k: u8) -> Result<u32> {
        let mut base = 0u32;
        let mut n = k;
        loop {
            let bit = self.decode_bypass()?;
            if bit == 0 {
                break;
            }
            if n >= 31 {
                return Err(CabacError::EgkPrefixTooLong);
            }
            base += 1 << n;
            n += 1;
            if n >= k + 32 {
                return Err(CabacError::EgkPrefixTooLong);
            }
        }
        let suffix = self.decode_bypass_bits(n)?;
        Ok(base + suffix)
    }

    /// Decode a terminate bin (end of slice check)
    pub fn decode_terminate(&mut self) -> Result<u8> {
        self.range -= 2;

        let scaled_range = self.range << 7;
        if self.value >= scaled_range {
            Ok(1)
        } else {
            self.renormalize()?;
            Ok(0)
        }
    }

    /// Renormalize the range and reload at most one byte.
    #[inline]
    fn renormalize(&mut self) -> Result<()> {
        if self.range >= 256 {
            return Ok(());
        }
        if self.range == 0 {
            return Err(CabacError::RenormalizationDiverged);
        }

        let shift = self.range.leading_zeros() - 23;
        self.range <<= shift;
        self.value <<= shift;

        // An incomplete substream can begin with no bits available. Its first
        // shift triggers a refill, just as in the single-bit loop.
        self.bits_needed = self.bits_needed.min(-1) + shift as i32;
        if self.bits_needed >= 0 {
            if let Some(&byte) = self.data.get(self.byte_pos) {
                self.value |= u32::from(byte) << self.bits_needed;
                self.byte_pos += 1;
            } else {
                self.overread_bytes = self.overread_bytes.saturating_add(1);
            }
            self.bits_needed -= 8;
        }
        Ok(())
    }

    /// Decode unsigned Exp-Golomb code using bypass bins
    pub fn decode_eg(&mut self, k: u8) -> Result<u32> {
        // Count leading zeros
        let mut n = 0;
        while self.decode_bypass()? != 0 {
            n += 1;
            if n > 31 {
                return Err(CabacError::ExpGolombOverflow);
            }
        }

        let mut value = 0u32;
        for _ in 0..(n + k) {
            value = (value << 1) | self.decode_bypass()? as u32;
        }

        Ok((1 << n) - 1 + value)
    }
}

/// Context indices for various syntax elements
#[allow(dead_code)]
pub mod context {
    /// Split CU flag contexts
    pub const SPLIT_CU_FLAG: usize = 0;
    /// CU transquant bypass flag
    pub const CU_TRANSQUANT_BYPASS_FLAG: usize = 3;
    /// CU skip flag
    pub const CU_SKIP_FLAG: usize = 4;
    /// Palette mode flag
    pub const PALETTE_MODE_FLAG: usize = 7;
    /// Pred mode flag
    pub const PRED_MODE_FLAG: usize = 8;
    /// Part mode contexts
    pub const PART_MODE: usize = 9;
    /// Prev intra luma pred flag
    pub const PREV_INTRA_LUMA_PRED_FLAG: usize = 13;
    /// Intra chroma pred mode
    pub const INTRA_CHROMA_PRED_MODE: usize = 14;
    /// Inter pred IDC
    pub const INTER_PRED_IDC: usize = 15;
    /// Merge flag
    pub const MERGE_FLAG: usize = 20;
    /// Merge IDX
    pub const MERGE_IDX: usize = 21;
    /// MVP L0/L1 flag
    pub const MVP_LX_FLAG: usize = 22;
    /// Ref IDX
    pub const REF_IDX: usize = 23;
    /// Abs MVD greater 0 flag
    pub const ABS_MVD_GREATER0_FLAG: usize = 25;
    /// Abs MVD greater 1 flag
    pub const ABS_MVD_GREATER1_FLAG: usize = 27;
    /// Split transform flag
    pub const SPLIT_TRANSFORM_FLAG: usize = 28;
    /// CBF luma
    pub const CBF_LUMA: usize = 31;
    /// CBF cb/cr
    pub const CBF_CBCR: usize = 33;
    /// Transform skip flag
    pub const TRANSFORM_SKIP_FLAG: usize = 38;
    /// Last sig coeff X prefix
    pub const LAST_SIG_COEFF_X_PREFIX: usize = 40;
    /// Last sig coeff Y prefix
    pub const LAST_SIG_COEFF_Y_PREFIX: usize = 58;
    /// Coded sub block flag
    pub const CODED_SUB_BLOCK_FLAG: usize = 76;
    /// Sig coeff flag
    pub const SIG_COEFF_FLAG: usize = 80;
    /// Coeff abs level greater 1 flag
    pub const COEFF_ABS_LEVEL_GREATER1_FLAG: usize = 124;
    /// Coeff abs level greater 2 flag
    pub const COEFF_ABS_LEVEL_GREATER2_FLAG: usize = 148;
    /// SAO merge flag
    pub const SAO_MERGE_FLAG: usize = 154;
    /// SAO type IDX
    pub const SAO_TYPE_IDX: usize = 155;
    /// CU QP delta abs
    pub const CU_QP_DELTA_ABS: usize = 156;
    /// CU chroma QP offset flag
    pub const CU_CHROMA_QP_OFFSET_FLAG: usize = 158;
    /// CU chroma QP offset IDX
    pub const CU_CHROMA_QP_OFFSET_IDX: usize = 159;
    /// Log2 res scale abs plus 1
    pub const LOG2_RES_SCALE_ABS_PLUS1: usize = 160;
    /// Res scale sign flag
    pub const RES_SCALE_SIGN_FLAG: usize = 168;
    /// Total number of contexts
    pub const NUM_CONTEXTS: usize = 170;
}

/// Initial context values from H.265 spec
pub static INIT_VALUES: [u8; context::NUM_CONTEXTS] = [
    // SPLIT_CU_FLAG (3)
    139, 141, 157, // CU_TRANSQUANT_BYPASS_FLAG (1)
    154, // CU_SKIP_FLAG (3)
    197, 185, 201, // PALETTE_MODE_FLAG (1)
    154, // PRED_MODE_FLAG (1)
    149, // PART_MODE (4)
    184, 154, 139, 154, // PREV_INTRA_LUMA_PRED_FLAG (1)
    184, // INTRA_CHROMA_PRED_MODE (1)
    63,  // INTER_PRED_IDC (5)
    95, 79, 63, 31, 31,  // MERGE_FLAG (1)
    110, // MERGE_IDX (1)
    122, // MVP_LX_FLAG (1)
    168, // REF_IDX (2)
    153, 153, // ABS_MVD_GREATER0_FLAG (2)
    140, 198, // ABS_MVD_GREATER1_FLAG (1)
    140, // SPLIT_TRANSFORM_FLAG (3)
    153, 138, 138, // CBF_LUMA (2)
    111, 141, // CBF_CBCR (5)
    94, 138, 182, 154, 154, // TRANSFORM_SKIP_FLAG (2)
    139, 139, // LAST_SIG_COEFF_X_PREFIX (18)
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
    // LAST_SIG_COEFF_Y_PREFIX (18)
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
    // CODED_SUB_BLOCK_FLAG (4)
    91, 171, 134, 141, // SIG_COEFF_FLAG (44)
    111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179,
    153, 125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152, 136, 153, 136, 139,
    111, 136, 139, 111, 155, 154, // COEFF_ABS_LEVEL_GREATER1_FLAG (24)
    140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122, 152, 140, 179, 166,
    182, 140, 227, 122, 197, // COEFF_ABS_LEVEL_GREATER2_FLAG (6)
    138, 153, 136, 167, 152, 152, // SAO_MERGE_FLAG (1)
    153, // SAO_TYPE_IDX (1)
    200, // CU_QP_DELTA_ABS (2)
    154, 154, // CU_CHROMA_QP_OFFSET_FLAG (1)
    154, // CU_CHROMA_QP_OFFSET_IDX (1)
    154, // LOG2_RES_SCALE_ABS_PLUS1 (8)
    154, 154, 154, 154, 154, 154, 154, 154, // RES_SCALE_SIGN_FLAG (2)
    154, 154,
];

/// Initial context values for P-slice (initType=1) from H.265 spec / libde265
///
/// Used for: P-slice with cabac_init_flag=0, or B-slice with cabac_init_flag=1
#[allow(dead_code)]
pub static INIT_VALUES_P: [u8; context::NUM_CONTEXTS] = [
    // SPLIT_CU_FLAG (3)
    107, 139, 126, // CU_TRANSQUANT_BYPASS_FLAG (1)
    154, // CU_SKIP_FLAG (3)
    197, 185, 201, // PALETTE_MODE_FLAG (1)
    154, // PRED_MODE_FLAG (1)
    149, // PART_MODE (4)
    154, 139, 154, 154, // PREV_INTRA_LUMA_PRED_FLAG (1)
    154, // INTRA_CHROMA_PRED_MODE (1)
    152, // INTER_PRED_IDC (5)
    95, 79, 63, 31, 31,  // MERGE_FLAG (1)
    110, // MERGE_IDX (1)
    122, // MVP_LX_FLAG (1)
    168, // REF_IDX (2)
    153, 153, // ABS_MVD_GREATER01_FLAG (2) — [0]=greater0, [1]=greater1
    140, 198, // RQT_ROOT_CBF (1) — repurposed from old ABS_MVD_GREATER1_FLAG slot
    79,  // SPLIT_TRANSFORM_FLAG (3)
    124, 138, 94, // CBF_LUMA (2)
    153, 111, // CBF_CBCR (5) — 4 from cbf_chroma + 1 default
    149, 107, 167, 154, 154, // TRANSFORM_SKIP_FLAG (2)
    139, 139, // LAST_SIG_COEFF_X_PREFIX (18)
    125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108,
    // LAST_SIG_COEFF_Y_PREFIX (18)
    125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108,
    // CODED_SUB_BLOCK_FLAG (4)
    121, 140, 61, 154, // SIG_COEFF_FLAG (42 + 2 skipmode = 44)
    155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136,
    153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 123, 123, 107, 121, 107, 121, 167, 151, 183,
    140, 151, 183, 140, 140, 140, // COEFF_ABS_LEVEL_GREATER1_FLAG (24)
    154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 137, 169, 194, 166,
    167, 154, 167, 137, 182, // COEFF_ABS_LEVEL_GREATER2_FLAG (6)
    107, 167, 91, 122, 107, 167, // SAO_MERGE_FLAG (1)
    153, // SAO_TYPE_IDX (1)
    185, // CU_QP_DELTA_ABS (2)
    154, 154, // CU_CHROMA_QP_OFFSET_FLAG (1)
    154, // CU_CHROMA_QP_OFFSET_IDX (1)
    154, // LOG2_RES_SCALE_ABS_PLUS1 (8)
    154, 154, 154, 154, 154, 154, 154, 154, // RES_SCALE_SIGN_FLAG (2)
    154, 154,
];

/// Initial context values for B-slice (initType=2) from H.265 spec / libde265
///
/// Used for: B-slice with cabac_init_flag=0, or P-slice with cabac_init_flag=1
#[allow(dead_code)]
pub static INIT_VALUES_B: [u8; context::NUM_CONTEXTS] = [
    // SPLIT_CU_FLAG (3)
    107, 139, 126, // CU_TRANSQUANT_BYPASS_FLAG (1)
    154, // CU_SKIP_FLAG (3)
    197, 185, 201, // PALETTE_MODE_FLAG (1)
    154, // PRED_MODE_FLAG (1)
    134, // PART_MODE (4)
    154, 139, 154, 154, // PREV_INTRA_LUMA_PRED_FLAG (1)
    183, // INTRA_CHROMA_PRED_MODE (1)
    152, // INTER_PRED_IDC (5)
    95, 79, 63, 31, 31,  // MERGE_FLAG (1)
    154, // MERGE_IDX (1)
    137, // MVP_LX_FLAG (1)
    168, // REF_IDX (2)
    153, 153, // ABS_MVD_GREATER01_FLAG (2) — [0]=greater0, [1]=greater1
    169, 198, // RQT_ROOT_CBF (1) — repurposed from old ABS_MVD_GREATER1_FLAG slot
    79,  // SPLIT_TRANSFORM_FLAG (3)
    224, 167, 122, // CBF_LUMA (2)
    153, 111, // CBF_CBCR (5) — 4 from cbf_chroma + 1 default
    149, 92, 167, 154, 154, // TRANSFORM_SKIP_FLAG (2)
    139, 139, // LAST_SIG_COEFF_X_PREFIX (18)
    125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93,
    // LAST_SIG_COEFF_Y_PREFIX (18)
    125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93,
    // CODED_SUB_BLOCK_FLAG (4)
    121, 140, 61, 154, // SIG_COEFF_FLAG (42 + 2 skipmode = 44)
    170, 154, 139, 153, 139, 123, 123, 63, 124, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136,
    153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 138, 138, 122, 121, 122, 121, 167, 151, 183,
    140, 151, 183, 140, 140, 140, // COEFF_ABS_LEVEL_GREATER1_FLAG (24)
    154, 196, 167, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 122, 169, 208, 166,
    167, 154, 152, 167, 182, // COEFF_ABS_LEVEL_GREATER2_FLAG (6)
    107, 167, 91, 107, 107, 167, // SAO_MERGE_FLAG (1)
    153, // SAO_TYPE_IDX (1)
    160, // CU_QP_DELTA_ABS (2)
    154, 154, // CU_CHROMA_QP_OFFSET_FLAG (1)
    154, // CU_CHROMA_QP_OFFSET_IDX (1)
    154, // LOG2_RES_SCALE_ABS_PLUS1 (8)
    154, 154, 154, 154, 154, 154, 154, 154, // RES_SCALE_SIGN_FLAG (2)
    154, 154,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_contexts_match_reference_transitions() {
        let data = [0, 0, 0xa5];
        for state in 0..64 {
            for mps in 0..=1 {
                for range in 256..=510u32 {
                    let lps_range = u32::from(LPS_TABLE[state][((range >> 6) & 3) as usize]);
                    let mps_range = range - lps_range;
                    let threshold = mps_range << 7;
                    for value in [threshold - 1, threshold] {
                        let mut actual = CabacDecoder::new(&data).unwrap();
                        actual.range = range;
                        actual.value = value;
                        let mut context = ContextModel((state as u8) << 1 | mps);
                        let mut expected = CabacDecoder::new(&data).unwrap();
                        let (bin, state, mps) = if value < threshold {
                            expected.range = mps_range;
                            expected.value = value;
                            (mps, STATE_TRANS_MPS[state], mps)
                        } else {
                            expected.range = lps_range;
                            expected.value = value - threshold;
                            (mps ^ 1, STATE_TRANS_LPS[state], mps ^ u8::from(state == 0))
                        };
                        expected.renormalize().unwrap();
                        assert_eq!(actual.decode_bin(&mut context).unwrap(), bin);
                        assert_eq!(context.get_state(), (state, mps));
                        assert_same_decoder(&actual, &expected);
                    }
                }
            }
        }
    }

    #[test]
    fn context_bins_match_reference_at_refill_boundaries() {
        let data = [0xa6, 0x31, 0x75];
        for bytes in [&data[..], &data[..2]] {
            for bits_needed in -8..=8 {
                for state in [0, 17, 63] {
                    for range in 256..=510u32 {
                        let lps = u32::from(LPS_TABLE[state][((range >> 6) & 3) as usize]);
                        let threshold = (range - lps) << 7;
                        for value in [threshold - 1, threshold + 1] {
                            let make_decoder = || {
                                let mut decoder = CabacDecoder::new(bytes).unwrap();
                                decoder.range = range;
                                decoder.value = value;
                                decoder.bits_needed = bits_needed;
                                decoder
                            };
                            let mut actual = make_decoder();
                            let mut expected = make_decoder();
                            let mut context = ContextModel((state as u8) << 1);
                            let bin = if value < threshold {
                                expected.range = range - lps;
                                0
                            } else {
                                expected.range = lps;
                                expected.value -= threshold;
                                1
                            };
                            expected.renormalize().unwrap();
                            assert_eq!(actual.decode_bin(&mut context).unwrap(), bin);
                            assert_same_decoder(&actual, &expected);
                        }
                    }
                }
            }
        }
    }

    fn assert_same_decoder(actual: &CabacDecoder<'_>, expected: &CabacDecoder<'_>) {
        assert_eq!(actual.get_state_extended(), expected.get_state_extended());
        assert_eq!(actual.byte_pos, expected.byte_pos);
        assert_eq!(actual.overread_bytes, expected.overread_bytes);
    }

    #[test]
    fn bypass_runs_match_single_bins_at_refills_and_eof() {
        for bytes in [[0x80, 0x42, 0x7e], [0xff; 3], [0; 3]] {
            for data in [&bytes[..], &bytes[..2]] {
                for range in [255, 256, 257, 365, 509, 510] {
                    let make_decoder = |value, bits_needed| {
                        let mut decoder = CabacDecoder::new(data).unwrap();
                        decoder.range = range;
                        decoder.value = value;
                        decoder.bits_needed = bits_needed;
                        decoder
                    };
                    let threshold = range << 7;
                    for value in [0, 1, threshold / 3, threshold - 1, threshold, threshold + 1] {
                        for bits_needed in -8..=0 {
                            for n in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 33] {
                                let mut actual = make_decoder(value, bits_needed);
                                let mut expected = make_decoder(value, bits_needed);
                                let mut bins = 0;
                                for _ in 0..n {
                                    bins =
                                        (bins << 1) | u32::from(expected.decode_bypass().unwrap());
                                }
                                assert_eq!(actual.decode_bypass_bits(n).unwrap(), bins);
                                assert_same_decoder(&actual, &expected);
                            }
                            for limit in [0, 1, 4, 7, 8, 24] {
                                let mut actual = make_decoder(value, bits_needed);
                                let mut expected = make_decoder(value, bits_needed);
                                let mut ones = 0u32;
                                while expected.decode_bypass().unwrap() != 0 && ones < limit {
                                    ones += 1;
                                }
                                assert_eq!(actual.decode_bypass_ones(limit as u8).unwrap(), ones);
                                assert_same_decoder(&actual, &expected);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn renormalize_matches_single_bit_refills() {
        let data = [0xa6, 0x31, 0x75];
        for range in 1..=510 {
            for bits_needed in [-8, -7, -6, -5, -4, -3, -2, -1, 0, 8] {
                for byte_pos in [2, 3] {
                    let mut decoder = CabacDecoder::new(&data).unwrap();
                    decoder.range = range;
                    decoder.bits_needed = bits_needed;
                    decoder.byte_pos = byte_pos;
                    decoder.value = 0x3421;

                    let mut expected_range = range;
                    let mut expected_value = decoder.value;
                    let mut expected_pos = byte_pos;
                    let mut expected_bits = bits_needed;
                    let mut expected_overread = 0;
                    while expected_range < 256 {
                        expected_range <<= 1;
                        expected_value <<= 1;
                        expected_bits += 1;
                        if expected_bits >= 0 {
                            if let Some(&byte) = data.get(expected_pos) {
                                expected_value |= u32::from(byte);
                                expected_pos += 1;
                            } else {
                                expected_overread += 1;
                            }
                            expected_bits = -8;
                        }
                    }

                    decoder.renormalize().unwrap();
                    assert_eq!(decoder.range, expected_range);
                    assert_eq!(decoder.value, expected_value);
                    assert_eq!(decoder.byte_pos, expected_pos);
                    assert_eq!(decoder.bits_needed, expected_bits);
                    assert_eq!(decoder.overread_bytes, expected_overread);
                }
            }
        }
    }
}

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod context_mask_tests {
    use super::*;

    #[test]
    fn wide_group_matches_all_legal_starting_bit_counts() {
        let indices = [0, 3, 6, 9, 12, 15, 1, 5, 11, 15, 2, 0, 1, 4, 5];
        for bits in -8..=-1 {
            for seed in 0..128u32 {
                let bytes = core::array::from_fn::<_, 8, _>(|index| {
                    (seed.wrapping_mul(0x9e37_79b9).rotate_left(index as u32 * 3) >> 24) as u8
                });
                for len in 4..=8 {
                    let data = &bytes[..len];
                    let mut wide = CabacDecoder::new(data).unwrap();
                    let mut narrow = CabacDecoder::new(data).unwrap();
                    let range = 256 + (seed * 73) % 255;
                    let raw = if seed & 1 == 0 {
                        (range << 7) - 1 - seed
                    } else {
                        seed * 503 % (range << 7)
                    };
                    let value = raw & (u32::MAX << (8 + bits));
                    wide.range = range;
                    narrow.range = range;
                    wide.value = value;
                    narrow.value = value;
                    wide.bits_needed = bits;
                    narrow.bits_needed = bits;
                    let mut a: [ContextModel; 16] = core::array::from_fn(|i| {
                        ContextModel(((i as u32 * 25 + seed) % 128) as u8)
                    });
                    let mut b = a;
                    let mut expected = 0u16;
                    for &index in indices.iter().rev() {
                        expected = (expected << 1)
                            | u16::from(narrow.decode_bin(&mut b[usize::from(index)]).unwrap());
                    }
                    assert_eq!(
                        wide.decode_context_mask_wide::<false>(&mut a, &indices, indices.len()),
                        Some(expected)
                    );
                    assert_eq!(wide.get_state_extended(), narrow.get_state_extended());
                    assert_eq!(wide.byte_pos, narrow.byte_pos);
                    assert_eq!(wide.overread_bytes, narrow.overread_bytes);
                    assert_eq!(a.map(|model| model.0), b.map(|model| model.0));
                }
            }
        }
    }

    #[test]
    fn greater_one_batch_preserves_adaptive_context_and_refills() {
        for bits in -8..=-1 {
            for seed in 0..128u32 {
                let bytes: [u8; 12] = core::array::from_fn(|index| {
                    (seed.wrapping_mul(0x9e37_79b9).rotate_left(index as u32 * 2) >> 24) as u8
                });
                for len in 4..=bytes.len() {
                    let data = &bytes[..len];
                    let mut grouped = CabacDecoder::new(data).unwrap();
                    let mut single = CabacDecoder::new(data).unwrap();
                    let range = 256 + (seed * 73) % 255;
                    let value = (seed * 503 % (range << 7)) & (u32::MAX << (8 + bits));
                    grouped.range = range;
                    single.range = range;
                    grouped.value = value;
                    single.value = value;
                    grouped.bits_needed = bits;
                    single.bits_needed = bits;
                    let mut grouped_contexts: [ContextModel; 4] = core::array::from_fn(|i| {
                        ContextModel(((i as u32 * 25 + seed) % 128) as u8)
                    });
                    let mut single_contexts = grouped_contexts;
                    let count = 1 + seed as usize % 8;
                    let mut expected = 0u16;
                    let mut index = 1usize;
                    for _ in 0..count {
                        let bit = single.decode_bin(&mut single_contexts[index]).unwrap();
                        expected = (expected << 1) | u16::from(bit);
                        if bit != 0 {
                            index = 0;
                        } else if index != 0 {
                            index = (index + 1).min(3);
                        }
                    }
                    assert_eq!(
                        grouped.try_decode_greater_one_flags(&mut grouped_contexts, count),
                        Some(expected)
                    );
                    assert_eq!(grouped.get_state_extended(), single.get_state_extended());
                    assert_eq!(grouped.byte_pos, single.byte_pos);
                    assert_eq!(grouped.overread_bytes, single.overread_bytes);
                    assert_eq!(
                        grouped_contexts.map(|model| model.0),
                        single_contexts.map(|model| model.0)
                    );
                }
            }
        }
    }

    #[test]
    fn combined_residual_flags_match_narrow_intervals() {
        let significance = [8, 7, 6, 5, 4, 5, 8, 7, 8, 4, 6, 7, 8, 9, 4, 9];
        for bits in -8..=-1 {
            for seed in 0..256u32 {
                let bytes: [u8; 12] = core::array::from_fn(|i| {
                    (seed.wrapping_mul(0x9e37_79b9).rotate_left(i as u32 * 2) >> 24) as u8
                });
                let len = 4 + seed as usize % 9;
                let mut grouped = CabacDecoder::new(&bytes[..len]).unwrap();
                let mut narrow = CabacDecoder::new(&bytes[..len]).unwrap();
                let range = 256 + (seed * 73) % 255;
                let raw = if seed & 2 == 0 {
                    (range << 7) - 1 - seed
                } else {
                    seed * 503 % (range << 7)
                };
                let value = raw & (u32::MAX << (8 + bits));
                grouped.range = range;
                narrow.range = range;
                grouped.value = value;
                narrow.value = value;
                grouped.bits_needed = bits;
                narrow.bits_needed = bits;
                let mut a: [ContextModel; 10] = core::array::from_fn(|index| {
                    ContextModel(((seed + index as u32 * 29) % 128) as u8)
                });
                let mut b = a;
                let known_last = seed & 1 != 0;
                let infer_dc = !known_last && seed & 4 != 0;
                let end = 4 + seed as usize % (13 - usize::from(known_last));
                let indices = &significance[..end];
                let mut mask = u16::from(known_last);
                for &index in indices[1..].iter().rev() {
                    let bit = narrow.decode_bin(&mut b[usize::from(index)]).unwrap();
                    mask = (mask << 1) | u16::from(bit);
                }
                let dc = if infer_dc && mask == 0 {
                    1
                } else {
                    narrow.decode_bin(&mut b[usize::from(indices[0])]).unwrap()
                };
                mask = (mask << 1) | u16::from(dc);
                let mut one = 0u16;
                let mut context = 1usize;
                for position in 0..mask.count_ones().min(8) {
                    let bit = narrow.decode_bin(&mut b[context]).unwrap();
                    one |= u16::from(bit) << position;
                    if bit != 0 {
                        context = 0;
                    } else if context != 0 {
                        context = (context + 1).min(3);
                    }
                }
                let two = one != 0 && narrow.decode_bin(&mut b[9]).unwrap() != 0;
                let allow_hiding = seed & 8 != 0;
                let hidden = mask != 0
                    && allow_hiding
                    && (15 - mask.leading_zeros() - mask.trailing_zeros()) > 3;
                let mut signs = 0;
                for _ in 0..mask.count_ones() - u32::from(hidden) {
                    signs = (signs << 1) | u32::from(narrow.decode_bypass().unwrap());
                }
                signs <<= u32::from(hidden);
                assert_eq!(
                    grouped.try_decode_residual_flags(
                        &mut a,
                        indices,
                        known_last,
                        infer_dc,
                        0,
                        9,
                        allow_hiding
                    ),
                    Some((mask, one, two, signs))
                );
                assert_eq!(grouped.get_state_extended(), narrow.get_state_extended());
                assert_eq!(grouped.byte_pos, narrow.byte_pos);
                assert_eq!(grouped.overread_bytes, narrow.overread_bytes);
                assert_eq!(a.map(|context| context.0), b.map(|context| context.0));
            }
        }
    }

    #[test]
    fn sixteen_bypass_bins_correct_a_rounded_up_quotient() {
        let range = 257;
        let next_boundary = 65_525;
        let numerator = next_boundary * range - 1;
        let mut wide = WideContextState {
            value: numerator << 7,
            range,
            input: 0,
            bits_until_load: -17,
        };
        assert_eq!(wide.decode_bypass_bits(&[], 16), next_boundary - 1);
        assert_eq!(wide.value, (range - 1) << 23);
        assert_eq!(wide.bits_until_load, -1);
    }

    #[test]
    fn batched_flags_match_single_bins_and_keep_the_same_state() {
        let mut random = 1u32;
        for len in [2usize, 3, 7, 19, 512] {
            let mut bytes = [0; 512];
            for byte in &mut bytes[..len] {
                random = random.wrapping_mul(1664525).wrapping_add(1013904223);
                *byte = (random >> 24) as u8;
            }
            bytes[0] &= 127;
            let mut grouped = CabacDecoder::new(&bytes[..len]).unwrap();
            let mut scalar = CabacDecoder::new(&bytes[..len]).unwrap();
            let mut grouped_models: [ContextModel; 16] =
                core::array::from_fn(|i| ContextModel((i * 9 % 128) as u8));
            let mut scalar_models = grouped_models;
            let indices = [0, 6, 12, 6, 3, 13, 3, 8, 1, 15, 1, 9, 7, 0, 2, 14];
            for step in 0..93 {
                let indices = &indices[..step % 17];
                let mut expected = 0u16;
                for &index in indices.iter().rev() {
                    let bin = scalar
                        .decode_bin(&mut scalar_models[usize::from(index)])
                        .unwrap();
                    expected = (expected << 1) | u16::from(bin);
                }
                assert_eq!(
                    grouped.decode_context_mask(&mut grouped_models, indices),
                    Ok(expected)
                );
                assert_eq!(grouped.get_state_extended(), scalar.get_state_extended());
                assert_eq!(grouped.byte_pos, scalar.byte_pos);
                assert_eq!(grouped.overread_bytes, scalar.overread_bytes);
                assert_eq!(
                    grouped_models.map(|state| state.0),
                    scalar_models.map(|state| state.0)
                );
            }
        }
    }
}
