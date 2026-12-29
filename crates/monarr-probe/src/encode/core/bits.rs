//! Reusable MSB-first bit writer and length-prefixed NAL framing for both
//! AVC (1-byte header) and HEVC (2-byte header).

/// Precomputed `se(v)` bit lengths for `|v| <= 128`.
/// `se(v)` maps `v > 0` to `2v - 1`, `v <= 0` to `-2v`, and `ue(k)` takes
/// `2 * floor(log2(k + 1)) + 1` bits.
const fn build_se_len_lut() -> [u8; 257] {
    let mut lut = [0u8; 257];
    let mut i = 0usize;
    while i < 257 {
        let v = i as i32 - 128;
        let k: u32 = if v > 0 {
            (2 * v - 1) as u32
        } else {
            (-2 * v) as u32
        };
        let kp1 = k + 1;
        let bits = 32 - kp1.leading_zeros() - 1;
        lut[i] = (2 * bits + 1) as u8;
        i += 1;
    }
    lut
}

static SE_LEN_LUT: [u8; 257] = build_se_len_lut();

/// Exact bit length of signed Exp-Golomb code `se(v)`.
#[inline(always)]
pub(crate) fn se_bits(v: i32) -> u32 {
    if (-128..=128).contains(&v) {
        u32::from(SE_LEN_LUT[(v + 128) as usize])
    } else {
        let k = if v > 0 {
            (v as i64 * 2 - 1) as u64
        } else {
            (-(v as i64) * 2) as u64
        };
        let bits = 63 - (k + 1).leading_zeros();
        2 * bits + 1
    }
}

/// Fast `u64`-buffered MSB-first bitstream writer backed by a reusable `Vec<u8>`.
pub(crate) struct BitWriter {
    buf: Vec<u8>,
    cache: u64,
    cached_bits: u32,
}

impl BitWriter {
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            cache: 0,
            cached_bits: 0,
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.buf.clear();
        self.cache = 0;
        self.cached_bits = 0;
    }

    /// Flush whole bytes from `cache` into `buf` when >= 32 bits are pending.
    #[inline(always)]
    fn flush_words(&mut self) {
        while self.cached_bits >= 32 {
            self.cached_bits -= 32;
            let word = (self.cache >> self.cached_bits) as u32;
            self.buf.extend_from_slice(&word.to_be_bytes());
        }
    }

    /// Write the lowest `n` bits (`1..=32`) of `val`, MSB first.
    #[inline(always)]
    pub(crate) fn write_bits(&mut self, val: u32, n: u32) {
        debug_assert!((1..=32).contains(&n));
        if self.cached_bits + n > 64 {
            self.flush_words();
        }
        let mask = if n == 32 { u64::MAX } else { (1u64 << n) - 1 };
        self.cache = (self.cache << n) | (u64::from(val) & mask);
        self.cached_bits += n;
        if self.cached_bits >= 32 {
            self.flush_words();
        }
    }

    /// Write a single bit (`0` or `1`).
    #[inline(always)]
    pub(crate) fn write_bit(&mut self, b: bool) {
        self.cache = (self.cache << 1) | u64::from(b);
        self.cached_bits += 1;
        if self.cached_bits >= 32 {
            self.flush_words();
        }
    }

    /// Write unsigned Exp-Golomb `ue(v)` (§9.1).
    #[inline]
    pub(crate) fn ue(&mut self, v: u32) {
        let code_num = u64::from(v) + 1;
        let len = 64 - code_num.leading_zeros();
        let leading_zeros = len - 1;
        let total = leading_zeros + len;
        if total <= 32 {
            self.write_bits(code_num as u32, total);
        } else {
            self.write_bits(0, leading_zeros);
            self.write_bits(code_num as u32, len);
        }
    }

    /// Write signed Exp-Golomb `se(v)` (§9.1.1).
    #[inline]
    pub(crate) fn se(&mut self, v: i32) {
        let code_num = if v > 0 {
            (v as i64 * 2 - 1) as u32
        } else {
            (-(v as i64) * 2) as u32
        };
        self.ue(code_num);
    }

    /// Emit §7.3.2.11 `rbsp_trailing_bits()`: a single `1` bit followed by
    /// zero bits to the next byte boundary.
    pub(crate) fn rbsp_trailing_bits(&mut self) {
        self.write_bit(true);
        let rem = self.cached_bits & 7;
        if rem != 0 {
            self.write_bits(0, 8 - rem);
        }
        while self.cached_bits >= 8 {
            self.cached_bits -= 8;
            let byte = (self.cache >> self.cached_bits) as u8;
            self.buf.push(byte);
        }
        self.cache = 0;
        self.cached_bits = 0;
    }

    /// Emit `cabac_alignment_one_bit` (`1` bits) until byte-aligned (§7.3.4)
    /// and flush all buffered bytes so a CABAC writer can append directly.
    pub(crate) fn align_ones(&mut self) {
        let rem = self.cached_bits & 7;
        if rem != 0 {
            let n = 8 - rem;
            self.write_bits((1u32 << n) - 1, n);
        }
        while self.cached_bits >= 8 {
            self.cached_bits -= 8;
            let byte = (self.cache >> self.cached_bits) as u8;
            self.buf.push(byte);
        }
        self.cache = 0;
        self.cached_bits = 0;
    }

    /// Mutable access to the byte-aligned RBSP buffer (for CABAC payload append).
    #[inline]
    pub(crate) fn buf_mut(&mut self) -> &mut Vec<u8> {
        debug_assert_eq!(self.cached_bits, 0);
        &mut self.buf
    }

    /// Borrow the completed RBSP bytes (valid after `rbsp_trailing_bits()`).
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        debug_assert_eq!(self.cached_bits, 0);
        &self.buf
    }
}

/// Append a 4-byte big-endian length-prefixed NAL unit (MP4/MKV AVCC/HVCC)
/// with emulation-prevention escaping (`00 00 00..=03` -> `00 00 03 ...`).
/// Works for both 1-byte AVC NAL headers and 2-byte HEVC NAL headers.
pub(crate) fn write_length_prefixed_nal(header: &[u8], rbsp: &[u8], out: &mut Vec<u8>) {
    let len_pos = out.len();
    out.extend_from_slice(&[0u8; 4]);
    out.reserve(header.len() + rbsp.len() + rbsp.len() / 64 + 16);
    out.extend_from_slice(header);

    // Escape RBSP in runs, bulk-copying clean segments without emulation bytes.
    let mut zeros = 0u32;
    let mut run_start = 0usize;
    let mut i = 0usize;
    while i < rbsp.len() {
        let b = rbsp[i];
        if zeros >= 2 && b <= 3 {
            if i > run_start {
                out.extend_from_slice(&rbsp[run_start..i]);
            }
            out.push(0x03);
            out.push(b);
            zeros = u32::from(b == 0);
            run_start = i + 1;
        } else {
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        i += 1;
    }
    if run_start < rbsp.len() {
        out.extend_from_slice(&rbsp[run_start..]);
    }

    let nal_len = (out.len() - len_pos - 4) as u32;
    out[len_pos..len_pos + 4].copy_from_slice(&nal_len.to_be_bytes());
}

/// Escape an RBSP into a standalone NAL unit (`header || escaped_rbsp`),
/// e.g. for `avcC` / `hvcC` SPS and PPS records.
pub(crate) fn build_nal_payload(header: &[u8], rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(header.len() + rbsp.len() + 8);
    out.extend_from_slice(header);
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Find the byte offset of the next Annex B start code (`00 00 01` or
/// `00 00 00 01`) in `data[from..]`, returning `(sc_start, payload_start)`.
pub(crate) fn find_annexb_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    let end = data.len();
    while i + 2 < end {
        if data[i + 1] != 0 {
            i += 2;
            continue;
        }
        if data[i] == 0 {
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
            if i + 3 < end && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
        }
        i += 1;
    }
    None
}
