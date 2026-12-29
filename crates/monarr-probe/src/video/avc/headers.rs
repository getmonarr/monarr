//! H.264 SPS, PPS, and Slice Header parser + eligibility check for `FastAvcDecoder`.
//!
//! Only progressive 8-bit 4:2:0 streams with flat scaling lists, POC type 0 or 2,
//! and single slice group (no FMO/ASO/redundant pictures) are accepted by the
//! native fast path; everything else falls back transparently to `rust_h264`.

use anyhow::{bail, Result};
use rust_h264::nal::NalUnitType;

use super::bitstream::BitReader;

#[derive(Clone, Debug)]
pub(crate) struct Sps {
    pub profile_idc: u8,
    pub seq_parameter_set_id: u32,
    pub log2_max_frame_num_minus4: u32,
    pub pic_order_cnt_type: u32,
    pub log2_max_pic_order_cnt_lsb_minus4: u32,
    pub max_num_ref_frames: u32,
    pub mb_width: usize,
    pub mb_height: usize,
    pub direct_8x8_inference_flag: bool,
    pub crop_left: usize,
    pub crop_right: usize,
    pub crop_top: usize,
    pub crop_bottom: usize,
    pub max_num_reorder_frames: Option<u32>,
}

impl Sps {
    pub(crate) fn coded_width(&self) -> usize {
        self.mb_width * 16
    }

    pub(crate) fn coded_height(&self) -> usize {
        self.mb_height * 16
    }

    pub(crate) fn disp_width(&self) -> usize {
        self.coded_width()
            .saturating_sub(self.crop_left + self.crop_right)
    }

    pub(crate) fn disp_height(&self) -> usize {
        self.coded_height()
            .saturating_sub(self.crop_top + self.crop_bottom)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Pps {
    pub pic_parameter_set_id: u32,
    pub seq_parameter_set_id: u32,
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_ref_idx_l0_default_active: u32,
    pub num_ref_idx_l1_default_active: u32,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp: i32,
    pub chroma_qp_index_offset: i32,
    pub second_chroma_qp_index_offset: i32,
    pub deblocking_filter_control_present_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub transform_8x8_mode_flag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliceType {
    P,
    B,
    I,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum RefListModOp {
    ShortTermSub(u32),
    ShortTermAdd(u32),
    LongTerm(u32),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum MmcoOp {
    UnmarkShortTerm(u32),
    UnmarkLongTerm(u32),
    AssignLongTerm {
        diff_pic_num_m1: u32,
        long_term_idx: u32,
    },
    SetMaxLongTerm(u32),
    ClearAll,
    MarkCurrentLongTerm(u32),
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RefWeight {
    pub luma_weight: i32,
    pub luma_offset: i32,
    pub chroma_weight: [i32; 2],
    pub chroma_offset: [i32; 2],
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PredWeightTable {
    pub luma_log2_weight_denom: u32,
    pub chroma_log2_weight_denom: u32,
    pub l0: Vec<RefWeight>,
    pub l1: Vec<RefWeight>,
}

#[derive(Clone, Debug)]
pub(crate) struct SliceHeader {
    pub slice_type: SliceType,
    pub frame_num: u32,
    pub pic_order_cnt_lsb: u32,
    pub direct_spatial_mv_pred_flag: bool,
    pub num_ref_idx_l0_active: u32,
    pub num_ref_idx_l1_active: u32,
    pub ref_mod_l0: Vec<RefListModOp>,
    pub ref_mod_l1: Vec<RefListModOp>,
    pub pred_weight_table: Option<PredWeightTable>,
    pub long_term_reference_flag: bool,
    pub adaptive_ref_pic_marking_mode_flag: bool,
    pub mmco_ops: Vec<MmcoOp>,
    pub cabac_init_idc: u32,
    pub slice_qp: i32,
    pub disable_deblocking_filter_idc: u32,
    pub slice_alpha_c0_offset_div2: i32,
    pub slice_beta_offset_div2: i32,
}

/// Parse an SPS for `FastAvcDecoder`. Returns `Ok(None)` when the SPS is valid
/// H.264 but uses features outside the fast path (caller falls back to `rust_h264`).
pub(crate) fn parse_sps_fast(rbsp: &[u8]) -> Result<Option<Sps>> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.read_bits(8)? as u8;
    let _constraint_flags = r.read_bits(8)?;
    let _level_idc = r.read_bits(8)?;
    let seq_parameter_set_id = r.read_ue()?;
    if seq_parameter_set_id > 31 {
        bail!("SPS id out of range");
    }

    // High-profile extensions (H.264 §7.3.2.1.1).
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.read_ue()?;
        if chroma_format_idc != 1 {
            return Ok(None);
        }
        let bit_depth_luma_minus8 = r.read_ue()?;
        let bit_depth_chroma_minus8 = r.read_ue()?;
        let qpprime_y_zero_transform_bypass_flag = r.read_bit()? != 0;
        let seq_scaling_matrix_present_flag = r.read_bit()? != 0;
        if bit_depth_luma_minus8 != 0
            || bit_depth_chroma_minus8 != 0
            || qpprime_y_zero_transform_bypass_flag
            || seq_scaling_matrix_present_flag
        {
            return Ok(None);
        }
    }

    let log2_max_frame_num_minus4 = r.read_ue()?;
    if log2_max_frame_num_minus4 > 12 {
        bail!("invalid log2_max_frame_num_minus4");
    }
    let pic_order_cnt_type = r.read_ue()?;
    let log2_max_pic_order_cnt_lsb_minus4 = match pic_order_cnt_type {
        0 => {
            let v = r.read_ue()?;
            if v > 12 {
                bail!("invalid log2_max_pic_order_cnt_lsb_minus4");
            }
            v
        }
        1 => return Ok(None), // Fallback to rust_h264 for POC type 1
        2 => 0,
        _ => bail!("invalid pic_order_cnt_type"),
    };

    let max_num_ref_frames = r.read_ue()?;
    if max_num_ref_frames > 16 {
        bail!("invalid max_num_ref_frames");
    }
    let _gaps_in_frame_num_value_allowed_flag = r.read_bit()? != 0;
    let mb_width = (r.read_ue()? as usize) + 1;
    let mb_height = (r.read_ue()? as usize) + 1;
    let frame_mbs_only_flag = r.read_bit()? != 0;
    if !frame_mbs_only_flag {
        return Ok(None); // Interlaced / MBAFF -> fallback
    }
    let direct_8x8_inference_flag = r.read_bit()? != 0;

    let frame_cropping_flag = r.read_bit()? != 0;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag {
        // Progressive 4:2:0: CropUnitX = 2, CropUnitY = 2.
        let l = (r.read_ue()? as usize) * 2;
        let ri = (r.read_ue()? as usize) * 2;
        let t = (r.read_ue()? as usize) * 2;
        let b = (r.read_ue()? as usize) * 2;
        (l, ri, t, b)
    } else {
        (0, 0, 0, 0)
    };

    let vui_present = r.read_bit()? != 0;
    let max_num_reorder_frames = if vui_present {
        parse_vui_reorder(&mut r)
    } else {
        None
    };

    let coded_w = mb_width * 16;
    let coded_h = mb_height * 16;
    if crop_left + crop_right >= coded_w || crop_top + crop_bottom >= coded_h {
        bail!("invalid SPS crop offsets");
    }

    Ok(Some(Sps {
        profile_idc,
        seq_parameter_set_id,
        log2_max_frame_num_minus4,
        pic_order_cnt_type,
        log2_max_pic_order_cnt_lsb_minus4,
        max_num_ref_frames,
        mb_width,
        mb_height,
        direct_8x8_inference_flag,
        crop_left,
        crop_right,
        crop_top,
        crop_bottom,
        max_num_reorder_frames,
    }))
}

fn parse_vui_reorder(r: &mut BitReader<'_>) -> Option<u32> {
    if r.read_bit().ok()? != 0 {
        let aspect_ratio_idc = r.read_bits(8).ok()?;
        if aspect_ratio_idc == 255 {
            r.skip_bits(32);
        }
    }
    if r.read_bit().ok()? != 0 {
        r.skip_bits(1);
    }
    if r.read_bit().ok()? != 0 {
        r.skip_bits(4);
        if r.read_bit().ok()? != 0 {
            r.skip_bits(24);
        }
    }
    if r.read_bit().ok()? != 0 {
        r.read_ue().ok()?;
        r.read_ue().ok()?;
    }
    if r.read_bit().ok()? != 0 {
        r.skip_bits(65);
    }
    let nal_hrd = r.read_bit().ok()? != 0;
    if nal_hrd {
        skip_hrd(r)?;
    }
    let vcl_hrd = r.read_bit().ok()? != 0;
    if vcl_hrd {
        skip_hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.skip_bits(1);
    }
    r.skip_bits(1); // pic_struct_present_flag
    if r.read_bit().ok()? == 0 {
        return None;
    }
    r.skip_bits(1);
    r.read_ue().ok()?;
    r.read_ue().ok()?;
    r.read_ue().ok()?;
    r.read_ue().ok()?;
    let reorder = r.read_ue().ok()?;
    r.read_ue().ok()?;
    Some(reorder)
}

fn skip_hrd(r: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt = r.read_ue().ok()?;
    if cpb_cnt > 31 {
        return None;
    }
    r.skip_bits(8);
    for _ in 0..=cpb_cnt {
        r.read_ue().ok()?;
        r.read_ue().ok()?;
        r.skip_bits(1);
    }
    r.skip_bits(20);
    Some(())
}

/// Parse a PPS for `FastAvcDecoder`. Returns `Ok(None)` if unsupported tools
/// (FMO, redundant pics, custom scaling matrices, constrained intra) are enabled.
pub(crate) fn parse_pps_fast(rbsp: &[u8]) -> Result<Option<Pps>> {
    let mut r = BitReader::new(rbsp);
    let pic_parameter_set_id = r.read_ue()?;
    let seq_parameter_set_id = r.read_ue()?;
    if pic_parameter_set_id > 255 || seq_parameter_set_id > 31 {
        bail!("PPS/SPS id out of range");
    }
    let entropy_coding_mode_flag = r.read_bit()? != 0;
    let bottom_field_pic_order_in_frame_present_flag = r.read_bit()? != 0;
    let num_slice_groups_minus1 = r.read_ue()?;
    if num_slice_groups_minus1 != 0 {
        return Ok(None); // FMO -> fallback
    }
    let num_ref_idx_l0_default_active = r.read_ue()? + 1;
    let num_ref_idx_l1_default_active = r.read_ue()? + 1;
    if num_ref_idx_l0_default_active > 32 || num_ref_idx_l1_default_active > 32 {
        bail!("invalid PPS ref_idx default active");
    }
    let weighted_pred_flag = r.read_bit()? != 0;
    let weighted_bipred_idc = r.read_bits(2)? as u8;
    if weighted_bipred_idc > 2 {
        bail!("invalid weighted_bipred_idc");
    }
    let pic_init_qp = 26 + r.read_se()?;
    let _pic_init_qs_minus26 = r.read_se()?;
    let chroma_qp_index_offset = r.read_se()?;
    let deblocking_filter_control_present_flag = r.read_bit()? != 0;
    let constrained_intra_pred_flag = r.read_bit()? != 0;
    let redundant_pic_cnt_present_flag = r.read_bit()? != 0;
    if redundant_pic_cnt_present_flag {
        return Ok(None); // Redundant pics -> fallback
    }

    let mut transform_8x8_mode_flag = false;
    let mut second_chroma_qp_index_offset = chroma_qp_index_offset;
    if r.more_rbsp_data() {
        transform_8x8_mode_flag = r.read_bit()? != 0;
        let pic_scaling_matrix_present_flag = r.read_bit()? != 0;
        if pic_scaling_matrix_present_flag {
            return Ok(None); // Custom scaling matrix -> fallback
        }
        second_chroma_qp_index_offset = r.read_se()?;
    }

    Ok(Some(Pps {
        pic_parameter_set_id,
        seq_parameter_set_id,
        entropy_coding_mode_flag,
        bottom_field_pic_order_in_frame_present_flag,
        num_ref_idx_l0_default_active,
        num_ref_idx_l1_default_active,
        weighted_pred_flag,
        weighted_bipred_idc,
        pic_init_qp,
        chroma_qp_index_offset,
        second_chroma_qp_index_offset,
        deblocking_filter_control_present_flag,
        constrained_intra_pred_flag,
        transform_8x8_mode_flag,
    }))
}

/// Parse an H.264 slice header and return `(SliceHeader, BitReader positioned at slice_data)`.
pub(crate) fn parse_slice_header<'a>(
    rbsp: &'a [u8],
    sps: &Sps,
    pps: &Pps,
    nal_unit_type: NalUnitType,
    nal_ref_idc: u8,
) -> Result<(SliceHeader, BitReader<'a>)> {
    let mut r = BitReader::new(rbsp);
    let _first_mb_in_slice = r.read_ue()?;
    let raw_slice_type = r.read_ue()?;
    let slice_type = match raw_slice_type % 5 {
        0 => SliceType::P,
        1 => SliceType::B,
        2 => SliceType::I,
        _ => bail!("unsupported H.264 slice_type {raw_slice_type}"),
    };
    let _pic_parameter_set_id = r.read_ue()?;
    let frame_num_bits = (sps.log2_max_frame_num_minus4 + 4) as u8;
    let frame_num = r.read_bits(frame_num_bits)?;
    // frame_mbs_only_flag is always true on the fast path.
    if nal_unit_type == NalUnitType::SliceIdr {
        let _idr_pic_id = r.read_ue()?;
    }
    let pic_order_cnt_lsb = if sps.pic_order_cnt_type == 0 {
        let bits = (sps.log2_max_pic_order_cnt_lsb_minus4 + 4) as u8;
        let lsb = r.read_bits(bits)?;
        if pps.bottom_field_pic_order_in_frame_present_flag {
            let _delta_poc_bottom = r.read_se()?;
        }
        lsb
    } else {
        0
    };

    let direct_spatial_mv_pred_flag = if slice_type == SliceType::B {
        r.read_bit()? != 0
    } else {
        false
    };

    let mut num_ref_idx_l0_active = pps.num_ref_idx_l0_default_active;
    let mut num_ref_idx_l1_active = pps.num_ref_idx_l1_default_active;
    if matches!(slice_type, SliceType::P | SliceType::B) && r.read_bit()? != 0 {
        num_ref_idx_l0_active = r.read_ue()? + 1;
        if slice_type == SliceType::B {
            num_ref_idx_l1_active = r.read_ue()? + 1;
        }
        if num_ref_idx_l0_active > 32 || num_ref_idx_l1_active > 32 {
            bail!("invalid num_ref_idx_active");
        }
    }

    let mut ref_mod_l0 = Vec::new();
    let mut ref_mod_l1 = Vec::new();
    if matches!(slice_type, SliceType::P | SliceType::B) {
        if r.read_bit()? != 0 {
            parse_ref_list_mod(&mut r, &mut ref_mod_l0)?;
        }
        if slice_type == SliceType::B && r.read_bit()? != 0 {
            parse_ref_list_mod(&mut r, &mut ref_mod_l1)?;
        }
    }

    let pred_weight_table = if (pps.weighted_pred_flag && slice_type == SliceType::P)
        || (pps.weighted_bipred_idc == 1 && slice_type == SliceType::B)
    {
        Some(parse_pred_weight_table(
            &mut r,
            slice_type == SliceType::B,
            num_ref_idx_l0_active as usize,
            num_ref_idx_l1_active as usize,
        )?)
    } else {
        None
    };

    let mut long_term_reference_flag = false;
    let mut adaptive_ref_pic_marking_mode_flag = false;
    let mut mmco_ops = Vec::new();
    if nal_ref_idc != 0 {
        if nal_unit_type == NalUnitType::SliceIdr {
            let _no_output_of_prior_pics_flag = r.read_bit()?;
            long_term_reference_flag = r.read_bit()? != 0;
        } else {
            adaptive_ref_pic_marking_mode_flag = r.read_bit()? != 0;
            if adaptive_ref_pic_marking_mode_flag {
                loop {
                    let op = r.read_ue()?;
                    match op {
                        0 => break,
                        1 => mmco_ops.push(MmcoOp::UnmarkShortTerm(r.read_ue()?)),
                        2 => mmco_ops.push(MmcoOp::UnmarkLongTerm(r.read_ue()?)),
                        3 => {
                            let diff_pic_num_m1 = r.read_ue()?;
                            let long_term_idx = r.read_ue()?;
                            mmco_ops.push(MmcoOp::AssignLongTerm {
                                diff_pic_num_m1,
                                long_term_idx,
                            });
                        }
                        4 => mmco_ops.push(MmcoOp::SetMaxLongTerm(r.read_ue()?)),
                        5 => mmco_ops.push(MmcoOp::ClearAll),
                        6 => mmco_ops.push(MmcoOp::MarkCurrentLongTerm(r.read_ue()?)),
                        _ => bail!("invalid MMCO opcode {op}"),
                    }
                    if mmco_ops.len() > 64 {
                        bail!("excessive MMCO operations");
                    }
                }
            }
        }
    }

    let cabac_init_idc = if pps.entropy_coding_mode_flag && slice_type != SliceType::I {
        let v = r.read_ue()?;
        if v > 2 {
            bail!("invalid cabac_init_idc");
        }
        v
    } else {
        0
    };

    let slice_qp_delta = r.read_se()?;
    let slice_qp = pps.pic_init_qp + slice_qp_delta;
    if !(0..=51).contains(&slice_qp) {
        bail!("slice_qp {slice_qp} out of range");
    }

    let (disable_deblocking_filter_idc, slice_alpha_c0_offset_div2, slice_beta_offset_div2) =
        if pps.deblocking_filter_control_present_flag {
            let idc = r.read_ue()?;
            if idc > 2 {
                bail!("invalid disable_deblocking_filter_idc");
            }
            if idc != 1 {
                let a = r.read_se()?;
                let b = r.read_se()?;
                (idc, a, b)
            } else {
                (idc, 0, 0)
            }
        } else {
            (0, 0, 0)
        };

    Ok((
        SliceHeader {
            slice_type,
            frame_num,
            pic_order_cnt_lsb,
            direct_spatial_mv_pred_flag,
            num_ref_idx_l0_active,
            num_ref_idx_l1_active,
            ref_mod_l0,
            ref_mod_l1,
            pred_weight_table,
            long_term_reference_flag,
            adaptive_ref_pic_marking_mode_flag,
            mmco_ops,
            cabac_init_idc,
            slice_qp,
            disable_deblocking_filter_idc,
            slice_alpha_c0_offset_div2,
            slice_beta_offset_div2,
        },
        r,
    ))
}

fn parse_ref_list_mod(r: &mut BitReader<'_>, ops: &mut Vec<RefListModOp>) -> Result<()> {
    loop {
        let idc = r.read_ue()?;
        match idc {
            0 => ops.push(RefListModOp::ShortTermSub(r.read_ue()?)),
            1 => ops.push(RefListModOp::ShortTermAdd(r.read_ue()?)),
            2 => ops.push(RefListModOp::LongTerm(r.read_ue()?)),
            3 => break,
            _ => bail!("invalid ref_pic_list_modification idc {idc}"),
        }
        if ops.len() > 64 {
            bail!("excessive ref_pic_list_modification ops");
        }
    }
    Ok(())
}

fn parse_pred_weight_table(
    r: &mut BitReader<'_>,
    is_b: bool,
    n_l0: usize,
    n_l1: usize,
) -> Result<PredWeightTable> {
    let luma_log2_weight_denom = r.read_ue()?;
    let chroma_log2_weight_denom = r.read_ue()?;
    if luma_log2_weight_denom > 7 || chroma_log2_weight_denom > 7 {
        bail!("invalid weight denom");
    }
    let def_luma = 1i32 << luma_log2_weight_denom;
    let def_chroma = 1i32 << chroma_log2_weight_denom;

    let read_list = |r: &mut BitReader<'_>, count: usize| -> Result<Vec<RefWeight>> {
        let mut list = Vec::with_capacity(count);
        for _ in 0..count {
            let (lw, lo) = if r.read_bit()? != 0 {
                let w = r.read_se()?;
                let o = r.read_se()?;
                if !(-128..=127).contains(&w) || !(-128..=127).contains(&o) {
                    bail!("luma weight out of range");
                }
                (w, o)
            } else {
                (def_luma, 0)
            };
            let (cw, co) = if r.read_bit()? != 0 {
                let w0 = r.read_se()?;
                let o0 = r.read_se()?;
                let w1 = r.read_se()?;
                let o1 = r.read_se()?;
                if !(-128..=127).contains(&w0)
                    || !(-128..=127).contains(&o0)
                    || !(-128..=127).contains(&w1)
                    || !(-128..=127).contains(&o1)
                {
                    bail!("chroma weight out of range");
                }
                ([w0, w1], [o0, o1])
            } else {
                ([def_chroma, def_chroma], [0, 0])
            };
            list.push(RefWeight {
                luma_weight: lw,
                luma_offset: lo,
                chroma_weight: cw,
                chroma_offset: co,
            });
        }
        Ok(list)
    };

    let l0 = read_list(r, n_l0)?;
    let l1 = if is_b {
        read_list(r, n_l1)?
    } else {
        Vec::new()
    };
    Ok(PredWeightTable {
        luma_log2_weight_denom,
        chroma_log2_weight_denom,
        l0,
        l1,
    })
}
