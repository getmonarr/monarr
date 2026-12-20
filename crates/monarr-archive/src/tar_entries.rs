//! Read raw members so extension records are bounded before allocation and
//! cannot change the payload boundaries used for listing and extraction.
use super::{checked_copy, Listing, MAX_NAMES};
use anyhow::{bail, ensure, Context, Result};
use std::collections::HashSet;
use std::io::{self, Read};

#[derive(Default)]
struct Pending {
    global: bool,
    local: bool,
    path: Option<String>,
    size: Option<u64>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        !self.global && !self.local && self.path.is_none()
    }

    fn set_path(&mut self, path: &[u8]) -> Result<()> {
        ensure!(
            self.path.is_none() && (1..=2049).contains(&path.len()),
            "ambiguous or invalid TAR path"
        );
        self.path = Some(std::str::from_utf8(path)?.to_owned());
        Ok(())
    }

    fn pax(&mut self, mut body: &[u8], global: bool) -> Result<()> {
        if global {
            ensure!(self.is_empty(), "unexpected global PAX header");
            self.global = true;
        } else {
            ensure!(!self.local, "duplicate local PAX header");
            self.local = true;
        }
        // Each record's decimal length includes the length field itself and
        // the final newline. Binary xattrs may also contain embedded newlines.
        let mut keys = HashSet::new();
        while !body.is_empty() {
            let space = body
                .iter()
                .position(|&b| b == b' ')
                .context("missing PAX length")?;
            let len = usize::try_from(decimal(&body[..space])?)?;
            let (record, rest) = body.split_at_checked(len).context("short PAX record")?;
            let field = record
                .get(space + 1..)
                .and_then(|s| s.strip_suffix(b"\n"))
                .context("invalid PAX record")?;
            let eq = field
                .iter()
                .position(|&b| b == b'=')
                .context("missing PAX value")?;
            let key = std::str::from_utf8(&field[..eq])?;
            let value = &field[eq + 1..];
            ensure!(
                keys.len() < 64 && keys.insert(key),
                "duplicate or excessive PAX fields"
            );
            match key {
                "path" if !global => self.set_path(value)?,
                "size" if !global => self.size = Some(decimal(value)?),
                // We never restore attributes, permissions or ownership.
                "mtime"
                | "atime"
                | "ctime"
                | "uid"
                | "gid"
                | "uname"
                | "gname"
                | "comment"
                | "LIBARCHIVE.creationtime"
                | "SCHILY.birthtime" => (),
                name if name.starts_with("LIBARCHIVE.xattr.")
                    || name.starts_with("SCHILY.xattr.") => {}
                _ => bail!("unsupported PAX field"),
            }
            body = rest;
        }
        Ok(())
    }
}

fn decimal(bytes: &[u8]) -> Result<u64> {
    ensure!(bytes.iter().all(u8::is_ascii_digit), "invalid PAX number");
    Ok(std::str::from_utf8(bytes)?.parse()?)
}

// Bound uncompressed tar padding and trailing data as well as file bytes.
pub(super) fn stream_limit(list: &Listing<'_>) -> u64 {
    list.remaining + 16 * 1024 * 1024
}

const MIN_PAX_LARGE_SIZE: u64 = 1u64 << 33;

fn read_block(reader: &mut impl Read) -> Result<Option<[u8; 512]>> {
    let mut block = [0u8; 512];
    let mut filled = 0;
    while filled < block.len() {
        match reader.read(&mut block[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(block))
}

fn consume_padding(reader: &mut impl Read, size: u64) -> Result<()> {
    let pad = ((512 - (size % 512)) % 512) as usize;
    if pad > 0 {
        let mut padding = [0u8; 512];
        reader.read_exact(&mut padding[..pad])?;
    }
    Ok(())
}

fn resolve_size(
    metadata: &Pending,
    header: &tar::Header,
    header_size: u64,
    is_file: bool,
) -> Result<u64> {
    match metadata.size {
        None => Ok(header_size),
        Some(pax_size) if pax_size == header_size => Ok(pax_size),
        // POSIX.1-2001 PAX encodes members >= 8 GiB with header size 0 and a
        // decimal PAX size record. Honor it for local PAX headers on USTAR
        // regular files; `list.entry` still enforces `list.remaining`.
        Some(pax_size)
            if is_file
                && header_size == 0
                && pax_size >= MIN_PAX_LARGE_SIZE
                && header.as_ustar().is_some()
                && metadata.local =>
        {
            Ok(pax_size)
        }
        Some(_) => bail!("conflicting PAX size"),
    }
}

pub(super) fn process(reader: impl Read, list: &mut Listing<'_>) -> Result<()> {
    let max = stream_limit(list);
    let mut input = reader.take(max + 1);
    let mut pending = Pending::default();
    let mut budget = MAX_NAMES;
    while let Some(block) = read_block(&mut input)? {
        if block == [0; 512] {
            break;
        }
        let header = tar::Header::from_byte_slice(&block);
        let sum = block[..148]
            .iter()
            .chain(&block[156..])
            .fold(0u32, |a, &b| a + u32::from(b))
            + 8 * 32;
        ensure!(sum == header.cksum()?, "archive header checksum mismatch");
        let kind = header.entry_type();
        let header_size = header.entry_size()?;
        ensure!(header.link_name_bytes().is_none(), "unexpected TAR link");
        // Pseudo-members and fallback names can be truncated mid-UTF8 or
        // contain placeholders. Never interpret these as extraction targets.
        let raw = header.path_bytes();
        ensure!(
            !raw.starts_with(b"/")
                && !raw
                    .iter()
                    .any(|b| b.is_ascii_control() || matches!(b, b'\\' | b':'))
                && !raw.split(|&b| b == b'/').any(|part| part == b".."),
            "unsafe TAR path"
        );
        if kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions()
            || kind.is_gnu_longname()
        {
            ensure!(
                header.as_ustar().is_some() || header.as_gnu().is_some(),
                "invalid TAR extension header"
            );
            let len = usize::try_from(header_size)?;
            ensure!(
                (1..=64 * 1024).contains(&len) && len <= budget,
                "TAR metadata limit"
            );
            budget -= len;
            let mut body = vec![0; len];
            input.read_exact(&mut body)?;
            consume_padding(&mut input, header_size)?;
            if kind.is_gnu_longname() {
                pending.set_path(body.strip_suffix(b"\0").context("unterminated GNU name")?)?;
            } else {
                pending.pax(&body, kind.is_pax_global_extensions())?;
            }
            continue;
        }
        ensure!(kind.is_dir() || kind.is_file(), "unsupported TAR member");
        let metadata = std::mem::take(&mut pending);
        let size = resolve_size(&metadata, header, header_size, kind.is_file())?;
        let name = match metadata.path.as_deref() {
            Some(name) => name,
            None => std::str::from_utf8(&raw)?,
        };
        let mut data = (&mut input).take(size);
        if list.entry(name, kind.is_dir(), size)? {
            list.frame(name, kind.is_dir(), size)?;
            checked_copy(&mut data, list.out, size)?;
        } else {
            checked_copy(&mut data, &mut io::sink(), size)?;
        }
        consume_padding(&mut input, size)?;
    }
    ensure!(pending.is_empty(), "orphaned TAR metadata");
    // Reach the compressed stream's end so a bad checksum cannot yield success.
    // The loop consumed the first zero block. Require the second marker
    // even when EOF followed a complete file body.
    let mut marker = [0u8; 512];
    input.read_exact(&mut marker)?;
    ensure!(marker == [0; 512], "missing TAR end marker");
    let mut buf = [0; 8192];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(buf[..n].iter().all(|&b| b == 0), "trailing TAR data");
    }
    ensure!(input.limit() > 0, "excessive TAR padding");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Operation, MAX_BYTES};

    fn pax_large_prefix(pax_size: u64, ustar_size: u64) -> Result<Vec<u8>> {
        let record = format!("size={pax_size}\n");
        let pax_body = format!("{} {record}", {
            let mut len = record.len() + 2;
            loop {
                let s = format!("{len} {record}");
                if s.len() == len {
                    break len;
                }
                len = s.len();
            }
        });
        let mut builder = tar::Builder::new(Vec::new());
        let mut pax_header = tar::Header::new_ustar();
        pax_header.set_entry_type(tar::EntryType::XHeader);
        pax_header.set_size(pax_body.len() as u64);
        builder.append_data(&mut pax_header, "PaxHeaders/large.mkv", pax_body.as_bytes())?;
        let mut file_header = tar::Header::new_ustar();
        file_header.set_entry_type(tar::EntryType::Regular);
        file_header.set_size(ustar_size);
        file_header.set_path("large.mkv")?;
        file_header.set_cksum();
        let mut bytes = builder.into_inner()?;
        // Trim Builder's trailing 1024 zero blocks so we can append the file header + body.
        bytes.truncate(bytes.len() - 1024);
        bytes.extend_from_slice(file_header.as_bytes());
        Ok(bytes)
    }

    struct TrackingReader {
        prefix: Vec<u8>,
        offset: usize,
        payload_left: u64,
        payload_read: u64,
    }

    impl Read for TrackingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.offset < self.prefix.len() {
                let n = buf.len().min(self.prefix.len() - self.offset);
                buf[..n].copy_from_slice(&self.prefix[self.offset..self.offset + n]);
                self.offset += n;
                return Ok(n);
            }
            if self.payload_left == 0 {
                return Ok(0);
            }
            let n = (buf.len() as u64).min(self.payload_left) as usize;
            buf[..n].fill(0);
            self.payload_left -= n as u64;
            self.payload_read += n as u64;
            Ok(n)
        }
    }

    #[test]
    fn accepts_posix_pax_large_member_within_remaining_and_rejects_invalid_mismatch() -> Result<()>
    {
        let eight_gib = 1u64 << 33;

        // Within remaining: parser honors 8 GiB size instead of USTAR 0 and reads past byte 0.
        let mut reader = TrackingReader {
            prefix: pax_large_prefix(eight_gib, 0)?,
            offset: 0,
            payload_left: 64 * 1024,
            payload_read: 0,
        };
        let mut out = Vec::new();
        let mut list = Listing {
            op: Operation::List { verbose: false },
            found: false,
            names: HashSet::new(),
            remaining: MAX_BYTES,
            name_budget: MAX_NAMES,
            out: &mut out,
        };
        let err = process(&mut reader, &mut list).unwrap_err();
        assert!(err.to_string().contains("wrong entry length"), "{err}");
        assert_eq!(reader.payload_read, 64 * 1024);

        // Beyond remaining: reports expansion limit rather than conflicting PAX size.
        let prefix = pax_large_prefix(eight_gib, 0)?;
        let mut out = Vec::new();
        let mut list = Listing {
            op: Operation::List { verbose: false },
            found: false,
            names: HashSet::new(),
            remaining: eight_gib - 1,
            name_budget: MAX_NAMES,
            out: &mut out,
        };
        let err = process(prefix.as_slice(), &mut list).unwrap_err();
        assert!(err.to_string().contains("expansion limit"), "{err}");

        // Under 8 GiB mismatch or non-zero USTAR mismatch still fails as conflicting PAX size.
        for (pax_size, ustar_size) in [(eight_gib - 1, 0), (eight_gib, 4)] {
            let prefix = pax_large_prefix(pax_size, ustar_size)?;
            let mut out = Vec::new();
            let mut list = Listing {
                op: Operation::List { verbose: false },
                found: false,
                names: HashSet::new(),
                remaining: MAX_BYTES,
                name_budget: MAX_NAMES,
                out: &mut out,
            };
            let err = process(prefix.as_slice(), &mut list).unwrap_err();
            assert!(err.to_string().contains("conflicting PAX size"), "{err}");
        }
        Ok(())
    }
}
