//! High-speed progressive H.264 CABAC arithmetic decoder with 64-bit
//! branchless-refill bit register, compact 460-entry context table, and
//! specialized progressive 4x4/8x8 residual decoders with fused dequant.

use super::cabac_tables::{CTX_INIT_I, CTX_INIT_PB, NUM_CTX};
use super::transform::{DEQUANT_4X4_SCAN, SCALE_8X8_SCAN, ZIGZAG_4X4, ZIGZAG_8X8};

const CABAC_BITS: u32 = 16;
const CABAC_MASK: u32 = (1 << CABAC_BITS) - 1;

/// H.264 Table 9-44 LPS range lookup indexed by `((range & 0xC0) << 1) | (state & 0x7F)`.
#[rustfmt::skip]
static LPS_RANGE: [u8; 512] = [
    128, 128, 128, 128, 128, 128, 123, 123, 116, 116, 111, 111, 105, 105, 100, 100,
     95,  95,  90,  90,  85,  85,  81,  81,  77,  77,  73,  73,  69,  69,  66,  66,
     62,  62,  59,  59,  56,  56,  53,  53,  51,  51,  48,  48,  46,  46,  43,  43,
     41,  41,  39,  39,  37,  37,  35,  35,  33,  33,  32,  32,  30,  30,  29,  29,
     27,  27,  26,  26,  24,  24,  23,  23,  22,  22,  21,  21,  20,  20,  19,  19,
     18,  18,  17,  17,  16,  16,  15,  15,  14,  14,  14,  14,  13,  13,  12,  12,
     12,  12,  11,  11,  11,  11,  10,  10,  10,  10,   9,   9,   9,   9,   8,   8,
      8,   8,   7,   7,   7,   7,   7,   7,   6,   6,   6,   6,   6,   6,   2,   2,
    176, 176, 167, 167, 158, 158, 150, 150, 142, 142, 135, 135, 128, 128, 122, 122,
    116, 116, 110, 110, 104, 104,  99,  99,  94,  94,  89,  89,  85,  85,  80,  80,
     76,  76,  72,  72,  69,  69,  65,  65,  62,  62,  59,  59,  56,  56,  53,  53,
     50,  50,  48,  48,  45,  45,  43,  43,  41,  41,  39,  39,  37,  37,  35,  35,
     33,  33,  31,  31,  30,  30,  28,  28,  27,  27,  26,  26,  24,  24,  23,  23,
     22,  22,  21,  21,  20,  20,  19,  19,  18,  18,  17,  17,  16,  16,  15,  15,
     14,  14,  14,  14,  13,  13,  12,  12,  12,  12,  11,  11,  11,  11,  10,  10,
      9,   9,   9,   9,   9,   9,   8,   8,   8,   8,   7,   7,   7,   7,   2,   2,
    208, 208, 197, 197, 187, 187, 178, 178, 169, 169, 160, 160, 152, 152, 144, 144,
    137, 137, 130, 130, 123, 123, 117, 117, 111, 111, 105, 105, 100, 100,  95,  95,
     90,  90,  86,  86,  81,  81,  77,  77,  73,  73,  69,  69,  66,  66,  63,  63,
     59,  59,  56,  56,  54,  54,  51,  51,  48,  48,  46,  46,  43,  43,  41,  41,
     39,  39,  37,  37,  35,  35,  33,  33,  32,  32,  30,  30,  29,  29,  27,  27,
     26,  26,  25,  25,  23,  23,  22,  22,  21,  21,  20,  20,  19,  19,  18,  18,
     17,  17,  16,  16,  15,  15,  15,  15,  14,  14,  13,  13,  12,  12,  12,  12,
     11,  11,  11,  11,  10,  10,  10,  10,   9,   9,   9,   9,   8,   8,   2,   2,
    240, 240, 227, 227, 216, 216, 205, 205, 195, 195, 185, 185, 175, 175, 166, 166,
    158, 158, 150, 150, 142, 142, 135, 135, 128, 128, 122, 122, 116, 116, 110, 110,
    104, 104,  99,  99,  94,  94,  89,  89,  85,  85,  80,  80,  76,  76,  72,  72,
     69,  69,  65,  65,  62,  62,  59,  59,  56,  56,  53,  53,  50,  50,  48,  48,
     45,  45,  43,  43,  41,  41,  39,  39,  37,  37,  35,  35,  33,  33,  31,  31,
     30,  30,  28,  28,  27,  27,  25,  25,  24,  24,  23,  23,  22,  22,  21,  21,
     20,  20,  19,  19,  18,  18,  17,  17,  16,  16,  15,  15,  14,  14,  14,  14,
     13,  13,  12,  12,  12,  12,  11,  11,  11,  11,  10,  10,   9,   9,   2,   2,
];

/// Combined MPS/LPS state transition table (`0..128` = LPS, `128..256` = MPS).
#[rustfmt::skip]
static MLPS_STATE: [u8; 256] = [
    127, 126,  77,  76,  77,  76,  75,  74,  75,  74,  75,  74,  73,  72,  73,  72,
     73,  72,  71,  70,  71,  70,  71,  70,  69,  68,  69,  68,  67,  66,  67,  66,
     67,  66,  65,  64,  65,  64,  63,  62,  61,  60,  61,  60,  61,  60,  59,  58,
     59,  58,  57,  56,  55,  54,  55,  54,  53,  52,  53,  52,  51,  50,  49,  48,
     49,  48,  47,  46,  45,  44,  45,  44,  43,  42,  43,  42,  39,  38,  39,  38,
     37,  36,  37,  36,  33,  32,  33,  32,  31,  30,  31,  30,  27,  26,  27,  26,
     25,  24,  23,  22,  23,  22,  19,  18,  19,  18,  17,  16,  15,  14,  13,  12,
     11,  10,   9,   8,   9,   8,   5,   4,   5,   4,   3,   2,   1,   0,   0,   1,
      2,   3,   4,   5,   6,   7,   8,   9,  10,  11,  12,  13,  14,  15,  16,  17,
     18,  19,  20,  21,  22,  23,  24,  25,  26,  27,  28,  29,  30,  31,  32,  33,
     34,  35,  36,  37,  38,  39,  40,  41,  42,  43,  44,  45,  46,  47,  48,  49,
     50,  51,  52,  53,  54,  55,  56,  57,  58,  59,  60,  61,  62,  63,  64,  65,
     66,  67,  68,  69,  70,  71,  72,  73,  74,  75,  76,  77,  78,  79,  80,  81,
     82,  83,  84,  85,  86,  87,  88,  89,  90,  91,  92,  93,  94,  95,  96,  97,
     98,  99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113,
    114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 124, 125, 126, 127,
];

#[rustfmt::skip]
const SIG_OFFSET_8X8: [u8; 64] = [
    0, 1, 2, 3, 4, 5, 5, 4, 4, 3, 3, 4, 4, 4, 5, 5,
    4, 4, 4, 4, 3, 3, 6, 7, 7, 7, 8, 9,10, 9, 8, 7,
    7, 6,11,12,13,11, 6, 7, 8, 9,14,10, 9, 8, 6,11,
   12,13,11, 6, 9,14,10, 9,11,12,13,11,14,10,12, 0,
];

#[rustfmt::skip]
const LAST_OFFSET_8X8: [u8; 64] = [
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    3, 3, 3, 3, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4,
    5, 5, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 0,
];

const LEVEL1_CTX: [usize; 8] = [1, 2, 3, 4, 0, 0, 0, 0];
const LEVELGT1_CTX: [usize; 8] = [5, 5, 5, 5, 6, 7, 8, 9];
const LEVEL_TRANS_1: [usize; 8] = [1, 2, 3, 3, 4, 5, 6, 7];
const LEVEL_TRANS_GT1: [usize; 8] = [4, 4, 4, 4, 5, 6, 7, 7];

#[cold]
#[inline(never)]
fn refill_low(data: &[u8], pos: &mut usize, low: u32) -> u32 {
    let p = *pos;
    *pos = p + 2;
    let (b0, b1) = if p + 1 < data.len() {
        (u32::from(data[p]), u32::from(data[p + 1]))
    } else {
        (
            u32::from(data.get(p).copied().unwrap_or(0)),
            u32::from(data.get(p + 1).copied().unwrap_or(0)),
        )
    };
    low.wrapping_add((b0 << 9) | (b1 << 1))
        .wrapping_sub(CABAC_MASK)
}

#[cold]
#[inline(never)]
fn refill2_low(data: &[u8], pos: &mut usize, low: u32) -> u32 {
    let i = low.trailing_zeros().wrapping_sub(CABAC_BITS);
    let p = *pos;
    *pos = p + 2;
    let (b0, b1) = if p + 1 < data.len() {
        (u32::from(data[p]), u32::from(data[p + 1]))
    } else {
        (
            u32::from(data.get(p).copied().unwrap_or(0)),
            u32::from(data.get(p + 1).copied().unwrap_or(0)),
        )
    };
    let x = ((b0 << 9) | (b1 << 1)).wrapping_sub(CABAC_MASK);
    low.wrapping_add(x << i)
}

/// Fast progressive H.264 CABAC decoder holding its own L1-resident context table
/// (padded to 512 entries so `ctx[idx & 511]` eliminates per-bin bounds checks).
pub(crate) struct CabacDecoder<'a> {
    low: u32,
    range: u32,
    data: &'a [u8],
    pos: usize,
    pub ctx: [u8; 512],
}

impl<'a> CabacDecoder<'a> {
    pub(crate) fn new(
        data: &'a [u8],
        byte_offset: usize,
        slice_qp: i32,
        is_i_slice: bool,
        cabac_init_idc: u32,
    ) -> Self {
        let qp = slice_qp.clamp(0, 51);
        let tab = if is_i_slice {
            &CTX_INIT_I
        } else {
            &CTX_INIT_PB[(cabac_init_idc as usize).min(2)]
        };
        let mut ctx = [0u8; 512];
        for (slot, &[m, n]) in ctx[..NUM_CTX].iter_mut().zip(tab.iter()) {
            let mut pre = 2 * (((i32::from(m) * qp) >> 4) + i32::from(n)) - 127;
            pre ^= pre >> 31;
            if pre > 124 {
                pre = 124 + (pre & 1);
            }
            *slot = pre as u8;
        }
        let b0 = u32::from(data.get(byte_offset).copied().unwrap_or(0));
        let b1 = u32::from(data.get(byte_offset + 1).copied().unwrap_or(0));
        let low = (b0 << 18).wrapping_add(b1 << 10).wrapping_add(1 << 9);
        Self {
            low,
            range: 0x1FE,
            data,
            pos: byte_offset + 2,
            ctx,
        }
    }

    #[inline(always)]
    pub(crate) fn overread(&self) -> bool {
        self.pos > self.data.len() + 2
    }

    #[inline]
    pub(crate) fn pcm_byte_position(&self) -> usize {
        let mut ptr = self.pos;
        if self.low & 0x1 != 0 {
            ptr -= 1;
        }
        if self.low & 0x1FF != 0 {
            ptr -= 1;
        }
        ptr
    }

    #[inline]
    pub(crate) fn reinit(&mut self, byte_offset: usize) {
        let b0 = u32::from(self.data.get(byte_offset).copied().unwrap_or(0));
        let b1 = u32::from(self.data.get(byte_offset + 1).copied().unwrap_or(0));
        self.low = (b0 << 18).wrapping_add(b1 << 10).wrapping_add(1 << 9);
        self.range = 0x1FE;
        self.pos = byte_offset + 2;
    }

    #[inline(always)]
    pub(crate) fn decode_bin(&mut self, ctx_idx: usize) -> u32 {
        let idx = ctx_idx & 511;
        let s = self.ctx[idx];
        let s_u = usize::from(s & 0x7F);
        let range = self.range;
        let low = self.low;
        let range_lps = u32::from(LPS_RANGE[((range & 0xC0) << 1) as usize | s_u]);
        let range_mps = range - range_lps;
        let shifted = range_mps << (CABAC_BITS + 1);

        if low < shifted {
            // MPS (~82% of bins): range_mps is always in 128..=508 (shift is 0 or 1).
            self.ctx[idx] = MLPS_STATE[128 + s_u];
            if range_mps < 0x100 {
                self.range = range_mps << 1;
                let shifted_low = low.wrapping_add(low);
                self.low = if shifted_low & CABAC_MASK == 0 {
                    refill_low(self.data, &mut self.pos, shifted_low)
                } else {
                    shifted_low
                };
            } else {
                self.range = range_mps;
            }
            u32::from(s & 1)
        } else {
            // LPS (~18% of bins): range_lps is in 2..=240 (shift is 1..=7).
            self.ctx[idx] = MLPS_STATE[127 - s_u];
            let shift = range_lps.leading_zeros().wrapping_sub(23);
            self.range = range_lps << shift;
            let shifted_low = low.wrapping_sub(shifted).wrapping_shl(shift);
            self.low = if shifted_low & CABAC_MASK == 0 {
                refill2_low(self.data, &mut self.pos, shifted_low)
            } else {
                shifted_low
            };
            u32::from((s & 1) ^ 1)
        }
    }

    #[inline(always)]
    pub(crate) fn decode_bypass(&mut self) -> u32 {
        let mut low = self.low.wrapping_add(self.low);
        if low & CABAC_MASK == 0 {
            low = refill_low(self.data, &mut self.pos, low);
        }
        let range = self.range << (CABAC_BITS + 1);
        if low < range {
            self.low = low;
            0
        } else {
            self.low = low.wrapping_sub(range);
            1
        }
    }

    #[inline(always)]
    pub(crate) fn decode_bypass_sign(&mut self, val: i32) -> i32 {
        let mut low = self.low.wrapping_add(self.low);
        if low & CABAC_MASK == 0 {
            low = refill_low(self.data, &mut self.pos, low);
        }
        let range = self.range << (CABAC_BITS + 1);
        let diff = low.wrapping_sub(range);
        let mask = (diff as i32) >> 31;
        self.low = diff.wrapping_add(range & mask as u32);
        (val ^ mask) - mask
    }

    #[inline]
    pub(crate) fn decode_terminate(&mut self) -> u32 {
        self.range -= 2;
        if self.low < self.range << (CABAC_BITS + 1) {
            let shift = self.range.wrapping_sub(0x100) >> 31;
            self.range <<= shift;
            let low = self.low.wrapping_shl(shift);
            self.low = if low & CABAC_MASK == 0 {
                refill_low(self.data, &mut self.pos, low)
            } else {
                low
            };
            0
        } else {
            self.pos as u32
        }
    }

    // ---- Syntax elements ----

    #[inline]
    pub(crate) fn decode_mb_skip(&mut self, left_skip: bool, top_skip: bool, is_b: bool) -> bool {
        let base = if is_b { 24 } else { 11 };
        let ctx = base + usize::from(!left_skip) + usize::from(!top_skip);
        self.decode_bin(ctx) != 0
    }

    #[inline]
    pub(crate) fn decode_intra_mb_type(
        &mut self,
        ctx_base: usize,
        left_i16: bool,
        top_i16: bool,
        intra_slice: bool,
    ) -> u32 {
        let ctx = ctx_base + usize::from(left_i16) + usize::from(top_i16);
        if self.decode_bin(ctx) == 0 {
            return 0; // I_4x4 / I_8x8
        }
        if self.decode_terminate() != 0 {
            return 25; // I_PCM
        }
        let is = usize::from(intra_slice);
        let base = if intra_slice { ctx_base + 2 } else { ctx_base };
        let cbp_luma_nz = self.decode_bin(base + 1);
        let cbp_chroma = if self.decode_bin(base + 2) != 0 {
            1 + self.decode_bin(base + 2 + is)
        } else {
            0
        };
        let pred_hi = self.decode_bin(base + 3 + is);
        let pred_lo = self.decode_bin(base + 3 + 2 * is);
        1 + 12 * cbp_luma_nz + 4 * cbp_chroma + ((pred_hi << 1) | pred_lo)
    }

    #[inline]
    pub(crate) fn decode_p_mb_type(&mut self) -> u32 {
        if self.decode_bin(14) == 0 {
            if self.decode_bin(15) == 0 {
                3 * self.decode_bin(16)
            } else {
                2 - self.decode_bin(17)
            }
        } else {
            5 + self.decode_intra_mb_type(17, false, false, false)
        }
    }

    #[inline]
    pub(crate) fn decode_b_mb_type(&mut self, left_not_direct: bool, top_not_direct: bool) -> u32 {
        let ctx = 27 + usize::from(left_not_direct) + usize::from(top_not_direct);
        if self.decode_bin(ctx) == 0 {
            return 0;
        }
        if self.decode_bin(30) == 0 {
            return 1 + self.decode_bin(32);
        }
        let mut bits = self.decode_bin(31) << 3;
        bits |= self.decode_bin(32) << 2;
        bits |= self.decode_bin(32) << 1;
        bits |= self.decode_bin(32);
        if bits < 8 {
            bits + 3
        } else if bits == 13 {
            23 + self.decode_intra_mb_type(32, false, false, false)
        } else if bits == 14 {
            11
        } else if bits == 15 {
            22
        } else {
            let extra = self.decode_bin(32);
            ((bits << 1) | extra) - 4
        }
    }

    #[inline]
    pub(crate) fn decode_p_sub_mb_type(&mut self) -> u32 {
        if self.decode_bin(21) != 0 {
            0
        } else if self.decode_bin(22) == 0 {
            1
        } else if self.decode_bin(23) != 0 {
            2
        } else {
            3
        }
    }

    #[inline]
    pub(crate) fn decode_b_sub_mb_type(&mut self) -> u32 {
        if self.decode_bin(36) == 0 {
            return 0;
        }
        if self.decode_bin(37) == 0 {
            return 1 + self.decode_bin(39);
        }
        let mut t = 3u32;
        if self.decode_bin(38) != 0 {
            if self.decode_bin(39) != 0 {
                return 11 + self.decode_bin(39);
            }
            t += 4;
        }
        t += 2 * self.decode_bin(39);
        t += self.decode_bin(39);
        t
    }

    #[inline]
    pub(crate) fn decode_transform_8x8_flag(&mut self, left_8x8: bool, top_8x8: bool) -> bool {
        self.decode_bin(399 + usize::from(left_8x8) + usize::from(top_8x8)) != 0
    }

    #[inline]
    pub(crate) fn decode_intra4x4_mode(&mut self, pred_mode: u8) -> u8 {
        if self.decode_bin(68) != 0 {
            return pred_mode;
        }
        let mut mode = self.decode_bin(69) as u8;
        mode |= (self.decode_bin(69) as u8) << 1;
        mode |= (self.decode_bin(69) as u8) << 2;
        if mode >= pred_mode {
            mode + 1
        } else {
            mode
        }
    }

    #[inline]
    pub(crate) fn decode_chroma_pred_mode(&mut self, left_nz: bool, top_nz: bool) -> u8 {
        let ctx = 64 + usize::from(left_nz) + usize::from(top_nz);
        if self.decode_bin(ctx) == 0 {
            return 0;
        }
        if self.decode_bin(67) == 0 {
            return 1;
        }
        if self.decode_bin(67) == 0 {
            return 2;
        }
        3
    }

    #[inline]
    pub(crate) fn decode_cbp_luma(&mut self, left_cbp: u8, top_cbp: u8) -> u8 {
        let mut cbp = 0u8;
        let c0 =
            usize::from(((left_cbp >> 1) & 1) == 0) + 2 * usize::from(((top_cbp >> 2) & 1) == 0);
        cbp |= self.decode_bin(73 + c0) as u8;
        let c1 = usize::from((cbp & 1) == 0) + 2 * usize::from(((top_cbp >> 3) & 1) == 0);
        cbp |= (self.decode_bin(73 + c1) as u8) << 1;
        let c2 = usize::from(((left_cbp >> 3) & 1) == 0) + 2 * usize::from((cbp & 1) == 0);
        cbp |= (self.decode_bin(73 + c2) as u8) << 2;
        let c3 = usize::from(((cbp >> 2) & 1) == 0) + 2 * usize::from(((cbp >> 1) & 1) == 0);
        cbp |= (self.decode_bin(73 + c3) as u8) << 3;
        cbp
    }

    #[inline]
    pub(crate) fn decode_cbp_chroma(&mut self, left_c: u8, top_c: u8) -> u8 {
        let c0 = usize::from(left_c > 0) + 2 * usize::from(top_c > 0);
        if self.decode_bin(77 + c0) == 0 {
            return 0;
        }
        let c1 = 4 + usize::from(left_c == 2) + 2 * usize::from(top_c == 2);
        1 + self.decode_bin(77 + c1) as u8
    }

    #[inline]
    pub(crate) fn decode_ref_idx(&mut self, left_ref: i8, top_ref: i8) -> i8 {
        let ctx = 54 + usize::from(left_ref > 0) + 2 * usize::from(top_ref > 0);
        if self.decode_bin(ctx) == 0 {
            return 0;
        }
        let mut ref_idx = 1i8;
        let mut uctx = 58usize;
        while self.decode_bin(uctx) != 0 {
            ref_idx += 1;
            uctx = 59;
            if ref_idx >= 32 {
                break;
            }
        }
        ref_idx
    }

    #[inline]
    pub(crate) fn decode_mvd_comp(&mut self, ctx_base: usize, amvd: u32) -> i32 {
        let off = if amvd < 3 {
            0
        } else if amvd <= 32 {
            1
        } else {
            2
        };
        if self.decode_bin(ctx_base + off) == 0 {
            return 0;
        }
        let mut abs_mvd = 1u32;
        let mut uctx = ctx_base + 3;
        while abs_mvd < 9 && self.decode_bin(uctx) != 0 {
            if abs_mvd < 4 {
                uctx += 1;
            }
            abs_mvd += 1;
        }
        if abs_mvd >= 9 {
            let mut k = 3u32;
            while self.decode_bypass() != 0 {
                abs_mvd += 1 << k;
                k += 1;
                if k >= 24 {
                    break;
                }
            }
            while k > 0 {
                k -= 1;
                abs_mvd += self.decode_bypass() << k;
            }
        }
        self.decode_bypass_sign(-(abs_mvd as i32))
    }

    #[inline]
    pub(crate) fn decode_mb_qp_delta(&mut self, last_nonzero: bool) -> i32 {
        let ctx = 60 + usize::from(last_nonzero);
        if self.decode_bin(ctx) == 0 {
            return 0;
        }
        let mut val = 1u32;
        let mut uctx = 62usize;
        while self.decode_bin(uctx) != 0 {
            uctx = 63;
            val += 1;
            if val > 128 {
                break;
            }
        }
        if val & 1 != 0 {
            ((val + 1) >> 1) as i32
        } else {
            -(((val + 1) >> 1) as i32)
        }
    }

    #[inline(always)]
    pub(crate) fn decode_cbf(&mut self, cat: usize, left_nz: bool, top_nz: bool) -> bool {
        const CBF_BASE: [usize; 5] = [85, 89, 93, 97, 101];
        self.decode_bin(CBF_BASE[cat] + usize::from(left_nz) + 2 * usize::from(top_nz)) != 0
    }

    /// Decode a coefficient level (`abs_level_minus1` + bypass sign).
    #[inline(always)]
    fn decode_level(&mut self, abs_base: usize, node_ctx: &mut usize, chroma_dc: bool) -> i32 {
        let l1_ctx = abs_base + LEVEL1_CTX[*node_ctx];
        let abs_level = if self.decode_bin(l1_ctx) == 0 {
            *node_ctx = LEVEL_TRANS_1[*node_ctx];
            1i32
        } else {
            let gt_inc = if chroma_dc {
                LEVELGT1_CTX[*node_ctx].min(8)
            } else {
                LEVELGT1_CTX[*node_ctx]
            };
            let gt_ctx = abs_base + gt_inc;
            *node_ctx = LEVEL_TRANS_GT1[*node_ctx];
            let mut val = 2u32;
            while val < 15 && self.decode_bin(gt_ctx) != 0 {
                val += 1;
            }
            if val >= 15 {
                let mut k = 0u32;
                while self.decode_bypass() != 0 && k < 23 {
                    k += 1;
                }
                let mut suffix = 1u32;
                while k > 0 {
                    k -= 1;
                    suffix = (suffix << 1) | self.decode_bypass();
                }
                val += suffix - 1;
            }
            val as i32
        };
        self.decode_bypass_sign(-abs_level)
    }

    /// Decode a coefficient level (`abs_level_minus1` + bypass sign) and multiply by `scale`,
    /// skipping the multiply on the common `abs_level == 1` path (~75% of all H.264 coeffs).
    #[inline(always)]
    fn decode_level_scaled(&mut self, abs_base: usize, node_ctx: &mut usize, scale: i32) -> i32 {
        let l1_ctx = abs_base + LEVEL1_CTX[*node_ctx];
        if self.decode_bin(l1_ctx) == 0 {
            *node_ctx = LEVEL_TRANS_1[*node_ctx];
            return self.decode_bypass_sign(-scale);
        }
        let gt_ctx = abs_base + LEVELGT1_CTX[*node_ctx];
        *node_ctx = LEVEL_TRANS_GT1[*node_ctx];
        let mut val = 2u32;
        while val < 15 && self.decode_bin(gt_ctx) != 0 {
            val += 1;
        }
        if val >= 15 {
            let mut k = 0u32;
            while self.decode_bypass() != 0 && k < 23 {
                k += 1;
            }
            let mut suffix = 1u32;
            while k > 0 {
                k -= 1;
                suffix = (suffix << 1) | self.decode_bypass();
            }
            val += suffix - 1;
        }
        self.decode_bypass_sign(-(val as i32)).wrapping_mul(scale)
    }

    /// Decode a 4x4 residual block (`cat` 1=luma AC, 2=luma 4x4, 4=chroma AC)
    /// with fused flat dequant directly into `block` (raster order).
    /// When `scan_offset == 0` (`cat == 2`), `block` is only zeroed if `last_scan > 0`.
    #[inline]
    pub(crate) fn decode_residual_4x4_dequant(
        &mut self,
        cat: usize,
        scan_offset: usize,
        qp: usize,
        block: &mut [i32; 16],
    ) -> (u8, usize) {
        const SIG_BASE: [usize; 5] = [105, 120, 134, 149, 152];
        const LAST_BASE: [usize; 5] = [166, 181, 195, 210, 213];
        const ABS_BASE: [usize; 5] = [227, 237, 247, 257, 266];

        let sig_base = SIG_BASE[cat];
        let last_base = LAST_BASE[cat];
        let abs_base = ABS_BASE[cat];
        let max_coeff = 16 - scan_offset;

        let mut sig_pos = [0u8; 16];
        let mut count = 0usize;
        let mut found_last = false;
        for pos in 0..max_coeff - 1 {
            if self.decode_bin(sig_base + pos) != 0 {
                sig_pos[count & 15] = pos as u8;
                count += 1;
                if self.decode_bin(last_base + pos) != 0 {
                    found_last = true;
                    break;
                }
            }
        }
        if !found_last {
            sig_pos[count & 15] = (max_coeff - 1) as u8;
            count += 1;
        }

        let dq = &DEQUANT_4X4_SCAN[qp];
        let mut node_ctx = 0usize;
        let last_scan = sig_pos[(count - 1) & 15] as usize + scan_offset;
        if scan_offset == 0 {
            if last_scan == 0 {
                block[0] = self.decode_level_scaled(abs_base, &mut node_ctx, dq[0]);
                return (1, 0);
            }
            block.fill(0);
        }
        for i in (0..count).rev() {
            let scan = sig_pos[i & 15] as usize + scan_offset;
            block[ZIGZAG_4X4[scan]] = self.decode_level_scaled(abs_base, &mut node_ctx, dq[scan]);
        }
        (count as u8, last_scan)
    }

    /// Decode I_16x16 luma DC (`cat = 0`) into raster-order `dc[16]` (unscaled, pre-Hadamard).
    #[inline]
    pub(crate) fn decode_residual_luma_dc(&mut self, dc: &mut [i32; 16]) -> u8 {
        let mut sig_pos = [0u8; 16];
        let mut count = 0usize;
        let mut found_last = false;
        for pos in 0..15 {
            if self.decode_bin(105 + pos) != 0 {
                sig_pos[count & 15] = pos as u8;
                count += 1;
                if self.decode_bin(166 + pos) != 0 {
                    found_last = true;
                    break;
                }
            }
        }
        if !found_last {
            sig_pos[count & 15] = 15;
            count += 1;
        }
        let mut node_ctx = 0usize;
        for i in (0..count).rev() {
            let scan = sig_pos[i & 15] as usize;
            let level = self.decode_level(227, &mut node_ctx, false);
            dc[ZIGZAG_4X4[scan]] = level;
        }
        count as u8
    }

    /// Decode 4:2:0 chroma DC (`cat = 3`) into raster-order `dc[4]` (unscaled, pre-Hadamard).
    #[inline]
    pub(crate) fn decode_residual_chroma_dc(&mut self, dc: &mut [i32; 4]) -> u8 {
        const INC: [usize; 3] = [0, 1, 2];
        let mut sig_pos = [0u8; 4];
        let mut count = 0usize;
        let mut found_last = false;
        for (pos, &inc) in INC.iter().enumerate() {
            if self.decode_bin(149 + inc) != 0 {
                sig_pos[count & 3] = pos as u8;
                count += 1;
                if self.decode_bin(210 + inc) != 0 {
                    found_last = true;
                    break;
                }
            }
        }
        if !found_last {
            sig_pos[count & 3] = 3;
            count += 1;
        }
        let mut node_ctx = 0usize;
        for i in (0..count).rev() {
            let pos = sig_pos[i & 3] as usize;
            let level = self.decode_level(257, &mut node_ctx, true);
            dc[pos] = level;
        }
        count as u8
    }

    /// Decode an 8x8 luma residual block (`cat = 5`, progressive) with fused flat dequant
    /// directly into raster-order `block[64]`. Only zeroes `block` when `last_scan > 0`
    /// (DC-only blocks write only `block[0]`). Returns `(coeff_count, last_scan_pos, row_mask)`.
    #[inline]
    pub(crate) fn decode_residual_8x8_dequant(
        &mut self,
        qp: i32,
        block: &mut [i32; 64],
    ) -> (u8, usize, u8) {
        let mut sig_pos = [0u8; 64];
        let mut count = 0usize;
        let mut found_last = false;
        for pos in 0..63 {
            if self.decode_bin(402 + SIG_OFFSET_8X8[pos] as usize) != 0 {
                sig_pos[count & 63] = pos as u8;
                count += 1;
                if self.decode_bin(417 + LAST_OFFSET_8X8[pos] as usize) != 0 {
                    found_last = true;
                    break;
                }
            }
        }
        if !found_last {
            sig_pos[count & 63] = 63;
            count += 1;
        }
        let mut node_ctx = 0usize;
        let last_scan = sig_pos[(count - 1) & 63] as usize;
        let qp_per = qp / 6;
        let scale = &SCALE_8X8_SCAN[(qp % 6) as usize];
        if last_scan == 0 {
            block[0] = if qp_per >= 2 {
                let s0 = scale[0].wrapping_shl((qp_per - 2) as u32);
                self.decode_level_scaled(426, &mut node_ctx, s0)
            } else {
                let level = self.decode_level(426, &mut node_ctx, false);
                if qp_per == 1 {
                    level.wrapping_mul(scale[0]).wrapping_add(1) >> 1
                } else {
                    level.wrapping_mul(scale[0]).wrapping_add(2) >> 2
                }
            };
            return (1, 0, 1);
        }
        block.fill(0);
        let mut row_mask = 0u8;
        if qp_per >= 2 {
            let sh = (qp_per - 2) as u32;
            for i in (0..count).rev() {
                let scan = sig_pos[i & 63] as usize;
                let s = scale[scan].wrapping_shl(sh);
                let raster = ZIGZAG_8X8[scan];
                row_mask |= 1u8 << (raster >> 3);
                block[raster] = self.decode_level_scaled(426, &mut node_ctx, s);
            }
        } else if qp_per == 1 {
            for i in (0..count).rev() {
                let scan = sig_pos[i & 63] as usize;
                let level = self.decode_level(426, &mut node_ctx, false);
                let raster = ZIGZAG_8X8[scan];
                row_mask |= 1u8 << (raster >> 3);
                block[raster] = level.wrapping_mul(scale[scan]).wrapping_add(1) >> 1;
            }
        } else {
            for i in (0..count).rev() {
                let scan = sig_pos[i & 63] as usize;
                let level = self.decode_level(426, &mut node_ctx, false);
                let raster = ZIGZAG_8X8[scan];
                row_mask |= 1u8 << (raster >> 3);
                block[raster] = level.wrapping_mul(scale[scan]).wrapping_add(2) >> 2;
            }
        }
        (count as u8, last_scan, row_mask)
    }
}
