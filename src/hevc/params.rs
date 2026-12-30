//! HEVC parameter set parsing (VPS, SPS, PPS)

use alloc::string::ToString;
use alloc::vec::Vec;

use super::bitstream::BitstreamReader;
use super::refpic::{self, LongTermRefPicSps, ShortTermRefPicSet};
use crate::error::HevcError;

use super::Result;
use whereat::at;

/// Upper bound for `pic_width_in_luma_samples` and
/// `pic_height_in_luma_samples` enforced at SPS parse time.
///
/// HEVC Level 6.2 caps luma dimensions at 8192×4320; we accept up to
/// 16384 on each axis to allow some headroom for non-conforming but
/// plausible content while rejecting crafted u32-scale values that
/// would otherwise feed the picture-buffer allocator with attacker-
/// chosen sizes.
pub const MAX_SPS_DIM: u32 = 16384;

/// Video Parameter Set
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Vps {
    /// VPS ID
    pub vps_id: u8,
    /// Base layer internal flag
    pub base_layer_internal_flag: bool,
    /// Base layer available flag
    pub base_layer_available_flag: bool,
    /// Max layers minus 1
    pub max_layers_minus1: u8,
    /// Max sub-layers minus 1
    pub max_sub_layers_minus1: u8,
    /// Temporal ID nesting flag
    pub temporal_id_nesting_flag: bool,
    /// Profile tier level
    pub ptl: ProfileTierLevel,
}

/// Sequence Parameter Set
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Sps {
    /// SPS ID
    pub sps_id: u8,
    /// VPS ID
    pub vps_id: u8,
    /// Max sub-layers minus 1
    pub max_sub_layers_minus1: u8,
    /// Temporal ID nesting flag
    pub temporal_id_nesting_flag: bool,
    /// Profile tier level
    pub ptl: ProfileTierLevel,
    /// Chroma format IDC (0=monochrome, 1=4:2:0, 2=4:2:2, 3=4:4:4)
    pub chroma_format_idc: u8,
    /// Separate color plane flag
    pub separate_colour_plane_flag: bool,
    /// Picture width in luma samples
    pub pic_width_in_luma_samples: u32,
    /// Picture height in luma samples
    pub pic_height_in_luma_samples: u32,
    /// Conformance window flag
    pub conformance_window_flag: bool,
    /// Conformance window offsets (left, right, top, bottom)
    pub conf_win_offset: (u32, u32, u32, u32),
    /// Bit depth luma minus 8
    pub bit_depth_luma_minus8: u8,
    /// Bit depth chroma minus 8
    pub bit_depth_chroma_minus8: u8,
    /// Log2 max POC LSB minus 4
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    /// Sub-layer ordering info present flag
    pub sub_layer_ordering_info_present_flag: bool,
    /// Per-sub-layer `sps_max_dec_pic_buffering_minus1[i]` (H.265 7.4.3.2.1)
    pub sps_max_dec_pic_buffering_minus1: Vec<u8>,
    /// Per-sub-layer `sps_max_num_reorder_pics[i]` (H.265 7.4.3.2.1)
    pub sps_max_num_reorder_pics: Vec<u8>,
    /// Per-sub-layer `sps_max_latency_increase_plus1[i]` (H.265 7.4.3.2.1)
    pub sps_max_latency_increase_plus1: Vec<u32>,
    /// Log2 min luma coding block size minus 3
    pub log2_min_luma_coding_block_size_minus3: u8,
    /// Log2 diff max min luma coding block size
    pub log2_diff_max_min_luma_coding_block_size: u8,
    /// Log2 min luma transform block size minus 2
    pub log2_min_luma_transform_block_size_minus2: u8,
    /// Log2 diff max min luma transform block size
    pub log2_diff_max_min_luma_transform_block_size: u8,
    /// Max transform hierarchy depth inter
    pub max_transform_hierarchy_depth_inter: u8,
    /// Max transform hierarchy depth intra
    pub max_transform_hierarchy_depth_intra: u8,
    /// Scaling list enabled flag
    pub scaling_list_enabled_flag: bool,
    /// Scaling list data (if enabled)
    pub scaling_list: Option<ScalingListData>,
    /// AMP enabled flag
    pub amp_enabled_flag: bool,
    /// SAO enabled flag
    pub sample_adaptive_offset_enabled_flag: bool,
    /// PCM enabled flag
    pub pcm_enabled_flag: bool,
    /// PCM parameters (if enabled)
    pub pcm_params: Option<PcmParams>,
    /// Number of short-term reference picture sets
    pub num_short_term_ref_pic_sets: u8,
    /// Parsed short-term reference picture sets from SPS
    pub short_term_rps: Vec<ShortTermRefPicSet>,
    /// Long-term reference pictures present flag
    pub long_term_ref_pics_present_flag: bool,
    /// Long-term reference picture info from SPS
    pub long_term_ref_pics_sps: LongTermRefPicSps,
    /// Temporal MVP enabled flag
    pub sps_temporal_mvp_enabled_flag: bool,
    /// Strong intra smoothing enabled flag
    pub strong_intra_smoothing_enabled_flag: bool,
    /// VUI parameters present flag
    pub vui_parameters_present_flag: bool,
    /// Video full range flag (from VUI). true = full \[0,255\], false = limited \[16,235\]
    pub video_full_range_flag: bool,
    /// Matrix coefficients (from VUI). 1=BT.709, 5/6=BT.601, 9=BT.2020
    pub matrix_coeffs: u8,
    /// Color primaries (from VUI). 1=BT.709, 9=BT.2020, 12=Display P3, 2=unspecified
    pub color_primaries: u8,
    /// Transfer characteristics (from VUI). 1=BT.709, 13=sRGB, 16=PQ, 18=HLG, 2=unspecified
    pub transfer_characteristics: u8,
    // --- sps_range_extension flags (H.265 7.3.2.2.2), default false ---
    /// `transform_skip_rotation_enabled_flag`
    pub transform_skip_rotation_enabled_flag: bool,
    /// `transform_skip_context_enabled_flag`
    pub transform_skip_context_enabled_flag: bool,
    /// `implicit_rdpcm_enabled_flag` — gates intra residual DPCM (modes 10/26)
    pub implicit_rdpcm_enabled_flag: bool,
    /// `explicit_rdpcm_enabled_flag`
    pub explicit_rdpcm_enabled_flag: bool,
    /// `extended_precision_processing_flag`
    pub extended_precision_processing_flag: bool,
    /// `intra_smoothing_disabled_flag`
    pub intra_smoothing_disabled_flag: bool,
    /// `high_precision_offsets_enabled_flag`
    pub high_precision_offsets_enabled_flag: bool,
    /// `persistent_rice_adaptation_enabled_flag` — RExt coeff_abs_level Rice init
    pub persistent_rice_adaptation_enabled_flag: bool,
    /// `cabac_bypass_alignment_enabled_flag`
    pub cabac_bypass_alignment_enabled_flag: bool,
}

impl Sps {
    /// Get ChromaArrayType
    pub fn chroma_array_type(&self) -> u8 {
        if self.separate_colour_plane_flag {
            0
        } else {
            self.chroma_format_idc
        }
    }

    /// Get bit depth for luma
    pub fn bit_depth_y(&self) -> u8 {
        8 + self.bit_depth_luma_minus8
    }

    /// Get bit depth for chroma
    pub fn bit_depth_c(&self) -> u8 {
        8 + self.bit_depth_chroma_minus8
    }

    /// Get log2 of min coding block size
    pub fn log2_min_cb_size(&self) -> u8 {
        self.log2_min_luma_coding_block_size_minus3 + 3
    }

    /// Get log2 of max coding block size (CTB size)
    pub fn log2_ctb_size(&self) -> u8 {
        self.log2_min_cb_size() + self.log2_diff_max_min_luma_coding_block_size
    }

    /// Get CTB size in samples
    pub fn ctb_size(&self) -> u32 {
        1 << self.log2_ctb_size()
    }

    /// Get picture width in CTBs
    pub fn pic_width_in_ctbs(&self) -> u32 {
        self.pic_width_in_luma_samples.div_ceil(self.ctb_size())
    }

    /// Get picture height in CTBs
    pub fn pic_height_in_ctbs(&self) -> u32 {
        self.pic_height_in_luma_samples.div_ceil(self.ctb_size())
    }

    /// Get log2 of min transform block size
    pub fn log2_min_tb_size(&self) -> u8 {
        self.log2_min_luma_transform_block_size_minus2 + 2
    }

    /// Get log2 of max transform block size
    pub fn log2_max_tb_size(&self) -> u8 {
        self.log2_min_tb_size() + self.log2_diff_max_min_luma_transform_block_size
    }

    /// Maximum DPB buffering size for the highest sub-layer (`sps_max_dec_pic_buffering_minus1 + 1`).
    pub fn max_dec_pic_buffering(&self) -> usize {
        self.sps_max_dec_pic_buffering_minus1
            .last()
            .map(|&v| (v as usize) + 1)
            .unwrap_or(1)
            .clamp(1, 16)
    }

    /// Maximum number of reordered pictures for the highest sub-layer.
    pub fn max_num_reorder_pics(&self) -> usize {
        self.sps_max_num_reorder_pics
            .last()
            .map(|&v| v as usize)
            .unwrap_or(0)
            .min(16)
    }

    /// `SpsMaxLatencyPictures` for the highest sub-layer, or `None` when
    /// `sps_max_latency_increase_plus1 == 0` (H.265 7-9).
    pub fn max_latency_pictures(&self) -> Option<u32> {
        let plus1 = self
            .sps_max_latency_increase_plus1
            .last()
            .copied()
            .unwrap_or(0);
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
}

/// PCM parameters
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PcmParams {
    /// PCM sample bit depth luma minus 1
    pub pcm_sample_bit_depth_luma_minus1: u8,
    /// PCM sample bit depth chroma minus 1
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    /// Log2 min PCM luma coding block size minus 3
    pub log2_min_pcm_luma_coding_block_size_minus3: u8,
    /// Log2 diff max min PCM luma coding block size
    pub log2_diff_max_min_pcm_luma_coding_block_size: u8,
    /// PCM loop filter disabled flag
    pub pcm_loop_filter_disabled_flag: bool,
}

/// HEVC scaling list data (H.265 7.3.4)
///
/// Stores per-coefficient scaling factors for dequantization.
/// sizeId: 0=4x4, 1=8x8, 2=16x16, 3=32x32
/// matrixId: 0-2=intra(Y,Cb,Cr), 3-5=inter(Y,Cb,Cr)
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ScalingListData {
    /// ScalingList coefficients in diagonal scan order.
    /// \[sizeId\]\[matrixId\]\[coef_index\]
    /// sizeId 0: 16 coefficients, sizeId 1-3: 64 coefficients
    pub lists: [[[u8; 64]; 6]; 4],
    /// DC coefficients for 16x16 (sizeId=2) and 32x32 (sizeId=3)
    /// Index 0 = sizeId 2, index 1 = sizeId 3
    pub dc_coef: [[u8; 6]; 2],
}

impl Default for ScalingListData {
    fn default() -> Self {
        Self::new_default()
    }
}

impl ScalingListData {
    /// Create scaling list with H.265 default values (Tables 7-5, 7-6)
    pub fn new_default() -> Self {
        let mut data = Self {
            lists: [[[16; 64]; 6]; 4],
            dc_coef: [[16; 6]; 2],
        };

        // Table 7-5: 4x4 default is all 16s (already set)

        // Table 7-6: 8x8/16x16/32x32 defaults
        // Intra (matrixId 0,1,2)
        #[rustfmt::skip]
        const DEFAULT_INTRA_8X8: [u8; 64] = [
            16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18,
            17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24, 22, 22, 24,
            24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
            29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
        ];
        // Inter (matrixId 3,4,5)
        #[rustfmt::skip]
        const DEFAULT_INTER_8X8: [u8; 64] = [
            16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18,
            18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24, 24, 24, 24,
            24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
            28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
        ];

        for matrices in &mut data.lists[1..4] {
            for matrix in &mut matrices[0..3] {
                *matrix = DEFAULT_INTRA_8X8;
            }
            for matrix in &mut matrices[3..6] {
                *matrix = DEFAULT_INTER_8X8;
            }
        }

        data
    }

    /// Create flat scaling list (all 16s) — equivalent to scaling_list_enabled_flag=0
    #[allow(dead_code)]
    pub fn new_flat() -> Self {
        Self {
            lists: [[[16; 64]; 6]; 4],
            dc_coef: [[16; 6]; 2],
        }
    }

    /// Get the scaling factor m\[x\]\[y\] for a given transform block.
    ///
    /// `log2_size`: log2 of transform block size (2=4x4, 3=8x8, 4=16x16, 5=32x32)
    /// `matrix_id`: from Table 7-4 (intra Y=0, intra Cb=1, intra Cr=2, inter Y=3, etc.)
    /// `x`, `y`: position within the transform block
    #[inline]
    pub fn get_scaling_factor(&self, log2_size: u8, matrix_id: u8, x: u32, y: u32) -> u8 {
        let size_id = (log2_size - 2) as usize;
        let mid = matrix_id as usize;

        match size_id {
            0 => {
                // 4x4: direct lookup via diagonal scan
                let idx = DIAG_SCAN_4X4_INV[y as usize][x as usize];
                self.lists[0][mid][idx]
            }
            1 => {
                // 8x8: direct lookup via diagonal scan
                let idx = DIAG_SCAN_8X8_INV[y as usize][x as usize];
                self.lists[1][mid][idx]
            }
            2 => {
                // 16x16: upscale from 8x8, DC override at (0,0)
                if x == 0 && y == 0 {
                    return self.dc_coef[0][mid];
                }
                let rx = (x / 2) as usize;
                let ry = (y / 2) as usize;
                let idx = DIAG_SCAN_8X8_INV[ry][rx];
                self.lists[2][mid][idx]
            }
            3 => {
                // 32x32: upscale from 8x8, DC override at (0,0)
                if x == 0 && y == 0 {
                    return self.dc_coef[1][mid];
                }
                let rx = (x / 4) as usize;
                let ry = (y / 4) as usize;
                let idx = DIAG_SCAN_8X8_INV[ry][rx];
                self.lists[3][mid][idx]
            }
            _ => 16,
        }
    }
}

/// Inverse diagonal scan for 4x4: DIAG_SCAN_4X4_INV[y][x] = scan_index
#[rustfmt::skip]
static DIAG_SCAN_4X4_INV: [[usize; 4]; 4] = [
    [ 0,  1,  3,  6],
    [ 2,  4,  7, 10],
    [ 5,  8, 11, 13],
    [ 9, 12, 14, 15],
];

/// Inverse diagonal scan for 8x8: DIAG_SCAN_8X8_INV[y][x] = scan_index
#[rustfmt::skip]
static DIAG_SCAN_8X8_INV: [[usize; 8]; 8] = [
    [ 0,  1,  3,  6, 10, 15, 21, 28],
    [ 2,  4,  7, 11, 16, 22, 29, 36],
    [ 5,  8, 12, 17, 23, 30, 37, 43],
    [ 9, 13, 18, 24, 31, 38, 44, 49],
    [14, 19, 25, 32, 39, 45, 50, 54],
    [20, 26, 33, 40, 46, 51, 55, 58],
    [27, 34, 41, 47, 52, 56, 59, 61],
    [35, 42, 48, 53, 57, 60, 62, 63],
];

/// Picture Parameter Set
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Pps {
    /// PPS ID
    pub pps_id: u8,
    /// SPS ID
    pub sps_id: u8,
    /// Dependent slice segments enabled flag
    pub dependent_slice_segments_enabled_flag: bool,
    /// Output flag present flag
    pub output_flag_present_flag: bool,
    /// Num extra slice header bits
    pub num_extra_slice_header_bits: u8,
    /// Sign data hiding enabled flag
    pub sign_data_hiding_enabled_flag: bool,
    /// Cabac init present flag
    pub cabac_init_present_flag: bool,
    /// Num ref idx L0 default active minus 1
    pub num_ref_idx_l0_default_active_minus1: u8,
    /// Num ref idx L1 default active minus 1
    pub num_ref_idx_l1_default_active_minus1: u8,
    /// Init QP minus 26
    pub init_qp_minus26: i8,
    /// Constrained intra pred flag
    pub constrained_intra_pred_flag: bool,
    /// Transform skip enabled flag
    pub transform_skip_enabled_flag: bool,
    /// CU QP delta enabled flag
    pub cu_qp_delta_enabled_flag: bool,
    /// Diff CU QP delta depth
    pub diff_cu_qp_delta_depth: u8,
    /// Cb QP offset
    pub pps_cb_qp_offset: i8,
    /// Cr QP offset
    pub pps_cr_qp_offset: i8,
    /// Slice chroma QP offsets present flag
    pub pps_slice_chroma_qp_offsets_present_flag: bool,
    /// Weighted pred flag
    pub weighted_pred_flag: bool,
    /// Weighted bipred flag
    pub weighted_bipred_flag: bool,
    /// Transquant bypass enabled flag
    pub transquant_bypass_enabled_flag: bool,
    /// Tiles enabled flag
    pub tiles_enabled_flag: bool,
    /// Entropy coding sync enabled flag
    pub entropy_coding_sync_enabled_flag: bool,
    /// Tile info (if tiles enabled)
    pub tile_info: Option<TileInfo>,
    /// Loop filter across slices enabled flag
    pub pps_loop_filter_across_slices_enabled_flag: bool,
    /// Deblocking filter control present flag
    pub deblocking_filter_control_present_flag: bool,
    /// Deblocking filter override enabled flag
    pub deblocking_filter_override_enabled_flag: bool,
    /// Deblocking filter disabled flag
    pub pps_deblocking_filter_disabled_flag: bool,
    /// Beta offset div2
    pub pps_beta_offset_div2: i8,
    /// Tc offset div2
    pub pps_tc_offset_div2: i8,
    /// Scaling list data present flag
    pub pps_scaling_list_data_present_flag: bool,
    /// PPS scaling list data (if present, overrides SPS scaling list)
    pub pps_scaling_list: Option<ScalingListData>,
    /// Lists modification present flag
    pub lists_modification_present_flag: bool,
    /// Log2 parallel merge level minus 2
    pub log2_parallel_merge_level_minus2: u8,
    /// Slice segment header extension present flag
    pub slice_segment_header_extension_present_flag: bool,
    /// Luma and chroma SAO offset shifts from the PPS range extension.
    pub(crate) sao_offset_scale: [u8; 2],
}

/// Tile configuration
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TileInfo {
    /// Number of tile columns minus 1
    pub num_tile_columns_minus1: u16,
    /// Number of tile rows minus 1
    pub num_tile_rows_minus1: u16,
    /// Uniform spacing flag
    pub uniform_spacing_flag: bool,
    /// Column widths (if not uniform)
    pub column_widths: Vec<u16>,
    /// Row heights (if not uniform)
    pub row_heights: Vec<u16>,
    /// Loop filter across tiles enabled flag
    pub loop_filter_across_tiles_enabled_flag: bool,
}

/// Profile tier level information
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct ProfileTierLevel {
    /// General profile space
    pub general_profile_space: u8,
    /// General tier flag
    pub general_tier_flag: bool,
    /// General profile IDC
    pub general_profile_idc: u8,
    /// General profile compatibility flags
    pub general_profile_compatibility_flag: [bool; 32],
    /// General progressive source flag
    pub general_progressive_source_flag: bool,
    /// General interlaced source flag
    pub general_interlaced_source_flag: bool,
    /// General non-packed constraint flag
    pub general_non_packed_constraint_flag: bool,
    /// General frame only constraint flag
    pub general_frame_only_constraint_flag: bool,
    /// General level IDC
    pub general_level_idc: u8,
}

/// Parse a VPS NAL payload.
pub fn parse_vps(data: &[u8]) -> Result<Vps> {
    let mut reader = BitstreamReader::new(data);

    let vps_id = reader.read_bits(4)? as u8;
    let base_layer_internal_flag = reader.read_bit()? != 0;
    let base_layer_available_flag = reader.read_bit()? != 0;
    let max_layers_minus1 = reader.read_bits(6)? as u8;
    let max_sub_layers_minus1 = reader.read_bits(3)? as u8;
    let temporal_id_nesting_flag = reader.read_bit()? != 0;

    // vps_reserved_0xffff_16bits
    let reserved = reader.read_bits(16)?;
    if reserved != 0xFFFF {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "VPS",
            msg: "invalid reserved bits".to_string(),
        }));
    }

    let ptl = parse_profile_tier_level(&mut reader, true, max_sub_layers_minus1)?;

    Ok(Vps {
        vps_id,
        base_layer_internal_flag,
        base_layer_available_flag,
        max_layers_minus1,
        max_sub_layers_minus1,
        temporal_id_nesting_flag,
        ptl,
    })
}

/// Parse and discard `hrd_parameters()` (H.265 E.3.2). We don't use the HRD
/// values but must consume the exact bits to reach `sps_extension_present_flag`.
fn skip_hrd_parameters(
    reader: &mut BitstreamReader,
    common_inf_present: bool,
    max_num_sub_layers_minus1: u8,
) -> Result<()> {
    let mut nal_hrd = false;
    let mut vcl_hrd = false;
    let mut sub_pic_hrd = false;
    if common_inf_present {
        nal_hrd = reader.read_bit()? != 0;
        vcl_hrd = reader.read_bit()? != 0;
        if nal_hrd || vcl_hrd {
            sub_pic_hrd = reader.read_bit()? != 0;
            if sub_pic_hrd {
                reader.read_bits(8)?; // tick_divisor_minus2
                reader.read_bits(5)?; // du_cpb_removal_delay_increment_length_minus1
                reader.read_bit()?; // sub_pic_cpb_params_in_pic_timing_sei_flag
                reader.read_bits(5)?; // dpb_output_delay_du_length_minus1
            }
            reader.read_bits(4)?; // bit_rate_scale
            reader.read_bits(4)?; // cpb_size_scale
            if sub_pic_hrd {
                reader.read_bits(4)?; // cpb_size_du_scale
            }
            reader.read_bits(5)?; // initial_cpb_removal_delay_length_minus1
            reader.read_bits(5)?; // au_cpb_removal_delay_length_minus1
            reader.read_bits(5)?; // dpb_output_delay_length_minus1
        }
    }
    for _ in 0..=max_num_sub_layers_minus1 {
        let fixed_pic_rate_general = reader.read_bit()? != 0;
        let mut fixed_pic_rate_within_cvs = fixed_pic_rate_general;
        if !fixed_pic_rate_general {
            fixed_pic_rate_within_cvs = reader.read_bit()? != 0;
        }
        let mut low_delay_hrd = false;
        if fixed_pic_rate_within_cvs {
            reader.read_ue()?; // elemental_duration_in_tc_minus1
        } else {
            low_delay_hrd = reader.read_bit()? != 0;
        }
        let cpb_cnt = if !low_delay_hrd {
            reader.read_ue()? + 1 // cpb_cnt_minus1 + 1
        } else {
            1
        };
        for &present in &[nal_hrd, vcl_hrd] {
            if present {
                for _ in 0..cpb_cnt {
                    reader.read_ue()?; // bit_rate_value_minus1
                    reader.read_ue()?; // cpb_size_value_minus1
                    if sub_pic_hrd {
                        reader.read_ue()?; // cpb_size_du_value_minus1
                        reader.read_ue()?; // bit_rate_du_value_minus1
                    }
                    reader.read_bit()?; // cbr_flag
                }
            }
        }
    }
    Ok(())
}

/// Parse an SPS NAL payload.
pub fn parse_sps(data: &[u8]) -> Result<Sps> {
    let mut reader = BitstreamReader::new(data);

    let vps_id = reader.read_bits(4)? as u8;
    let max_sub_layers_minus1 = reader.read_bits(3)? as u8;
    let temporal_id_nesting_flag = reader.read_bit()? != 0;

    let ptl = parse_profile_tier_level(&mut reader, true, max_sub_layers_minus1)?;

    let sps_id = reader.read_ue()? as u8;
    let chroma_format_idc = reader.read_ue()? as u8;

    let separate_colour_plane_flag = if chroma_format_idc == 3 {
        reader.read_bit()? != 0
    } else {
        false
    };

    let pic_width_in_luma_samples = reader.read_ue()?;
    let pic_height_in_luma_samples = reader.read_ue()?;

    // Cap luma dimensions before they feed allocators downstream. The HEVC
    // spec's highest non-extension level (6.2) is 8192x4320; we accept up
    // to MAX_SPS_DIM on each axis to leave headroom for unusual but
    // plausible content while still rejecting attacker-crafted u32::MAX
    // values that would drive the picture-buffer allocator into OOM.
    if pic_width_in_luma_samples == 0 || pic_width_in_luma_samples > MAX_SPS_DIM {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "pic_width_in_luma_samples={pic_width_in_luma_samples} out of range (1..={MAX_SPS_DIM})"
            ),
        }));
    }
    if pic_height_in_luma_samples == 0 || pic_height_in_luma_samples > MAX_SPS_DIM {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "pic_height_in_luma_samples={pic_height_in_luma_samples} out of range (1..={MAX_SPS_DIM})"
            ),
        }));
    }

    let conformance_window_flag = reader.read_bit()? != 0;
    let conf_win_offset = if conformance_window_flag {
        let left = reader.read_ue()?;
        let right = reader.read_ue()?;
        let top = reader.read_ue()?;
        let bottom = reader.read_ue()?;

        // Validate conformance-window offsets against the picture dimensions
        // *at parse time*, in luma-sample units (i.e. multiplied by SubWidthC/
        // SubHeightC). Without this gate, `cropped_width()` and the crop
        // multiplications in mod.rs underflow / wrap on crafted input.
        let (sub_width_c, sub_height_c) = match chroma_format_idc {
            0 => (1u32, 1u32),
            1 => (2, 2),
            2 => (2, 1),
            3 => (1, 1),
            _ => (2, 2),
        };
        let left_luma = left.checked_mul(sub_width_c);
        let right_luma = right.checked_mul(sub_width_c);
        let top_luma = top.checked_mul(sub_height_c);
        let bottom_luma = bottom.checked_mul(sub_height_c);
        let horiz = left_luma.and_then(|l| right_luma.and_then(|r| l.checked_add(r)));
        let vert = top_luma.and_then(|t| bottom_luma.and_then(|b| t.checked_add(b)));
        match (horiz, vert) {
            (Some(h), Some(v))
                if h < pic_width_in_luma_samples && v < pic_height_in_luma_samples => {}
            _ => {
                return Err(at!(HevcError::InvalidParameterSet {
                    kind: "SPS",
                    msg: alloc::format!(
                        "conformance window offsets ({left},{right},{top},{bottom}) exceed picture dimensions {pic_width_in_luma_samples}x{pic_height_in_luma_samples}"
                    ),
                }));
            }
        }

        (left, right, top, bottom)
    } else {
        (0, 0, 0, 0)
    };

    let bit_depth_luma_minus8 = reader.read_ue()? as u8;
    if bit_depth_luma_minus8 > 8 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!("bit_depth_luma_minus8={bit_depth_luma_minus8} exceeds 8"),
        }));
    }
    let bit_depth_chroma_minus8 = reader.read_ue()? as u8;
    if bit_depth_chroma_minus8 > 8 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!("bit_depth_chroma_minus8={bit_depth_chroma_minus8} exceeds 8"),
        }));
    }
    let log2_max_pic_order_cnt_lsb_minus4 = reader.read_ue()? as u8;
    if log2_max_pic_order_cnt_lsb_minus4 > 12 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "log2_max_pic_order_cnt_lsb_minus4={log2_max_pic_order_cnt_lsb_minus4} exceeds 12"
            ),
        }));
    }

    let sub_layer_ordering_info_present_flag = reader.read_bit()? != 0;

    let start = if sub_layer_ordering_info_present_flag {
        0
    } else {
        max_sub_layers_minus1
    };
    let count = (max_sub_layers_minus1 as usize) + 1;
    let mut sps_max_dec_pic_buffering_minus1 = alloc::vec![0u8; count];
    let mut sps_max_num_reorder_pics = alloc::vec![0u8; count];
    let mut sps_max_latency_increase_plus1 = alloc::vec![0u32; count];
    for i in start..=max_sub_layers_minus1 {
        let max_dec_pic_buffering_minus1 = reader.read_ue()?;
        let max_num_reorder_pics = reader.read_ue()?;
        let max_latency_increase_plus1 = reader.read_ue()?;
        if max_dec_pic_buffering_minus1 > 15 {
            return Err(at!(HevcError::InvalidParameterSet {
                kind: "SPS",
                msg: alloc::format!(
                    "sps_max_dec_pic_buffering_minus1={max_dec_pic_buffering_minus1} exceeds 15"
                ),
            }));
        }
        sps_max_dec_pic_buffering_minus1[i as usize] = max_dec_pic_buffering_minus1 as u8;
        sps_max_num_reorder_pics[i as usize] = max_num_reorder_pics.min(16) as u8;
        sps_max_latency_increase_plus1[i as usize] = max_latency_increase_plus1;
    }
    if !sub_layer_ordering_info_present_flag && max_sub_layers_minus1 > 0 {
        let last = max_sub_layers_minus1 as usize;
        for i in 0..last {
            sps_max_dec_pic_buffering_minus1[i] = sps_max_dec_pic_buffering_minus1[last];
            sps_max_num_reorder_pics[i] = sps_max_num_reorder_pics[last];
            sps_max_latency_increase_plus1[i] = sps_max_latency_increase_plus1[last];
        }
    }

    // Validate log2 block sizes against HEVC spec ranges.
    // Reject out-of-range values rather than clamping — they indicate a corrupt bitstream.
    let log2_min_luma_coding_block_size_minus3 = reader.read_ue()? as u8;
    if log2_min_luma_coding_block_size_minus3 > 3 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "log2_min_cb_size_minus3={log2_min_luma_coding_block_size_minus3} exceeds 3"
            ),
        }));
    }
    let log2_diff_max_min_luma_coding_block_size = reader.read_ue()? as u8;
    if log2_diff_max_min_luma_coding_block_size > 3 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "log2_diff_max_min_cb={log2_diff_max_min_luma_coding_block_size} exceeds 3"
            ),
        }));
    }
    let log2_min_luma_transform_block_size_minus2 = reader.read_ue()? as u8;
    if log2_min_luma_transform_block_size_minus2 > 3 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "log2_min_tb_size_minus2={log2_min_luma_transform_block_size_minus2} exceeds 3"
            ),
        }));
    }
    let log2_diff_max_min_luma_transform_block_size = reader.read_ue()? as u8;
    if log2_diff_max_min_luma_transform_block_size > 3 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "log2_diff_max_min_tb={log2_diff_max_min_luma_transform_block_size} exceeds 3"
            ),
        }));
    }
    // Validate the DERIVED transform-block sizes (H.265 7.4.3.2), not just the
    // individual minus2/diff fields above. A crafted SPS with min_tb=5 (minus2=3)
    // and diff=3 yields log2_max_tb=8 (256×256); an inter-CU transform leaf can
    // then reach that size — bypassing intra's log2>5 guard — and slice the
    // fixed `[i16; 1024]` CoeffBuffer out of bounds in residual dequant
    // (ctu.rs). Spec requires MinTb ≤ MinCb and MinTb ≤ MaxTb ≤ min(CtbSize, 5).
    let log2_min_cb = log2_min_luma_coding_block_size_minus3 + 3;
    let log2_ctb = log2_min_cb + log2_diff_max_min_luma_coding_block_size;
    let log2_min_tb = log2_min_luma_transform_block_size_minus2 + 2;
    let log2_max_tb = log2_min_tb + log2_diff_max_min_luma_transform_block_size;
    if log2_max_tb > 5 || log2_min_tb > log2_min_cb || log2_max_tb > log2_ctb {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "derived transform sizes invalid: log2_min_tb={log2_min_tb} \
                 log2_max_tb={log2_max_tb} log2_min_cb={log2_min_cb} log2_ctb={log2_ctb}"
            ),
        }));
    }
    let max_transform_hierarchy_depth_inter = reader.read_ue()? as u8;
    if max_transform_hierarchy_depth_inter > 5 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "max_transform_depth_inter={max_transform_hierarchy_depth_inter} exceeds 5"
            ),
        }));
    }
    let max_transform_hierarchy_depth_intra = reader.read_ue()? as u8;
    if max_transform_hierarchy_depth_intra > 5 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "SPS",
            msg: alloc::format!(
                "max_transform_depth_intra={max_transform_hierarchy_depth_intra} exceeds 5"
            ),
        }));
    }

    let scaling_list_enabled_flag = reader.read_bit()? != 0;
    let scaling_list = if scaling_list_enabled_flag {
        let scaling_list_data_present = reader.read_bit()? != 0;
        if scaling_list_data_present {
            Some(parse_scaling_list_data(&mut reader)?)
        } else {
            // Use H.265 default scaling matrices
            Some(ScalingListData::new_default())
        }
    } else {
        None
    };

    let amp_enabled_flag = reader.read_bit()? != 0;
    let sample_adaptive_offset_enabled_flag = reader.read_bit()? != 0;

    let pcm_enabled_flag = reader.read_bit()? != 0;
    let pcm_params = if pcm_enabled_flag {
        let pcm_sample_bit_depth_luma_minus1 = reader.read_bits(4)? as u8;
        let pcm_sample_bit_depth_chroma_minus1 = reader.read_bits(4)? as u8;
        let log2_min_pcm_val = reader.read_ue()?;
        if log2_min_pcm_val > 2 {
            return Err(at!(HevcError::InvalidBitstream(
                "log2_min_pcm_luma_coding_block_size_minus3 exceeds 2",
            )));
        }
        let log2_min_pcm_luma_coding_block_size_minus3 = log2_min_pcm_val as u8;
        let log2_diff_val = reader.read_ue()?;
        if log2_diff_val > 2 {
            return Err(at!(HevcError::InvalidBitstream(
                "log2_diff_max_min_pcm_luma_coding_block_size exceeds 2",
            )));
        }
        let log2_diff_max_min_pcm_luma_coding_block_size = log2_diff_val as u8;
        let pcm_loop_filter_disabled_flag = reader.read_bit()? != 0;
        Some(PcmParams {
            pcm_sample_bit_depth_luma_minus1,
            pcm_sample_bit_depth_chroma_minus1,
            log2_min_pcm_luma_coding_block_size_minus3,
            log2_diff_max_min_pcm_luma_coding_block_size,
            pcm_loop_filter_disabled_flag,
        })
    } else {
        None
    };

    let num_short_term_ref_pic_sets = reader.read_ue()? as u8;
    let mut short_term_rps = Vec::with_capacity(num_short_term_ref_pic_sets as usize);
    for i in 0..num_short_term_ref_pic_sets {
        let rps = refpic::parse_short_term_rps(
            &mut reader,
            i,
            num_short_term_ref_pic_sets,
            &short_term_rps,
        )?;
        short_term_rps.push(rps);
    }

    let long_term_ref_pics_present_flag = reader.read_bit()? != 0;
    let mut long_term_ref_pics_sps = LongTermRefPicSps::default();
    if long_term_ref_pics_present_flag {
        let num_long_term_ref_pics_sps = reader.read_ue()? as usize;
        // H.265 spec limit: num_long_term_ref_pics_sps shall be in range 0..32
        if num_long_term_ref_pics_sps > 32 {
            return Err(at!(HevcError::InvalidParameterSet {
                kind: "SPS",
                msg: alloc::format!(
                    "num_long_term_ref_pics_sps {} exceeds spec limit of 32",
                    num_long_term_ref_pics_sps
                ),
            }));
        }
        let poc_bits = log2_max_pic_order_cnt_lsb_minus4.saturating_add(4);
        long_term_ref_pics_sps
            .lt_ref_pic_poc_lsb
            .reserve(num_long_term_ref_pics_sps);
        long_term_ref_pics_sps
            .used_by_curr_pic_lt
            .reserve(num_long_term_ref_pics_sps);
        for _ in 0..num_long_term_ref_pics_sps {
            let poc_lsb = reader.read_bits(poc_bits)?;
            let used = reader.read_bit()? != 0;
            long_term_ref_pics_sps.lt_ref_pic_poc_lsb.push(poc_lsb);
            long_term_ref_pics_sps.used_by_curr_pic_lt.push(used);
        }
    }

    let sps_temporal_mvp_enabled_flag = reader.read_bit()? != 0;
    let strong_intra_smoothing_enabled_flag = reader.read_bit()? != 0;

    let vui_parameters_present_flag = reader.read_bit()? != 0;

    // Parse VUI color parameters if present
    let mut video_full_range_flag = false; // default: limited range
    let mut matrix_coeffs = 2u8; // default: unspecified
    let mut colour_primaries = 2u8; // default: unspecified
    let mut transfer_chars = 2u8; // default: unspecified
    let mut transform_skip_rotation_enabled_flag = false;
    let mut transform_skip_context_enabled_flag = false;
    let mut implicit_rdpcm_enabled_flag = false;
    let mut explicit_rdpcm_enabled_flag = false;
    let mut extended_precision_processing_flag = false;
    let mut intra_smoothing_disabled_flag = false;
    let mut high_precision_offsets_enabled_flag = false;
    let mut persistent_rice_adaptation_enabled_flag = false;
    let mut cabac_bypass_alignment_enabled_flag = false;
    if vui_parameters_present_flag {
        let aspect_ratio_info_present = reader.read_bit()? != 0;
        if aspect_ratio_info_present {
            let aspect_ratio_idc = reader.read_bits(8)?;
            if aspect_ratio_idc == 255 {
                // Extended_SAR
                let _sar_width = reader.read_bits(16)?;
                let _sar_height = reader.read_bits(16)?;
            }
        }
        let overscan_info_present = reader.read_bit()? != 0;
        if overscan_info_present {
            let _overscan_appropriate = reader.read_bit()?;
        }
        let video_signal_type_present = reader.read_bit()? != 0;
        if video_signal_type_present {
            let _video_format = reader.read_bits(3)?;
            video_full_range_flag = reader.read_bit()? != 0;
            let colour_description_present = reader.read_bit()? != 0;
            if colour_description_present {
                colour_primaries = reader.read_bits(8)? as u8;
                transfer_chars = reader.read_bits(8)? as u8;
                matrix_coeffs = reader.read_bits(8)? as u8;
            }
        }
        // Remaining VUI fields (H.265 E.2.1) — consumed to reach the SPS
        // extension flags. We don't use these values.
        let chroma_loc_info_present = reader.read_bit()? != 0;
        if chroma_loc_info_present {
            reader.read_ue()?; // chroma_sample_loc_type_top_field
            reader.read_ue()?; // chroma_sample_loc_type_bottom_field
        }
        reader.read_bit()?; // neutral_chroma_indication_flag
        reader.read_bit()?; // field_seq_flag
        reader.read_bit()?; // frame_field_info_present_flag
        let default_display_window = reader.read_bit()? != 0;
        if default_display_window {
            reader.read_ue()?; // def_disp_win_left_offset
            reader.read_ue()?; // def_disp_win_right_offset
            reader.read_ue()?; // def_disp_win_top_offset
            reader.read_ue()?; // def_disp_win_bottom_offset
        }
        let vui_timing_info_present = reader.read_bit()? != 0;
        if vui_timing_info_present {
            reader.read_bits(32)?; // vui_num_units_in_tick
            reader.read_bits(32)?; // vui_time_scale
            let poc_proportional = reader.read_bit()? != 0;
            if poc_proportional {
                reader.read_ue()?; // vui_num_ticks_poc_diff_one_minus1
            }
            let hrd_present = reader.read_bit()? != 0;
            if hrd_present {
                skip_hrd_parameters(&mut reader, true, max_sub_layers_minus1)?;
            }
        }
        let bitstream_restriction = reader.read_bit()? != 0;
        if bitstream_restriction {
            reader.read_bit()?; // tiles_fixed_structure_flag
            reader.read_bit()?; // motion_vectors_over_pic_boundaries_flag
            reader.read_bit()?; // restricted_ref_pic_lists_flag
            reader.read_ue()?; // min_spatial_segmentation_idc
            reader.read_ue()?; // max_bytes_per_pic_denom
            reader.read_ue()?; // max_bits_per_min_cu_denom
            reader.read_ue()?; // log2_max_mv_length_horizontal
            reader.read_ue()?; // log2_max_mv_length_vertical
        }
    }

    // sps_extension (H.265 7.3.2.2.1) → sps_range_extension (7.3.2.2.2)
    let sps_extension_present_flag = reader.read_bit()? != 0;
    if sps_extension_present_flag {
        let sps_range_extension_flag = reader.read_bit()? != 0;
        reader.read_bit()?; // sps_multilayer_extension_flag
        reader.read_bit()?; // sps_3d_extension_flag
        reader.read_bit()?; // sps_scc_extension_flag
        reader.read_bits(4)?; // sps_extension_4bits
        if sps_range_extension_flag {
            transform_skip_rotation_enabled_flag = reader.read_bit()? != 0;
            transform_skip_context_enabled_flag = reader.read_bit()? != 0;
            implicit_rdpcm_enabled_flag = reader.read_bit()? != 0;
            explicit_rdpcm_enabled_flag = reader.read_bit()? != 0;
            extended_precision_processing_flag = reader.read_bit()? != 0;
            intra_smoothing_disabled_flag = reader.read_bit()? != 0;
            high_precision_offsets_enabled_flag = reader.read_bit()? != 0;
            persistent_rice_adaptation_enabled_flag = reader.read_bit()? != 0;
            cabac_bypass_alignment_enabled_flag = reader.read_bit()? != 0;
        }
    }

    Ok(Sps {
        sps_id,
        vps_id,
        max_sub_layers_minus1,
        temporal_id_nesting_flag,
        ptl,
        chroma_format_idc,
        separate_colour_plane_flag,
        pic_width_in_luma_samples,
        pic_height_in_luma_samples,
        conformance_window_flag,
        conf_win_offset,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        log2_max_pic_order_cnt_lsb_minus4,
        sub_layer_ordering_info_present_flag,
        sps_max_dec_pic_buffering_minus1,
        sps_max_num_reorder_pics,
        sps_max_latency_increase_plus1,
        log2_min_luma_coding_block_size_minus3,
        log2_diff_max_min_luma_coding_block_size,
        log2_min_luma_transform_block_size_minus2,
        log2_diff_max_min_luma_transform_block_size,
        max_transform_hierarchy_depth_inter,
        max_transform_hierarchy_depth_intra,
        scaling_list_enabled_flag,
        scaling_list,
        amp_enabled_flag,
        sample_adaptive_offset_enabled_flag,
        pcm_enabled_flag,
        pcm_params,
        num_short_term_ref_pic_sets,
        short_term_rps,
        long_term_ref_pics_present_flag,
        long_term_ref_pics_sps,
        sps_temporal_mvp_enabled_flag,
        strong_intra_smoothing_enabled_flag,
        vui_parameters_present_flag,
        video_full_range_flag,
        matrix_coeffs,
        color_primaries: colour_primaries,
        transfer_characteristics: transfer_chars,
        transform_skip_rotation_enabled_flag,
        transform_skip_context_enabled_flag,
        implicit_rdpcm_enabled_flag,
        explicit_rdpcm_enabled_flag,
        extended_precision_processing_flag,
        intra_smoothing_disabled_flag,
        high_precision_offsets_enabled_flag,
        persistent_rice_adaptation_enabled_flag,
        cabac_bypass_alignment_enabled_flag,
    })
}

/// Parse a PPS NAL payload.
pub fn parse_pps(data: &[u8]) -> Result<Pps> {
    let mut reader = BitstreamReader::new(data);

    let pps_id = reader.read_ue()? as u8;
    let sps_id = reader.read_ue()? as u8;
    let dependent_slice_segments_enabled_flag = reader.read_bit()? != 0;
    let output_flag_present_flag = reader.read_bit()? != 0;
    let num_extra_slice_header_bits = reader.read_bits(3)? as u8;
    let sign_data_hiding_enabled_flag = reader.read_bit()? != 0;
    let cabac_init_present_flag = reader.read_bit()? != 0;
    let num_ref_idx_l0_default_active_minus1 = reader.read_ue()? as u8;
    if num_ref_idx_l0_default_active_minus1 > 14 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "PPS",
            msg: alloc::format!(
                "num_ref_idx_l0_default_active_minus1={num_ref_idx_l0_default_active_minus1} exceeds 14"
            ),
        }));
    }
    let num_ref_idx_l1_default_active_minus1 = reader.read_ue()? as u8;
    if num_ref_idx_l1_default_active_minus1 > 14 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "PPS",
            msg: alloc::format!(
                "num_ref_idx_l1_default_active_minus1={num_ref_idx_l1_default_active_minus1} exceeds 14"
            ),
        }));
    }
    let init_qp_minus26 = reader.read_se()? as i8;
    let constrained_intra_pred_flag = reader.read_bit()? != 0;
    let transform_skip_enabled_flag = reader.read_bit()? != 0;

    let cu_qp_delta_enabled_flag = reader.read_bit()? != 0;
    let diff_cu_qp_delta_depth = if cu_qp_delta_enabled_flag {
        reader.read_ue()? as u8
    } else {
        0
    };

    let pps_cb_qp_offset = reader.read_se()? as i8;
    let pps_cr_qp_offset = reader.read_se()? as i8;
    let pps_slice_chroma_qp_offsets_present_flag = reader.read_bit()? != 0;
    let weighted_pred_flag = reader.read_bit()? != 0;
    let weighted_bipred_flag = reader.read_bit()? != 0;
    let transquant_bypass_enabled_flag = reader.read_bit()? != 0;
    let tiles_enabled_flag = reader.read_bit()? != 0;
    let entropy_coding_sync_enabled_flag = reader.read_bit()? != 0;

    let tile_info = if tiles_enabled_flag {
        let num_tile_columns_minus1 = reader.read_ue()?;
        let num_tile_rows_minus1 = reader.read_ue()?;
        // H.265 Table A.1 caps tile columns at 20 and rows at 22 across all
        // levels; the DXVA/VA-API picture-parameter structs carry
        // column_width_minus1[19] / row_height_minus1[21] arrays sized to
        // exactly that. Reject anything larger so (a) the `as u16` (and the
        // native-backend `as u8`) narrowing can never silently truncate a huge
        // attacker count and (b) native backends never index past their fixed
        // tile arrays. Without this, read_ue() up to ~4.29e9 truncated to u16
        // produced a desynced tile grid and an out-of-array FFI tile count.
        if num_tile_columns_minus1 > 19 || num_tile_rows_minus1 > 21 {
            return Err(at!(HevcError::InvalidParameterSet {
                kind: "PPS",
                msg: alloc::format!(
                    "tile grid {}x{} exceeds HEVC max 20x22",
                    num_tile_columns_minus1.saturating_add(1),
                    num_tile_rows_minus1.saturating_add(1)
                ),
            }));
        }
        let num_tile_columns_minus1 = num_tile_columns_minus1 as u16;
        let num_tile_rows_minus1 = num_tile_rows_minus1 as u16;
        let uniform_spacing_flag = reader.read_bit()? != 0;

        let (column_widths, row_heights) = if !uniform_spacing_flag {
            let mut cols = Vec::with_capacity(num_tile_columns_minus1 as usize);
            let mut rows = Vec::with_capacity(num_tile_rows_minus1 as usize);
            for _ in 0..num_tile_columns_minus1 {
                cols.push(reader.read_ue()? as u16);
            }
            for _ in 0..num_tile_rows_minus1 {
                rows.push(reader.read_ue()? as u16);
            }
            (cols, rows)
        } else {
            (Vec::new(), Vec::new())
        };

        let loop_filter_across_tiles_enabled_flag = reader.read_bit()? != 0;

        Some(TileInfo {
            num_tile_columns_minus1,
            num_tile_rows_minus1,
            uniform_spacing_flag,
            column_widths,
            row_heights,
            loop_filter_across_tiles_enabled_flag,
        })
    } else {
        None
    };

    let pps_loop_filter_across_slices_enabled_flag = reader.read_bit()? != 0;
    let deblocking_filter_control_present_flag = reader.read_bit()? != 0;

    let (
        deblocking_filter_override_enabled_flag,
        pps_deblocking_filter_disabled_flag,
        pps_beta_offset_div2,
        pps_tc_offset_div2,
    ) = if deblocking_filter_control_present_flag {
        let override_enabled = reader.read_bit()? != 0;
        let disabled = reader.read_bit()? != 0;
        let (beta, tc) = if !disabled {
            (reader.read_se()? as i8, reader.read_se()? as i8)
        } else {
            (0, 0)
        };
        (override_enabled, disabled, beta, tc)
    } else {
        (false, false, 0, 0)
    };

    let pps_scaling_list_data_present_flag = reader.read_bit()? != 0;
    let pps_scaling_list = if pps_scaling_list_data_present_flag {
        Some(parse_scaling_list_data(&mut reader)?)
    } else {
        None
    };

    let lists_modification_present_flag = reader.read_bit()? != 0;
    let log2_parallel_merge_level_minus2 = reader.read_ue()? as u8;
    let slice_segment_header_extension_present_flag = reader.read_bit()? != 0;
    let sao_offset_scale = parse_pps_sao_scales(&mut reader, transform_skip_enabled_flag)?;

    Ok(Pps {
        pps_id,
        sps_id,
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
        tile_info,
        pps_loop_filter_across_slices_enabled_flag,
        deblocking_filter_control_present_flag,
        deblocking_filter_override_enabled_flag,
        pps_deblocking_filter_disabled_flag,
        pps_beta_offset_div2,
        pps_tc_offset_div2,
        pps_scaling_list_data_present_flag,
        pps_scaling_list,
        lists_modification_present_flag,
        log2_parallel_merge_level_minus2,
        slice_segment_header_extension_present_flag,
        sao_offset_scale,
    })
}

fn parse_pps_sao_scales(
    reader: &mut BitstreamReader<'_>,
    transform_skip_enabled: bool,
) -> Result<[u8; 2]> {
    if !reader.more_rbsp_data() || reader.read_bit()? == 0 {
        return Ok([0; 2]);
    }

    let range_extension_present = reader.read_bit()? != 0;
    // Multilayer, 3D, SCC, and extension_4bits.
    reader.read_bits(7)?;
    if !range_extension_present {
        return Ok([0; 2]);
    }

    if transform_skip_enabled {
        reader.read_ue()?; // log2_max_transform_skip_block_size_minus2
    }
    reader.read_bit()?; // cross_component_prediction_enabled_flag
    if reader.read_bit()? != 0 {
        reader.read_ue()?; // diff_cu_chroma_qp_offset_depth
        let len_minus_one = reader.read_ue()?;
        if len_minus_one > 5 {
            return Err(at!(HevcError::InvalidParameterSet {
                kind: "PPS",
                msg: "chroma_qp_offset_list_len_minus1 exceeds 5".into(),
            }));
        }
        for _ in 0..=len_minus_one {
            reader.read_se()?; // cb_qp_offset_list[i]
            reader.read_se()?; // cr_qp_offset_list[i]
        }
    }

    let luma = reader.read_ue()?;
    let chroma = reader.read_ue()?;
    // Slice parsing validates the shifts against the active SPS bit depths.
    if luma > 6 || chroma > 6 {
        return Err(at!(HevcError::InvalidParameterSet {
            kind: "PPS",
            msg: "SAO offset scale exceeds the maximum of 6".into(),
        }));
    }
    Ok([luma as u8, chroma as u8])
}

fn parse_profile_tier_level(
    reader: &mut BitstreamReader<'_>,
    profile_present: bool,
    max_sub_layers_minus1: u8,
) -> Result<ProfileTierLevel> {
    let mut ptl = ProfileTierLevel::default();

    if profile_present {
        ptl.general_profile_space = reader.read_bits(2)? as u8;
        ptl.general_tier_flag = reader.read_bit()? != 0;
        ptl.general_profile_idc = reader.read_bits(5)? as u8;

        for flag in &mut ptl.general_profile_compatibility_flag {
            *flag = reader.read_bit()? != 0;
        }

        ptl.general_progressive_source_flag = reader.read_bit()? != 0;
        ptl.general_interlaced_source_flag = reader.read_bit()? != 0;
        ptl.general_non_packed_constraint_flag = reader.read_bit()? != 0;
        ptl.general_frame_only_constraint_flag = reader.read_bit()? != 0;

        // Skip 44 reserved bits
        reader.read_bits(32)?;
        reader.read_bits(12)?;
    }

    ptl.general_level_idc = reader.read_bits(8)? as u8;

    // Skip sub-layer profile/level info
    let mut sub_layer_profile_present = [false; 8];
    let mut sub_layer_level_present = [false; 8];

    for i in 0..max_sub_layers_minus1 as usize {
        sub_layer_profile_present[i] = reader.read_bit()? != 0;
        sub_layer_level_present[i] = reader.read_bit()? != 0;
    }

    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            reader.read_bits(2)?; // reserved_zero_2bits
        }
    }

    for i in 0..max_sub_layers_minus1 as usize {
        if sub_layer_profile_present[i] {
            // Skip sub-layer profile info (88 bits)
            reader.read_bits(32)?;
            reader.read_bits(32)?;
            reader.read_bits(24)?;
        }
        if sub_layer_level_present[i] {
            reader.read_bits(8)?;
        }
    }

    Ok(ptl)
}

fn parse_scaling_list_data(reader: &mut BitstreamReader<'_>) -> Result<ScalingListData> {
    let mut data = ScalingListData::new_default();

    for size_id in 0..4usize {
        let matrix_step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            let pred_mode_flag = reader.read_bit()? != 0;
            if !pred_mode_flag {
                // Copy from a reference matrix
                let pred_matrix_id_delta = reader.read_ue()? as usize;
                if pred_matrix_id_delta == 0 {
                    // Use default scaling list (already initialized)
                } else if let Some(ref_id) =
                    matrix_id.checked_sub(pred_matrix_id_delta * matrix_step)
                    && ref_id < 6
                {
                    data.lists[size_id][matrix_id] = data.lists[size_id][ref_id];
                    if size_id >= 2 {
                        data.dc_coef[size_id - 2][matrix_id] = data.dc_coef[size_id - 2][ref_id];
                    }
                }
            } else {
                // Parse explicit scaling list
                let coef_num = core::cmp::min(64, 1usize << (4 + (size_id << 1)));
                let mut next_coef: i32 = 8;
                if size_id > 1 {
                    let dc_coef_minus8 = reader.read_se()?;
                    // H.265 7.4.5: scaling_list_dc_coef_minus8 ∈ [-7, 247].
                    // Reject out-of-range rather than computing `+ 8` with plain
                    // `+`: read_se() can return up to i32::MAX, so `i32::MAX + 8`
                    // overflow-panics in overflow-checked builds (debug /
                    // cargo-fuzz) or wraps to a garbage DC factor in release
                    // (wrong dequant). Matches the delta path's hardening below.
                    if !(-7..=247).contains(&dc_coef_minus8) {
                        return Err(at!(HevcError::InvalidParameterSet {
                            kind: "scaling_list",
                            msg: alloc::format!(
                                "scaling_list_dc_coef_minus8={dc_coef_minus8} out of range [-7,247]"
                            ),
                        }));
                    }
                    next_coef = dc_coef_minus8 + 8;
                    data.dc_coef[size_id - 2][matrix_id] = ((next_coef + 256) % 256) as u8;
                }
                for slot in data.lists[size_id][matrix_id].iter_mut().take(coef_num) {
                    let delta = reader.read_se()?;
                    next_coef = (next_coef.wrapping_add(delta).wrapping_add(256)) & 255;
                    *slot = next_coef as u8;
                }
            }
            matrix_id += matrix_step;
        }
    }
    Ok(data)
}
