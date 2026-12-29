//! The decoder reads only the file handles validated in private scratch.
//! Archive metadata never selects a path or expands the volume set.
use super::{open_input, stream, Listing, MAX_BYTES, MAX_ENTRIES};
use anyhow::{bail, ensure, Context, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub(super) fn process(
    dir: &Path,
    mut file: File,
    mut bytes: u64,
    request: Option<(u64, usize)>,
    list: &mut Listing<'_>,
) -> Result<()> {
    let mut following = Vec::new();
    let mut chain = Chain::default();
    let count = request.map_or(1, |(_, count)| count);
    chain.check(&mut file, bytes, 1, count)?;
    if let Some((seed, count)) = request {
        for index in 2..=count {
            let (mut volume, len) = open_input(dir, &stream::volume_name(seed, index))?;
            bytes += len;
            ensure!(bytes <= MAX_BYTES, "excessive RAR input");
            chain.check(&mut volume, len, index, count)?;
            following.push(volume);
        }
        list.remaining = MAX_BYTES.min(bytes * 1000);
    }
    let mut following = following.into_iter();
    let mut limits = rar_reader::Limits::default();
    limits.max_entries = MAX_ENTRIES as u32;
    limits.max_memory = 128 << 20;
    limits.max_entry_size = list.remaining;
    limits.max_total_size = list.remaining;
    limits.max_ratio = 1000;
    limits.sfx_search = 0;
    // RAR4 asks for one last None to confirm the set has ended.
    limits.max_volumes = (count + 1) as u32;
    let mut rar = rar_reader::Archive::with_volumes(file, |_| Ok(following.next()), limits)?;
    ensure!(
        rar.is_multi_volume() == request.is_some() && rar.volume_count() == count,
        "inconsistent RAR volume set"
    );
    let mut selected = Vec::new();
    for (i, item) in rar.entries().iter().enumerate() {
        ensure!(
            !item.encrypted && (item.is_file() || item.is_dir()) && !item.is_link(),
            "unsupported RAR member"
        );
        let attr_ok = match item.host_os {
            rar_reader::HostOs::Unix | rar_reader::HostOs::MacOs | rar_reader::HostOs::BeOs => {
                let mode = item.attributes & 0o170000;
                let expected = if item.is_dir() { 0o040000 } else { 0o100000 };
                mode == 0 || mode == expected
            }
            rar_reader::HostOs::Windows => item.attributes & 0x440 == 0,
            _ => true,
        };
        ensure!(
            item.name_encoding != rar_reader::NameEncoding::Lossy
                && (item.is_dir() || item.checksum.is_some())
                && attr_ok,
            "ambiguous or unverified RAR member"
        );
        if list.entry(&item.name, item.is_dir(), item.size)? {
            selected.push(i);
        }
    }
    // Archive order keeps the reader's RAR5 solid window between members.
    for i in selected {
        let item = &rar.entries()[i];
        let size = item.size;
        list.frame(&item.name, item.is_dir(), size)?;
        if !item.is_dir() {
            ensure!(rar.extract(i, list.out)? == size, "wrong RAR size");
        }
    }
    Ok(())
}

// The reader merges split headers into one entry, losing the flags on
// continuations. Validate those flags and end markers before merging.
// Header CRCs, file names, decompression and file checksums remain the
// reader's responsibility. Skip packed data here to avoid a second read.
#[derive(Default)]
struct Chain {
    rar5: Option<bool>,
    metadata: u64,
    parts: usize,
    continuation: bool,
}

enum Block {
    Main,
    File { before: bool, after: bool },
    Service,
    End { numbered: bool },
}

impl Chain {
    fn check(&mut self, file: &mut File, len: u64, index: usize, count: usize) -> Result<()> {
        let mut reader = BufReader::with_capacity(8192, &mut *file);
        let mut sig = [0; 8];
        reader.read_exact(&mut sig)?;
        let rar5 = match &sig {
            b"Rar!\x1a\x07\x01\x00" => true,
            _ if &sig[..7] == b"Rar!\x1a\x07\x00" => false,
            _ => bail!("invalid RAR volume signature"),
        };
        ensure!(
            self.rar5.replace(rar5).is_none_or(|prev| prev == rar5),
            "mixed RAR format volumes"
        );
        let mut offset = if rar5 { 8 } else { 7 };
        let mut main = false;
        let mut seen = false;
        let mut tail = false;
        loop {
            reader.seek(SeekFrom::Start(offset))?;
            let (kind, packed) = if rar5 {
                block5(&mut reader, index == count)?
            } else {
                block4(&mut reader, index, count)?
            };
            let end = reader.stream_position()?;
            self.metadata += end - offset;
            ensure!(
                self.metadata <= 16 << 20 && end <= len && packed <= len - end,
                "invalid RAR bounds"
            );
            offset = end + packed;
            match kind {
                Block::Main if !main => main = true,
                Block::File { before, after } if main && !tail => {
                    self.parts += 1;
                    ensure!(
                        self.parts <= MAX_ENTRIES && before == (!seen && self.continuation),
                        "broken RAR continuation"
                    );
                    seen = true;
                    tail = after;
                }
                Block::Service if main => (),
                Block::End { numbered } if seen => {
                    // Without RAR4 volume numbers, every boundary must
                    // continue a member covered by its final checksum.
                    ensure!(
                        numbered || ((index == 1 || self.continuation) && (index == count || tail)),
                        "ambiguous RAR4 sequence"
                    );
                    break;
                }
                _ => bail!("invalid RAR volume structure"),
            }
        }
        ensure!(!tail || index < count, "unfinished RAR member");
        self.continuation = tail;
        // RAR5 permits zero fill at the end of a volume.
        ensure!(len - offset <= 4096, "excessive RAR padding");
        let mut padding = [0; 4096];
        reader.read_exact(&mut padding[..(len - offset) as usize])?;
        ensure!(padding.iter().all(|b| *b == 0), "trailing RAR data");
        drop(reader);
        file.rewind()?;
        Ok(())
    }
}

fn block4(file: &mut (impl Read + Seek), index: usize, count: usize) -> Result<(Block, u64)> {
    let mut head = [0; 7];
    file.read_exact(&mut head)?;
    let flags = u16::from_le_bytes([head[3], head[4]]);
    let size = usize::from(u16::from_le_bytes([head[5], head[6]]));
    ensure!(size >= 7, "short RAR4 header");
    let mut body = vec![0; size - 7];
    file.read_exact(&mut body)?;
    let mut packed = 0;
    let kind = match head[2] {
        0x73 => {
            ensure!(
                flags & 0x80 == 0
                    && (flags & 1 != 0) == (count > 1)
                    && (flags & 0x100 != 0) == (count > 1 && index == 1),
                "invalid RAR4 first volume"
            );
            Block::Main
        }
        0x74 | 0x7a => {
            ensure!(
                body.len() >= 25 && flags & 4 == 0,
                "invalid or encrypted RAR4 member"
            );
            packed = u64::from(u32::from_le_bytes(body[..4].try_into()?));
            if flags & 0x100 != 0 {
                ensure!(body.len() >= 33, "short RAR4 large size");
                packed |= u64::from(u32::from_le_bytes(body[25..29].try_into()?)) << 32;
            }
            if head[2] == 0x7a {
                Block::Service
            } else {
                let host_os = body[8];
                let attributes = u32::from_le_bytes(body[21..25].try_into()?);
                let dir_flag = flags & 0xe0 == 0xe0;
                if (3..=5).contains(&host_os) {
                    let mode = attributes & 0o170000;
                    let valid = match mode {
                        0 => true,
                        0o100000 => !dir_flag,
                        0o040000 => flags & 3 == 0,
                        _ => false,
                    };
                    ensure!(valid, "special RAR4 member");
                } else if host_os == 2 {
                    ensure!(attributes & 0x440 == 0, "special Windows RAR4 member");
                }
                ensure!(!dir_flag || flags & 3 == 0, "split RAR4 directory");
                Block::File {
                    before: flags & 1 != 0,
                    after: flags & 2 != 0,
                }
            }
        }
        0x7b => {
            ensure!(
                (flags & 1 != 0) == (index < count),
                "inconsistent RAR4 last volume"
            );
            if flags & 8 != 0 {
                let start = if flags & 2 != 0 { 4 } else { 0 };
                let number = body
                    .get(start..start + 2)
                    .context("short RAR4 volume number")?;
                ensure!(
                    usize::from(u16::from_le_bytes(number.try_into()?)) + 1 == index,
                    "wrong RAR4 volume order"
                );
            }
            Block::End {
                numbered: flags & 8 != 0,
            }
        }
        _ => bail!("unsupported RAR4 volume header"),
    };
    Ok((kind, packed))
}

fn vint(mut r: impl Read) -> Result<u64> {
    let mut n = 0;
    for shift in (0..=63).step_by(7) {
        let mut b = [0];
        r.read_exact(&mut b)?;
        ensure!(shift < 63 || b[0] <= 1, "invalid RAR5 integer");
        n |= u64::from(b[0] & 127) << shift;
        if b[0] < 128 {
            return Ok(n);
        }
    }
    bail!("invalid RAR5 integer")
}

fn block5(file: &mut (impl Read + Seek), last: bool) -> Result<(Block, u64)> {
    file.seek(SeekFrom::Current(4))?;
    let size = vint(&mut *file)?;
    ensure!((2..=2 << 20).contains(&size), "invalid RAR5 header size");
    let mut body = vec![0; size as usize];
    file.read_exact(&mut body)?;
    let mut rest = body.as_slice();
    let id = vint(&mut rest)?;
    let flags = vint(&mut rest)?;
    let extra_len = if flags & 1 != 0 {
        usize::try_from(vint(&mut rest)?)?
    } else {
        0
    };
    let packed = if flags & 2 != 0 { vint(&mut rest)? } else { 0 };
    ensure!(extra_len <= rest.len(), "invalid RAR5 extra area");
    let (mut fields, mut extra) = rest.split_at(rest.len() - extra_len);
    let kind = match id {
        1 if packed == 0 => Block::Main,
        2 | 3 => {
            while !extra.is_empty() {
                let n = usize::try_from(vint(&mut extra)?)?;
                let (record, tail) = extra.split_at_checked(n).context("short RAR5 extra")?;
                ensure!(
                    !matches!(vint(record)?, 1 | 5),
                    "encrypted or redirected RAR5 member"
                );
                extra = tail;
            }
            if id == 3 {
                Block::Service
            } else {
                // The merged entry exposes only the first part's attributes.
                // Inspect every part, including otherwise invisible middle ones.
                let file_flags = vint(&mut fields)?;
                let directory = file_flags & 1 != 0;
                ensure!(!directory || flags & 24 == 0, "split RAR5 directory");
                let _size = vint(&mut fields)?;
                let attributes = u32::try_from(vint(&mut fields)?)?;
                let optional = (file_flags & 6).count_ones() as usize * 4; // mtime, CRC32
                fields = fields.get(optional..).context("short RAR5 file fields")?;
                let _compression = vint(&mut fields)?;
                match vint(&mut fields)? {
                    0 => ensure!(attributes & 0x440 == 0, "special Windows RAR5 member"),
                    1 => {
                        let mode = attributes & 0o170000;
                        ensure!(
                            mode == 0 || mode == if directory { 0o040000 } else { 0o100000 },
                            "special RAR5 member"
                        );
                    }
                    _ => (),
                }
                Block::File {
                    before: flags & 8 != 0,
                    after: flags & 16 != 0,
                }
            }
        }
        5 if packed == 0 => {
            ensure!(
                (vint(&mut fields)? & 1 == 0) == last,
                "inconsistent RAR5 last volume"
            );
            Block::End { numbered: true }
        }
        _ => bail!("unsupported RAR5 volume header"),
    };
    Ok((kind, packed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // Tiny split stored RAR5. Recompute every header CRC even for malformed
    // fixtures, so refusals exercise the sequence and continuation checks.
    fn volume(index: u8, before: bool, more: bool, crypt: bool, data: &[u8]) -> Vec<u8> {
        part(index, before, more, crypt, data, &[0])
    }

    fn part(index: u8, before: bool, more: bool, crypt: bool, data: &[u8], mode: &[u8]) -> Vec<u8> {
        fn block(out: &mut Vec<u8>, body: &[u8]) {
            let record = [&[body.len() as u8][..], body].concat();
            out.extend(crc32fast::hash(&record).to_le_bytes());
            out.extend(record);
        }
        let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
        block(&mut out, &[1, 0, 3, index]);
        let flags = 2 | (u8::from(before) << 3) | (u8::from(more) << 4) | u8::from(crypt);
        let mut entry = vec![2, flags];
        if crypt {
            entry.push(2);
        }
        entry.extend([data.len() as u8, 4, 5]);
        entry.extend(mode);
        entry.extend(crc32fast::hash(if more { data } else { b"hello" }).to_le_bytes());
        entry.extend([0, 1, 8]);
        entry.extend(b"clip.mkv");
        if crypt {
            entry.extend([1, 1]);
        }
        block(&mut out, &entry);
        out.extend(data);
        block(&mut out, &[5, 4, u8::from(more)]);
        out
    }

    #[test]
    fn archive_rar5_stream_requires_the_exact_set_and_member_checksum() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let first = stream::volume_name(0xabcd, 1);
        let last = dir.join(stream::volume_name(0xabcd, 2));
        let args = [stream::RAR_OP.into(), first.clone(), "2".into()];
        let decode = || {
            let mut out = Vec::new();
            crate::process(dir, &args, &mut out)?;
            Ok::<_, anyhow::Error>(out)
        };
        fs::write(dir.join(&first), volume(0, false, true, false, b"he"))?;
        assert!(decode().is_err());
        let second = volume(1, true, false, false, b"llo");
        fs::write(&last, &second)?;
        assert_eq!(
            decode()?,
            b"MNAR0001\x01\0\x08\0\0\0\0\0\0\0\x05clip.mkvhello\0"
        );
        assert!(crate::process(dir, &[stream::OP.into(), first.clone()], &mut Vec::new()).is_err());
        // Flip the CRC itself on the main, continuation and end headers.
        for position in [8, 17, second.len() - 8] {
            let mut broken = second.clone();
            broken[position] ^= 1;
            fs::write(&last, broken)?;
            assert!(decode().is_err());
        }
        for invalid in [
            // Unix symlink type 0120000 encoded as a RAR5 unsigned integer.
            part(1, true, false, false, b"llo", &[0x80, 0xc0, 0x02]),
            volume(2, true, false, false, b"llo"),
            volume(1, false, false, false, b"llo"),
            volume(1, true, true, false, b"llo"),
            volume(1, true, false, true, b"llo"),
            volume(1, true, false, false, b"xxx"),
            second[..second.len() - 8].to_vec(),
            [second.as_slice(), b"x"].concat(),
        ] {
            fs::write(&last, invalid)?;
            assert!(decode().is_err());
        }
        #[cfg(unix)]
        {
            let copy = dir.join("linked");
            fs::write(&copy, &second)?;
            fs::remove_file(&last)?;
            fs::hard_link(&copy, &last)?;
            assert!(decode().is_err());
            fs::remove_file(&last)?;
            std::os::unix::fs::symlink(&copy, &last)?;
            assert!(decode().is_err());
        }
        for count in ["1", "129", "02", "+2", "2 "] {
            assert_eq!(
                stream::multipart_request(stream::RAR_OP, &first, count),
                None
            );
        }
        for name in [
            first.to_ascii_uppercase(),
            stream::volume_name(0xabcd, 2),
            format!("../{first}"),
        ] {
            assert_eq!(stream::multipart_request(stream::RAR_OP, &name, "2"), None);
        }
        Ok(())
    }

    fn enc_vint(mut n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                return out;
            }
        }
    }

    fn rar5_single(
        host_os: u8,
        file_flags: u8,
        attributes: u64,
        crc: Option<u32>,
        data: &[u8],
        extra: &[u8],
    ) -> Vec<u8> {
        fn block(out: &mut Vec<u8>, body: &[u8]) {
            let mut record = enc_vint(body.len() as u64);
            record.extend_from_slice(body);
            out.extend(crc32fast::hash(&record).to_le_bytes());
            out.extend(record);
        }
        let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
        block(&mut out, &[1, 0, 0]);
        let has_data = !(data.is_empty() && file_flags & 1 != 0);
        let block_flags = u8::from(!extra.is_empty()) | (u8::from(has_data) << 1);
        let mut entry = vec![2, block_flags];
        if !extra.is_empty() {
            entry.extend(enc_vint(extra.len() as u64));
        }
        if has_data {
            entry.extend(enc_vint(data.len() as u64));
        }
        entry.push(file_flags);
        entry.extend(enc_vint(data.len() as u64));
        entry.extend(enc_vint(attributes));
        if let Some(crc) = crc {
            entry.extend(crc.to_le_bytes());
        }
        entry.extend([0, host_os, 8]);
        entry.extend(b"clip.mkv");
        entry.extend(extra);
        block(&mut out, &entry);
        out.extend(data);
        block(&mut out, &[5, 4, 0]);
        out
    }

    fn rar4_single(host_os: u8, flags_extra: u16, attr: u32, name: &[u8], data: &[u8]) -> Vec<u8> {
        fn block(out: &mut Vec<u8>, kind: u8, flags: u16, body: &[u8]) {
            let mut header = vec![kind];
            header.extend(flags.to_le_bytes());
            header.extend(((body.len() + 7) as u16).to_le_bytes());
            header.extend(body);
            out.extend((crc32fast::hash(&header) as u16).to_le_bytes());
            out.extend(header);
        }
        let mut out = b"Rar!\x1a\x07\x00".to_vec();
        block(&mut out, 0x73, 0, &[0; 6]);
        let mut header = Vec::new();
        header.extend((data.len() as u32).to_le_bytes());
        header.extend((data.len() as u32).to_le_bytes());
        header.push(host_os);
        header.extend(crc32fast::hash(data).to_le_bytes());
        header.extend([0; 4]);
        header.extend([20, 0x30]);
        header.extend((name.len() as u16).to_le_bytes());
        header.extend(attr.to_le_bytes());
        header.extend(name);
        block(&mut out, 0x74, 0x8000 | flags_extra, &header);
        out.extend(data);
        block(&mut out, 0x7b, 0, &[]);
        out
    }

    #[test]
    fn archive_rar_enforces_checks_on_all_ops_and_single_volume() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join("clip.rar");
        let crc = crc32fast::hash(b"hello");
        let valid5 = rar5_single(1, 4, 0o100644, Some(crc), b"hello", &[]);
        let valid4 = rar4_single(3, 0, 0o100644, b"clip.mkv", b"hello");
        for fixture in [&valid5, &valid4] {
            fs::write(&path, fixture)?;
            for args in [
                vec!["-tf".into(), "clip.rar".into()],
                vec![
                    "-xOf".into(),
                    "clip.rar".into(),
                    "--".into(),
                    "clip.mkv".into(),
                ],
                vec![stream::OP.into(), "clip.rar".into()],
            ] {
                assert!(crate::process(dir, &args, &mut Vec::new()).is_ok());
            }
        }
        let cases = [
            // Missing CRC32
            (
                "rar5_no_crc",
                rar5_single(1, 0, 0o100644, None, b"hello", &[]),
            ),
            // Unix FIFO mode 0o010000
            (
                "rar5_fifo",
                rar5_single(1, 4, 0o010644, Some(crc), b"hello", &[]),
            ),
            (
                "rar4_macos_fifo",
                rar4_single(4, 0, 0o010644, b"clip.mkv", b"hello"),
            ),
            (
                "rar4_beos_fifo",
                rar4_single(5, 0, 0o010644, b"clip.mkv", b"hello"),
            ),
            // File with directory mode 0o040000 and dir with file mode 0o100000
            (
                "rar5_file_dir_mode",
                rar5_single(1, 4, 0o040755, Some(crc), b"hello", &[]),
            ),
            (
                "rar5_dir_file_mode",
                rar5_single(1, 1, 0o100644, None, b"", &[]),
            ),
            (
                "rar4_dir_flag_file_mode",
                rar4_single(3, 0xe0, 0o100644, b"clip.mkv", b""),
            ),
            // Windows REPARSE_POINT (0x400) and DEVICE (0x40)
            (
                "rar5_win_reparse",
                rar5_single(0, 4, 0x400, Some(crc), b"hello", &[]),
            ),
            (
                "rar5_win_device",
                rar5_single(0, 4, 0x40, Some(crc), b"hello", &[]),
            ),
            (
                "rar4_win_reparse",
                rar4_single(2, 0, 0x400, b"clip.mkv", b"hello"),
            ),
            // Lossy RAR4 filename (FHD_UNICODE set, no NUL, invalid UTF-8)
            (
                "rar4_lossy_name",
                rar4_single(3, 0x0200, 0o100644, b"bad\xff.mkv", b"hello"),
            ),
            // Single-volume RAR5 trailing byte and unknown extra type 5 redirection
            ("rar5_trailing", [valid5.as_slice(), b"x"].concat()),
            (
                "rar5_redir_extra",
                rar5_single(1, 4, 0o100644, Some(crc), b"hello", &[5, 5, 99, 0, 1, b'a']),
            ),
        ];
        for (label, data) in cases {
            fs::write(&path, data)?;
            for args in [
                vec![
                    "-xOf".into(),
                    "clip.rar".into(),
                    "--".into(),
                    "clip.mkv".into(),
                ],
                vec![stream::OP.into(), "clip.rar".into()],
            ] {
                assert!(
                    crate::process(dir, &args, &mut Vec::new()).is_err(),
                    "{label} unexpectedly succeeded for {args:?}"
                );
            }
        }
        // Reject mixed RAR5 + RAR4 multi-volume sets.
        let first = stream::volume_name(0x1234, 1);
        let second = stream::volume_name(0x1234, 2);
        fs::write(dir.join(&first), volume(0, false, true, false, b"he"))?;
        let mut rar4_part2 = b"Rar!\x1a\x07\x00".to_vec();
        let mut main = vec![0x73, 0x01, 0x00, 13, 0];
        main.extend([0; 6]);
        rar4_part2.extend((crc32fast::hash(&main) as u16).to_le_bytes());
        rar4_part2.extend(main);
        fs::write(dir.join(&second), rar4_part2)?;
        assert!(crate::process(
            dir,
            &[stream::RAR_OP.into(), first, "2".into()],
            &mut Vec::new(),
        )
        .is_err());
        Ok(())
    }
}
