//! ITU-T H.264 Baseline profile SPS, PPS, AVCC record, and slice headers.

use crate::encode::core::bits::{build_nal_payload, BitWriter};

/// Compute a conformant Baseline/Main H.264 `level_idc` (Table A-1) for the
/// given coded macroblock count and frame rate.
pub(crate) fn compute_level_idc(w_mbs: usize, h_mbs: usize, fps_num: u32, fps_den: u32) -> u8 {
    let pic_mbs = (w_mbs * h_mbs) as u64;
    let mb_rate = (pic_mbs * u64::from(fps_num)).div_ceil(u64::from(fps_den).max(1));
    const LEVELS: [(u8, u64, u64); 15] = [
        (10, 99, 1_485),
        (11, 396, 3_000),
        (12, 396, 6_000),
        (13, 396, 11_880),
        (20, 396, 11_880),
        (21, 792, 19_800),
        (22, 1_620, 20_250),
        (30, 1_620, 40_500),
        (31, 3_600, 108_000),
        (32, 5_120, 216_000),
        (40, 8_192, 245_760),
        (41, 8_192, 245_760),
        (42, 8_704, 522_240),
        (50, 22_080, 589_824),
        (51, 36_864, 983_040),
    ];
    for &(idc, max_fs, max_mbps) in &LEVELS {
        if pic_mbs <= max_fs && mb_rate <= max_mbps {
            return idc;
        }
    }
    52
}

/// Build an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (`avcC`) for
/// Baseline/Main/High 8-bit 4:2:0 with 4-byte NAL length prefixes.
pub(crate) fn build_avcc(sps_nal: &[u8], pps_nal: &[u8]) -> Vec<u8> {
    let is_high = sps_nal.get(1).copied() == Some(100);
    let mut rec =
        Vec::with_capacity(11 + sps_nal.len() + pps_nal.len() + if is_high { 4 } else { 0 });
    rec.push(1); // configurationVersion
    rec.push(sps_nal[1]); // AVCProfileIndication
    rec.push(sps_nal[2]); // profile_compatibility
    rec.push(sps_nal[3]); // AVCLevelIndication
    rec.push(0xFF); // reserved(6=1) | lengthSizeMinusOne(2=3 -> 4 bytes)
    rec.push(0xE1); // reserved(3=1) | numOfSequenceParameterSets(5=1)
    rec.extend_from_slice(&(sps_nal.len() as u16).to_be_bytes());
    rec.extend_from_slice(sps_nal);
    rec.push(1); // numOfPictureParameterSets
    rec.extend_from_slice(&(pps_nal.len() as u16).to_be_bytes());
    rec.extend_from_slice(pps_nal);
    if is_high {
        // ISO/IEC 14496-15 §5.2.4.1.1 High profile extension bytes:
        // chroma_format = 1 (4:2:0), bit_depth_luma_minus8 = 0,
        // bit_depth_chroma_minus8 = 0, numOfSequenceParameterSetExt = 0.
        rec.push(0xFD);
        rec.push(0xF8);
        rec.push(0xF8);
        rec.push(0x00);
    }
    rec
}

/// Encode the H.264 SPS NAL unit (no start code / length prefix).
/// Uses High profile (`profile_idc = 100`, 8x8 transform + CABAC) when
/// `use_cabac` is true, or Constrained Baseline (`profile_idc = 66`) for CAVLC.
pub(crate) fn build_sps_nal(
    vis_w: usize,
    vis_h: usize,
    w_mbs: usize,
    h_mbs: usize,
    level_idc: u8,
    use_cabac: bool,
) -> Vec<u8> {
    let coded_w = w_mbs * 16;
    let coded_h = h_mbs * 16;
    let crop_right = ((coded_w - vis_w) / 2) as u32;
    let crop_bottom = ((coded_h - vis_h) / 2) as u32;

    let mut bw = BitWriter::with_capacity(64);
    if use_cabac {
        // profile_idc = 100 (High), constraint flags = 0x00.
        bw.write_bits(100, 8);
        bw.write_bits(0x00, 8);
    } else {
        // profile_idc = 66 (Constrained Baseline).
        bw.write_bits(66, 8);
        bw.write_bits(0xC0, 8);
    }
    bw.write_bits(u32::from(level_idc), 8);
    bw.ue(0); // seq_parameter_set_id
    if use_cabac {
        bw.ue(1); // chroma_format_idc = 1 (4:2:0)
        bw.ue(0); // bit_depth_luma_minus8 = 0
        bw.ue(0); // bit_depth_chroma_minus8 = 0
        bw.write_bit(false); // qpprime_y_zero_transform_bypass_flag
        bw.write_bit(false); // seq_scaling_matrix_present_flag (flat 16s)
    }
    bw.ue(4); // log2_max_frame_num_minus4 (8-bit frame_num)
    bw.ue(0); // pic_order_cnt_type = 0
    bw.ue(4); // log2_max_pic_order_cnt_lsb_minus4 (8-bit poc_lsb)
    bw.ue(1); // max_num_ref_frames = 1
    bw.write_bit(false); // gaps_in_frame_num_value_allowed_flag
    bw.ue((w_mbs - 1) as u32); // pic_width_in_mbs_minus1
    bw.ue((h_mbs - 1) as u32); // pic_height_in_map_units_minus1
    bw.write_bit(true); // frame_mbs_only_flag
    bw.write_bit(true); // direct_8x8_inference_flag
    if crop_right > 0 || crop_bottom > 0 {
        bw.write_bit(true); // frame_cropping_flag
        bw.ue(0); // frame_crop_left_offset
        bw.ue(crop_right);
        bw.ue(0); // frame_crop_top_offset
        bw.ue(crop_bottom);
    } else {
        bw.write_bit(false); // frame_cropping_flag
    }
    bw.write_bit(false); // vui_parameters_present_flag
    bw.rbsp_trailing_bits();
    build_nal_payload(&[0x67], bw.as_slice())
}

/// Encode the H.264 PPS NAL unit (no start code / length prefix).
pub(crate) fn build_pps_nal(use_cabac: bool) -> Vec<u8> {
    let mut bw = BitWriter::with_capacity(32);
    bw.ue(0); // pic_parameter_set_id
    bw.ue(0); // seq_parameter_set_id
    bw.write_bit(use_cabac); // entropy_coding_mode_flag (0 = CAVLC, 1 = CABAC)
    bw.write_bit(false); // bottom_field_pic_order_in_frame_present_flag
    bw.ue(0); // num_slice_groups_minus1
    bw.ue(0); // num_ref_idx_l0_default_active_minus1 (1 ref)
    bw.ue(0); // num_ref_idx_l1_default_active_minus1
    bw.write_bit(false); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.se(0); // pic_init_qp_minus26 (anchor QP = 26)
    bw.se(0); // pic_init_qs_minus26
              // Match x264 High Profile (`chroma_qp_index_offset = -2`) so luma and
              // chroma distortion stay balanced for optimal YUV PSNR-per-byte.
    let chroma_qp_offset = if use_cabac { -2 } else { 0 };
    bw.se(chroma_qp_offset); // chroma_qp_index_offset
    bw.write_bit(true); // deblocking_filter_control_present_flag
    bw.write_bit(false); // constrained_intra_pred_flag
    bw.write_bit(false); // redundant_pic_cnt_present_flag
    if use_cabac {
        // High profile PPS extension: 8x8 transform enabled, flat scaling lists.
        bw.write_bit(true); // transform_8x8_mode_flag = 1
        bw.write_bit(false); // pic_scaling_matrix_present_flag = 0
        bw.se(chroma_qp_offset); // second_chroma_qp_index_offset
    }
    bw.rbsp_trailing_bits();
    build_nal_payload(&[0x68], bw.as_slice())
}

/// Write an IDR I-slice header (`slice_type = 7`, `nal_ref_idc = 3`).
pub(crate) fn write_idr_slice_header(
    bw: &mut BitWriter,
    idr_pic_id: u32,
    qp: i32,
    use_cabac: bool,
) {
    bw.ue(0); // first_mb_in_slice
    bw.ue(7); // slice_type = I (all I)
    bw.ue(0); // pic_parameter_set_id
    bw.write_bits(0, 8); // frame_num
    bw.ue(idr_pic_id & 0xFFFF); // idr_pic_id
    bw.write_bits(0, 8); // pic_order_cnt_lsb
                         // dec_ref_pic_marking() for IDR:
    bw.write_bit(false); // no_output_of_prior_pics_flag
    bw.write_bit(false); // long_term_reference_flag
    bw.se(qp - 26); // slice_qp_delta
                    // deblocking_filter_control_present_flag == 1:
    bw.ue(0); // disable_deblocking_filter_idc = 0 (enabled)
    bw.se(0); // slice_alpha_c0_offset_div2
    bw.se(0); // slice_beta_offset_div2
    if use_cabac {
        bw.align_ones();
    }
}

/// Write a P-slice header (`slice_type = 5`, `nal_ref_idc = 2`, 1 ref).
pub(crate) fn write_p_slice_header(
    bw: &mut BitWriter,
    frame_num: u32,
    poc_lsb: u32,
    qp: i32,
    use_cabac: bool,
) {
    bw.ue(0); // first_mb_in_slice
    bw.ue(5); // slice_type = P (all P)
    bw.ue(0); // pic_parameter_set_id
    bw.write_bits(frame_num & 0xFF, 8); // frame_num
    bw.write_bits(poc_lsb & 0xFF, 8); // pic_order_cnt_lsb
    bw.write_bit(false); // num_ref_idx_active_override_flag
    bw.write_bit(false); // ref_pic_list_modification_flag_l0
    bw.write_bit(false); // adaptive_ref_pic_marking_mode_flag (sliding window)
    if use_cabac {
        bw.ue(0); // cabac_init_idc = 0
    }
    bw.se(qp - 26); // slice_qp_delta
    bw.ue(0); // disable_deblocking_filter_idc = 0 (enabled)
    bw.se(0); // slice_alpha_c0_offset_div2
    bw.se(0); // slice_beta_offset_div2
    if use_cabac {
        bw.align_ones();
    }
}
