//! Fast MSB-first bitstream reader for H.264 SPS, PPS, slice headers, and CAVLC.

use anyhow::{bail, Result};

/// Zero-allocation MSB-first H.264 bitstream reader over an RBSP slice.
#[derive(Clone)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    total_bits: usize,
}

impl<'a> BitReader<'a> {
    #[inline]
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bit_pos: 0,
            total_bits: data.len() * 8,
        }
    }

    #[inline]
    pub(crate) fn byte_pos(&self) -> usize {
        self.bit_pos >> 3
    }

    #[inline]
    pub(crate) fn align_to_byte(&mut self) {
        let rem = self.bit_pos & 7;
        if rem != 0 {
            self.bit_pos = (self.bit_pos + (8 - rem)).min(self.total_bits);
        }
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> Result<u32> {
        if self.bit_pos >= self.total_bits {
            bail!("unexpected end of H.264 bitstream");
        }
        let byte = self.data[self.bit_pos >> 3];
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Ok(u32::from((byte >> shift) & 1))
    }

    #[inline]
    pub(crate) fn read_bits(&mut self, n: u8) -> Result<u32> {
        let n = usize::from(n);
        if n == 0 {
            return Ok(0);
        }
        if self.bit_pos + n > self.total_bits {
            bail!("unexpected end of H.264 bitstream");
        }
        let mut val = 0u32;
        let mut rem = n;
        while rem > 0 {
            let byte_idx = self.bit_pos >> 3;
            let bit_off = self.bit_pos & 7;
            let avail = 8 - bit_off;
            let take = rem.min(avail);
            let shift = avail - take;
            let mask = ((1u16 << take) - 1) as u8;
            val = (val << take) | u32::from((self.data[byte_idx] >> shift) & mask);
            self.bit_pos += take;
            rem -= take;
        }
        Ok(val)
    }

    #[inline]
    pub(crate) fn skip_bits(&mut self, n: usize) {
        self.bit_pos = (self.bit_pos + n).min(self.total_bits);
    }

    /// Read unsigned Exp-Golomb code `ue(v)` (H.264 §9.1).
    #[inline]
    pub(crate) fn read_ue(&mut self) -> Result<u32> {
        let mut zeros = 0u8;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros >= 32 {
                bail!("invalid ue(v) code");
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(zeros)?;
        Ok(((1u32 << zeros) - 1).wrapping_add(suffix))
    }

    /// Read signed Exp-Golomb code `se(v)` (H.264 §9.1.1).
    #[inline]
    pub(crate) fn read_se(&mut self) -> Result<i32> {
        let code = self.read_ue()?;
        let val = ((code + 1) >> 1) as i32;
        if code & 1 != 0 {
            Ok(val)
        } else {
            Ok(-val)
        }
    }

    /// Check `more_rbsp_data()` per H.264 §7.2 (used for PPS extensions and CAVLC).
    pub(crate) fn more_rbsp_data(&self) -> bool {
        if self.bit_pos >= self.total_bits {
            return false;
        }
        // Locate the last non-zero byte in the RBSP; its lowest set bit is rbsp_stop_one_bit.
        let mut last_byte = self.data.len();
        while last_byte > 0 && self.data[last_byte - 1] == 0 {
            last_byte -= 1;
        }
        if last_byte == 0 {
            return false;
        }
        let b = self.data[last_byte - 1];
        let trailing_zeros = b.trailing_zeros() as usize;
        let stop_bit_pos = (last_byte - 1) * 8 + (7 - trailing_zeros);
        self.bit_pos < stop_bit_pos
    }
}
