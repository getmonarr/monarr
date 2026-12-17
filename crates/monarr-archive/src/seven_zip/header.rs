//! Bounded subset of the 7z container grammar. Counts, output sizes and
//! dictionary sizes are checked before allocating or instantiating a codec.
//! See https://github.com/ip7z/7zip/blob/main/DOC/7zFormat.txt
use super::{Block, Codec, Filter, Stream, MAX_HEADER};
use crate::{MAX_BYTES, MAX_ENTRIES};
use anyhow::{bail, ensure, Context, Result};

pub(super) struct Header<'a>(pub &'a [u8]);

impl<'a> Header<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (data, rest) = self.0.split_at_checked(n).context("short 7z header")?;
        self.0 = rest;
        Ok(data)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Result<u64> {
        let first = self.byte()?;
        let n = first.leading_ones() as usize;
        let mut bytes = [0; 8];
        bytes[..n].copy_from_slice(self.take(n)?);
        if n < 8 {
            bytes[n] = first & (0x7f >> n);
        }
        Ok(u64::from_le_bytes(bytes))
    }

    fn count(&mut self, max: usize) -> Result<usize> {
        let n = self.number()?;
        ensure!((1..=max as u64).contains(&n), "invalid 7z count");
        Ok(n as usize)
    }

    pub(super) fn accept(&mut self, id: u8) -> bool {
        if self.0.first() == Some(&id) {
            self.0 = &self.0[1..];
            true
        } else {
            false
        }
    }

    pub(super) fn expect(&mut self, id: u8) -> Result<()> {
        ensure!(self.accept(id), "missing 7z field {id:#x}");
        Ok(())
    }

    pub(super) fn finish(self) -> Result<()> {
        ensure!(self.0.is_empty(), "unexpected 7z metadata");
        Ok(())
    }

    fn flags(&mut self, n: usize) -> Result<Vec<bool>> {
        let data = self.take(n.div_ceil(8))?;
        Ok((0..n)
            .map(|i| data[i / 8] & (0x80 >> (i % 8)) != 0)
            .collect())
    }

    fn defined(&mut self, n: usize) -> Result<Vec<bool>> {
        match self.byte()? {
            0 => self.flags(n),
            1 => Ok(vec![true; n]),
            _ => bail!("invalid 7z definition flags"),
        }
    }

    fn word(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    fn digests(&mut self, n: usize) -> Result<Vec<Option<u32>>> {
        if !self.accept(0x0a) {
            return Ok(vec![None; n]);
        }
        self.defined(n)?
            .into_iter()
            .map(|defined| defined.then(|| self.word()).transpose())
            .collect()
    }

    fn method(&mut self) -> Result<(&'a [u8], &'a [u8])> {
        // Only simple coders with exactly one input and one output.
        let flags = self.byte()?;
        ensure!(flags & 0xd0 == 0, "complex 7z coder");
        let id = self.take(usize::from(flags & 15))?;
        let props = if flags & 0x20 != 0 {
            let len = self.count(5)?;
            self.take(len)?
        } else {
            &[]
        };
        Ok((id, props))
    }

    fn folder(&mut self) -> Result<(Codec, Option<Filter>)> {
        let count = self.count(2)?;
        let codec = match self.method()? {
            ([0], []) => Codec::Copy,
            ([4, 1, 8], []) => Codec::Deflate,
            ([4, 2, 2], []) => Codec::Bzip2,
            ([3, 1, 1], [p, bytes @ ..]) if *p < 225 => {
                let dict = u32::from_le_bytes(bytes.try_into()?);
                ensure!(
                    dict <= 64 << 20 && (p % 45) / 9 + p % 9 <= 4,
                    "7z LZMA budget"
                );
                Codec::Lzma(*p, dict)
            }
            ([0x21], [p]) if *p <= 28 => {
                let dict = (2u32 | u32::from(p & 1)) << (11 + p / 2);
                Codec::Lzma2(dict)
            }
            _ => bail!("unsupported 7z compression or dictionary"),
        };
        if count == 1 {
            return Ok((codec, None));
        }
        let filter = match self.method()? {
            // Only the standard BCJ filters starting at offset zero.
            ([3, 3, 1, 3], []) => Filter::X86,
            ([3, 3, 2, 5], []) => Filter::PowerPc,
            ([3, 3, 4, 1], []) => Filter::Ia64,
            ([3, 3, 5, 1], []) => Filter::Arm,
            ([3, 3, 7, 1], []) => Filter::ArmThumb,
            ([3, 3, 8, 5], []) => Filter::Sparc,
            ([0x0a], []) => Filter::Arm64,
            ([0x0b], []) => Filter::RiscV,
            ([3], [d]) => Filter::Delta(usize::from(*d) + 1),
            _ => bail!("unsupported 7z filter"),
        };
        // The only allowed bind pair feeds output 0 into input 1. Cycles,
        // reversed order and extra packed streams have no valid encoding here.
        ensure!(
            self.number()? == 1 && self.number()? == 0,
            "invalid 7z filter binding"
        );
        Ok((codec, Some(filter)))
    }

    // One packed input per folder. Require the complete input region to be
    // accounted for, up to the start of the next (possibly encoded) header.
    pub(super) fn streams(&mut self, end: u64, budget: u64) -> Result<(u64, Vec<Block>)> {
        self.expect(6)?; // PackInfo
        let start = self.number()?;
        let n = self.count(MAX_ENTRIES)?;
        self.expect(9)?;
        let mut packed = start;
        let mut lengths = Vec::with_capacity(n);
        for _ in 0..n {
            let len = self.number()?;
            ensure!(
                len > 0 && len <= end.saturating_sub(packed),
                "7z packed length"
            );
            packed += len;
            lengths.push(len);
        }
        ensure!(packed == end, "inconsistent 7z packed boundary");
        let packed_crcs = self.digests(n)?;
        self.expect(0)?;
        self.expect(7)?; // UnpackInfo
        self.expect(0x0b)?;
        ensure!(self.number()? == n as u64, "7z folder count");
        self.expect(0)?; // Inline folder descriptions
        let mut blocks = Vec::with_capacity(n);
        for (size, crc) in lengths.into_iter().zip(packed_crcs) {
            let (codec, filter) = self.folder()?;
            blocks.push(Block {
                codec,
                filter,
                packed: Stream { size, crc },
                output: Stream::default(),
                members: Vec::new(),
            });
        }
        self.expect(0x0c)?;
        let mut remaining = budget.min(MAX_BYTES);
        for block in &mut blocks {
            let size = self.number()?;
            ensure!(size > 0 && size <= remaining, "7z expansion limit");
            if block.filter.is_some() {
                ensure!(self.number()? == size, "7z filter length mismatch");
            }
            remaining -= size;
            block.output.size = size;
        }
        for (block, crc) in blocks.iter_mut().zip(self.digests(n)?) {
            block.output.crc = crc;
        }
        self.expect(0)?;
        let substreams = self.accept(8);
        let counts = substreams && self.accept(0x0d);
        let mut total = 0;
        let mut need_crc = 0;
        for block in &mut blocks {
            let count = if counts {
                self.count(MAX_ENTRIES - total)?
            } else {
                1
            };
            total += count;
            if count != 1 || block.output.crc.is_none() {
                need_crc += count;
            }
            block.members.resize(count, Stream::default());
        }
        let sizes = substreams && self.accept(9);
        ensure!(sizes || total == n, "missing solid 7z lengths");
        for block in &mut blocks {
            let mut left = block.output.size;
            let (last, others) = block.members.split_last_mut().context("empty 7z folder")?;
            for member in others {
                member.size = self.number()?;
                ensure!(member.size <= left, "invalid 7z substream size");
                left -= member.size;
            }
            last.size = left;
        }
        if substreams {
            let mut crcs = self.digests(need_crc)?.into_iter();
            for block in &mut blocks {
                if block.members.len() > 1 || block.output.crc.is_none() {
                    for member in &mut block.members {
                        member.crc = crcs.next().context("missing 7z digest")?;
                    }
                }
            }
            self.expect(0)?;
        }
        self.expect(0)?;
        for block in &blocks {
            ensure!(
                block.output.crc.is_some() || block.members.iter().all(|m| m.crc.is_some()),
                "missing 7z checksum"
            );
        }
        Ok((start, blocks))
    }

    fn names(&mut self, count: usize) -> Result<Vec<String>> {
        self.expect(0)?; // Inline UTF-16LE
        let mut names = Vec::with_capacity(count);
        let mut units = Vec::new();
        for _ in 0..count {
            units.clear();
            loop {
                let unit = u16::from_le_bytes(self.take(2)?.try_into()?);
                if unit == 0 {
                    break;
                }
                ensure!(units.len() < 2048, "7z name too long");
                units.push(unit);
            }
            names.push(String::from_utf16(&units)?);
        }
        Ok(names)
    }

    pub(super) fn files(&mut self) -> Result<Vec<Entry>> {
        self.expect(5)?; // FilesInfo
        let n = self.count(MAX_ENTRIES)?;
        let mut names: Option<Vec<String>> = None;
        let mut empty = vec![false; n];
        let mut empty_files = Vec::new();
        let mut attrs: Vec<Option<u32>> = vec![None; n];
        let mut seen = [false; 26];
        for _ in 0..64 {
            let id = self.byte()?;
            if id == 0 {
                let mut empty_files = empty_files.into_iter();
                let mut entries = Vec::with_capacity(n);
                for ((name, no_stream), attr) in names
                    .context("missing 7z names")?
                    .into_iter()
                    .zip(empty)
                    .zip(attrs)
                {
                    let directory = no_stream && !empty_files.next().unwrap_or(false);
                    if let Some(attr) = attr {
                        let kind = (attr >> 16) & 0xf000;
                        ensure!(
                            attr & 0x440 == 0
                                && (attr & 0x10 != 0) == directory
                                && (kind == 0 || kind == if directory { 0x4000 } else { 0x8000 }),
                            "7z link, device or inconsistent type"
                        );
                    }
                    entries.push(Entry {
                        name,
                        directory,
                        has_data: !no_stream,
                    });
                }
                return Ok(entries);
            }
            if id != 0x19 {
                let flag = seen
                    .get_mut(usize::from(id))
                    .context("unknown 7z property")?;
                ensure!(!*flag, "duplicate 7z property");
                *flag = true;
            }
            let size = self.number()?;
            ensure!(size <= MAX_HEADER, "7z metadata limit");
            let mut field = Header(self.take(size as usize)?);
            match id {
                0x0e => empty = field.flags(n)?,
                0x0f if seen[0x0e] => {
                    empty_files = field.flags(empty.iter().filter(|&&v| v).count())?
                }
                0x11 => names = Some(field.names(n)?),
                0x12..=0x15 => {
                    let defined = field.defined(n)?;
                    field.expect(0)?;
                    for (attr, present) in attrs.iter_mut().zip(defined) {
                        if present {
                            if id == 0x15 {
                                *attr = Some(field.word()?);
                            } else {
                                field.take(8)?; // Times never affect publication.
                            }
                        }
                    }
                }
                0x19 if field.0.iter().all(|&b| b == 0) => continue,
                _ => bail!("unsupported 7z file property"),
            }
            field.finish()?;
        }
        bail!("excessive 7z file properties")
    }
}

pub(super) struct Entry {
    pub name: String,
    pub directory: bool,
    pub has_data: bool,
}
