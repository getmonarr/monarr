//! Single-disk and multipart ZIP and ZIP64. Validate the indexed records independently:
//! the zip crate indexes by name, tolerates some damaged extra fields, and
//! can skip the ZIP64 footer when all classic offsets still fit in 32 bits.
//! Check compressed stream termination separately from the decoded size and CRC.
mod directory;
#[cfg(test)]
mod tests;
mod winzip;

use super::{
    bzip, checked_copy, deflate, parts::Parts, stream, xz, zstandard, Listing, Operation,
    MAX_ENTRIES,
};
use anyhow::{ensure, Context, Result};
use directory::{Directory, Disks};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use winzip::{Aes, Authenticated};

const MAX_METADATA: u64 = 16 << 20;
const DESCRIPTOR: u16 = 1 << 3;

struct Resolved<const N: usize> {
    values: [u64; N],
    disk: u32,
    zip64: Option<Range<usize>>,
    aes: Option<Aes>,
}

// ZIP64 values appear in sentinel order: size, compressed size, then the
// local header offset and disk (central entries only). Reject duplicate or hidden
// values, even when the decoder would ignore them.
fn resolve<const N: usize>(mut extra: &[u8], fields: [u32; N], disk: u16) -> Result<Resolved<N>> {
    let bytes = extra.len();
    let mut zip64 = None;
    let mut aes = None;
    let mut wide = None;
    while !extra.is_empty() {
        let mut tag = [0; 4];
        extra.read_exact(&mut tag)?;
        let len = u16::from_le_bytes([tag[2], tag[3]]) as usize;
        let (data, rest) = extra
            .split_at_checked(len)
            .context("truncated ZIP extra field")?;
        if tag[..2] == [0x01, 0x99] {
            ensure!(aes.is_none(), "ambiguous ZIP AES field");
            aes = Some(Aes::parse(data)?);
        }
        if tag[..2] == [1, 0] {
            ensure!(wide.is_none() && !data.is_empty(), "ambiguous ZIP64 field");
            zip64 = Some(bytes - extra.len() - 4..bytes - rest.len());
            wide = Some(data);
        }
        extra = rest;
    }
    let mut wide = wide.unwrap_or_default();
    let mut values = fields.map(u64::from);
    for value in &mut values {
        if *value == u64::from(u32::MAX) {
            let mut bytes = [0; 8];
            wide.read_exact(&mut bytes)?;
            *value = u64::from_le_bytes(bytes);
        }
    }
    let disk = if disk == u16::MAX {
        let mut bytes = [0; 4];
        wide.read_exact(&mut bytes)?;
        u32::from_le_bytes(bytes)
    } else {
        disk.into()
    };
    ensure!(wide.is_empty(), "unexpected ZIP64 values");
    Ok(Resolved {
        values,
        disk,
        zip64,
        aes,
    })
}

// Info-ZIP can store a second, UTF-8 copy of a name or comment, with a CRC over
// the original. The zip crate ignores a damaged copy. Refuse it instead, along
// with a second name that differs from the one checked here.
fn check_unicode(mut extra: &[u8], name: &[u8], comment: &[u8]) -> Result<()> {
    while let Some((tag, rest)) = extra.split_at_checked(4) {
        let len = u16::from_le_bytes([tag[2], tag[3]]) as usize;
        let (data, rest) = rest
            .split_at_checked(len)
            .context("truncated ZIP extra field")?;
        let original = match tag[..2] {
            [0x75, 0x70] => Some(name),
            [0x75, 0x63] => Some(comment),
            _ => None,
        };
        if let Some(original) = original {
            let (head, text) = data
                .split_at_checked(5)
                .context("truncated ZIP Unicode field")?;
            ensure!(
                head[1..] == crc32fast::hash(original).to_le_bytes()
                    && std::str::from_utf8(text).is_ok()
                    && (tag[1] != 0x70 || text == name),
                "invalid ZIP Unicode field"
            );
        }
        extra = rest;
    }
    Ok(())
}

struct Member {
    offset: u64,
    data: u64,
    name: Vec<u8>,
    flags: u16,
    method: u16,
    aes: Option<Aes>,
    crc: u32,
    compressed: u64,
    size: u64,
}

impl Member {
    fn central(
        reader: &mut impl Read,
        disks: &Disks,
        index: &mut Vec<u8>,
        info_zip: &mut bool,
    ) -> Result<Self> {
        let mut h = [0; 46];
        reader.read_exact(&mut h)?;
        let flags = u16::from_le_bytes(h[8..10].try_into()?);
        let method = u16::from_le_bytes(h[10..12].try_into()?);
        *info_zip &= h[4..6] == [30, 3];
        let disk = u16::from_le_bytes(h[34..36].try_into()?);
        let n = u16::from_le_bytes(h[28..30].try_into()?) as usize;
        let extra = u16::from_le_bytes(h[30..32].try_into()?) as usize;
        let comment = u16::from_le_bytes(h[32..34].try_into()?) as usize;
        ensure!(
            h[..4] == *b"PK\x01\x02"
                && (disks.split() || disk == 0)
                && flags & !0x080f == 0
                && (flags & 1 != 0) == (method == 99)
                && (1..=2049).contains(&n),
            "unsupported ZIP header"
        );
        let mut name = vec![0; n];
        let mut fields = vec![0; extra];
        reader.read_exact(&mut name)?;
        reader.read_exact(&mut fields)?;
        let mut comment = vec![0; comment];
        reader.read_exact(&mut comment)?;
        check_unicode(&fields, &name, &comment)?;
        let resolved = resolve(
            &fields,
            [
                u32::from_le_bytes(h[24..28].try_into()?),
                u32::from_le_bytes(h[20..24].try_into()?),
                u32::from_le_bytes(h[42..46].try_into()?),
            ],
            disk,
        )?;
        let [size, compressed, rel] = resolved.values;
        let crc = u32::from_le_bytes(h[16..20].try_into()?);
        // Require all three signals. The AES field alone can override the
        // compression method in other readers even with bit zero cleared.
        ensure!(
            resolved.aes.is_some() == (method == 99),
            "conflicting ZIP encryption"
        );
        let codec = resolved.aes.map_or(method, |aes| aes.method);
        ensure!(
            matches!(codec, 0 | 8)
                || (codec == 14 && flags & 6 == 2)
                || (matches!(codec, 12 | 20 | 93 | 95) && flags & 6 == 0),
            "unsupported ZIP method or flags"
        );
        if let Some(aes) = resolved.aes {
            aes.validate(compressed, size, crc)?;
        }
        let offset = disks.absolute(resolved.disk, rel)?;
        if disks.split() {
            // Preserve names, modes, comments and non-ZIP64 fields. Unicode
            // comment extra fields include a CRC over the original comment.
            if let Some(range) = resolved.zip64 {
                fields.drain(range);
            }
            h[34..36].fill(0);
            let mut wide = Vec::new();
            for (at, value) in [(24, size), (20, compressed), (42, offset)] {
                let narrow = u32::try_from(value).unwrap_or(u32::MAX);
                h[at..at + 4].copy_from_slice(&narrow.to_le_bytes());
                if narrow == u32::MAX {
                    wide.extend(value.to_le_bytes());
                }
            }
            if !wide.is_empty() {
                fields.extend([1, 0, wide.len() as u8, 0]);
                fields.extend(wide);
            }
            h[30..32].copy_from_slice(&u16::try_from(fields.len())?.to_le_bytes());
            index.extend(h);
            index.extend(&name);
            index.extend(fields);
            index.extend(comment);
        }
        ensure!(
            method != 0 || compressed == size,
            "invalid stored ZIP length"
        );
        Ok(Self {
            offset,
            data: 0,
            name,
            flags,
            method,
            aes: resolved.aes,
            crc,
            compressed,
            size,
        })
    }

    fn check_local(
        &mut self,
        file: &mut Parts,
        disks: &Disks,
        boundary: u64,
        budget: &mut u64,
    ) -> Result<()> {
        ensure!(self.offset < boundary, "overlapping ZIP headers");
        file.seek(SeekFrom::Start(self.offset))?;
        let mut h = [0; 30];
        file.read_exact(&mut h)?;
        let n = u16::from_le_bytes(h[26..28].try_into()?) as usize;
        let extra = u16::from_le_bytes(h[28..30].try_into()?) as usize;
        let len = (30 + n + extra) as u64;
        ensure!(
            h[..4] == *b"PK\x03\x04"
                && u16::from_le_bytes(h[6..8].try_into()?) == self.flags
                && u16::from_le_bytes(h[8..10].try_into()?) == self.method
                && n == self.name.len()
                && len <= *budget
                && len <= boundary - self.offset,
            "invalid local ZIP header"
        );
        disks.record(self.offset, len)?;
        *budget -= len;
        self.data = self.offset + len;
        ensure!(
            self.compressed <= boundary - self.data,
            "overlapping ZIP members"
        );
        let mut name = vec![0; n];
        file.read_exact(&mut name)?;
        ensure!(name == self.name, "inconsistent ZIP names");
        let mut fields = vec![0; extra];
        file.read_exact(&mut fields)?;
        let resolved = resolve(
            &fields,
            [
                u32::from_le_bytes(h[22..26].try_into()?),
                u32::from_le_bytes(h[18..22].try_into()?),
            ],
            0,
        )?;
        let [size, compressed] = resolved.values;
        let crc = u32::from_le_bytes(h[14..18].try_into()?);
        let streaming = self.flags & DESCRIPTOR != 0;
        ensure!(
            resolved.aes == self.aes
                && (size == self.size || streaming && size == 0)
                && (compressed == self.compressed || streaming && compressed == 0)
                && (crc == self.crc || streaming && crc == 0),
            "conflicting ZIP member metadata"
        );
        if streaming {
            self.check_descriptor(file, boundary)?;
        } else {
            ensure!(
                self.data + self.compressed == boundary,
                "unclaimed ZIP data"
            );
        }
        Ok(())
    }

    fn check_descriptor(&self, file: &mut Parts, boundary: u64) -> Result<()> {
        let start = self.data + self.compressed;
        let len = boundary - start;
        ensure!(
            matches!(len, 12 | 16 | 20 | 24),
            "invalid ZIP descriptor length"
        );
        file.seek(SeekFrom::Start(start))?;
        let mut buf = [0; 24];
        let mut data = &mut buf[..len as usize];
        file.read_exact(data)?;
        if matches!(len, 16 | 24) {
            ensure!(data[..4] == *b"PK\x07\x08", "invalid ZIP descriptor");
            data = &mut data[4..];
        }
        let (packed, size) = if data.len() == 20 {
            (
                u64::from_le_bytes(data[4..12].try_into()?),
                u64::from_le_bytes(data[12..].try_into()?),
            )
        } else {
            (
                u32::from_le_bytes(data[4..8].try_into()?) as u64,
                u32::from_le_bytes(data[8..].try_into()?) as u64,
            )
        };
        ensure!(
            self.crc == u32::from_le_bytes(data[..4].try_into()?)
                && packed == self.compressed
                && size == self.size,
            "conflicting ZIP data descriptor"
        );
        Ok(())
    }
}

struct CheckedOutput<'a> {
    out: &'a mut dyn io::Write,
    left: u64,
    crc: crc32fast::Hasher,
}

impl io::Write for CheckedOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "excess ZIP member output",
            ));
        }
        self.out.write_all(buf)?;
        self.left -= buf.len() as u64;
        self.crc.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn copy_stream(
    raw: &mut (impl Read + Seek),
    method: u16,
    packed: u64,
    out: &mut CheckedOutput<'_>,
) -> Result<()> {
    let size = out.left;
    let copy = |reader: &mut dyn Read| {
        checked_copy(reader, out, size)?;
        Ok(())
    };
    match method {
        0 => checked_copy(&mut raw.take(packed), out, size)?,
        8 => deflate::decode(raw, packed, copy)?,
        12 => bzip::decode(raw, packed, copy)?,
        14 => copy_lzma(raw, packed, out)?,
        20 | 93 => zstandard::decode(raw, packed, size, zstandard::Container::Zip, copy)?,
        95 => checked_copy(&mut xz::reader(raw, packed, size)?, out, size)?,
        _ => anyhow::bail!("unsupported ZIP method"),
    }
    Ok(())
}

fn copy_member(
    file: &mut Parts,
    entry: &Member,
    out: &mut dyn io::Write,
    authenticated: &mut impl Iterator<Item = Authenticated>,
) -> Result<()> {
    let mut output = CheckedOutput {
        out,
        left: entry.size,
        crc: crc32fast::Hasher::new(),
    };
    if let Some(aes) = entry.aes {
        let verified = authenticated.next().context("missing ZIP AES key")?;
        let packed = verified.packed;
        copy_stream(&mut verified.reader(file), aes.method, packed, &mut output)?;
    } else {
        file.seek(SeekFrom::Start(entry.data))?;
        copy_stream(file, entry.method, entry.compressed, &mut output)?;
    }
    ensure!(
        output.left == 0
            && (entry.aes.is_some_and(|aes| aes.version == 2)
                || output.crc.finalize() == entry.crc),
        "invalid ZIP member length or CRC"
    );
    Ok(())
}

fn copy_lzma(raw: impl Read, packed: u64, out: &mut CheckedOutput<'_>) -> Result<()> {
    // ZIP method 14 stores an SDK version and a little-endian property
    // length before the raw LZMA1 stream. Require the initial range byte.
    let mut raw = raw.take(packed);
    let size = out.left;
    let mut header = [0; 10];
    raw.read_exact(&mut header)?;
    let p = header[4];
    let dict = u32::from_le_bytes(header[5..9].try_into()?);
    ensure!(
        header[2..4] == [5, 0]
            && header[9] == 0
            && p < 225
            && (p % 45) / 9 + p % 9 <= 4
            && (4096..=64 << 20).contains(&dict),
        "unsupported ZIP LZMA properties"
    );
    let mut input = io::BufReader::new(header[4..].chain(raw));
    // Use the strict decoder here. A relaxed final range code can accept
    // damaged trailing bytes even when the size and CRC still match.
    lzma_rs::lzma_decompress_with_options(
        &mut input,
        out,
        &lzma_rs::decompress::Options {
            unpacked_size: lzma_rs::decompress::UnpackedSize::UseProvided(None),
            memlimit: Some(size.min(u64::from(dict)) as usize),
            allow_incomplete: false,
        },
    )?;
    ensure!(
        input.buffer().is_empty() && input.get_ref().get_ref().1.limit() == 0,
        "invalid ZIP LZMA stream boundary"
    );
    Ok(())
}

enum Mode<'a> {
    Plain,
    Plan,
    Keyed(&'a [u8]),
}

pub(super) fn process(file: Parts, split: bool, list: &mut Listing<'_>) -> Result<()> {
    run(file, split, list, Mode::Plain)
}

pub(super) fn protected(
    file: Parts,
    split: bool,
    list: &mut Listing<'_>,
    keys: Option<&[u8]>,
) -> Result<()> {
    ensure!(
        matches!(list.op, Operation::Stream),
        "invalid ZIP AES operation"
    );
    run(file, split, list, keys.map_or(Mode::Plan, Mode::Keyed))
}

fn run(mut file: Parts, split: bool, list: &mut Listing<'_>, mode: Mode<'_>) -> Result<()> {
    let disks = Disks::new(&file, split);
    let mut marker = [0; 4];
    file.read_exact(&mut marker)?;
    let signed = marker == *b"PK\x07\x08";
    let mut info_zip = split && signed;
    let directory = Directory::read(&mut file, &disks)?;
    let Directory {
        count, size, start, ..
    } = directory;
    file.seek(SeekFrom::Start(start))?;
    let mut central = io::BufReader::new(&mut file).take(size);
    let mut entries = Vec::with_capacity(count);
    let mut index = Vec::new();
    let mut here = 0;
    for _ in 0..count {
        let before = central.limit();
        let entry = Member::central(&mut central, &disks, &mut index, &mut info_zip)?;
        let at = start + size - before;
        if disks.on_last_disk(at, before - central.limit())? {
            here += 1;
        }
        entries.push(entry);
    }
    ensure!(central.limit() == 0, "unindexed ZIP directory data");
    directory.check_count(here, info_zip)?;
    let encrypted = entries.iter().filter(|entry| entry.aes.is_some()).count();
    ensure!(
        encrypted <= stream::AES_MAX_ENTRIES,
        "excessive ZIP AES entries"
    );
    match mode {
        Mode::Plain => ensure!(encrypted == 0, "encrypted ZIP member"),
        Mode::Keyed(_) => ensure!(encrypted != 0, "missing ZIP AES member"),
        Mode::Plan => {}
    }

    // Check local headers in physical order, preserving the directory order
    // for the decoder. No payload is opened until the entire index passes.
    let mut budget = MAX_METADATA;
    let mut ordered: Vec<_> = entries.iter_mut().collect();
    ordered.sort_unstable_by_key(|entry| entry.offset);
    let mut boundary = start;
    for entry in ordered.into_iter().rev() {
        entry.check_local(&mut file, &disks, boundary, &mut budget)?;
        boundary = entry.offset;
    }
    // Info-ZIP writes PK00 if a planned span fits on one logical disk.
    let prefix = if signed || (!split && marker == *b"PK00") {
        4
    } else {
        0
    };
    ensure!(boundary == prefix, "invalid ZIP prefix");
    if split {
        directory.finish_index(&mut index);
        file.replace_index(start, index)?;
    } else {
        file.rewind()?;
    }
    let mut zip = zip::ZipArchive::new(file)?;
    ensure!(
        zip.len() == count && zip.offset() == 0 && zip.central_directory_start() == start,
        "ambiguous ZIP directory"
    );
    let mut selected = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let item = zip.by_index_raw(i)?;
        let name = std::str::from_utf8(&entry.name)?;
        let kind = item.unix_mode().unwrap_or(0) & 0o170000;
        ensure!(
            item.name_raw() == entry.name
                && item.name().is_ok_and(|n| n == name)
                && item.header_start() == entry.offset
                && item.data_start() == Some(entry.data)
                && item.size() == entry.size
                && item.compressed_size() == entry.compressed
                && item.crc32() == entry.crc
                && (kind == 0 || kind == if item.is_dir() { 0o040000 } else { 0o100000 })
                && item.encrypted() == entry.aes.is_some()
                && !item.is_symlink(),
            "unsupported or ambiguous ZIP member"
        );
        if list.entry(name, item.is_dir(), item.size())? {
            selected.push((entry, item.is_dir()));
        }
    }
    // XZ needs the index at the end of its member. Seek only to validated
    // data boundaries and keep each decoder within the declared input.
    let mut file = zip.into_inner();
    let mut authenticated = match mode {
        Mode::Plain => Vec::new(),
        Mode::Plan => return winzip::plan(&mut file, &entries, encrypted, list.out),
        Mode::Keyed(keys) => winzip::authenticate(&mut file, &entries, keys)?,
    }
    .into_iter();
    for (entry, directory) in selected {
        list.frame(std::str::from_utf8(&entry.name)?, directory, entry.size)?;
        copy_member(&mut file, entry, list.out, &mut authenticated)?;
    }
    Ok(())
}
