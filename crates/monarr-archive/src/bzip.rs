//! Decode a block at a time. ZIP and 7z require exactly one BZip2 stream,
//! even when the following stream is empty. A parallel TAR compressor can
//! split its input anywhere, so verify each stream before continuing.
use anyhow::{ensure, Result};
use mibz2::{
    bits::Bits,
    block::{read_item_with_scratch, Item, ScanScratch},
    decode_block, Kernels, Scratch,
};
use std::io::{self, Read};

const INITIAL: usize = 1 << 20;
const MAX_PACKED_BLOCK: usize = 4 << 20;
const MAX_TAR_STREAMS: usize = 1 << 17;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid BZip2 stream")
}

pub(super) fn decode(
    raw: impl Read,
    packed: u64,
    unpack: impl FnOnce(&mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut reader = Reader::new(raw, packed, 1);
    unpack(&mut reader)?;
    ensure!(
        reader.read(&mut [0])? == 0 && reader.finished,
        "incorrect BZip2 stream boundary"
    );
    Ok(())
}

pub(super) fn tar_reader(raw: impl Read, packed: u64) -> impl Read {
    Reader::new(raw, packed, MAX_TAR_STREAMS)
}

struct Reader<R> {
    raw: io::Take<R>,
    packed: Vec<u8>,
    bit: usize,
    level: u32,
    combined: u32,
    streams_left: usize,
    scan: ScanScratch,
    scratch: Scratch,
    symbols: Vec<u16>,
    plain: Vec<u8>,
    pos: usize,
    finished: bool,
}

impl<R: Read> Reader<R> {
    fn new(raw: R, bytes: u64, streams_left: usize) -> Self {
        Self {
            raw: raw.take(bytes),
            packed: Vec::new(),
            bit: 0,
            level: 0,
            combined: 0,
            streams_left,
            scan: ScanScratch::default(),
            scratch: Scratch::default(),
            symbols: Vec::new(),
            plain: Vec::new(),
            pos: 0,
            finished: false,
        }
    }

    // Keep the byte containing the next block's first bit. Grow only
    // when the block crosses the input window, never with total file size.
    fn refill(&mut self) -> io::Result<()> {
        self.packed.drain(..self.bit / 8);
        self.bit %= 8;
        let n = self.packed.len();
        let target = (n * 2).clamp(INITIAL, MAX_PACKED_BLOCK);
        let add = self.raw.limit().min((target - n) as u64) as usize;
        if add == 0 {
            return Err(invalid());
        }
        self.packed.resize(n + add, 0);
        self.raw.read_exact(&mut self.packed[n..])
    }

    fn next(&mut self) -> io::Result<()> {
        self.plain.clear();
        self.pos = 0;
        loop {
            if self.packed.len() - self.bit / 8 < INITIAL / 4 && self.raw.limit() != 0 {
                self.refill()?;
            }
            if self.level == 0 {
                let [b'B', b'Z', b'h', level @ b'1'..=b'9', ..] = &self.packed[self.bit / 8..]
                else {
                    return Err(invalid());
                };
                self.streams_left = self.streams_left.checked_sub(1).ok_or_else(invalid)?;
                self.level = u32::from(level - b'0');
                self.combined = 0;
                self.bit += 32;
            }
            let mut bits = Bits::at(&self.packed, self.bit as u64);
            let item = read_item_with_scratch(
                &mut bits,
                self.level,
                std::mem::take(&mut self.symbols),
                &mut self.scan,
            );
            // The bit reader supplies zeros beyond the window. Commit
            // neither symbols nor a trailer until all those bits exist.
            if bits.overran() {
                self.refill()?;
                continue;
            }
            self.bit = bits.bit_pos() as usize;
            match item.map_err(|_| invalid())? {
                Item::Block(block) => {
                    let crc = decode_block(
                        &block,
                        Kernels::detect(),
                        &mut self.scratch,
                        &mut self.plain,
                    )
                    .map_err(|_| invalid())?;
                    if self.plain.is_empty() {
                        return Err(invalid());
                    }
                    self.combined = self.combined.rotate_left(1) ^ crc;
                    self.symbols = block.syms;
                    return Ok(());
                }
                Item::End(stored) => {
                    let pad = (8 - self.bit % 8) % 8;
                    if self.combined != stored || (pad != 0 && bits.bits(pad as u32) != 0) {
                        return Err(invalid());
                    }
                    self.bit += pad;
                    if self.bit / 8 == self.packed.len() && self.raw.limit() == 0 {
                        self.finished = true;
                        return Ok(());
                    }
                    self.level = 0;
                }
            }
        }
    }
}

impl<R: Read> Read for Reader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.finished {
            return Ok(0);
        }
        if self.pos == self.plain.len() {
            self.next()?;
        }
        let n = (self.plain.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_bzip2_requires_run_count_and_exact_end() -> Result<()> {
        // Four zeroes. Omitting the zero run count can leave both the
        // decoded bytes and their checksums unchanged in lenient readers.
        let good = [
            66, 90, 104, 49, 49, 65, 89, 38, 83, 89, 56, 251, 34, 132, 0, 0, 0, 64, 0, 64, 0, 32,
            0, 33, 24, 70, 176, 187, 146, 41, 194, 132, 129, 199, 217, 20, 32,
        ];
        let check = |bytes: &[u8]| {
            decode(bytes, bytes.len() as u64, |r| {
                let mut got = [1; 4];
                r.read_exact(&mut got)?;
                ensure!(got == [0; 4]);
                Ok(())
            })
        };
        check(&good)?;
        let mut bad = good;
        bad[26] = 224;
        assert!(check(&bad).is_err());
        bad = good;
        bad[36] |= 1;
        assert!(check(&bad).is_err());
        let empty = b"BZh1\x17\x72\x45\x38\x50\x90\0\0\0\0";
        let joined = [good.as_slice(), empty].concat();
        assert!(check(&joined).is_err());
        let mut input = joined.as_slice();
        decode(&mut input, good.len() as u64, |r| {
            io::copy(r, &mut io::sink())?;
            Ok(())
        })?;
        assert_eq!(input, empty);
        Ok(())
    }
}
