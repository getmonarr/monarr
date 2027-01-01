//! Native 100% safe-Rust fast H.264/AVC decoder for progressive 8-bit 4:2:0
//! single-slice streams with transparent fallback to `rust_h264`.

pub(crate) mod bitstream;
pub(crate) mod cabac;
pub(crate) mod cabac_tables;
pub(crate) mod deblock;
pub(crate) mod headers;
pub(crate) mod intra;
pub(crate) mod mv;
pub(crate) mod slice;
pub(crate) mod transform;

use anyhow::{anyhow, bail, Result};
use rust_h264::nal::{NalUnit, NalUnitType};
use std::collections::BTreeMap;

use crate::video::core::dpb::{FramePool, PaddedFrame};
use crate::video::Picture;

use deblock::deblock_frame;
use headers::{
    parse_pps_fast, parse_slice_header, parse_sps_fast, MmcoOp, Pps, RefListModOp, SliceHeader,
    SliceType, Sps,
};
use mv::{ColMotion, SliceWeights};
use slice::{decode_cabac_slice, PicScratch, SliceEnv};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefMark {
    ShortTerm,
    LongTerm(u32),
}

struct DpbSlot {
    frame: PaddedFrame,
    frame_num: u32,
    poc: i32,
    mark: RefMark,
    motion: Option<ColMotion>,
}

struct ReorderEntry {
    gop_id: u32,
    poc: i32,
    pic: Picture,
}

/// Fast native progressive 8-bit 4:2:0 H.264 decoder with reusable padded DPB
/// and bounded POC reorder buffer.
pub(crate) struct FastAvcDecoder {
    sps_table: BTreeMap<u32, Sps>,
    pps_table: BTreeMap<u32, Pps>,
    dpb: Vec<DpbSlot>,
    pool: FramePool,
    motion_pool: Vec<ColMotion>,
    scratch: PicScratch,
    reorder: Vec<ReorderEntry>,
    max_reorder: usize,
    gop_id: u32,
    // POC type 0 state
    prev_poc_msb: i32,
    prev_poc_lsb: u32,
    // POC type 2 state
    prev_frame_num: u32,
    prev_frame_num_offset: i32,
    // Active max long-term frame index (`None` = no long-term frames allowed)
    max_long_term_idx: Option<u32>,
}

impl FastAvcDecoder {
    /// Attempt to create a `FastAvcDecoder` from out-of-band SPS/PPS NALs.
    /// Returns `Ok(None)` when any parameter set uses features outside the
    /// fast path (e.g. CAVLC for now, custom scaling matrices, POC type 1,
    /// FMO, redundant pics), signalling the caller to use `rust_h264`.
    pub(crate) fn try_open(
        sps_nals: &[NalUnit<'_>],
        pps_nals: &[NalUnit<'_>],
    ) -> Result<Option<Self>> {
        let mut sps_table = BTreeMap::new();
        let mut pps_table = BTreeMap::new();
        let mut max_reorder = 16usize;

        for nal in sps_nals {
            let Some(sps) = parse_sps_fast(&nal.rbsp)? else {
                return Ok(None);
            };
            max_reorder =
                if sps.profile_idc == 66 && sps.max_num_reorder_frames.is_none_or(|r| r == 0) {
                    0
                } else if let Some(r) = sps.max_num_reorder_frames {
                    (r as usize).min(16)
                } else {
                    16
                };
            sps_table.insert(sps.seq_parameter_set_id, sps);
        }

        for nal in pps_nals {
            let Some(pps) = parse_pps_fast(&nal.rbsp)? else {
                return Ok(None);
            };
            if !pps.entropy_coding_mode_flag {
                // CAVLC fallback to rust_h264 until fast CAVLC is wired.
                return Ok(None);
            }
            pps_table.insert(pps.pic_parameter_set_id, pps);
        }

        if sps_table.is_empty() || pps_table.is_empty() {
            return Ok(None);
        }

        Ok(Some(Self {
            sps_table,
            pps_table,
            dpb: Vec::with_capacity(16),
            pool: FramePool::new(2),
            motion_pool: Vec::with_capacity(2),
            scratch: PicScratch::default(),
            reorder: Vec::with_capacity(max_reorder + 2),
            max_reorder,
            gop_id: 0,
            prev_poc_msb: 0,
            prev_poc_lsb: 0,
            prev_frame_num: 0,
            prev_frame_num_offset: 0,
            max_long_term_idx: None,
        }))
    }

    pub(crate) fn decode_nal(
        &mut self,
        nal: &NalUnit<'_>,
        emit: &mut impl FnMut(Picture) -> Result<()>,
    ) -> Result<()> {
        match nal.nal_unit_type {
            NalUnitType::Sps => {
                let Some(sps) = parse_sps_fast(&nal.rbsp)? else {
                    bail!("unsupported in-band SPS for FastAvcDecoder");
                };
                self.sps_table.insert(sps.seq_parameter_set_id, sps);
                Ok(())
            }
            NalUnitType::Pps => {
                let Some(pps) = parse_pps_fast(&nal.rbsp)? else {
                    bail!("unsupported in-band PPS for FastAvcDecoder");
                };
                if !pps.entropy_coding_mode_flag {
                    bail!("in-band CAVLC PPS switch unsupported");
                }
                self.pps_table.insert(pps.pic_parameter_set_id, pps);
                Ok(())
            }
            NalUnitType::Slice | NalUnitType::SliceIdr => self.decode_slice_nal(nal, emit),
            _ => Ok(()),
        }
    }

    pub(crate) fn flush(&mut self, emit: &mut impl FnMut(Picture) -> Result<()>) -> Result<()> {
        self.reorder.sort_by_key(|e| (e.gop_id, e.poc));
        for entry in self.reorder.drain(..) {
            emit(entry.pic)?;
        }
        Ok(())
    }

    fn decode_slice_nal(
        &mut self,
        nal: &NalUnit<'_>,
        emit: &mut impl FnMut(Picture) -> Result<()>,
    ) -> Result<()> {
        // Peek PPS id to select active PPS + SPS.
        let pps_id = {
            let mut r = bitstream::BitReader::new(&nal.rbsp);
            let first_mb = r.read_ue()?;
            if first_mb != 0 {
                bail!("multi-slice picture unsupported in FastAvcDecoder");
            }
            let _slice_type = r.read_ue()?;
            r.read_ue()?
        };
        let pps = self
            .pps_table
            .get(&pps_id)
            .ok_or_else(|| anyhow!("missing PPS {pps_id}"))?
            .clone();
        let sps = self
            .sps_table
            .get(&pps.seq_parameter_set_id)
            .ok_or_else(|| anyhow!("missing SPS {}", pps.seq_parameter_set_id))?
            .clone();

        let (hdr, mut reader) =
            parse_slice_header(&nal.rbsp, &sps, &pps, nal.nal_unit_type, nal.nal_ref_idc)?;
        // CABAC byte alignment: skip any remaining bits in current byte.
        reader.align_to_byte();
        let cabac_offset = reader.byte_pos();

        let is_idr = nal.nal_unit_type == NalUnitType::SliceIdr;
        if is_idr {
            // Drain prior GOP in display order and clear DPB.
            self.gop_id = self.gop_id.wrapping_add(1);
            self.drain_older_gops(emit)?;
            self.clear_dpb();
        }

        let max_frame_num = 1u32 << (sps.log2_max_frame_num_minus4 + 4);
        let cur_poc = self.compute_poc(&sps, &hdr, is_idr, nal.nal_ref_idc);

        // Build RefPicList0 and RefPicList1 as indices into `self.dpb`.
        let (list0_idx, list1_idx) = self.build_ref_lists(&hdr, cur_poc, max_frame_num);

        let refs_l0: Vec<&PaddedFrame> = list0_idx.iter().map(|&i| &self.dpb[i].frame).collect();
        let refs_l1: Vec<&PaddedFrame> = list1_idx.iter().map(|&i| &self.dpb[i].frame).collect();
        let ref_poc_l0: Vec<i32> = list0_idx.iter().map(|&i| self.dpb[i].poc).collect();
        let ref_poc_l1: Vec<i32> = list1_idx.iter().map(|&i| self.dpb[i].poc).collect();
        let ref_lt_l0: Vec<bool> = list0_idx
            .iter()
            .map(|&i| matches!(self.dpb[i].mark, RefMark::LongTerm(_)))
            .collect();
        let ref_lt_l1: Vec<bool> = list1_idx
            .iter()
            .map(|&i| matches!(self.dpb[i].mark, RefMark::LongTerm(_)))
            .collect();
        let col_motion = list1_idx.first().and_then(|&i| self.dpb[i].motion.as_ref());

        let weight_mode = if (hdr.slice_type == SliceType::P && pps.weighted_pred_flag)
            || (hdr.slice_type == SliceType::B && pps.weighted_bipred_idc == 1)
        {
            1
        } else if hdr.slice_type == SliceType::B && pps.weighted_bipred_idc == 2 {
            2
        } else {
            0
        };
        let weights = SliceWeights::build(
            weight_mode,
            hdr.pred_weight_table.clone(),
            cur_poc,
            &ref_poc_l0,
            &ref_poc_l1,
            &ref_lt_l0,
            &ref_lt_l1,
        );

        let coded_w = sps.coded_width();
        let coded_h = sps.coded_height();
        let mut frame = self.pool.acquire(coded_w, coded_h);

        let env = SliceEnv {
            sps: &sps,
            pps: &pps,
            hdr: &hdr,
            cur_poc,
            refs_l0: &refs_l0,
            refs_l1: &refs_l1,
            ref_poc_l0: &ref_poc_l0,
            ref_lt_l0: &ref_lt_l0,
            col_motion,
            weights: &weights,
        };

        decode_cabac_slice(&nal.rbsp, cabac_offset, &env, &mut frame, &mut self.scratch)?;

        // In-loop deblocking directly on the padded frame.
        deblock_frame(
            &mut frame,
            &self.scratch.meta,
            sps.mb_width,
            sps.mb_height,
            &self.scratch.mv_l0,
            &self.scratch.mv_l1,
            &self.scratch.ref_l0,
            &self.scratch.ref_l1,
            &ref_poc_l0,
            &ref_poc_l1,
            hdr.slice_type == SliceType::B,
            hdr.disable_deblocking_filter_idc,
            hdr.slice_alpha_c0_offset_div2,
            hdr.slice_beta_offset_div2,
            pps.chroma_qp_index_offset,
            pps.second_chroma_qp_index_offset,
        );

        // Extract display Picture before border padding (only visible cropped pixels).
        let pic = frame.to_picture(
            sps.crop_left,
            sps.crop_top,
            sps.disp_width(),
            sps.disp_height(),
        );

        let has_mmco5 = hdr.mmco_ops.iter().any(|op| matches!(op, MmcoOp::ClearAll));

        // Update DPB if this is a reference picture; otherwise recycle the padded buffer immediately.
        if nal.nal_ref_idc != 0 {
            frame.pad_borders();
            // Snapshot co-located motion only when B-frames can exist (`max_reorder > 0`).
            let motion = if self.max_reorder == 0 {
                None
            } else {
                let mut m = self.motion_pool.pop().unwrap_or_default();
                m.poc = cur_poc;
                m.is_intra = hdr.slice_type == SliceType::I;
                m.is_p_slice = hdr.slice_type == SliceType::P;
                m.direct_8x8 = sps.direct_8x8_inference_flag;
                if !m.is_intra {
                    m.ref_poc_l0 = [0; 32];
                    m.ref_poc_l1 = [0; 32];
                    for (i, &p) in ref_poc_l0.iter().take(32).enumerate() {
                        m.ref_poc_l0[i] = p;
                    }
                    if !m.is_p_slice {
                        for (i, &p) in ref_poc_l1.iter().take(32).enumerate() {
                            m.ref_poc_l1[i] = p;
                        }
                    }
                    let total_mbs = sps.mb_width * sps.mb_height;
                    if m.direct_8x8 {
                        let n = total_mbs * 4;
                        m.mv_l0.resize(n, [0, 0]);
                        m.ref_l0.resize(n, -1);
                        let src_mv0 = &self.scratch.mv_l0;
                        let src_rf0 = &self.scratch.ref_l0;
                        for mb in 0..total_mbs {
                            let sb = mb * 16;
                            let db = mb * 4;
                            m.mv_l0[db] = src_mv0[sb];
                            m.mv_l0[db + 1] = src_mv0[sb + 5];
                            m.mv_l0[db + 2] = src_mv0[sb + 10];
                            m.mv_l0[db + 3] = src_mv0[sb + 15];
                            m.ref_l0[db] = src_rf0[sb];
                            m.ref_l0[db + 1] = src_rf0[sb + 5];
                            m.ref_l0[db + 2] = src_rf0[sb + 10];
                            m.ref_l0[db + 3] = src_rf0[sb + 15];
                        }
                        if !m.is_p_slice {
                            m.mv_l1.resize(n, [0, 0]);
                            m.ref_l1.resize(n, -1);
                            let src_mv1 = &self.scratch.mv_l1;
                            let src_rf1 = &self.scratch.ref_l1;
                            for mb in 0..total_mbs {
                                let sb = mb * 16;
                                let db = mb * 4;
                                m.mv_l1[db] = src_mv1[sb];
                                m.mv_l1[db + 1] = src_mv1[sb + 5];
                                m.mv_l1[db + 2] = src_mv1[sb + 10];
                                m.mv_l1[db + 3] = src_mv1[sb + 15];
                                m.ref_l1[db] = src_rf1[sb];
                                m.ref_l1[db + 1] = src_rf1[sb + 5];
                                m.ref_l1[db + 2] = src_rf1[sb + 10];
                                m.ref_l1[db + 3] = src_rf1[sb + 15];
                            }
                        }
                    } else {
                        let total_blks = total_mbs * 16;
                        m.mv_l0.resize(total_blks, [0, 0]);
                        m.ref_l0.resize(total_blks, -1);
                        m.mv_l0.copy_from_slice(&self.scratch.mv_l0[..total_blks]);
                        m.ref_l0.copy_from_slice(&self.scratch.ref_l0[..total_blks]);
                        if !m.is_p_slice {
                            m.mv_l1.resize(total_blks, [0, 0]);
                            m.ref_l1.resize(total_blks, -1);
                            m.mv_l1.copy_from_slice(&self.scratch.mv_l1[..total_blks]);
                            m.ref_l1.copy_from_slice(&self.scratch.ref_l1[..total_blks]);
                        }
                    }
                }
                Some(m)
            };
            self.mark_and_insert_ref(frame, motion, &sps, &hdr, is_idr, cur_poc, max_frame_num);
        } else {
            self.pool.recycle(frame);
        }

        // MMCO 5 starts a new output period (spec C.4.4).
        if has_mmco5 {
            self.gop_id = self.gop_id.wrapping_add(1);
            self.drain_older_gops(emit)?;
            self.prev_poc_msb = 0;
            self.prev_poc_lsb = 0;
            self.prev_frame_num = 0;
            self.prev_frame_num_offset = 0;
        }

        // Output ordering: zero reorder -> emit directly; otherwise bounded POC reorder queue.
        if self.max_reorder == 0 {
            emit(pic)?;
        } else {
            self.reorder.push(ReorderEntry {
                gop_id: self.gop_id,
                poc: cur_poc,
                pic,
            });
            while self.reorder.len() > self.max_reorder {
                let min_idx = self
                    .reorder
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| (e.gop_id, e.poc))
                    .map(|(i, _)| i)
                    .unwrap();
                let entry = self.reorder.remove(min_idx);
                emit(entry.pic)?;
            }
        }

        Ok(())
    }

    fn drain_older_gops(&mut self, emit: &mut impl FnMut(Picture) -> Result<()>) -> Result<()> {
        let cur = self.gop_id;
        let mut completed = Vec::new();
        let mut remaining = Vec::with_capacity(self.reorder.len());
        for entry in self.reorder.drain(..) {
            if entry.gop_id != cur {
                completed.push(entry);
            } else {
                remaining.push(entry);
            }
        }
        self.reorder = remaining;
        completed.sort_by_key(|e| (e.gop_id, e.poc));
        for entry in completed {
            emit(entry.pic)?;
        }
        Ok(())
    }

    fn recycle_slot(&mut self, slot: DpbSlot) {
        self.pool.recycle(slot.frame);
        if let Some(m) = slot.motion {
            if self.motion_pool.len() < 2 {
                self.motion_pool.push(m);
            }
        }
    }

    fn clear_dpb(&mut self) {
        while let Some(slot) = self.dpb.pop() {
            self.recycle_slot(slot);
        }
        self.prev_poc_msb = 0;
        self.prev_poc_lsb = 0;
        self.prev_frame_num = 0;
        self.prev_frame_num_offset = 0;
        self.max_long_term_idx = None;
    }

    fn compute_poc(&mut self, sps: &Sps, hdr: &SliceHeader, is_idr: bool, nal_ref_idc: u8) -> i32 {
        match sps.pic_order_cnt_type {
            0 => {
                if is_idr {
                    self.prev_poc_msb = 0;
                    self.prev_poc_lsb = 0;
                    return 0;
                }
                let max_lsb = 1i32 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
                let lsb = hdr.pic_order_cnt_lsb as i32;
                let prev_lsb = self.prev_poc_lsb as i32;
                let msb = if lsb < prev_lsb && (prev_lsb - lsb) >= max_lsb / 2 {
                    self.prev_poc_msb + max_lsb
                } else if lsb > prev_lsb && (lsb - prev_lsb) > max_lsb / 2 {
                    self.prev_poc_msb - max_lsb
                } else {
                    self.prev_poc_msb
                };
                if nal_ref_idc != 0 {
                    self.prev_poc_msb = msb;
                    self.prev_poc_lsb = hdr.pic_order_cnt_lsb;
                }
                msb + lsb
            }
            2 => {
                if is_idr {
                    self.prev_frame_num = 0;
                    self.prev_frame_num_offset = 0;
                    return 0;
                }
                let max_fn = 1i32 << (sps.log2_max_frame_num_minus4 + 4);
                let offset = if self.prev_frame_num > hdr.frame_num {
                    self.prev_frame_num_offset + max_fn
                } else {
                    self.prev_frame_num_offset
                };
                let temp = offset + hdr.frame_num as i32;
                let poc = if nal_ref_idc == 0 {
                    2 * temp - 1
                } else {
                    2 * temp
                };
                self.prev_frame_num = hdr.frame_num;
                self.prev_frame_num_offset = offset;
                poc
            }
            _ => 0,
        }
    }

    fn pic_num(frame_num: u32, cur_frame_num: u32, max_frame_num: u32) -> i32 {
        if frame_num > cur_frame_num {
            frame_num as i32 - max_frame_num as i32
        } else {
            frame_num as i32
        }
    }

    fn build_ref_lists(
        &self,
        hdr: &SliceHeader,
        cur_poc: i32,
        max_frame_num: u32,
    ) -> (Vec<usize>, Vec<usize>) {
        if hdr.slice_type == SliceType::I {
            return (Vec::new(), Vec::new());
        }

        let mut short_terms: Vec<usize> = self
            .dpb
            .iter()
            .enumerate()
            .filter(|(_, s)| s.mark == RefMark::ShortTerm)
            .map(|(i, _)| i)
            .collect();
        let mut long_terms: Vec<(usize, u32)> = self
            .dpb
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match s.mark {
                RefMark::LongTerm(lt) => Some((i, lt)),
                RefMark::ShortTerm => None,
            })
            .collect();
        long_terms.sort_by_key(|&(_, lt)| lt);

        let mut l0 = Vec::new();
        let mut l1 = Vec::new();

        if hdr.slice_type == SliceType::P {
            short_terms.sort_by(|&a, &b| {
                let pa = Self::pic_num(self.dpb[a].frame_num, hdr.frame_num, max_frame_num);
                let pb = Self::pic_num(self.dpb[b].frame_num, hdr.frame_num, max_frame_num);
                pb.cmp(&pa)
            });
            l0.extend(&short_terms);
            l0.extend(long_terms.iter().map(|&(i, _)| i));
            pad_and_truncate(&mut l0, hdr.num_ref_idx_l0_active as usize);
            if !hdr.ref_mod_l0.is_empty() {
                self.apply_ref_mod(&mut l0, &hdr.ref_mod_l0, hdr.frame_num, max_frame_num);
            }
        } else {
            // B-slice RefPicList0: POC <= cur_poc descending, then POC > cur_poc ascending, then long-term.
            let mut before: Vec<usize> = short_terms
                .iter()
                .copied()
                .filter(|&i| self.dpb[i].poc <= cur_poc)
                .collect();
            let mut after: Vec<usize> = short_terms
                .iter()
                .copied()
                .filter(|&i| self.dpb[i].poc > cur_poc)
                .collect();
            before.sort_by(|&a, &b| self.dpb[b].poc.cmp(&self.dpb[a].poc));
            after.sort_by(|&a, &b| self.dpb[a].poc.cmp(&self.dpb[b].poc));
            l0.extend(&before);
            l0.extend(&after);
            l0.extend(long_terms.iter().map(|&(i, _)| i));

            // B-slice RefPicList1: POC > cur_poc ascending, then POC <= cur_poc descending, then long-term.
            l1.extend(&after);
            l1.extend(&before);
            l1.extend(long_terms.iter().map(|&(i, _)| i));
            if l1.len() > 1 && l1 == l0 {
                l1.swap(0, 1);
            }

            pad_and_truncate(&mut l0, hdr.num_ref_idx_l0_active as usize);
            pad_and_truncate(&mut l1, hdr.num_ref_idx_l1_active as usize);
            if !hdr.ref_mod_l0.is_empty() {
                self.apply_ref_mod(&mut l0, &hdr.ref_mod_l0, hdr.frame_num, max_frame_num);
            }
            if !hdr.ref_mod_l1.is_empty() {
                self.apply_ref_mod(&mut l1, &hdr.ref_mod_l1, hdr.frame_num, max_frame_num);
            }
        }

        (l0, l1)
    }

    fn apply_ref_mod(
        &self,
        list: &mut Vec<usize>,
        ops: &[RefListModOp],
        cur_frame_num: u32,
        max_frame_num: u32,
    ) {
        let target_len = list.len();
        if target_len == 0 {
            return;
        }
        let mut pic_num_pred = cur_frame_num as i64;
        let max_fn = max_frame_num as i64;
        let mut ref_idx = 0usize;

        for &op in ops {
            let found = match op {
                RefListModOp::ShortTermSub(diff_m1) => {
                    let diff = i64::from(diff_m1) + 1;
                    let mut no_wrap = pic_num_pred - diff;
                    if no_wrap < 0 {
                        no_wrap += max_fn;
                    }
                    pic_num_pred = no_wrap;
                    let target_fn = (no_wrap.rem_euclid(max_fn)) as u32;
                    self.dpb
                        .iter()
                        .position(|s| s.mark == RefMark::ShortTerm && s.frame_num == target_fn)
                }
                RefListModOp::ShortTermAdd(diff_m1) => {
                    let diff = i64::from(diff_m1) + 1;
                    let mut no_wrap = pic_num_pred + diff;
                    if no_wrap >= max_fn {
                        no_wrap -= max_fn;
                    }
                    pic_num_pred = no_wrap;
                    let target_fn = (no_wrap.rem_euclid(max_fn)) as u32;
                    self.dpb
                        .iter()
                        .position(|s| s.mark == RefMark::ShortTerm && s.frame_num == target_fn)
                }
                RefListModOp::LongTerm(lt_idx) => self
                    .dpb
                    .iter()
                    .position(|s| s.mark == RefMark::LongTerm(lt_idx)),
            };
            if let Some(slot_idx) = found {
                if ref_idx < target_len {
                    // Remove any later duplicate of `slot_idx` and insert at `ref_idx`.
                    if let Some(existing) = list[ref_idx..].iter().position(|&x| x == slot_idx) {
                        list.remove(ref_idx + existing);
                    }
                    list.insert(ref_idx, slot_idx);
                    list.truncate(target_len);
                }
                ref_idx += 1;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_and_insert_ref(
        &mut self,
        frame: PaddedFrame,
        motion: Option<ColMotion>,
        sps: &Sps,
        hdr: &SliceHeader,
        is_idr: bool,
        cur_poc: i32,
        max_frame_num: u32,
    ) {
        let mut mark = RefMark::ShortTerm;
        let mut current_fn = hdr.frame_num;
        let mut current_poc = cur_poc;

        if is_idr {
            if hdr.long_term_reference_flag {
                mark = RefMark::LongTerm(0);
                self.max_long_term_idx = Some(0);
            } else {
                self.max_long_term_idx = None;
            }
        } else if hdr.adaptive_ref_pic_marking_mode_flag {
            for &op in &hdr.mmco_ops {
                match op {
                    MmcoOp::UnmarkShortTerm(diff_m1) => {
                        let target_fn = (hdr.frame_num + max_frame_num
                            - ((diff_m1 + 1) % max_frame_num))
                            % max_frame_num;
                        if let Some(pos) = self
                            .dpb
                            .iter()
                            .position(|s| s.mark == RefMark::ShortTerm && s.frame_num == target_fn)
                        {
                            let removed = self.dpb.remove(pos);
                            self.recycle_slot(removed);
                        }
                    }
                    MmcoOp::UnmarkLongTerm(lt_idx) => {
                        if let Some(pos) = self
                            .dpb
                            .iter()
                            .position(|s| s.mark == RefMark::LongTerm(lt_idx))
                        {
                            let removed = self.dpb.remove(pos);
                            self.recycle_slot(removed);
                        }
                    }
                    MmcoOp::AssignLongTerm {
                        diff_pic_num_m1,
                        long_term_idx,
                    } => {
                        // Evict any existing picture with the same long_term_idx.
                        if let Some(pos) = self
                            .dpb
                            .iter()
                            .position(|s| s.mark == RefMark::LongTerm(long_term_idx))
                        {
                            let removed = self.dpb.remove(pos);
                            self.recycle_slot(removed);
                        }
                        let target_fn = (hdr.frame_num + max_frame_num
                            - ((diff_pic_num_m1 + 1) % max_frame_num))
                            % max_frame_num;
                        if let Some(slot) = self
                            .dpb
                            .iter_mut()
                            .find(|s| s.mark == RefMark::ShortTerm && s.frame_num == target_fn)
                        {
                            slot.mark = RefMark::LongTerm(long_term_idx);
                        }
                    }
                    MmcoOp::SetMaxLongTerm(max_plus1) => {
                        self.max_long_term_idx = max_plus1.checked_sub(1);
                        let max_lt = self.max_long_term_idx;
                        let mut i = 0;
                        while i < self.dpb.len() {
                            let evict = match self.dpb[i].mark {
                                RefMark::LongTerm(lt) => max_lt.is_none_or(|m| lt > m),
                                RefMark::ShortTerm => false,
                            };
                            if evict {
                                let removed = self.dpb.remove(i);
                                self.recycle_slot(removed);
                            } else {
                                i += 1;
                            }
                        }
                    }
                    MmcoOp::ClearAll => {
                        while let Some(slot) = self.dpb.pop() {
                            self.recycle_slot(slot);
                        }
                        self.max_long_term_idx = None;
                        current_fn = 0;
                        current_poc = 0;
                    }
                    MmcoOp::MarkCurrentLongTerm(lt_idx) => {
                        if let Some(pos) = self
                            .dpb
                            .iter()
                            .position(|s| s.mark == RefMark::LongTerm(lt_idx))
                        {
                            let removed = self.dpb.remove(pos);
                            self.recycle_slot(removed);
                        }
                        mark = RefMark::LongTerm(lt_idx);
                    }
                }
            }
        } else {
            // Sliding window marking (§8.2.5.3): evict oldest short-term ref when DPB is full.
            let max_refs = (sps.max_num_ref_frames as usize).max(1);
            while self.dpb.len() >= max_refs {
                if let Some(pos) = self.dpb.iter().position(|s| s.mark == RefMark::ShortTerm) {
                    let removed = self.dpb.remove(pos);
                    self.recycle_slot(removed);
                } else {
                    break;
                }
            }
        }

        // Guard against DPB overflow on weird streams.
        while self.dpb.len() >= 16 {
            let removed = self.dpb.remove(0);
            self.recycle_slot(removed);
        }

        self.dpb.push(DpbSlot {
            frame,
            frame_num: current_fn,
            poc: current_poc,
            mark,
            motion,
        });
    }
}

fn pad_and_truncate(list: &mut Vec<usize>, target: usize) {
    if !list.is_empty() {
        while list.len() < target {
            list.push(*list.last().unwrap());
        }
    }
    list.truncate(target);
}
