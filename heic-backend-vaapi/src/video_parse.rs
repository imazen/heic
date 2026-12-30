//! Self-contained HEVC NAL framing and SPS/PPS/slice-header parser for
//! multi-frame VA-API video decoding.
//!
//! `heic-backend-vaapi` depends only on `heic-core` (not the pure-Rust `heic`
//! crate), so this module parses the parameter sets and I/P/B slice headers
//! needed to populate `VAPictureParameterBufferHEVC`, `VAIQMatrixBufferHEVC`,
//! and `VASliceParameterBufferHEVC`.

#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
#![allow(clippy::too_many_lines)]

use std::vec;
use std::vec::Vec;

use heic_core::BackendError;
use heic_core::sps::{HevcScalingListData, ParsedPps, ParsedSps};

/// Maximum number of reference pictures per list in HEVC.
pub(crate) const MAX_REFS: usize = 16;

/// Short-term reference picture set (H.265 7.3.7 / 7.4.8).
#[derive(Clone, Debug, Default)]
pub(crate) struct StRps {
    pub delta_poc_s0: [i32; MAX_REFS],
    pub delta_poc_s1: [i32; MAX_REFS],
    pub used_s0: [bool; MAX_REFS],
    pub used_s1: [bool; MAX_REFS],
    pub num_negative: u8,
    pub num_positive: u8,
}

impl StRps {
    pub fn num_delta_pocs(&self) -> usize {
        self.num_negative as usize + self.num_positive as usize
    }
}

/// Long-term reference picture entry from a slice header (H.265 7.3.6.1).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LtRefEntry {
    pub poc_lsb_lt: u32,
    pub used_by_curr_pic_lt: bool,
    pub delta_poc_msb_present: bool,
    pub delta_poc_msb_cycle_lt: u32,
}

/// Parsed SPS state retained by [`crate::VaApiVideoDecoder`].
#[derive(Clone, Debug)]
pub(crate) struct VaSps {
    pub sps_id: u8,
    pub parsed: ParsedSps,
    pub short_term_rps: Vec<StRps>,
    pub lt_sps_poc_lsb: Vec<u32>,
    pub lt_sps_used: Vec<bool>,
    pub max_num_reorder_pics: Vec<u8>,
    pub max_latency_increase_plus1: Vec<u32>,
    pub full_range: bool,
    pub matrix_coeffs: u8,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
}

impl VaSps {
    pub fn bit_depth_y(&self) -> u8 {
        8 + self.parsed.bit_depth_luma_minus8
    }

    pub fn max_dec_pic_buffering(&self) -> usize {
        self.parsed
            .sps_max_dec_pic_buffering_minus1
            .last()
            .map(|&v| v as usize + 1)
            .unwrap_or(1)
            .clamp(1, 16)
    }

    pub fn max_num_reorder_pics(&self) -> usize {
        self.max_num_reorder_pics
            .last()
            .map(|&v| v as usize)
            .unwrap_or(0)
            .min(16)
    }

    pub fn max_latency_pictures(&self) -> Option<u32> {
        let plus1 = self.max_latency_increase_plus1.last().copied().unwrap_or(0);
        if plus1 == 0 {
            None
        } else {
            Some(
                (self.max_num_reorder_pics() as u32)
                    .saturating_add(plus1)
                    .saturating_sub(1),
            )
        }
    }

    /// Visible (conformance-cropped) geometry: `(width, height, crop_left, crop_top)`.
    pub fn visible_geometry(&self) -> (u32, u32, u32, u32) {
        let w = self.parsed.pic_width_in_luma_samples;
        let h = self.parsed.pic_height_in_luma_samples;
        if !self.parsed.conformance_window_flag {
            return (w, h, 0, 0);
        }
        let (sx, sy) = match self.parsed.chroma_format_idc {
            0 | 3 => (1u32, 1u32),
            2 => (2, 1),
            _ => (2, 2),
        };
        let left = self.parsed.conf_win_offset.0.saturating_mul(sx);
        let right = self.parsed.conf_win_offset.1.saturating_mul(sx);
        let top = self.parsed.conf_win_offset.2.saturating_mul(sy);
        let bottom = self.parsed.conf_win_offset.3.saturating_mul(sy);
        let vw = w.saturating_sub(left).saturating_sub(right).max(1);
        let vh = h.saturating_sub(top).saturating_sub(bottom).max(1);
        (vw, vh, left, top)
    }
}

/// Parsed PPS state retained by [`crate::VaApiVideoDecoder`].
#[derive(Clone, Debug)]
pub(crate) struct VaPps {
    pub pps_id: u8,
    pub sps_id: u8,
    pub parsed: ParsedPps,
}

/// Explicit weighted prediction table parsed from a slice header (H.265 7.3.6.3).
#[derive(Clone, Debug, Default)]
pub(crate) struct VaPredWeightTable {
    pub luma_log2_weight_denom: u8,
    pub delta_chroma_log2_weight_denom: i8,
    pub delta_luma_weight_l0: [i8; 15],
    pub luma_offset_l0: [i8; 15],
    pub delta_chroma_weight_l0: [[i8; 2]; 15],
    pub chroma_offset_l0: [[i8; 2]; 15],
    pub delta_luma_weight_l1: [i8; 15],
    pub luma_offset_l1: [i8; 15],
    pub delta_chroma_weight_l1: [[i8; 2]; 15],
    pub chroma_offset_l1: [[i8; 2]; 15],
}

/// Parsed multi-frame I/P/B slice header fields needed by libva.
#[derive(Clone, Debug)]
pub(crate) struct VideoSliceHeader {
    pub nal_type: u8,
    pub temporal_id: u8,
    pub first_slice_segment_in_pic: bool,
    pub no_output_of_prior_pics: bool,
    pub dependent_slice_segment: bool,
    pub slice_segment_address: u32,
    /// HEVC slice_type: 0 = B, 1 = P, 2 = I.
    pub slice_type: u8,
    pub pic_output_flag: bool,
    pub colour_plane_id: u8,
    pub pic_order_cnt_lsb: u32,
    pub short_term_rps_idx: u8,
    pub inline_short_term_rps: Option<StRps>,
    /// Number of RBSP bits consumed by the inline `short_term_ref_pic_set` (0 if from SPS or IDR).
    pub st_rps_bits: u32,
    pub long_term_refs: Vec<LtRefEntry>,
    pub temporal_mvp_enabled: bool,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    pub num_ref_idx_l0_active: u8,
    pub num_ref_idx_l1_active: u8,
    pub ref_pic_list_mod_flag: [bool; 2],
    pub ref_pic_list_mod: [[u8; 15]; 2],
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub collocated_from_l0: bool,
    pub collocated_ref_idx: u8,
    pub pred_weight_table: Option<VaPredWeightTable>,
    pub five_minus_max_num_merge_cand: u8,
    pub slice_qp_delta: i8,
    pub slice_cb_qp_offset: i8,
    pub slice_cr_qp_offset: i8,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
    pub loop_filter_across_slices: bool,
    pub num_entry_point_offsets: u16,
    /// EBSP byte offset from start of NAL unit (including 2-byte header) to `slice_data`.
    pub data_byte_offset: u32,
    /// Number of emulation prevention `0x03` bytes inside the slice header.
    pub header_ep_bytes: u16,
}

// ── NAL type helpers ────────────────────────────────────────────────────────

pub(crate) fn is_vcl(nal_type: u8) -> bool {
    matches!(nal_type, 0..=9 | 16..=21)
}

pub(crate) fn is_idr(nal_type: u8) -> bool {
    matches!(nal_type, 19 | 20)
}

pub(crate) fn is_bla(nal_type: u8) -> bool {
    matches!(nal_type, 16..=18)
}

pub(crate) fn is_cra(nal_type: u8) -> bool {
    nal_type == 21
}

pub(crate) fn is_irap(nal_type: u8) -> bool {
    (16..=23).contains(&nal_type)
}

pub(crate) fn is_rasl(nal_type: u8) -> bool {
    matches!(nal_type, 8 | 9)
}

pub(crate) fn is_radl(nal_type: u8) -> bool {
    matches!(nal_type, 6 | 7)
}

pub(crate) fn is_slnr(nal_type: u8) -> bool {
    matches!(nal_type, 0 | 2 | 4 | 6 | 8 | 10 | 12 | 14)
}

// ── Framing helpers ─────────────────────────────────────────────────────────

/// Split an Annex B byte stream (`00 00 01` / `00 00 00 01`) into raw NAL slices.
pub(crate) fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();

    let find_start = |from: usize| -> Option<(usize, usize)> {
        let mut p = from;
        while p + 2 < len {
            if data[p] == 0 && data[p + 1] == 0 {
                if data[p + 2] == 1 {
                    return Some((p, p + 3));
                }
                if p + 3 < len && data[p + 2] == 0 && data[p + 3] == 1 {
                    return Some((p, p + 4));
                }
            }
            p += 1;
        }
        None
    };

    let Some((_, mut nal_start)) = find_start(0) else {
        return nals;
    };
    let mut i = nal_start;
    while let Some((next_sc, next_start)) = find_start(i) {
        let mut nal_end = next_sc;
        while nal_end > nal_start && data[nal_end - 1] == 0 {
            nal_end -= 1;
        }
        if nal_end > nal_start {
            nals.push(&data[nal_start..nal_end]);
        }
        nal_start = next_start;
        i = next_start;
    }
    let mut nal_end = len;
    while nal_end > nal_start && data[nal_end - 1] == 0 {
        nal_end -= 1;
    }
    if nal_end > nal_start {
        nals.push(&data[nal_start..nal_end]);
    }
    nals
}

/// Split an `hvcC` length-prefixed buffer into raw NAL slices.
pub(crate) fn split_hvcc(data: &[u8], length_size: u8) -> Result<Vec<&[u8]>, BackendError> {
    if !(1..=4).contains(&length_size) {
        return Err(BackendError::Decode(
            "invalid hvcC length_size (expected 1..=4)".into(),
        ));
    }
    let ls = length_size as usize;
    let mut nals = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        if i + ls > data.len() {
            return Err(BackendError::Decode(
                "truncated hvcC NAL length prefix".into(),
            ));
        }
        let mut nal_len = 0usize;
        for &b in &data[i..i + ls] {
            nal_len = (nal_len << 8) | usize::from(b);
        }
        i += ls;
        let end = i
            .checked_add(nal_len)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| BackendError::Decode("truncated hvcC NAL payload".into()))?;
        if nal_len > 0 {
            nals.push(&data[i..end]);
        }
        i = end;
    }
    Ok(nals)
}

/// Remove emulation prevention bytes (`00 00 03` -> `00 00`) from a NAL payload
/// (after the 2-byte NAL header), returning `(rbsp, ep_ebsp_positions)`.
pub(crate) fn strip_ep(ebsp: &[u8]) -> (Vec<u8>, Vec<usize>) {
    let mut rbsp = Vec::with_capacity(ebsp.len());
    let mut ep_pos = Vec::new();
    let mut zeros = 0u32;
    for (idx, &b) in ebsp.iter().enumerate() {
        if zeros >= 2 && b == 3 {
            ep_pos.push(idx);
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    (rbsp, ep_pos)
}

// ── Bit reader ──────────────────────────────────────────────────────────────

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn bit_position(&self) -> usize {
        self.bit_pos
    }

    fn bit(&mut self) -> Result<bool, BackendError> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return Err(BackendError::Decode("unexpected end of HEVC RBSP".into()));
        }
        let shift = 7 - (self.bit_pos % 8);
        let v = (self.data[byte_idx] >> shift) & 1;
        self.bit_pos += 1;
        Ok(v != 0)
    }

    fn bits(&mut self, n: u32) -> Result<u32, BackendError> {
        if n > 32 {
            return Err(BackendError::Decode("read_bits > 32".into()));
        }
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.bit()?);
        }
        Ok(v)
    }

    fn skip_bits(&mut self, n: usize) -> Result<(), BackendError> {
        let next = self
            .bit_pos
            .checked_add(n)
            .ok_or_else(|| BackendError::Decode("bit skip overflow".into()))?;
        if next > self.data.len().saturating_mul(8) {
            return Err(BackendError::Decode("unexpected end of HEVC RBSP".into()));
        }
        self.bit_pos = next;
        Ok(())
    }

    fn ue(&mut self) -> Result<u32, BackendError> {
        let mut lz = 0u32;
        while !self.bit()? {
            lz += 1;
            if lz > 31 {
                return Err(BackendError::Decode("ue(v) overflow".into()));
            }
        }
        if lz == 0 {
            return Ok(0);
        }
        let suffix = self.bits(lz)?;
        Ok((1u32 << lz) - 1 + suffix)
    }

    fn se(&mut self) -> Result<i32, BackendError> {
        let k = self.ue()?;
        Ok(if k & 1 == 1 {
            ((k + 1) >> 1) as i32
        } else {
            -((k >> 1) as i32)
        })
    }

    fn byte_align_after_trailing_one(&mut self) -> Result<(), BackendError> {
        // H.265 7.3.6.1 byte_alignment(): alignment_bit_equal_to_one (1 bit) + zero pad.
        let _one = self.bit()?;
        let rem = self.bit_pos % 8;
        if rem != 0 {
            self.skip_bits(8 - rem)?;
        }
        Ok(())
    }
}

fn ceil_log2(x: u32) -> u32 {
    if x <= 1 {
        0
    } else {
        32 - (x - 1).leading_zeros()
    }
}

// ── Profile / tier / level & scaling lists ──────────────────────────────────

fn skip_profile_tier_level(
    r: &mut BitReader<'_>,
    max_sub_layers_minus1: u8,
) -> Result<(), BackendError> {
    // general_profile_space(2) + general_tier_flag(1) + general_profile_idc(5)
    // + general_profile_compatibility_flag[32] + constraint_flags(48) + general_level_idc(8) = 96 bits
    r.skip_bits(96)?;
    let n = max_sub_layers_minus1 as usize;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..n {
        sub_profile[i] = r.bit()?;
        sub_level[i] = r.bit()?;
    }
    if n > 0 {
        for _ in n..8 {
            r.skip_bits(2)?;
        }
    }
    for i in 0..n {
        if sub_profile[i] {
            r.skip_bits(88)?;
        }
        if sub_level[i] {
            r.skip_bits(8)?;
        }
    }
    Ok(())
}

fn default_scaling_list() -> HevcScalingListData {
    let mut data = HevcScalingListData::flat();
    #[rustfmt::skip]
    const INTRA_8X8: [u8; 64] = [
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18,
        17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24, 22, 22, 24,
        24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
        29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
    ];
    #[rustfmt::skip]
    const INTER_8X8: [u8; 64] = [
        16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18,
        18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24, 24, 24, 24,
        24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
        28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
    ];
    for matrices in &mut data.lists[1..4] {
        for m in &mut matrices[0..3] {
            *m = INTRA_8X8;
        }
        for m in &mut matrices[3..6] {
            *m = INTER_8X8;
        }
    }
    data
}

fn parse_scaling_list_data(r: &mut BitReader<'_>) -> Result<HevcScalingListData, BackendError> {
    let defaults = default_scaling_list();
    let mut data = defaults.clone();
    for size_id in 0..4usize {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            let pred_mode_flag = r.bit()?;
            if !pred_mode_flag {
                let delta = r.ue()? as usize;
                if delta == 0 {
                    data.lists[size_id][matrix_id] = defaults.lists[size_id][matrix_id];
                    if size_id >= 2 {
                        data.dc_coef[size_id - 2][matrix_id] = 16;
                    }
                } else {
                    let ref_id = matrix_id.checked_sub(delta * step).ok_or_else(|| {
                        BackendError::Decode(
                            "scaling_list_pred_matrix_id_delta out of range".into(),
                        )
                    })?;
                    data.lists[size_id][matrix_id] = data.lists[size_id][ref_id];
                    if size_id >= 2 {
                        data.dc_coef[size_id - 2][matrix_id] = data.dc_coef[size_id - 2][ref_id];
                    }
                }
            } else {
                let coef_num = (1usize << (4 + (size_id << 1))).min(64);
                let mut next_coef = 8i32;
                if size_id > 1 {
                    let dc_minus8 = r.se()?;
                    next_coef = dc_minus8 + 8;
                    data.dc_coef[size_id - 2][matrix_id] = next_coef.clamp(1, 255) as u8;
                }
                for slot in data.lists[size_id][matrix_id].iter_mut().take(coef_num) {
                    let delta = r.se()?;
                    next_coef = (next_coef + delta + 256) % 256;
                    *slot = next_coef as u8;
                }
            }
            matrix_id += step;
        }
    }
    Ok(data)
}

// ── Short-term RPS parser (H.265 7.3.7) ─────────────────────────────────────

fn parse_st_rps(
    r: &mut BitReader<'_>,
    st_rps_idx: u8,
    num_st_rps: u8,
    prev_sets: &[StRps],
) -> Result<StRps, BackendError> {
    let mut rps = StRps::default();
    let inter_pred = if st_rps_idx != 0 { r.bit()? } else { false };
    if inter_pred {
        let delta_idx_minus1 = if st_rps_idx == num_st_rps { r.ue()? } else { 0 };
        let ref_idx = u32::from(st_rps_idx)
            .checked_sub(delta_idx_minus1)
            .and_then(|v| v.checked_sub(1))
            .ok_or_else(|| BackendError::Decode("st_rps ref index underflow".into()))?
            as usize;
        let ref_set = prev_sets
            .get(ref_idx)
            .ok_or_else(|| BackendError::Decode("st_rps ref index out of range".into()))?;

        let delta_rps_sign = i32::from(r.bit()?);
        let abs_delta_rps_minus1 = r.ue()? as i32;
        let delta_rps = (1 - 2 * delta_rps_sign).wrapping_mul(abs_delta_rps_minus1.wrapping_add(1));

        let ref_num = ref_set.num_delta_pocs();
        let mut used = [false; 33];
        let mut use_delta = [true; 33];
        for j in 0..=ref_num {
            used[j] = r.bit()?;
            if !used[j] {
                use_delta[j] = r.bit()?;
            }
        }

        let mut ref_deltas = [0i32; 32];
        let mut ref_count = 0usize;
        for &dp in ref_set
            .delta_poc_s0
            .iter()
            .take(ref_set.num_negative as usize)
        {
            ref_deltas[ref_count] = dp;
            ref_count += 1;
        }
        for &dp in ref_set
            .delta_poc_s1
            .iter()
            .take(ref_set.num_positive as usize)
        {
            ref_deltas[ref_count] = dp;
            ref_count += 1;
        }

        let mut neg = 0usize;
        let mut pos = 0usize;
        if use_delta[ref_num] || used[ref_num] {
            if delta_rps < 0 && neg < MAX_REFS {
                rps.delta_poc_s0[neg] = delta_rps;
                rps.used_s0[neg] = used[ref_num];
                neg += 1;
            } else if delta_rps > 0 && pos < MAX_REFS {
                rps.delta_poc_s1[pos] = delta_rps;
                rps.used_s1[pos] = used[ref_num];
                pos += 1;
            }
        }
        for j in 0..ref_count {
            if use_delta[j] || used[j] {
                let dp = ref_deltas[j].wrapping_add(delta_rps);
                if dp < 0 && neg < MAX_REFS {
                    rps.delta_poc_s0[neg] = dp;
                    rps.used_s0[neg] = used[j];
                    neg += 1;
                } else if dp > 0 && pos < MAX_REFS {
                    rps.delta_poc_s1[pos] = dp;
                    rps.used_s1[pos] = used[j];
                    pos += 1;
                }
            }
        }
        rps.num_negative = neg as u8;
        rps.num_positive = pos as u8;

        // Sort S0 decreasing (closest to 0 first) and S1 increasing (smallest positive first)
        for i in 1..neg {
            let dp = rps.delta_poc_s0[i];
            let u = rps.used_s0[i];
            let mut j = i;
            while j > 0 && rps.delta_poc_s0[j - 1] < dp {
                rps.delta_poc_s0[j] = rps.delta_poc_s0[j - 1];
                rps.used_s0[j] = rps.used_s0[j - 1];
                j -= 1;
            }
            rps.delta_poc_s0[j] = dp;
            rps.used_s0[j] = u;
        }
        for i in 1..pos {
            let dp = rps.delta_poc_s1[i];
            let u = rps.used_s1[i];
            let mut j = i;
            while j > 0 && rps.delta_poc_s1[j - 1] > dp {
                rps.delta_poc_s1[j] = rps.delta_poc_s1[j - 1];
                rps.used_s1[j] = rps.used_s1[j - 1];
                j -= 1;
            }
            rps.delta_poc_s1[j] = dp;
            rps.used_s1[j] = u;
        }
    } else {
        let num_neg = r.ue()? as usize;
        let num_pos = r.ue()? as usize;
        if num_neg > MAX_REFS || num_pos > MAX_REFS {
            return Err(BackendError::Decode(
                "too many short-term reference pictures".into(),
            ));
        }
        rps.num_negative = num_neg as u8;
        rps.num_positive = num_pos as u8;

        let mut prev = 0i32;
        for i in 0..num_neg {
            let delta_minus1 = r.ue()? as i32;
            let u = r.bit()?;
            prev = prev.wrapping_sub(delta_minus1.wrapping_add(1));
            rps.delta_poc_s0[i] = prev;
            rps.used_s0[i] = u;
        }
        prev = 0;
        for i in 0..num_pos {
            let delta_minus1 = r.ue()? as i32;
            let u = r.bit()?;
            prev = prev.wrapping_add(delta_minus1.wrapping_add(1));
            rps.delta_poc_s1[i] = prev;
            rps.used_s1[i] = u;
        }
    }
    Ok(rps)
}

// ── SPS / PPS parsers ───────────────────────────────────────────────────────

/// Parse an SPS NAL unit (raw EBSP bytes starting with the 2-byte NAL header).
pub(crate) fn parse_sps_nal(nal: &[u8]) -> Result<VaSps, BackendError> {
    if nal.len() < 3 {
        return Err(BackendError::Decode("truncated SPS NAL".into()));
    }
    let (rbsp, _) = strip_ep(&nal[2..]);
    let mut r = BitReader::new(&rbsp);

    let _vps_id = r.bits(4)?;
    let max_sub_layers_minus1 = r.bits(3)? as u8;
    if max_sub_layers_minus1 > 6 {
        return Err(BackendError::Decode("sps_max_sub_layers_minus1 > 6".into()));
    }
    let _temporal_id_nesting = r.bit()?;
    skip_profile_tier_level(&mut r, max_sub_layers_minus1)?;

    let sps_id = r.ue()?;
    if sps_id >= 16 {
        return Err(BackendError::Decode("sps_id out of range".into()));
    }
    let chroma_format_idc = r.ue()? as u8;
    let separate_colour_plane_flag = if chroma_format_idc == 3 {
        r.bit()?
    } else {
        false
    };
    let pic_width_in_luma_samples = r.ue()?;
    let pic_height_in_luma_samples = r.ue()?;
    if pic_width_in_luma_samples == 0
        || pic_height_in_luma_samples == 0
        || pic_width_in_luma_samples > 16384
        || pic_height_in_luma_samples > 16384
    {
        return Err(BackendError::Decode("invalid SPS dimensions".into()));
    }

    let conformance_window_flag = r.bit()?;
    let conf_win_offset = if conformance_window_flag {
        (r.ue()?, r.ue()?, r.ue()?, r.ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let bit_depth_luma_minus8 = r.ue()? as u8;
    let bit_depth_chroma_minus8 = r.ue()? as u8;
    let log2_max_pic_order_cnt_lsb_minus4 = r.ue()? as u8;
    if log2_max_pic_order_cnt_lsb_minus4 > 12 {
        return Err(BackendError::Decode(
            "log2_max_pic_order_cnt_lsb_minus4 > 12".into(),
        ));
    }

    let sub_layer_ordering = r.bit()?;
    let start = if sub_layer_ordering {
        0
    } else {
        max_sub_layers_minus1
    };
    let n_layers = max_sub_layers_minus1 as usize + 1;
    let mut sps_max_dec_pic_buffering_minus1 = vec![0u8; n_layers];
    let mut max_num_reorder_pics = vec![0u8; n_layers];
    let mut max_latency_increase_plus1 = vec![0u32; n_layers];
    for i in start..=max_sub_layers_minus1 {
        sps_max_dec_pic_buffering_minus1[i as usize] = r.ue()?.min(15) as u8;
        max_num_reorder_pics[i as usize] = r.ue()?.min(16) as u8;
        max_latency_increase_plus1[i as usize] = r.ue()?;
    }
    if !sub_layer_ordering && max_sub_layers_minus1 > 0 {
        let last = max_sub_layers_minus1 as usize;
        for i in 0..last {
            sps_max_dec_pic_buffering_minus1[i] = sps_max_dec_pic_buffering_minus1[last];
            max_num_reorder_pics[i] = max_num_reorder_pics[last];
            max_latency_increase_plus1[i] = max_latency_increase_plus1[last];
        }
    }

    let log2_min_luma_coding_block_size_minus3 = r.ue()? as u8;
    let log2_diff_max_min_luma_coding_block_size = r.ue()? as u8;
    let log2_min_luma_transform_block_size_minus2 = r.ue()? as u8;
    let log2_diff_max_min_luma_transform_block_size = r.ue()? as u8;
    let max_transform_hierarchy_depth_inter = r.ue()? as u8;
    let max_transform_hierarchy_depth_intra = r.ue()? as u8;

    let scaling_list_enabled_flag = r.bit()?;
    let scaling_list = if scaling_list_enabled_flag {
        if r.bit()? {
            Some(parse_scaling_list_data(&mut r)?)
        } else {
            Some(default_scaling_list())
        }
    } else {
        None
    };

    let amp_enabled_flag = r.bit()?;
    let sample_adaptive_offset_enabled_flag = r.bit()?;
    let pcm_enabled_flag = r.bit()?;
    let (
        pcm_sample_bit_depth_luma_minus1,
        pcm_sample_bit_depth_chroma_minus1,
        log2_min_pcm_luma_coding_block_size_minus3,
        log2_diff_max_min_pcm_luma_coding_block_size,
        pcm_loop_filter_disabled_flag,
    ) = if pcm_enabled_flag {
        (
            r.bits(4)? as u8,
            r.bits(4)? as u8,
            r.ue()? as u8,
            r.ue()? as u8,
            r.bit()?,
        )
    } else {
        (0, 0, 0, 0, false)
    };

    let num_short_term_ref_pic_sets = r.ue()? as u8;
    let mut short_term_rps = Vec::with_capacity(num_short_term_ref_pic_sets as usize);
    for i in 0..num_short_term_ref_pic_sets {
        let rps = parse_st_rps(&mut r, i, num_short_term_ref_pic_sets, &short_term_rps)?;
        short_term_rps.push(rps);
    }

    let long_term_ref_pics_present_flag = r.bit()?;
    let mut lt_sps_poc_lsb = Vec::new();
    let mut lt_sps_used = Vec::new();
    let mut num_long_term_ref_pics_sps = 0u8;
    if long_term_ref_pics_present_flag {
        let count = r.ue()? as usize;
        if count > 32 {
            return Err(BackendError::Decode(
                "num_long_term_ref_pics_sps > 32".into(),
            ));
        }
        num_long_term_ref_pics_sps = count as u8;
        let poc_bits = u32::from(log2_max_pic_order_cnt_lsb_minus4) + 4;
        for _ in 0..count {
            lt_sps_poc_lsb.push(r.bits(poc_bits)?);
            lt_sps_used.push(r.bit()?);
        }
    }

    let sps_temporal_mvp_enabled_flag = r.bit()?;
    let strong_intra_smoothing_enabled_flag = r.bit()?;

    let mut full_range = false;
    let mut color_primaries = 2u8;
    let mut transfer_characteristics = 2u8;
    let mut matrix_coeffs = 2u8;

    let vui_present = r.bit()?;
    if vui_present {
        if r.bit()? {
            let aspect_idc = r.bits(8)?;
            if aspect_idc == 255 {
                r.skip_bits(32)?;
            }
        }
        if r.bit()? {
            let _ = r.bit()?;
        }
        if r.bit()? {
            let _video_format = r.bits(3)?;
            full_range = r.bit()?;
            if r.bit()? {
                color_primaries = r.bits(8)? as u8;
                transfer_characteristics = r.bits(8)? as u8;
                matrix_coeffs = r.bits(8)? as u8;
            }
        }
    }

    let parsed = ParsedSps {
        chroma_format_idc,
        separate_colour_plane_flag,
        pic_width_in_luma_samples,
        pic_height_in_luma_samples,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        log2_max_pic_order_cnt_lsb_minus4,
        sps_max_sub_layers_minus1: max_sub_layers_minus1,
        sps_max_dec_pic_buffering_minus1,
        log2_min_luma_coding_block_size_minus3,
        log2_diff_max_min_luma_coding_block_size,
        log2_min_luma_transform_block_size_minus2,
        log2_diff_max_min_luma_transform_block_size,
        max_transform_hierarchy_depth_inter,
        max_transform_hierarchy_depth_intra,
        scaling_list_enabled_flag,
        amp_enabled_flag,
        sample_adaptive_offset_enabled_flag,
        pcm_enabled_flag,
        pcm_sample_bit_depth_luma_minus1,
        pcm_sample_bit_depth_chroma_minus1,
        log2_min_pcm_luma_coding_block_size_minus3,
        log2_diff_max_min_pcm_luma_coding_block_size,
        pcm_loop_filter_disabled_flag,
        num_short_term_ref_pic_sets,
        num_long_term_ref_pics_sps,
        long_term_ref_pics_present_flag,
        sps_temporal_mvp_enabled_flag,
        strong_intra_smoothing_enabled_flag,
        conformance_window_flag,
        conf_win_offset,
        sps_range_extension_flag: false,
        range_extension: Default::default(),
        scaling_list,
    };

    Ok(VaSps {
        sps_id: sps_id as u8,
        parsed,
        short_term_rps,
        lt_sps_poc_lsb,
        lt_sps_used,
        max_num_reorder_pics,
        max_latency_increase_plus1,
        full_range,
        matrix_coeffs,
        color_primaries,
        transfer_characteristics,
    })
}

/// Parse a PPS NAL unit (raw EBSP bytes starting with the 2-byte NAL header).
pub(crate) fn parse_pps_nal(nal: &[u8]) -> Result<VaPps, BackendError> {
    if nal.len() < 3 {
        return Err(BackendError::Decode("truncated PPS NAL".into()));
    }
    let (rbsp, _) = strip_ep(&nal[2..]);
    let mut r = BitReader::new(&rbsp);

    let pps_id = r.ue()?;
    let sps_id = r.ue()?;
    if pps_id >= 64 || sps_id >= 16 {
        return Err(BackendError::Decode("PPS/SPS ID out of range".into()));
    }

    let dependent_slice_segments_enabled_flag = r.bit()?;
    let output_flag_present_flag = r.bit()?;
    let num_extra_slice_header_bits = r.bits(3)? as u8;
    let sign_data_hiding_enabled_flag = r.bit()?;
    let cabac_init_present_flag = r.bit()?;
    let num_ref_idx_l0_default_active_minus1 = r.ue()?.min(14) as u8;
    let num_ref_idx_l1_default_active_minus1 = r.ue()?.min(14) as u8;
    let init_qp_minus26 = r.se()? as i8;
    let constrained_intra_pred_flag = r.bit()?;
    let transform_skip_enabled_flag = r.bit()?;
    let cu_qp_delta_enabled_flag = r.bit()?;
    let diff_cu_qp_delta_depth = if cu_qp_delta_enabled_flag {
        r.ue()? as u8
    } else {
        0
    };
    let pps_cb_qp_offset = r.se()? as i8;
    let pps_cr_qp_offset = r.se()? as i8;
    let pps_slice_chroma_qp_offsets_present_flag = r.bit()?;
    let weighted_pred_flag = r.bit()?;
    let weighted_bipred_flag = r.bit()?;
    let transquant_bypass_enabled_flag = r.bit()?;
    let tiles_enabled_flag = r.bit()?;
    let entropy_coding_sync_enabled_flag = r.bit()?;

    let mut num_tile_columns_minus1 = 0u8;
    let mut num_tile_rows_minus1 = 0u8;
    let mut uniform_spacing_flag = true;
    let mut column_widths = Vec::new();
    let mut row_heights = Vec::new();
    let mut loop_filter_across_tiles_enabled_flag = true;

    if tiles_enabled_flag {
        num_tile_columns_minus1 = r.ue()?.min(18) as u8;
        num_tile_rows_minus1 = r.ue()?.min(20) as u8;
        uniform_spacing_flag = r.bit()?;
        if !uniform_spacing_flag {
            for _ in 0..num_tile_columns_minus1 {
                column_widths.push(r.ue()? as u16);
            }
            for _ in 0..num_tile_rows_minus1 {
                row_heights.push(r.ue()? as u16);
            }
        }
        loop_filter_across_tiles_enabled_flag = r.bit()?;
    }

    let pps_loop_filter_across_slices_enabled_flag = r.bit()?;
    let deblocking_filter_control_present_flag = r.bit()?;
    let mut deblocking_filter_override_enabled_flag = false;
    let mut pps_deblocking_filter_disabled_flag = false;
    let mut pps_beta_offset_div2 = 0i8;
    let mut pps_tc_offset_div2 = 0i8;

    if deblocking_filter_control_present_flag {
        deblocking_filter_override_enabled_flag = r.bit()?;
        pps_deblocking_filter_disabled_flag = r.bit()?;
        if !pps_deblocking_filter_disabled_flag {
            pps_beta_offset_div2 = r.se()? as i8;
            pps_tc_offset_div2 = r.se()? as i8;
        }
    }

    let pps_scaling_list_data_present_flag = r.bit()?;
    let pps_scaling_list = if pps_scaling_list_data_present_flag {
        Some(parse_scaling_list_data(&mut r)?)
    } else {
        None
    };

    let lists_modification_present_flag = r.bit()?;
    let log2_parallel_merge_level_minus2 = r.ue()? as u8;
    let slice_segment_header_extension_present_flag = r.bit()?;

    let parsed = ParsedPps {
        dependent_slice_segments_enabled_flag,
        output_flag_present_flag,
        num_extra_slice_header_bits,
        sign_data_hiding_enabled_flag,
        cabac_init_present_flag,
        num_ref_idx_l0_default_active_minus1,
        num_ref_idx_l1_default_active_minus1,
        init_qp_minus26,
        constrained_intra_pred_flag,
        transform_skip_enabled_flag,
        cu_qp_delta_enabled_flag,
        diff_cu_qp_delta_depth,
        pps_cb_qp_offset,
        pps_cr_qp_offset,
        pps_slice_chroma_qp_offsets_present_flag,
        weighted_pred_flag,
        weighted_bipred_flag,
        transquant_bypass_enabled_flag,
        tiles_enabled_flag,
        entropy_coding_sync_enabled_flag,
        num_tile_columns_minus1,
        num_tile_rows_minus1,
        uniform_spacing_flag,
        column_widths,
        row_heights,
        pps_loop_filter_across_slices_enabled_flag,
        deblocking_filter_control_present_flag,
        deblocking_filter_override_enabled_flag,
        pps_deblocking_filter_disabled_flag,
        pps_beta_offset_div2,
        pps_tc_offset_div2,
        pps_scaling_list_data_present_flag,
        lists_modification_present_flag,
        log2_parallel_merge_level_minus2,
        slice_segment_header_extension_present_flag,
        loop_filter_across_tiles_enabled_flag,
        pps_scaling_list,
    };

    Ok(VaPps {
        pps_id: pps_id as u8,
        sps_id: sps_id as u8,
        parsed,
    })
}

// ── Multi-frame slice header parser ─────────────────────────────────────────

/// Peek `slice_pic_parameter_set_id` from a raw slice NAL unit.
pub(crate) fn peek_slice_pps_id(nal: &[u8]) -> Result<u8, BackendError> {
    if nal.len() < 3 {
        return Err(BackendError::Decode("truncated slice NAL".into()));
    }
    let nal_type = (nal[0] >> 1) & 0x3F;
    let (rbsp, _) = strip_ep(&nal[2..nal.len().min(32)]);
    let mut r = BitReader::new(&rbsp);
    let _first = r.bit()?;
    if is_irap(nal_type) {
        let _no_output_prior = r.bit()?;
    }
    let pps_id = r.ue()?;
    if pps_id >= 64 {
        return Err(BackendError::Decode("slice PPS ID > 63".into()));
    }
    Ok(pps_id as u8)
}

/// Parse a full I/P/B slice segment header for VA-API submission.
pub(crate) fn parse_video_slice(
    nal: &[u8],
    sps: &VaSps,
    pps: &VaPps,
) -> Result<VideoSliceHeader, BackendError> {
    if nal.len() < 3 {
        return Err(BackendError::Decode("truncated slice NAL".into()));
    }
    let nal_type = (nal[0] >> 1) & 0x3F;
    let temporal_id = (nal[1] & 0x07).saturating_sub(1);
    if !is_vcl(nal_type) {
        return Err(BackendError::Decode(
            "non-VCL NAL passed to slice parser".into(),
        ));
    }

    // Only strip emulation prevention bytes on the prefix needed for the slice header
    // (capped conservatively, fallback to full slice if entry points are huge).
    let (rbsp, ep_positions) = strip_ep(&nal[2..]);
    let mut r = BitReader::new(&rbsp);

    let first_slice_segment_in_pic = r.bit()?;
    let no_output_of_prior_pics = if is_irap(nal_type) { r.bit()? } else { false };
    let pps_id = r.ue()? as u8;
    if pps_id != pps.pps_id {
        return Err(BackendError::Decode("slice PPS ID mismatch".into()));
    }

    let (dependent_slice_segment, slice_segment_address) = if !first_slice_segment_in_pic {
        let dep = if pps.parsed.dependent_slice_segments_enabled_flag {
            r.bit()?
        } else {
            false
        };
        let ctb_log2 = u32::from(sps.parsed.log2_min_luma_coding_block_size_minus3)
            + 3
            + u32::from(sps.parsed.log2_diff_max_min_luma_coding_block_size);
        let ctb_size = 1u32 << ctb_log2;
        let pic_ctbs = sps.parsed.pic_width_in_luma_samples.div_ceil(ctb_size)
            * sps.parsed.pic_height_in_luma_samples.div_ceil(ctb_size);
        let addr_bits = ceil_log2(pic_ctbs);
        let addr = r.bits(addr_bits)?;
        (dep, addr)
    } else {
        (false, 0)
    };

    if dependent_slice_segment {
        // Dependent slices inherit the remaining header fields from the preceding
        // independent slice; only entry points / byte alignment follow.
        let num_entry_point_offsets = skip_entry_points_and_ext(&mut r, &pps.parsed)?;
        r.byte_align_after_trailing_one()?;
        let rbsp_offset = r.bit_position() / 8;
        let (ebsp_offset, ep_in_hdr) = rbsp_to_ebsp_offset(rbsp_offset, &ep_positions);
        return Ok(VideoSliceHeader {
            nal_type,
            temporal_id,
            first_slice_segment_in_pic,
            no_output_of_prior_pics,
            dependent_slice_segment: true,
            slice_segment_address,
            slice_type: 2,
            pic_output_flag: true,
            colour_plane_id: 0,
            pic_order_cnt_lsb: 0,
            short_term_rps_idx: 0,
            inline_short_term_rps: None,
            st_rps_bits: 0,
            long_term_refs: Vec::new(),
            temporal_mvp_enabled: false,
            sao_luma: false,
            sao_chroma: false,
            num_ref_idx_l0_active: 0,
            num_ref_idx_l1_active: 0,
            ref_pic_list_mod_flag: [false; 2],
            ref_pic_list_mod: [[0; 15]; 2],
            mvd_l1_zero: false,
            cabac_init: false,
            collocated_from_l0: true,
            collocated_ref_idx: 0,
            pred_weight_table: None,
            five_minus_max_num_merge_cand: 5,
            slice_qp_delta: 0,
            slice_cb_qp_offset: 0,
            slice_cr_qp_offset: 0,
            deblocking_disabled: false,
            beta_offset_div2: 0,
            tc_offset_div2: 0,
            loop_filter_across_slices: false,
            num_entry_point_offsets,
            data_byte_offset: 2 + ebsp_offset as u32,
            header_ep_bytes: ep_in_hdr as u16,
        });
    }

    r.skip_bits(usize::from(pps.parsed.num_extra_slice_header_bits))?;

    let slice_type_raw = r.ue()?;
    if slice_type_raw > 2 {
        return Err(BackendError::Decode("invalid HEVC slice_type".into()));
    }
    let slice_type = slice_type_raw as u8;

    let pic_output_flag = if pps.parsed.output_flag_present_flag {
        r.bit()?
    } else {
        true
    };
    let colour_plane_id = if sps.parsed.separate_colour_plane_flag {
        r.bits(2)? as u8
    } else {
        0
    };

    let mut pic_order_cnt_lsb = 0u32;
    let mut short_term_rps_idx = 0u8;
    let mut inline_short_term_rps = None;
    let mut st_rps_bits = 0u32;
    let mut long_term_refs = Vec::new();
    let mut temporal_mvp_enabled = false;

    if !is_idr(nal_type) {
        let poc_bits = u32::from(sps.parsed.log2_max_pic_order_cnt_lsb_minus4) + 4;
        pic_order_cnt_lsb = r.bits(poc_bits)?;

        let st_rps_sps_flag = r.bit()?;
        if !st_rps_sps_flag {
            let start_bit = r.bit_position();
            let rps = parse_st_rps(
                &mut r,
                sps.parsed.num_short_term_ref_pic_sets,
                sps.parsed.num_short_term_ref_pic_sets,
                &sps.short_term_rps,
            )?;
            let end_bit = r.bit_position();
            st_rps_bits = (end_bit - start_bit) as u32;
            inline_short_term_rps = Some(rps);
            short_term_rps_idx = sps.parsed.num_short_term_ref_pic_sets;
        } else if sps.parsed.num_short_term_ref_pic_sets > 1 {
            let bits = ceil_log2(u32::from(sps.parsed.num_short_term_ref_pic_sets));
            short_term_rps_idx = r.bits(bits)? as u8;
        }

        if sps.parsed.long_term_ref_pics_present_flag {
            let num_lt_sps = sps.lt_sps_poc_lsb.len();
            let num_long_term_sps = if num_lt_sps > 0 { r.ue()? } else { 0 };
            let num_long_term_pics = r.ue()?;
            if num_long_term_sps as usize > num_lt_sps
                || num_long_term_sps > 16
                || num_long_term_pics > 16
                || num_long_term_sps + num_long_term_pics > 16
            {
                return Err(BackendError::Decode("long-term ref count > 16".into()));
            }
            let total_lt = num_long_term_sps + num_long_term_pics;
            let mut prev_cycle = 0u32;
            for i in 0..total_lt {
                let (poc_lsb_lt, used_by_curr_pic_lt) = if i < num_long_term_sps {
                    let lt_idx = if num_lt_sps > 1 {
                        r.bits(ceil_log2(num_lt_sps as u32))? as usize
                    } else {
                        0
                    };
                    if lt_idx >= num_lt_sps {
                        return Err(BackendError::Decode("lt_idx_sps out of range".into()));
                    }
                    (sps.lt_sps_poc_lsb[lt_idx], sps.lt_sps_used[lt_idx])
                } else {
                    (r.bits(poc_bits)?, r.bit()?)
                };
                let delta_poc_msb_present = r.bit()?;
                let delta_poc_msb_cycle_lt = if delta_poc_msb_present {
                    let d = r.ue()?;
                    let c = if i == 0 || i == num_long_term_sps {
                        d
                    } else {
                        prev_cycle.wrapping_add(d)
                    };
                    prev_cycle = c;
                    c
                } else {
                    0
                };
                long_term_refs.push(LtRefEntry {
                    poc_lsb_lt,
                    used_by_curr_pic_lt,
                    delta_poc_msb_present,
                    delta_poc_msb_cycle_lt,
                });
            }
        }

        if sps.parsed.sps_temporal_mvp_enabled_flag {
            temporal_mvp_enabled = r.bit()?;
        }
    }

    let chroma_array_type = if sps.parsed.separate_colour_plane_flag {
        0
    } else {
        sps.parsed.chroma_format_idc
    };
    let (sao_luma, sao_chroma) = if sps.parsed.sample_adaptive_offset_enabled_flag {
        let luma = r.bit()?;
        let chroma = if chroma_array_type != 0 {
            r.bit()?
        } else {
            false
        };
        (luma, chroma)
    } else {
        (false, false)
    };

    let mut num_ref_idx_l0_active = if slice_type != 2 {
        pps.parsed.num_ref_idx_l0_default_active_minus1 + 1
    } else {
        0
    };
    let mut num_ref_idx_l1_active = if slice_type == 0 {
        pps.parsed.num_ref_idx_l1_default_active_minus1 + 1
    } else {
        0
    };
    let mut ref_pic_list_mod_flag = [false; 2];
    let mut ref_pic_list_mod = [[0u8; 15]; 2];
    let mut mvd_l1_zero = false;
    let mut cabac_init = false;
    let mut collocated_from_l0 = true;
    let mut collocated_ref_idx = 0u8;
    let mut pred_weight_table = None;
    let mut five_minus_max_num_merge_cand = 5u8;

    if slice_type != 2 {
        if r.bit()? {
            let v0 = r.ue()?;
            if v0 > 14 {
                return Err(BackendError::Decode("num_ref_idx_l0_active > 15".into()));
            }
            num_ref_idx_l0_active = v0 as u8 + 1;
            if slice_type == 0 {
                let v1 = r.ue()?;
                if v1 > 14 {
                    return Err(BackendError::Decode("num_ref_idx_l1_active > 15".into()));
                }
                num_ref_idx_l1_active = v1 as u8 + 1;
            }
        }

        if pps.parsed.lists_modification_present_flag {
            let total_curr = count_total_curr(
                sps,
                short_term_rps_idx,
                inline_short_term_rps.as_ref(),
                &long_term_refs,
            );
            if total_curr > 1 {
                let bits = ceil_log2(total_curr).max(1);
                let l0_flag = r.bit()?;
                ref_pic_list_mod_flag[0] = l0_flag;
                if l0_flag {
                    for entry in ref_pic_list_mod[0]
                        .iter_mut()
                        .take(num_ref_idx_l0_active as usize)
                    {
                        *entry = r.bits(bits)? as u8;
                    }
                }
                if slice_type == 0 {
                    let l1_flag = r.bit()?;
                    ref_pic_list_mod_flag[1] = l1_flag;
                    if l1_flag {
                        for entry in ref_pic_list_mod[1]
                            .iter_mut()
                            .take(num_ref_idx_l1_active as usize)
                        {
                            *entry = r.bits(bits)? as u8;
                        }
                    }
                }
            }
        }

        if slice_type == 0 {
            mvd_l1_zero = r.bit()?;
        }
        if pps.parsed.cabac_init_present_flag {
            cabac_init = r.bit()?;
        }
        if temporal_mvp_enabled {
            if slice_type == 0 {
                collocated_from_l0 = r.bit()?;
            }
            let max_ref = if collocated_from_l0 {
                num_ref_idx_l0_active
            } else {
                num_ref_idx_l1_active
            };
            if max_ref > 1 {
                collocated_ref_idx = r.ue()? as u8;
            }
        }

        if (pps.parsed.weighted_pred_flag && slice_type == 1)
            || (pps.parsed.weighted_bipred_flag && slice_type == 0)
        {
            pred_weight_table = Some(parse_pred_weight_table(
                &mut r,
                chroma_array_type,
                slice_type,
                num_ref_idx_l0_active,
                num_ref_idx_l1_active,
            )?);
        }

        five_minus_max_num_merge_cand = r.ue()?.min(4) as u8;
    }

    let slice_qp_delta = r.se()? as i8;
    let (slice_cb_qp_offset, slice_cr_qp_offset) =
        if pps.parsed.pps_slice_chroma_qp_offsets_present_flag {
            (r.se()? as i8, r.se()? as i8)
        } else {
            (0, 0)
        };

    let deblocking_override = if pps.parsed.deblocking_filter_override_enabled_flag {
        r.bit()?
    } else {
        false
    };
    let (deblocking_disabled, beta_offset_div2, tc_offset_div2) = if deblocking_override {
        let disabled = r.bit()?;
        if !disabled {
            (false, r.se()? as i8, r.se()? as i8)
        } else {
            (true, 0, 0)
        }
    } else {
        (
            pps.parsed.pps_deblocking_filter_disabled_flag,
            pps.parsed.pps_beta_offset_div2,
            pps.parsed.pps_tc_offset_div2,
        )
    };

    let loop_filter_across_slices = if pps.parsed.pps_loop_filter_across_slices_enabled_flag
        && (sao_luma || sao_chroma || !deblocking_disabled)
    {
        r.bit()?
    } else {
        pps.parsed.pps_loop_filter_across_slices_enabled_flag
    };

    let num_entry_point_offsets = skip_entry_points_and_ext(&mut r, &pps.parsed)?;
    r.byte_align_after_trailing_one()?;

    let rbsp_offset = r.bit_position() / 8;
    let (ebsp_offset, ep_in_hdr) = rbsp_to_ebsp_offset(rbsp_offset, &ep_positions);

    Ok(VideoSliceHeader {
        nal_type,
        temporal_id,
        first_slice_segment_in_pic,
        no_output_of_prior_pics,
        dependent_slice_segment: false,
        slice_segment_address,
        slice_type,
        pic_output_flag,
        colour_plane_id,
        pic_order_cnt_lsb,
        short_term_rps_idx,
        inline_short_term_rps,
        st_rps_bits,
        long_term_refs,
        temporal_mvp_enabled,
        sao_luma,
        sao_chroma,
        num_ref_idx_l0_active,
        num_ref_idx_l1_active,
        ref_pic_list_mod_flag,
        ref_pic_list_mod,
        mvd_l1_zero,
        cabac_init,
        collocated_from_l0,
        collocated_ref_idx,
        pred_weight_table,
        five_minus_max_num_merge_cand,
        slice_qp_delta,
        slice_cb_qp_offset,
        slice_cr_qp_offset,
        deblocking_disabled,
        beta_offset_div2,
        tc_offset_div2,
        loop_filter_across_slices,
        num_entry_point_offsets,
        data_byte_offset: 2 + ebsp_offset as u32,
        header_ep_bytes: ep_in_hdr as u16,
    })
}

fn skip_entry_points_and_ext(r: &mut BitReader<'_>, pps: &ParsedPps) -> Result<u16, BackendError> {
    let mut num_ep = 0u16;
    if pps.tiles_enabled_flag || pps.entropy_coding_sync_enabled_flag {
        let n = r.ue()?;
        num_ep = n.min(u32::from(u16::MAX)) as u16;
        if n > 0 {
            let len_minus1 = r.ue()?;
            if len_minus1 > 31 {
                return Err(BackendError::Decode("offset_len_minus1 > 31".into()));
            }
            for _ in 0..n {
                let _ = r.bits(len_minus1 + 1)?;
            }
        }
    }
    if pps.slice_segment_header_extension_present_flag {
        let ext_len = r.ue()?;
        for _ in 0..ext_len {
            let _ = r.bits(8)?;
        }
    }
    Ok(num_ep)
}

/// Convert an RBSP byte offset (after the 2-byte NAL header) into `(ebsp_offset, ep_count_before)`.
fn rbsp_to_ebsp_offset(rbsp_offset: usize, ep_positions: &[usize]) -> (usize, usize) {
    let mut ep_in_header = 0usize;
    for (i, &ep_ebsp_pos) in ep_positions.iter().enumerate() {
        let ep_rbsp_pos = ep_ebsp_pos - i;
        if ep_rbsp_pos < rbsp_offset {
            ep_in_header += 1;
        } else {
            break;
        }
    }
    (rbsp_offset + ep_in_header, ep_in_header)
}

fn count_total_curr(
    sps: &VaSps,
    rps_idx: u8,
    inline_rps: Option<&StRps>,
    lt_refs: &[LtRefEntry],
) -> u32 {
    let mut count = 0u32;
    let rps = inline_rps.or_else(|| sps.short_term_rps.get(rps_idx as usize));
    if let Some(rps) = rps {
        for &u in rps.used_s0.iter().take(rps.num_negative as usize) {
            if u {
                count += 1;
            }
        }
        for &u in rps.used_s1.iter().take(rps.num_positive as usize) {
            if u {
                count += 1;
            }
        }
    }
    for lt in lt_refs {
        if lt.used_by_curr_pic_lt {
            count += 1;
        }
    }
    count
}

fn parse_pred_weight_table(
    r: &mut BitReader<'_>,
    chroma_array_type: u8,
    slice_type: u8,
    num_l0: u8,
    num_l1: u8,
) -> Result<VaPredWeightTable, BackendError> {
    let mut wt = VaPredWeightTable::default();
    let luma_wd = r.ue()?;
    if luma_wd > 7 {
        return Err(BackendError::Decode("luma_log2_weight_denom > 7".into()));
    }
    wt.luma_log2_weight_denom = luma_wd as u8;
    let chroma_wd = if chroma_array_type != 0 {
        let d = r.se()?;
        wt.delta_chroma_log2_weight_denom = d as i8;
        (luma_wd as i32 + d).clamp(0, 7) as u8
    } else {
        0
    };
    let chroma_denom = 1i32 << chroma_wd;

    let mut luma_flag_l0 = [false; 15];
    let mut chroma_flag_l0 = [false; 15];
    for f in luma_flag_l0.iter_mut().take(num_l0 as usize) {
        *f = r.bit()?;
    }
    if chroma_array_type != 0 {
        for f in chroma_flag_l0.iter_mut().take(num_l0 as usize) {
            *f = r.bit()?;
        }
    }
    for i in 0..num_l0 as usize {
        if luma_flag_l0[i] {
            wt.delta_luma_weight_l0[i] = r.se()? as i8;
            wt.luma_offset_l0[i] = r.se()? as i8;
        }
        if chroma_flag_l0[i] {
            for j in 0..2 {
                let dw = r.se()?;
                let doff = r.se()?;
                wt.delta_chroma_weight_l0[i][j] = dw as i8;
                let w = chroma_denom + dw;
                let off = (doff - ((128 * w) >> chroma_wd) + 128).clamp(-128, 127);
                wt.chroma_offset_l0[i][j] = off as i8;
            }
        }
    }

    if slice_type == 0 {
        let mut luma_flag_l1 = [false; 15];
        let mut chroma_flag_l1 = [false; 15];
        for f in luma_flag_l1.iter_mut().take(num_l1 as usize) {
            *f = r.bit()?;
        }
        if chroma_array_type != 0 {
            for f in chroma_flag_l1.iter_mut().take(num_l1 as usize) {
                *f = r.bit()?;
            }
        }
        for i in 0..num_l1 as usize {
            if luma_flag_l1[i] {
                wt.delta_luma_weight_l1[i] = r.se()? as i8;
                wt.luma_offset_l1[i] = r.se()? as i8;
            }
            if chroma_flag_l1[i] {
                for j in 0..2 {
                    let dw = r.se()?;
                    let doff = r.se()?;
                    wt.delta_chroma_weight_l1[i][j] = dw as i8;
                    let w = chroma_denom + dw;
                    let off = (doff - ((128 * w) >> chroma_wd) + 128).clamp(-128, 127);
                    wt.chroma_offset_l1[i][j] = off as i8;
                }
            }
        }
    }

    Ok(wt)
}
