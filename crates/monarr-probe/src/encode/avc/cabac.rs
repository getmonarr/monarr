//! Zero-allocation, 100% safe-Rust ITU-T H.264 §9.3 Main Profile CABAC encoder.
//!
//! Uses a byte-buffered arithmetic coder with carry propagation (`pending_byte`
//! and `bytes_outstanding`) and compact 277-entry context tables covering all
//! progressive frame I/P slice syntax elements (`ctxIdx 0..=276`).

/// Number of CABAC context models needed for progressive frame High Profile
/// I/P slices (4x4 + 8x8 transforms, `ctxIdx 0..=276` and `399..=435`).
pub(crate) const NUM_CTX: usize = 436;
const NUM_BASE_CTX: usize = 277;
const HIGH_8X8_CTX_START: usize = 399;
const NUM_HIGH_8X8_CTX: usize = 37;

/// ITU-T H.264 Tables 9-12..9-33 `(m, n)` initialization pairs for I slices (`0..277`).
#[rustfmt::skip]
const INIT_I: [[i8; 2]; NUM_BASE_CTX] = [
    [20,-15], [2,54], [3,74], [20,-15], [2,54], [3,74], [-28,127], [-23,104],
    [-6,53], [-1,54], [7,51], [0,0], [0,0], [0,0], [0,0], [0,0],
    [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0],
    [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0],
    [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0],
    [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0],
    [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0], [0,0],
    [0,0], [0,0], [0,0], [0,0], [0,41], [0,63], [0,63], [0,63],
    [-9,83], [4,86], [0,97], [-7,72], [13,41], [3,62], [0,11], [1,55],
    [0,69], [-17,127], [-13,102], [0,82], [-7,74], [-21,107], [-27,127], [-31,127],
    [-24,127], [-18,95], [-27,127], [-21,114], [-30,127], [-17,123], [-12,115], [-16,122],
    [-11,115], [-12,63], [-2,68], [-15,84], [-13,104], [-3,70], [-8,93], [-10,90],
    [-30,127], [-1,74], [-6,97], [-7,91], [-20,127], [-4,56], [-5,82], [-7,76],
    [-22,125], [-7,93], [-11,87], [-3,77], [-5,71], [-4,63], [-4,68], [-12,84],
    [-7,62], [-7,65], [8,61], [5,56], [-2,66], [1,64], [0,61], [-2,78],
    [1,50], [7,52], [10,35], [0,44], [11,38], [1,45], [0,46], [5,44],
    [31,17], [1,51], [7,50], [28,19], [16,33], [14,62], [-13,108], [-15,100],
    [-13,101], [-13,91], [-12,94], [-10,88], [-16,84], [-10,86], [-7,83], [-13,87],
    [-19,94], [1,70], [0,72], [-5,74], [18,59], [-8,102], [-15,100], [0,95],
    [-4,75], [2,72], [-11,75], [-3,71], [15,46], [-13,69], [0,62], [0,65],
    [21,37], [-15,72], [9,57], [16,54], [0,62], [12,72], [24,0], [15,9],
    [8,25], [13,18], [15,9], [13,19], [10,37], [12,18], [6,29], [20,33],
    [15,30], [4,45], [1,58], [0,62], [7,61], [12,38], [11,45], [15,39],
    [11,42], [13,44], [16,45], [12,41], [10,49], [30,34], [18,42], [10,55],
    [17,51], [17,46], [0,89], [26,-19], [22,-17], [26,-17], [30,-25], [28,-20],
    [33,-23], [37,-27], [33,-23], [40,-28], [38,-17], [33,-11], [40,-15], [41,-6],
    [38,1], [41,17], [30,-6], [27,3], [26,22], [37,-16], [35,-4], [38,-8],
    [38,-3], [37,3], [38,5], [42,0], [35,16], [39,22], [14,48], [27,37],
    [21,60], [12,68], [2,97], [-3,71], [-6,42], [-5,50], [-3,54], [-2,62],
    [0,58], [1,63], [-2,72], [-1,74], [-9,91], [-5,67], [-5,27], [-3,39],
    [-2,44], [0,46], [-16,64], [-8,68], [-10,78], [-6,77], [-10,86], [-12,92],
    [-15,55], [-10,60], [-6,62], [-4,65], [-12,73], [-8,76], [-7,80], [-9,88],
    [-17,110], [-11,97], [-20,84], [-11,79], [-6,73], [-4,74], [-13,86], [-13,96],
    [-11,97], [-19,117], [-8,78], [-5,33], [-4,48], [-2,53], [-3,62], [-13,71],
    [-10,79], [-12,86], [-13,90], [-14,97], [0,0],
];

/// ITU-T H.264 Tables 9-12..9-33 `(m, n)` initialization pairs for P slices
/// with `cabac_init_idc = 0` (`0..277`).
#[rustfmt::skip]
const INIT_P0: [[i8; 2]; NUM_BASE_CTX] = [
    [20,-15], [2,54], [3,74], [20,-15], [2,54], [3,74], [-28,127], [-23,104],
    [-6,53], [-1,54], [7,51], [23,33], [23,2], [21,0], [1,9], [0,49],
    [-37,118], [5,57], [-13,78], [-11,65], [1,62], [12,49], [-4,73], [17,50],
    [18,64], [9,43], [29,0], [26,67], [16,90], [9,104], [-46,127], [-20,104],
    [1,67], [-13,78], [-11,65], [1,62], [-6,86], [-17,95], [-6,61], [9,45],
    [-3,69], [-6,81], [-11,96], [6,55], [7,67], [-5,86], [2,88], [0,58],
    [-3,76], [-10,94], [5,54], [4,69], [-3,81], [0,88], [-7,67], [-5,74],
    [-4,74], [-5,80], [-7,72], [1,58], [0,41], [0,63], [0,63], [0,63],
    [-9,83], [4,86], [0,97], [-7,72], [13,41], [3,62], [0,45], [-4,78],
    [-3,96], [-27,126], [-28,98], [-25,101], [-23,67], [-28,82], [-20,94], [-16,83],
    [-22,110], [-21,91], [-18,102], [-13,93], [-29,127], [-7,92], [-5,89], [-7,96],
    [-13,108], [-3,46], [-1,65], [-1,57], [-9,93], [-3,74], [-9,92], [-8,87],
    [-23,126], [5,54], [6,60], [6,59], [6,69], [-1,48], [0,68], [-4,69],
    [-8,88], [-2,85], [-6,78], [-1,75], [-7,77], [2,54], [5,50], [-3,68],
    [1,50], [6,42], [-4,81], [1,63], [-4,70], [0,67], [2,57], [-2,76],
    [11,35], [4,64], [1,61], [11,35], [18,25], [12,24], [13,29], [13,36],
    [-10,93], [-7,73], [-2,73], [13,46], [9,49], [-7,100], [9,53], [2,53],
    [5,53], [-2,61], [0,56], [0,56], [-13,63], [-5,60], [-1,62], [4,57],
    [-6,69], [4,57], [14,39], [4,51], [13,68], [3,64], [1,61], [9,63],
    [7,50], [16,39], [5,44], [4,52], [11,48], [-5,60], [-1,59], [0,59],
    [22,33], [5,44], [14,43], [-1,78], [0,60], [9,69], [11,28], [2,40],
    [3,44], [0,49], [0,46], [2,44], [2,51], [0,47], [4,39], [2,62],
    [6,46], [0,54], [3,54], [2,58], [4,63], [6,51], [6,57], [7,53],
    [6,52], [6,55], [11,45], [14,36], [8,53], [-1,82], [7,55], [-3,78],
    [15,46], [22,31], [-1,84], [25,7], [30,-7], [28,3], [28,4], [32,0],
    [34,-1], [30,6], [30,6], [32,9], [31,19], [26,27], [26,30], [37,20],
    [28,34], [17,70], [1,67], [5,59], [9,67], [16,30], [18,32], [18,35],
    [22,29], [24,31], [23,38], [18,43], [20,41], [11,63], [9,59], [9,64],
    [-1,94], [-2,89], [-9,108], [-6,76], [-2,44], [0,45], [0,52], [-3,64],
    [-2,59], [-4,70], [-4,75], [-8,82], [-17,102], [-9,77], [3,24], [0,42],
    [0,48], [0,55], [-6,59], [-7,71], [-12,83], [-11,87], [-30,119], [1,58],
    [-3,29], [-1,36], [1,38], [2,43], [-6,55], [0,58], [0,64], [-3,74],
    [-10,90], [0,70], [-4,29], [5,31], [7,42], [1,59], [-2,58], [-3,72],
    [-3,81], [-11,97], [0,58], [8,5], [10,14], [14,18], [13,27], [2,40],
    [0,58], [-3,70], [-6,79], [-8,85], [0,0],
];

/// High Profile 8x8 transform `(m, n)` init pairs (`ctxIdx 399..=435`) for I slices.
#[rustfmt::skip]
const INIT_I_8X8: [[i8; 2]; NUM_HIGH_8X8_CTX] = [
    [31,21], [31,31], [25,50], [-17,120], [-20,112], [-18,114], [-11,85], [-15,92],
    [-14,89], [-26,71], [-15,81], [-14,80], [0,68], [-14,70], [-24,56], [-23,68],
    [-24,50], [-11,74], [23,-13], [26,-13], [40,-15], [49,-14], [44,3], [45,6],
    [44,34], [33,54], [19,82], [-3,75], [-1,23], [1,34], [1,43], [0,54],
    [-2,55], [0,61], [1,64], [0,68], [-9,92],
];

/// High Profile 8x8 transform `(m, n)` init pairs (`ctxIdx 399..=435`) for P slices (`cabac_init_idc = 0`).
#[rustfmt::skip]
const INIT_P0_8X8: [[i8; 2]; NUM_HIGH_8X8_CTX] = [
    [12,40], [11,51], [14,59], [-4,79], [-7,71], [-5,69], [-9,70], [-8,66],
    [-10,68], [-19,73], [-12,69], [-16,70], [-15,67], [-20,62], [-19,70], [-16,66],
    [-22,65], [-20,63], [9,-2], [26,-9], [33,-9], [39,-7], [41,-2], [45,3],
    [49,9], [45,27], [36,59], [-6,66], [-7,35], [-7,42], [-8,45], [-5,48],
    [-12,56], [-6,60], [-5,62], [-8,66], [-8,76],
];

/// Table 9-43: `ctxIdxInc` for `significant_coeff_flag` in frame 8x8 blocks.
#[rustfmt::skip]
const SIG_OFFSET_8X8: [u8; 64] = [
    0, 1, 2, 3, 4, 5, 5, 4, 4, 3, 3, 4, 4, 4, 5, 5,
    4, 4, 4, 4, 3, 3, 6, 7, 7, 7, 8, 9,10, 9, 8, 7,
    7, 6,11,12,13,11, 6, 7, 8, 9,14,10, 9, 8, 6,11,
   12,13,11, 6, 9,14,10, 9,11,12,13,11,14,10,12, 0,
];

/// Table 9-43: `ctxIdxInc` for `last_significant_coeff_flag` in 8x8 blocks.
#[rustfmt::skip]
const LAST_OFFSET_8X8: [u8; 64] = [
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    3, 3, 3, 3, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4,
    5, 5, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 0,
];

/// Table 9-44: `rangeTabLPS[pStateIdx][qCodIRangeIdx]` flattened as
/// `LPS_RANGE[(qCodIRangeIdx << 6) | pStateIdx]` so lookup is a single
/// bounds-check-free `((range & 0xC0) | (state >> 1))` index.
const LPS_RANGE: [u8; 256] = {
    #[rustfmt::skip]
    const RAW: [[u8; 4]; 64] = [
        [128, 176, 208, 240], [128, 167, 197, 227], [128, 158, 187, 216], [123, 150, 178, 205],
        [116, 142, 169, 195], [111, 135, 160, 185], [105, 128, 152, 175], [100, 122, 144, 166],
        [ 95, 116, 137, 158], [ 90, 110, 130, 150], [ 85, 104, 123, 142], [ 81,  99, 117, 135],
        [ 77,  94, 111, 128], [ 73,  89, 105, 122], [ 69,  85, 100, 116], [ 66,  80,  95, 110],
        [ 62,  76,  90, 104], [ 59,  72,  86,  99], [ 56,  69,  81,  94], [ 53,  65,  77,  89],
        [ 51,  62,  73,  85], [ 48,  59,  69,  80], [ 46,  56,  66,  76], [ 43,  53,  63,  72],
        [ 41,  50,  59,  69], [ 39,  48,  56,  65], [ 37,  45,  54,  62], [ 35,  43,  51,  59],
        [ 33,  41,  48,  56], [ 32,  39,  46,  53], [ 30,  37,  43,  50], [ 29,  35,  41,  48],
        [ 27,  33,  39,  45], [ 26,  31,  37,  43], [ 24,  30,  35,  41], [ 23,  28,  33,  39],
        [ 22,  27,  32,  37], [ 21,  26,  30,  35], [ 20,  24,  29,  33], [ 19,  23,  27,  31],
        [ 18,  22,  26,  30], [ 17,  21,  25,  28], [ 16,  20,  23,  27], [ 15,  19,  22,  25],
        [ 14,  18,  21,  24], [ 14,  17,  20,  23], [ 13,  16,  19,  22], [ 12,  15,  18,  21],
        [ 12,  14,  17,  20], [ 11,  14,  16,  19], [ 11,  13,  15,  18], [ 10,  12,  15,  17],
        [ 10,  12,  14,  16], [  9,  11,  13,  15], [  9,  11,  12,  14], [  8,  10,  12,  14],
        [  8,   9,  11,  13], [  7,   9,  11,  12], [  7,   9,  10,  12], [  7,   8,  10,  11],
        [  6,   8,   9,  11], [  6,   7,   9,  10], [  6,   7,   8,   9], [  2,   2,   2,   2],
    ];
    let mut flat = [0u8; 256];
    let mut q = 0usize;
    while q < 4 {
        let mut p = 0usize;
        while p < 64 {
            flat[(q << 6) | p] = RAW[p][q];
            p += 1;
        }
        q += 1;
    }
    flat
};

/// Table 9-45: `transIdxLPS[pStateIdx]` (for `0..64`).
#[rustfmt::skip]
const TRANS_IDX_LPS: [u8; 64] = [
     0,  0,  1,  2,  2,  4,  4,  5,  6,  7,  8,  9,  9, 11, 11, 12,
    13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21, 21, 22, 22, 23, 24,
    24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33,
    33, 33, 34, 34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

/// Combined next-state table indexed by `((state & 0x7F) << 1) | bin`:
/// state encoding is `(pStateIdx << 1) | valMPS` (`0..=127`).
const NEXT_STATE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut s = 0usize;
    while s < 128 {
        let p = s >> 1;
        let mps = s & 1;
        // MPS transition: p -> min(p + 1, 62), except p == 63 stays 63.
        let p_mps = if p == 63 {
            63
        } else if p < 62 {
            p + 1
        } else {
            62
        };
        let next_mps = ((p_mps << 1) | mps) as u8;
        // LPS transition: if p == 0 flip mps; else keep mps with TRANS_IDX_LPS[p].
        let next_lps = if p == 0 {
            (mps ^ 1) as u8
        } else {
            (((TRANS_IDX_LPS[p] as usize) << 1) | mps) as u8
        };
        t[(s << 1) | mps] = next_mps;
        t[(s << 1) | (mps ^ 1)] = next_lps;
        s += 1;
    }
    t
};

/// Context base indices for `coded_block_flag`, `significant_coeff_flag`,
/// `last_significant_coeff_flag`, and `coeff_abs_level_minus1` by category
/// (`0`: I16 DC, `1`: I16 AC, `2`: Luma 4x4, `3`: Chroma DC, `4`: Chroma AC).
const CBF_BASE: [usize; 5] = [85, 89, 93, 97, 101];
const SIG_BASE: [usize; 5] = [105, 120, 134, 149, 152];
const LAST_BASE: [usize; 5] = [166, 181, 195, 210, 213];
const ABS_BASE: [usize; 5] = [227, 237, 247, 257, 266];

const LEVEL1_CTX: [usize; 8] = [1, 2, 3, 4, 0, 0, 0, 0];
const LEVELGT1_CTX: [usize; 8] = [5, 5, 5, 5, 6, 7, 8, 9];
const TRANS_1: [usize; 8] = [1, 2, 3, 3, 4, 5, 6, 7];
const TRANS_GT1: [usize; 8] = [4, 4, 4, 4, 5, 6, 7, 7];

/// Reusable H.264 CABAC arithmetic encoder.
pub(crate) struct CabacWriter {
    low: u32,
    range: u32,
    queue: i32,
    bytes_outstanding: u32,
    pending_byte: u8,
    has_pending: bool,
    pub(crate) ctx: [u8; NUM_CTX],
}

impl CabacWriter {
    pub(crate) fn new() -> Self {
        Self {
            low: 0,
            range: 0x1FE,
            queue: -9,
            bytes_outstanding: 0,
            pending_byte: 0,
            has_pending: false,
            ctx: [0u8; NUM_CTX],
        }
    }

    /// Initialize arithmetic engine and all 277 context states for a slice (§9.3.1.1).
    pub(crate) fn init(&mut self, slice_qp: i32, is_i_slice: bool) {
        self.low = 0;
        self.range = 0x1FE;
        self.queue = -9;
        self.bytes_outstanding = 0;
        self.pending_byte = 0;
        self.has_pending = false;

        let qp = slice_qp.clamp(0, 51);
        let init_pair = |m: i8, n: i8| -> u8 {
            let pre = (((i32::from(m) * qp) >> 4) + i32::from(n)).clamp(1, 126);
            if pre <= 63 {
                ((63 - pre) << 1) as u8 // valMPS = 0
            } else {
                (((pre - 64) << 1) | 1) as u8 // valMPS = 1
            }
        };
        let tab = if is_i_slice { &INIT_I } else { &INIT_P0 };
        for (slot, &[m, n]) in self.ctx[..NUM_BASE_CTX].iter_mut().zip(tab.iter()) {
            *slot = init_pair(m, n);
        }
        let tab8 = if is_i_slice {
            &INIT_I_8X8
        } else {
            &INIT_P0_8X8
        };
        for (slot, &[m, n]) in self.ctx[HIGH_8X8_CTX_START..HIGH_8X8_CTX_START + NUM_HIGH_8X8_CTX]
            .iter_mut()
            .zip(tab8.iter())
        {
            *slot = init_pair(m, n);
        }
    }

    /// Emit one buffered byte with carry propagation into `out`.
    #[cold]
    #[inline(never)]
    fn put_byte(&mut self, out: &mut Vec<u8>) {
        let shift = (self.queue + 10) as u32;
        let byte = self.low >> shift;
        self.low &= (1u32 << shift) - 1;
        self.queue -= 8;

        if (byte & 0xFF) == 0xFF {
            self.bytes_outstanding += 1;
        } else {
            let carry = (byte >> 8) as u8;
            if self.has_pending {
                out.push(self.pending_byte.wrapping_add(carry));
            }
            if self.bytes_outstanding > 0 {
                let fill = 0xFFu8.wrapping_add(carry);
                out.resize(out.len() + self.bytes_outstanding as usize, fill);
                self.bytes_outstanding = 0;
            }
            self.pending_byte = byte as u8;
            self.has_pending = true;
        }
    }

    /// Encode one regular context-modeled bin (`b` = 0 or 1).
    /// Completely branchless on MPS/LPS and renorm shift (only the cold
    /// byte-flush branch remains), eliminating CABAC branch mispredictions.
    #[inline(always)]
    pub(crate) fn encode_decision(&mut self, out: &mut Vec<u8>, ctx_idx: usize, b: u32) {
        let s = self.ctx[ctx_idx] & 0x7F;
        let r_lps = u32::from(LPS_RANGE[((self.range & 0xC0) as usize) | usize::from(s >> 1)]);
        let r_mps = self.range - r_lps;
        let is_lps = (b & 1) != u32::from(s & 1);
        self.low += if is_lps { r_mps } else { 0 };
        self.range = if is_lps { r_lps } else { r_mps };
        self.ctx[ctx_idx] = NEXT_STATE[(usize::from(s) << 1) | ((b as usize) & 1)];

        // `self.range` is always in `2..=508`, so `leading_zeros() - 23` is in
        // `0..=7` (0 when already >= 256, exact shift otherwise).
        let shift = self.range.leading_zeros() - 23;
        self.range <<= shift;
        self.low <<= shift;
        self.queue += shift as i32;
        if self.queue >= 0 {
            self.put_byte(out);
        }
    }

    /// Encode one equiprobable bypass bin (`b` = 0 or 1).
    #[inline(always)]
    pub(crate) fn encode_bypass(&mut self, out: &mut Vec<u8>, b: u32) {
        self.low <<= 1;
        if b != 0 {
            self.low += self.range;
        }
        self.queue += 1;
        if self.queue >= 0 {
            self.put_byte(out);
        }
    }

    /// Encode `end_of_slice_flag = 0` or `I_16x16 != I_PCM` (`encode_terminate(0)`).
    #[inline(always)]
    pub(crate) fn encode_terminate_0(&mut self, out: &mut Vec<u8>) {
        self.range -= 2;
        if self.range < 256 {
            self.range <<= 1;
            self.low <<= 1;
            self.queue += 1;
            if self.queue >= 0 {
                self.put_byte(out);
            }
        }
    }

    /// Encode `end_of_slice_flag = 1` and flush CABAC RBSP trailing bits (§9.3.4.3.5).
    pub(crate) fn encode_terminate_1_and_flush(&mut self, out: &mut Vec<u8>) {
        self.range -= 2;
        self.low += self.range;
        self.range = 2;
        // Renorm by 7 (range 2 -> 256).
        self.range <<= 7;
        self.low <<= 7;
        self.queue += 7;
        if self.queue >= 0 {
            self.put_byte(out);
        }
        // Now `-8 <= queue <= -1`.
        // Emit bit 9 of `low`, bit 8 of `low`, and the stop `1` bit at bit 7,
        // zeroing bits 0..7.
        self.low = (self.low & !0xFF) | 0x80;
        self.low <<= 3;
        self.queue += 3;
        if self.queue >= 0 {
            self.put_byte(out);
        }
        // If any remaining bits (`queue > -8`, i.e., 1..=7 bits left), pad with 0s to byte boundary.
        if self.queue > -8 {
            let pad = (-self.queue) as u32;
            self.low <<= pad;
            self.queue = 0;
            self.put_byte(out);
        }
        // Flush pending byte + outstanding 0xFFs (carry = 0 since final byte was emitted cleanly).
        if self.has_pending {
            out.push(self.pending_byte);
            self.has_pending = false;
        }
        if self.bytes_outstanding > 0 {
            out.resize(out.len() + self.bytes_outstanding as usize, 0xFF);
            self.bytes_outstanding = 0;
        }
    }

    // ---- Syntax element encoders ----

    /// Encode `mb_skip_flag` in a P-slice (`ctxIdx 11..=13`).
    #[inline]
    pub(crate) fn write_mb_skip(
        &mut self,
        out: &mut Vec<u8>,
        left_skip: bool,
        top_skip: bool,
        skip: bool,
    ) {
        let ctx = 11 + usize::from(!left_skip) + usize::from(!top_skip);
        self.encode_decision(out, ctx, u32::from(skip));
    }

    /// Encode Intra `mb_type` (`0` = I_4x4, `1..=24` = I_16x16).
    /// `is_i_slice`: `true` uses `ctx_base = 3` + neighbor context; `false` (intra in P)
    /// uses `ctx_base = 17` without neighbor context.
    #[inline]
    pub(crate) fn write_intra_mb_type(
        &mut self,
        out: &mut Vec<u8>,
        left_is_i16: bool,
        top_is_i16: bool,
        is_i_slice: bool,
        mb_type: u32,
    ) {
        let (ctx_base, inc) = if is_i_slice {
            (3usize, usize::from(left_is_i16) + usize::from(top_is_i16))
        } else {
            (17usize, 0usize)
        };
        if mb_type == 0 {
            self.encode_decision(out, ctx_base + inc, 0);
            return;
        }
        self.encode_decision(out, ctx_base + inc, 1);
        self.encode_terminate_0(out); // Not I_PCM

        let mt = mb_type - 1;
        let cbp_luma_nz = u32::from(mt >= 12);
        let cbp_chroma = (mt / 4) % 3;
        let pred_mode = mt & 3;

        let (base, is) = if is_i_slice {
            (5usize, 1usize)
        } else {
            (17usize, 0usize)
        };
        self.encode_decision(out, base + 1, cbp_luma_nz);
        if cbp_chroma == 0 {
            self.encode_decision(out, base + 2, 0);
        } else {
            self.encode_decision(out, base + 2, 1);
            self.encode_decision(out, base + 2 + is, cbp_chroma - 1);
        }
        self.encode_decision(out, base + 3 + is, (pred_mode >> 1) & 1);
        self.encode_decision(out, base + 3 + 2 * is, pred_mode & 1);
    }

    /// Encode P-slice `mb_type`:
    /// `0` = P_L0_16x16, `1` = P_L0_L0_16x8, `2` = P_L0_L0_8x16, `5+` = Intra-in-P.
    #[inline]
    pub(crate) fn write_p_mb_type(&mut self, out: &mut Vec<u8>, mb_type: u32) {
        if mb_type < 5 {
            self.encode_decision(out, 14, 0);
            match mb_type {
                0 => {
                    // P_L0_16x16
                    self.encode_decision(out, 15, 0);
                    self.encode_decision(out, 16, 0);
                }
                1 => {
                    // P_L0_L0_16x8
                    self.encode_decision(out, 15, 1);
                    self.encode_decision(out, 17, 1);
                }
                2 => {
                    // P_L0_L0_8x16
                    self.encode_decision(out, 15, 1);
                    self.encode_decision(out, 17, 0);
                }
                _ => {
                    // P_8x8
                    self.encode_decision(out, 15, 0);
                    self.encode_decision(out, 16, 1);
                }
            }
        } else {
            self.encode_decision(out, 14, 1);
            self.write_intra_mb_type(out, false, false, false, mb_type - 5);
        }
    }

    /// Encode one `sub_mb_type = 0` (`P_L0_8x8`) bin (`ctxIdx 21`).
    #[inline]
    pub(crate) fn write_p_sub_mb_type_8x8(&mut self, out: &mut Vec<u8>) {
        self.encode_decision(out, 21, 1);
    }

    /// Encode one Intra_4x4 prediction mode (`ctx 68, 69`; LSB-first fixed-length 3-bit!).
    #[inline]
    pub(crate) fn write_i4x4_mode(&mut self, out: &mut Vec<u8>, mpm: u8, mode: u8) {
        if mode == mpm {
            self.encode_decision(out, 68, 1);
        } else {
            self.encode_decision(out, 68, 0);
            let rem = if mode < mpm { mode } else { mode - 1 };
            self.encode_decision(out, 69, u32::from(rem & 1));
            self.encode_decision(out, 69, u32::from((rem >> 1) & 1));
            self.encode_decision(out, 69, u32::from((rem >> 2) & 1));
        }
    }

    /// Encode `intra_chroma_pred_mode` (`ctx 64..=67`).
    #[inline]
    pub(crate) fn write_chroma_mode(
        &mut self,
        out: &mut Vec<u8>,
        left_mode: u8,
        top_mode: u8,
        mode: u8,
    ) {
        let ctx0 = 64 + usize::from(left_mode != 0) + usize::from(top_mode != 0);
        if mode == 0 {
            self.encode_decision(out, ctx0, 0);
            return;
        }
        self.encode_decision(out, ctx0, 1);
        if mode == 1 {
            self.encode_decision(out, 67, 0);
            return;
        }
        self.encode_decision(out, 67, 1);
        self.encode_decision(out, 67, u32::from(mode == 3));
    }

    /// Encode `coded_block_pattern` luma 4 bits (`ctx 73..=76`) and chroma (`ctx 77..=84`).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn write_cbp(
        &mut self,
        out: &mut Vec<u8>,
        left_cbp_luma: u8,
        top_cbp_luma: u8,
        left_cbp_chroma: u8,
        top_cbp_chroma: u8,
        cbp_luma: u8,
        cbp_chroma: u8,
    ) {
        // Luma 8x8 blocks 0..3.
        let b0 = u32::from(cbp_luma & 1);
        let b1 = u32::from((cbp_luma >> 1) & 1);
        let b2 = u32::from((cbp_luma >> 2) & 1);
        let b3 = u32::from((cbp_luma >> 3) & 1);

        let ctx0 = usize::from(((left_cbp_luma >> 1) & 1) == 0)
            + 2 * usize::from(((top_cbp_luma >> 2) & 1) == 0);
        self.encode_decision(out, 73 + ctx0, b0);

        let ctx1 = usize::from(b0 == 0) + 2 * usize::from(((top_cbp_luma >> 3) & 1) == 0);
        self.encode_decision(out, 73 + ctx1, b1);

        let ctx2 = usize::from(((left_cbp_luma >> 3) & 1) == 0) + 2 * usize::from(b0 == 0);
        self.encode_decision(out, 73 + ctx2, b2);

        let ctx3 = usize::from(b2 == 0) + 2 * usize::from(b1 == 0);
        self.encode_decision(out, 73 + ctx3, b3);

        // Chroma CBP (0, 1, 2).
        let cctx0 = usize::from(left_cbp_chroma > 0) + 2 * usize::from(top_cbp_chroma > 0);
        if cbp_chroma == 0 {
            self.encode_decision(out, 77 + cctx0, 0);
        } else {
            self.encode_decision(out, 77 + cctx0, 1);
            let cctx1 =
                4 + usize::from(left_cbp_chroma == 2) + 2 * usize::from(top_cbp_chroma == 2);
            self.encode_decision(out, 77 + cctx1, u32::from(cbp_chroma == 2));
        }
    }

    /// Encode one MVD component (`ctx_base = 40` for x, `47` for y).
    #[inline]
    pub(crate) fn write_mvd(&mut self, out: &mut Vec<u8>, ctx_base: usize, amvd: u32, mvd: i32) {
        let ctx_off = if amvd < 3 {
            0
        } else if amvd <= 32 {
            1
        } else {
            2
        };
        if mvd == 0 {
            self.encode_decision(out, ctx_base + ctx_off, 0);
            return;
        }
        self.encode_decision(out, ctx_base + ctx_off, 1);
        let abs = mvd.unsigned_abs();
        let mut uctx = ctx_base + 3;
        let prefix = abs.min(9);
        for v in 1..prefix {
            self.encode_decision(out, uctx, 1);
            if v < 4 {
                uctx += 1;
            }
        }
        if abs < 9 {
            self.encode_decision(out, uctx, 0);
        } else {
            // EG3 bypass suffix for abs - 9.
            let mut rem = abs - 9;
            let mut k = 3u32;
            while rem >= (1u32 << k) {
                self.encode_bypass(out, 1);
                rem -= 1u32 << k;
                k += 1;
            }
            self.encode_bypass(out, 0);
            while k > 0 {
                k -= 1;
                self.encode_bypass(out, (rem >> k) & 1);
            }
        }
        self.encode_bypass(out, u32::from(mvd < 0));
    }

    /// Encode `transform_size_8x8_flag` (`ctxIdx 399..=401`).
    #[inline]
    pub(crate) fn write_transform_size_8x8(
        &mut self,
        out: &mut Vec<u8>,
        left_8x8: bool,
        top_8x8: bool,
        is_8x8: bool,
    ) {
        let ctx = 399 + usize::from(left_8x8) + usize::from(top_8x8);
        self.encode_decision(out, ctx, u32::from(is_8x8));
    }

    /// Encode one CABAC 8x8 luma residual block (`cat = 5`, 64 scan positions).
    /// Per H.264 §7.3.5.3.3, 8x8 blocks do NOT code `coded_block_flag` (the
    /// luma CBP bit already guarantees `nz >= 1`). Returns `nz`.
    #[inline]
    pub(crate) fn write_residual_block_8x8(
        &mut self,
        out: &mut Vec<u8>,
        levels: &[i16; 64],
        nz: u8,
    ) -> u8 {
        debug_assert!(nz > 0);
        let target = usize::from(nz);
        let mut nz_vals = [0i16; 64];
        let mut count = 0usize;
        let mut last_pos = 0usize;
        for (i, &lv) in levels.iter().enumerate() {
            if lv != 0 {
                nz_vals[count] = lv;
                count += 1;
                last_pos = i;
                if count == target {
                    break;
                }
            }
        }
        debug_assert_eq!(count, target);

        // Phase 1: significance map (`0..=min(last_pos, 62)`).
        let map_end = last_pos.min(62);
        for (pos, &lv) in levels.iter().take(map_end + 1).enumerate() {
            if lv != 0 {
                self.encode_decision(out, 402 + usize::from(SIG_OFFSET_8X8[pos]), 1);
                self.encode_decision(
                    out,
                    417 + usize::from(LAST_OFFSET_8X8[pos]),
                    u32::from(pos == last_pos),
                );
            } else {
                self.encode_decision(out, 402 + usize::from(SIG_OFFSET_8X8[pos]), 0);
            }
        }

        // Phase 2: coefficient levels in reverse scan order (`abs_base = 426`).
        let mut node_ctx = 0usize;
        for &lv in nz_vals[..count].iter().rev() {
            let abs = lv.unsigned_abs() as u32;
            let l1_ctx = 426 + LEVEL1_CTX[node_ctx];
            if abs == 1 {
                self.encode_decision(out, l1_ctx, 0);
                node_ctx = TRANS_1[node_ctx];
            } else {
                self.encode_decision(out, l1_ctx, 1);
                let gt1_ctx = 426 + LEVELGT1_CTX[node_ctx];
                node_ctx = TRANS_GT1[node_ctx];

                let prefix = (abs - 2).min(13);
                for _ in 0..prefix {
                    self.encode_decision(out, gt1_ctx, 1);
                }
                if abs < 15 {
                    self.encode_decision(out, gt1_ctx, 0);
                } else {
                    let val = abs - 14;
                    let k = 31 - val.leading_zeros();
                    for _ in 0..k {
                        self.encode_bypass(out, 1);
                    }
                    self.encode_bypass(out, 0);
                    let mut b = k;
                    while b > 0 {
                        b -= 1;
                        self.encode_bypass(out, (val >> b) & 1);
                    }
                }
            }
            self.encode_bypass(out, u32::from(lv < 0));
        }
        count as u8
    }

    /// Encode `mb_qp_delta` (`ctx 60..=63`).
    #[inline]
    pub(crate) fn write_mb_qp_delta(&mut self, out: &mut Vec<u8>, last_nz: bool, delta: i32) {
        let ctx0 = 60 + usize::from(last_nz);
        if delta == 0 {
            self.encode_decision(out, ctx0, 0);
            return;
        }
        self.encode_decision(out, ctx0, 1);
        let code: u32 = if delta > 0 {
            (2 * delta - 1) as u32
        } else {
            (-2 * delta) as u32
        };
        let mut uctx = 62usize;
        for _ in 1..code {
            self.encode_decision(out, uctx, 1);
            uctx = 63;
        }
        self.encode_decision(out, uctx, 0);
    }

    /// Encode one CABAC residual block (`cat` 0..=4) including `coded_block_flag`.
    /// Returns `nz` (`total_coeff`, 0 if empty).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn write_residual_block(
        &mut self,
        out: &mut Vec<u8>,
        cat: usize,
        max_coeffs: usize,
        left_nz: bool,
        top_nz: bool,
        levels: &[i16],
        nz: u8,
    ) -> u8 {
        let cbf_ctx = CBF_BASE[cat] + usize::from(left_nz) + 2 * usize::from(top_nz);
        if nz == 0 {
            self.encode_decision(out, cbf_ctx, 0);
            return 0;
        }
        self.encode_decision(out, cbf_ctx, 1);

        let sig_base = SIG_BASE[cat];
        let last_base = LAST_BASE[cat];
        let abs_base = ABS_BASE[cat];

        // Collect non-zero positions & values, breaking as soon as all `nz` are found.
        let target = usize::from(nz);
        let mut nz_vals = [0i16; 16];
        let mut count = 0usize;
        let mut last_pos = 0usize;
        for (i, &lv) in levels.iter().take(max_coeffs).enumerate() {
            if lv != 0 {
                nz_vals[count] = lv;
                count += 1;
                last_pos = i;
                if count == target {
                    break;
                }
            }
        }
        debug_assert_eq!(count, target);

        // Phase 1: significance map (`0..last_pos` inclusive, stopping before `max_coeffs - 1`).
        let map_end = last_pos.min(max_coeffs - 2);
        if cat == 3 {
            for (pos, &lv) in levels.iter().take(map_end + 1).enumerate() {
                let inc = pos.min(2);
                if lv != 0 {
                    self.encode_decision(out, sig_base + inc, 1);
                    self.encode_decision(out, last_base + inc, u32::from(pos == last_pos));
                } else {
                    self.encode_decision(out, sig_base + inc, 0);
                }
            }
        } else {
            for (pos, &lv) in levels.iter().take(map_end + 1).enumerate() {
                if lv != 0 {
                    self.encode_decision(out, sig_base + pos, 1);
                    self.encode_decision(out, last_base + pos, u32::from(pos == last_pos));
                } else {
                    self.encode_decision(out, sig_base + pos, 0);
                }
            }
        }
        // Note: if `last_pos == max_coeffs - 1`, the loop ran `0..=max_coeffs-2`,
        // emitting `0` or `(1, 0)` for every position < `max_coeffs - 1`, so the
        // decoder implicitly infers `max_coeffs - 1` is significant & last!

        // Phase 2: coefficient levels in reverse scan order.
        let mut node_ctx = 0usize;
        for &lv in nz_vals[..count].iter().rev() {
            let abs = lv.unsigned_abs() as u32;
            let l1_ctx = abs_base + LEVEL1_CTX[node_ctx];
            if abs == 1 {
                self.encode_decision(out, l1_ctx, 0);
                node_ctx = TRANS_1[node_ctx];
            } else {
                self.encode_decision(out, l1_ctx, 1);
                let gt1_off = LEVELGT1_CTX[node_ctx];
                let gt1_ctx = abs_base + if cat == 3 { gt1_off.min(8) } else { gt1_off };
                node_ctx = TRANS_GT1[node_ctx];

                let prefix = (abs - 2).min(13);
                for _ in 0..prefix {
                    self.encode_decision(out, gt1_ctx, 1);
                }
                if abs < 15 {
                    self.encode_decision(out, gt1_ctx, 0);
                } else {
                    // EG0 bypass for `val = abs - 15 + 1`.
                    let val = abs - 14;
                    let k = 31 - val.leading_zeros();
                    for _ in 0..k {
                        self.encode_bypass(out, 1);
                    }
                    self.encode_bypass(out, 0);
                    let mut b = k;
                    while b > 0 {
                        b -= 1;
                        self.encode_bypass(out, (val >> b) & 1);
                    }
                }
            }
            self.encode_bypass(out, u32::from(lv < 0));
        }

        count as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cabac_init_and_next_state_invariants() {
        for &(qp, is_i) in &[(0, true), (26, true), (28, false), (51, false)] {
            let mut cw = CabacWriter::new();
            cw.init(qp, is_i);
            for (i, &s) in cw.ctx.iter().enumerate() {
                assert!(s <= 126, "invalid init state {s} at ctx {i} qp={qp}");
            }
        }
        // State 0 LPS flips MPS to 1; state 126/127 stay at 126/127 on MPS.
        assert_eq!(NEXT_STATE[1], 1);
        assert_eq!(NEXT_STATE[1 << 1], 0);
        assert_eq!(NEXT_STATE[124 << 1], 124);
        assert_eq!(NEXT_STATE[(125 << 1) | 1], 125);
        assert_eq!(NEXT_STATE[126 << 1], 126);
        assert_eq!(NEXT_STATE[(127 << 1) | 1], 127);
    }
}
