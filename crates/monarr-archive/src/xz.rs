//! A single XZ stream, one LZMA2 filter per block. Validate the bounded
//! index up front. Decode only one block at a time, even for solid TARs.
use super::MAX_ENTRIES;
use anyhow::{bail, ensure, Context, Result};
use lzma_rust2::Lzma2Reader;
use sha2::{Digest, Sha256};
use std::io::{self, BufReader, Read, Seek, SeekFrom};

const CRC64: crc::Crc<u64> = crc::Crc::<u64>::new(&crc::CRC_64_XZ);

enum Check {
    Crc32(crc32fast::Hasher),
    Crc64(crc::Digest<'static, u64>),
    Sha256(Sha256),
}

impl Check {
    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Crc32(h) => h.update(data),
            Self::Crc64(h) => h.update(data),
            Self::Sha256(h) => h.update(data),
        }
    }
    fn matches(self, expected: &[u8]) -> bool {
        match self {
            Self::Crc32(h) => h.finalize().to_le_bytes() == expected,
            Self::Crc64(h) => h.finalize().to_le_bytes() == expected,
            Self::Sha256(h) => &h.finalize()[..] == expected,
        }
    }
}

fn vli(input: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for i in 0..9 {
        let (&b, rest) = input.split_first().context("truncated XZ integer")?;
        *input = rest;
        value |= u64::from(b & 127) << (7 * i);
        if b < 128 {
            ensure!(i == 0 || b != 0, "noncanonical XZ integer");
            return Ok(value);
        }
    }
    bail!("oversized XZ integer")
}

fn checked(data: &[u8]) -> Result<&[u8]> {
    let (body, crc) = data.split_at(data.len() - 4);
    ensure!(
        crc32fast::hash(body).to_le_bytes() == crc,
        "XZ metadata checksum"
    );
    Ok(body)
}

struct Record {
    unpadded: u64,
    size: u64,
}

type Input<'a> = BufReader<io::Take<&'a mut dyn Read>>;

struct Block<'a> {
    decoder: Lzma2Reader<io::Take<Input<'a>>>,
    left: u64,
    padding: usize,
    check: Check,
    check_len: usize,
}

impl<'a> Block<'a> {
    fn open(mut input: Input<'a>, record: Record, check_id: u8) -> Result<Self> {
        let (check, check_len) = match check_id {
            1 => (Check::Crc32(crc32fast::Hasher::new()), 4),
            4 => (Check::Crc64(CRC64.digest()), 8),
            10 => (Check::Sha256(Sha256::new()), 32),
            _ => bail!("unsupported XZ integrity check"),
        };
        let mut header = [0; 1024];
        input.read_exact(&mut header[..1])?;
        let len = (usize::from(header[0]) + 1) * 4;
        ensure!(
            len >= 8 && record.unpadded > (len + check_len) as u64,
            "invalid XZ block length"
        );
        let packed = record.unpadded - (len + check_len) as u64;
        input.read_exact(&mut header[1..len])?;
        let body = checked(&header[..len])?;
        let flags = body[1];
        let mut fields = &body[2..];
        ensure!(
            flags & 0x3f == 0
                && (flags & 0x40 == 0 || vli(&mut fields)? == packed)
                && (flags & 0x80 == 0 || vli(&mut fields)? == record.size),
            "invalid XZ block flags or sizes"
        );
        // Filter ID 0x21, exactly one property byte, zero header padding.
        let [0x21, 1, prop, padding @ ..] = fields else {
            bail!("unsupported XZ filter")
        };
        ensure!(
            *prop <= 28 && padding.iter().all(|&b| b == 0),
            "XZ filter properties or padding"
        );
        let dict = (2u32 | u32::from(prop & 1)) << (11 + prop / 2);
        let window = dict.min(record.size.clamp(4096, 64 << 20) as u32);
        Ok(Self {
            decoder: Lzma2Reader::new(input.take(packed), window, None),
            left: record.size,
            padding: (record.unpadded.wrapping_neg() & 3) as usize,
            check,
            check_len,
        })
    }

    fn finish(mut self) -> Result<Input<'a>> {
        ensure!(self.decoder.read(&mut [0])? == 0, "excess XZ block output");
        let raw = self.decoder.into_inner();
        ensure!(raw.limit() == 0, "trailing XZ block input");
        let mut input = raw.into_inner();
        let mut trailer = [0; 35];
        let (pad, check) = trailer[..self.padding + self.check_len].split_at_mut(self.padding);
        input.read_exact(pad)?;
        input.read_exact(check)?;
        ensure!(
            pad.iter().all(|&b| b == 0) && self.check.matches(check),
            "XZ block padding or checksum"
        );
        Ok(input)
    }
}

struct Reader<'a> {
    remaining: std::vec::IntoIter<Record>,
    block: Option<Box<Block<'a>>>,
    check_id: u8,
}

impl Reader<'_> {
    fn decode(&mut self, buf: &mut [u8]) -> Result<usize> {
        while let Some(block) = self.block.as_mut() {
            if block.left != 0 {
                let limit = block.left.min(buf.len() as u64) as usize;
                let n = block.decoder.read(&mut buf[..limit])?;
                ensure!(n != 0, "short XZ block");
                block.check.update(&buf[..n]);
                block.left -= n as u64;
                return Ok(n);
            }
            let input = self.block.take().unwrap().finish()?;
            if let Some(record) = self.remaining.next() {
                self.block = Some(Box::new(Block::open(input, record, self.check_id)?));
            } else {
                ensure!(
                    input.buffer().is_empty() && input.get_ref().limit() == 0,
                    "unindexed XZ data"
                );
            }
        }
        Ok(0)
    }
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.decode(buf)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

pub(super) fn reader(
    file: &mut (impl Read + Seek),
    bytes: u64,
    limit: u64,
) -> Result<impl Read + '_> {
    ensure!(bytes >= 32 && bytes.is_multiple_of(4), "invalid XZ size");
    let base = file.stream_position()?;
    let mut header = [0; 12];
    file.read_exact(&mut header)?;
    let flags = checked(&header[6..])?;
    ensure!(
        header[..6] == *b"\xfd7zXZ\0" && matches!(flags, [0, 1 | 4 | 10]),
        "unsupported XZ header or integrity check"
    );
    let mut footer = [0; 12];
    file.seek(SeekFrom::Start(base + bytes - 12))?;
    file.read_exact(&mut footer)?;
    ensure!(
        footer[10..] == *b"YZ"
            && &footer[8..10] == flags
            && crc32fast::hash(&footer[4..10]).to_le_bytes() == footer[..4],
        "invalid XZ footer"
    );
    let index_len = (1 + u64::from(u32::from_le_bytes(footer[4..8].try_into()?))) * 4;
    // Each record is two canonical integers of at most nine bytes each.
    ensure!(
        (8..=(MAX_ENTRIES * 18 + 20) as u64).contains(&index_len) && index_len <= bytes - 24,
        "invalid XZ index size"
    );
    let blocks_len = bytes - 24 - index_len;
    file.seek(SeekFrom::Start(base + 12 + blocks_len))?;
    let mut index = vec![0; index_len as usize];
    file.read_exact(&mut index)?;
    let mut rows = checked(&index)?
        .strip_prefix(&[0])
        .context("missing XZ index")?;
    let count = usize::try_from(vli(&mut rows)?)?;
    ensure!(count <= MAX_ENTRIES, "excessive XZ blocks");
    let mut blocks = Vec::with_capacity(count);
    let mut packed_left = blocks_len;
    let mut output_left = limit;
    for _ in 0..count {
        let unpadded = vli(&mut rows)?;
        let size = vli(&mut rows)?;
        ensure!(unpadded != 0, "empty XZ block record");
        packed_left = packed_left
            .checked_sub((unpadded + 3) & !3)
            .context("excess XZ input")?;
        output_left = output_left.checked_sub(size).context("excess XZ output")?;
        blocks.push(Record { unpadded, size });
    }
    ensure!(
        packed_left == 0 && rows.len() <= 3 && rows.iter().all(|&b| b == 0),
        "inconsistent XZ index"
    );
    file.seek(SeekFrom::Start(base + 12))?;
    let mut remaining = blocks.into_iter();
    let input = BufReader::new((file as &mut dyn Read).take(blocks_len));
    let check_id = flags[1];
    let block = remaining
        .next()
        .map(|record| Block::open(input, record, check_id).map(Box::new))
        .transpose()?;
    Ok(Reader {
        remaining,
        block,
        check_id,
    })
}
