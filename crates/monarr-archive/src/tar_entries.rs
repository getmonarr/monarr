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

pub(super) fn process(reader: impl Read, list: &mut Listing<'_>) -> Result<()> {
    let max = stream_limit(list);
    let mut archive = tar::Archive::new(reader.take(max + 1));
    let mut pending = Pending::default();
    let mut budget = MAX_NAMES;
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let header = entry.header();
        let kind = header.entry_type();
        let size = entry.size();
        ensure!(entry.link_name_bytes().is_none(), "unexpected TAR link");
        // Pseudo-members and fallback names can be truncated mid-UTF8 or
        // contain placeholders. Never interpret these as extraction targets.
        let raw = entry.path_bytes();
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
            let len = usize::try_from(size)?;
            ensure!(
                (1..=64 * 1024).contains(&len) && len <= budget,
                "TAR metadata limit"
            );
            budget -= len;
            let mut body = vec![0; len];
            entry.read_exact(&mut body)?;
            if kind.is_gnu_longname() {
                pending.set_path(body.strip_suffix(b"\0").context("unterminated GNU name")?)?;
            } else {
                pending.pax(&body, kind.is_pax_global_extensions())?;
            }
            continue;
        }
        ensure!(kind.is_dir() || kind.is_file(), "unsupported TAR member");
        let metadata = std::mem::take(&mut pending);
        ensure!(
            metadata.size.is_none_or(|n| n == size),
            "conflicting PAX size"
        );
        let name = match metadata.path.as_deref() {
            Some(name) => name,
            None => std::str::from_utf8(&raw)?,
        };
        if list.entry(name, kind.is_dir(), size)? {
            list.frame(name, kind.is_dir(), size)?;
            checked_copy(&mut entry, list.out, size)?;
        } else {
            checked_copy(&mut entry, &mut io::sink(), size)?;
        }
    }
    ensure!(pending.is_empty(), "orphaned TAR metadata");
    // Reach the compressed stream's end so a bad checksum cannot yield success.
    let mut tail = archive.into_inner();
    // entries() consumed the first zero block. Require the second marker
    // even when EOF followed a complete file body.
    let mut marker = [0u8; 512];
    tail.read_exact(&mut marker)?;
    ensure!(marker == [0; 512], "missing TAR end marker");
    let mut buf = [0; 8192];
    loop {
        let n = tail.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(buf[..n].iter().all(|&b| b == 0), "trailing TAR data");
    }
    ensure!(tail.limit() > 0, "excessive TAR padding");
    Ok(())
}
