//! Bounded PAR2 worker for Monarr's flat, private scratch directory.
//! Packet and file MD5s are format checksums. They never authorize paths.
//! rust-par2 handles the Reed-Solomon math, and never opens input paths.
//! Format: https://parchive.github.io/doc/Parity%20Volume%20Set%20Specification%20v2.0.html
mod displaced;

use crate::safe_leaf;
use anyhow::{bail, ensure, Context, Result};
use md5::{Digest, Md5};
use rust_par2::matrix::par2_input_constants;
use rust_par2::recovery::RecoveryBlock;
use rust_par2::{gf, Repair, SliceChecksum, SliceHasher};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

const MAX_FILES: usize = 10_000;
const MAX_PACKETS: usize = 250_000;
const MAX_SLICES: usize = 32_768;
const MAX_SLICE: usize = 16 * 1024 * 1024;
const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
// Keep the input and output rows, I/O buffer, matrix and metadata inside
// the worker's -m256 budget. Bound the cubic matrix solve separately.
const MAX_ROWS: usize = 256;
const MAX_ROW_BYTES: usize = 64 * 1024 * 1024;
// Convert each staged temporary file to a `TempPath` so open FDs stay bounded
// while every reconstruction verifies. Relocations must not raise the former
// one-file-per-missing-row ceiling.
const MAX_STAGED_FILES: usize = 256;
// Count all excess lengths, even when an intact pair was exchanged.
// Unverified trailing bytes are never searched or fed to the matrix.
const MAX_APPENDED: u64 = 64 << 20;
type Id = [u8; 16];

fn md5(bytes: &[u8]) -> Id {
    Md5::digest(bytes).into()
}

// Under Linux Landlock, metadata must come from an access-checked
// descriptor. The sandbox blocks path-based stat and O_PATH handles. Keep
// the second independent open and identity comparison in regular().
#[cfg(target_os = "linux")]
fn checked_metadata(path: &Path) -> std::io::Result<fs::Metadata> {
    use rustix::fs::OFlags;
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?
        .metadata()
}

#[cfg(not(target_os = "linux"))]
fn checked_metadata(path: &Path) -> std::io::Result<fs::Metadata> {
    path.symlink_metadata()
}

fn regular(path: &Path) -> Result<Option<File>> {
    let before = match checked_metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(before.is_file(), "non-regular PAR2 input");
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = options.open(path)?;
    let after = file.metadata()?;
    ensure!(after.is_file(), "non-regular PAR2 input");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            after.nlink() == 1 && before.dev() == after.dev() && before.ino() == after.ino(),
            "linked or redirected PAR2 input"
        );
    }
    Ok(Some(file))
}

/// Matching hints for a PAR2 member. Neither checksum grants permission to
/// use a path or to skip the worker's independent slice verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Par2Fingerprint {
    full: Id,
    prefix: Id,
}

#[derive(Default)]
pub struct Par2Hasher {
    full: Md5,
    prefix: Md5,
    prefix_len: usize,
}

impl Par2Hasher {
    pub fn update(&mut self, bytes: &[u8]) {
        self.full.update(bytes);
        let take = bytes.len().min(16_384 - self.prefix_len);
        if take != 0 {
            self.prefix.update(&bytes[..take]);
            self.prefix_len += take;
        }
    }

    pub fn finish(self) -> Par2Fingerprint {
        Par2Fingerprint {
            full: self.full.finalize().into(),
            prefix: self.prefix.finalize().into(),
        }
    }
}

/// Flat, validated PAR2 FileDesc metadata shared by staging and the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Par2Description {
    pub id: Id,
    pub name: String,
    pub size: u64,
    pub fingerprint: Par2Fingerprint,
}

impl Par2Description {
    pub fn from_packet(header: &[u8; 64], body: &[u8]) -> Result<Self> {
        ensure!(
            &header[..8] == b"PAR2\0PKT"
                && &header[48..] == b"PAR 2.0\0FileDesc"
                && body.len() <= 56 + 256
                && body.len().is_multiple_of(4)
                && u64::from_le_bytes(header[8..16].try_into()?) == 64 + body.len() as u64,
            "invalid PAR2 descriptor packet"
        );
        let checksum: Id = Md5::new()
            .chain_update(&header[32..])
            .chain_update(body)
            .finalize()
            .into();
        ensure!(checksum == header[16..32], "invalid PAR2 descriptor digest");
        Self::parse(body)
    }

    fn parse(body: &[u8]) -> Result<Self> {
        ensure!(body.len() >= 60, "short PAR2 descriptor");
        let name = std::str::from_utf8(&body[56..])?.trim_end_matches('\0');
        ensure!(
            body.len() - 56 - name.len() <= 3
                && name.len() <= 255
                && safe_leaf(name)
                && !is_parity(name),
            "unsafe PAR2 filename"
        );
        let id: Id = body[..16].try_into()?;
        ensure!(
            md5(&body[32..56 + name.len()]) == id,
            "invalid PAR2 file identity"
        );
        Ok(Self {
            id,
            name: name.to_owned(),
            size: u64::from_le_bytes(body[48..56].try_into()?),
            fingerprint: Par2Fingerprint {
                full: body[16..32].try_into()?,
                prefix: body[32..48].try_into()?,
            },
        })
    }
}

#[derive(PartialEq, Eq)]
struct Member {
    name: String,
    size: u64,
    hash: Id,
    prefix: Id,
    checks: Vec<SliceChecksum>,
}

struct Row {
    path: Arc<Path>,
    offset: u64,
    len: usize,
    hash: Id,
}

#[derive(Default)]
struct Index {
    set_id: Option<Id>,
    order: Vec<Id>,
    slice: usize,
    members: BTreeMap<Id, Member>,
    checks: BTreeMap<Id, Vec<SliceChecksum>>,
    rows: BTreeMap<u32, Row>,
    packets: usize,
    checksum_count: usize,
    bytes: u64,
}

impl Index {
    fn scan(&mut self, path: Arc<Path>) -> Result<()> {
        let mut file = regular(&path)?.context("missing PAR2 volume")?;
        let size = file.metadata()?.len();
        ensure!(
            size > 0 && size <= MAX_BYTES - self.bytes,
            "invalid PAR2 volume size"
        );
        self.bytes += size;
        let mut offset = 0;
        let mut volume_id = None;
        let mut body = Vec::new();
        while offset < size {
            self.packets += 1;
            ensure!(self.packets <= MAX_PACKETS, "too many PAR2 packets");
            let mut header = [0u8; 64];
            file.read_exact(&mut header)?;
            let length = u64::from_le_bytes(header[8..16].try_into()?);
            ensure!(
                &header[..8] == b"PAR2\0PKT"
                    && length >= 64
                    && length % 4 == 0
                    && length <= size - offset,
                "invalid PAR2 packet"
            );
            offset += length;
            let id: Id = header[32..48].try_into()?;
            ensure!(
                *volume_id.get_or_insert(id) == id,
                "mixed PAR2 sets in a volume"
            );
            // The requested seed is scanned first. Different release sets
            // may share the staging directory, never the repair matrix.
            if *self.set_id.get_or_insert(id) != id {
                file.seek(SeekFrom::Start(offset))?;
                continue;
            }
            let kind = &header[48..64];
            let cap = match kind {
                b"PAR 2.0\0Main\0\0\0\0" => 12 + MAX_FILES * 16,
                b"PAR 2.0\0FileDesc" => 56 + 256,
                b"PAR 2.0\0IFSC\0\0\0\0" => 16 + MAX_SLICES * 20,
                b"PAR 2.0\0RecvSlic" => 4 + MAX_SLICE,
                b"PAR 2.0\0UniFileN" => bail!("alternate PAR2 paths unsupported"),
                _ => 1024 * 1024,
            };
            ensure!(
                length - 64 <= cap as u64,
                "PAR2 packet exceeds worker budget"
            );
            body.resize((length - 64) as usize, 0);
            file.read_exact(&mut body)?;
            let hash: Id = Md5::new()
                .chain_update(&header[32..])
                .chain_update(&body)
                .finalize()
                .into();
            ensure!(hash == header[16..32], "invalid PAR2 packet checksum");
            match kind {
                b"PAR 2.0\0Main\0\0\0\0" => self.main_packet(id, &body)?,
                b"PAR 2.0\0FileDesc" => self.describe(&body)?,
                b"PAR 2.0\0IFSC\0\0\0\0" => self.checksums(&body)?,
                b"PAR 2.0\0RecvSlic" => {
                    ensure!(body.len() >= 8, "short recovery row");
                    let exponent = u32::from_le_bytes(body[..4].try_into()?);
                    ensure!(exponent < 65_535, "invalid recovery exponent");
                    let len = body.len() - 4;
                    let row = Row {
                        path: path.clone(),
                        offset: offset - len as u64,
                        len,
                        hash,
                    };
                    if let Some(previous) = self.rows.insert(exponent, row) {
                        ensure!(previous.hash == hash, "conflicting recovery row");
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn main_packet(&mut self, id: Id, body: &[u8]) -> Result<()> {
        ensure!(
            body.len() >= 12 && (body.len() - 12).is_multiple_of(16) && md5(body) == id,
            "invalid PAR2 Main packet"
        );
        let slice = u64::from_le_bytes(body[..8].try_into()?);
        let count = u32::from_le_bytes(body[8..12].try_into()?) as usize;
        ensure!(
            (4..=MAX_SLICE as u64).contains(&slice) && slice % 4 == 0,
            "invalid PAR2 slice size"
        );
        ensure!(
            count > 0 && count <= (body.len() - 12) / 16,
            "invalid PAR2 file count"
        );
        let order = body[12..]
            .as_chunks::<16>()
            .0
            .iter()
            .take(count)
            .copied()
            .collect::<Vec<Id>>();
        ensure!(
            self.order.is_empty() || (self.order == order && self.slice == slice as usize),
            "conflicting PAR2 Main packets"
        );
        self.order = order;
        self.slice = slice as usize;
        Ok(())
    }

    fn describe(&mut self, body: &[u8]) -> Result<()> {
        let desc = Par2Description::parse(body)?;
        let id = desc.id;
        let member = Member {
            name: desc.name,
            size: desc.size,
            hash: desc.fingerprint.full,
            prefix: desc.fingerprint.prefix,
            checks: Vec::new(),
        };
        if let Some(previous) = self.members.get(&id) {
            ensure!(*previous == member, "conflicting PAR2 descriptors");
        } else {
            ensure!(self.members.len() < MAX_FILES, "excessive PAR2 members");
            self.members.insert(id, member);
        }
        Ok(())
    }

    fn checksums(&mut self, body: &[u8]) -> Result<()> {
        ensure!(
            body.len() >= 16 && (body.len() - 16).is_multiple_of(20),
            "invalid PAR2 slice checksums"
        );
        let id: Id = body[..16].try_into()?;
        let checks: Vec<_> = body[16..]
            .as_chunks::<20>()
            .0
            .iter()
            .map(|part| SliceChecksum {
                md5: part[..16].try_into().unwrap(),
                crc32: u32::from_le_bytes(part[16..].try_into().unwrap()),
            })
            .collect();
        if let Some(previous) = self.checks.get(&id) {
            ensure!(*previous == checks, "conflicting PAR2 slice checksums");
        } else {
            self.checksum_count += checks.len();
            ensure!(
                self.checksum_count <= MAX_SLICES && self.checks.len() < MAX_FILES,
                "excessive PAR2 checksums"
            );
            self.checks.insert(id, checks);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Set> {
        let id = self.set_id.context("empty PAR2 set")?;
        ensure!(!self.order.is_empty(), "missing PAR2 Main packet");
        ensure!(
            self.rows.values().all(|r| r.len == self.slice),
            "incorrect recovery slice size"
        );
        let mut names = BTreeSet::new();
        let mut files = Vec::new();
        let mut count = 0;
        for key in self.order {
            let mut member = self
                .members
                .remove(&key)
                .context("missing or duplicate PAR2 descriptor")?;
            ensure!(
                names.insert(member.name.to_lowercase()),
                "ambiguous PAR2 path"
            );
            member.checks = self
                .checks
                .remove(&key)
                .context("missing PAR2 slice checksums")?;
            ensure!(
                member.size > 0
                    && member.size.div_ceil(self.slice as u64) == member.checks.len() as u64,
                "inconsistent PAR2 slice count"
            );
            count += member.checks.len();
            files.push(member);
        }
        ensure!(
            count <= MAX_SLICES && count as u64 * self.slice as u64 <= MAX_BYTES,
            "excessive PAR2 working set"
        );
        Ok(Set {
            id,
            files,
            slice: self.slice,
            count,
            rows: self.rows,
        })
    }
}

struct Set {
    id: Id,
    files: Vec<Member>,
    slice: usize,
    count: usize,
    rows: BTreeMap<u32, Row>,
}

// PAR2 hashes include zero padding. A short tail must match the exact
// unpadded length as well as both checksums before it can supply bytes.
type SliceKey = (Id, u32, usize);

#[derive(Clone, Copy)]
struct Source {
    member: usize,
    offset: u64,
}

#[derive(Default)]
struct Plan {
    // Only damaged destinations are listed. None needs a recovery row.
    changes: BTreeMap<usize, Option<Source>>,
    missing: Vec<usize>,
    // Length changes. Slice repairs in changes override the default source.
    // Pin the length expected at the destination before replacement.
    rewrites: BTreeMap<usize, Rewrite>,
}

struct Rewrite {
    source: usize,
    original_len: u64,
}

enum Condition {
    Intact,
    Damaged,
    Appended(u64),
}

fn is_parity(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".par2")
}

fn load(dir: &Path, seed: &str) -> Result<Set> {
    ensure!(
        checked_metadata(dir)?.is_dir() && safe_leaf(seed) && is_parity(seed),
        "unsafe PAR2 seed"
    );
    let mut index = Index::default();
    index.scan(dir.join(seed).into())?;
    for (i, entry) in fs::read_dir(dir)?.enumerate() {
        ensure!(i < MAX_FILES, "too many working files");
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 filename"))?;
        if name != seed && is_parity(&name) {
            ensure!(safe_leaf(&name), "unsafe PAR2 volume name");
            index.scan(entry.path().into())?;
        }
    }
    index.finish()
}

impl Member {
    fn open(&self, dir: &Path) -> Result<Option<File>> {
        self.reopen(dir, None)
    }

    fn reopen(&self, dir: &Path, original_len: Option<u64>) -> Result<Option<File>> {
        let input = regular(&dir.join(&self.name))?;
        let len = input
            .as_ref()
            .map(File::metadata)
            .transpose()?
            .map_or(0, |m| m.len());
        ensure!(
            original_len.map_or(len <= self.size, |expected| len == expected),
            "unexpected PAR2 input length"
        );
        Ok(input)
    }

    fn bytes_at(&self, i: usize, slice: usize) -> usize {
        (self.size - i as u64 * slice as u64).min(slice as u64) as usize
    }

    fn inspect(
        &self,
        mut file: Option<File>,
        block: &mut [u8],
        mut record: impl FnMut(usize, SliceKey, Option<SliceKey>),
    ) -> Result<Condition> {
        let available = file
            .as_ref()
            .map(File::metadata)
            .transpose()?
            .map_or(0, |info| info.len());
        let extra = available.saturating_sub(self.size);
        ensure!(extra <= MAX_APPENDED, "oversized PAR2 input");
        let available = available.min(self.size);
        let mut fingerprint = Par2Hasher::default();
        let mut intact = true;
        for (i, expected) in self.checks.iter().enumerate() {
            let offset = i as u64 * block.len() as u64;
            let want = (expected.md5, expected.crc32, self.bytes_at(i, block.len()));
            let n = available.saturating_sub(offset).min(block.len() as u64) as usize;
            let found = if n == 0 {
                None
            } else {
                file.as_mut()
                    .context("PAR2 input disappeared")?
                    .read_exact(&mut block[..n])?;
                fingerprint.update(&block[..n]);
                let actual = SliceHasher::checksum(&block[..n], block.len() as u64);
                Some((actual.md5, actual.crc32, n))
            };
            intact &= found == Some(want);
            record(i, want, found);
        }
        if intact {
            let fingerprint = fingerprint.finish();
            ensure!(
                fingerprint.full == self.hash && fingerprint.prefix == self.prefix,
                "PAR2 whole-file checksum mismatch"
            );
        }
        Ok(if extra != 0 {
            Condition::Appended(extra)
        } else if intact {
            Condition::Intact
        } else {
            Condition::Damaged
        })
    }
}

impl Set {
    // Index aligned locations in one pass. Only scan damaged regions of
    // this set for shifted slices if the aligned index cannot supply them.
    fn plan(&self, dir: &Path, block: &mut [u8]) -> Result<Plan> {
        let mut sources = HashMap::with_capacity(self.count);
        let mut damaged = Vec::new();
        let mut start = 0;
        let mut regions = Vec::new();
        let mut allowance = MAX_APPENDED.min(MAX_BYTES - self.count as u64 * self.slice as u64);
        let swaps = displaced::swaps(self, dir, block, &mut allowance)?;
        let mut plan = Plan {
            rewrites: swaps.rewrites,
            ..Plan::default()
        };
        for (member, file) in self.files.iter().enumerate() {
            let before = damaged.len();
            if let Some(rewrite) = plan.rewrites.get(&member) {
                // Both complete inputs were already verified against the
                // opposite descriptors. Index their real locations so they
                // can also supply matching slices to a third damaged file.
                for (i, sum) in file.checks.iter().enumerate() {
                    sources
                        .entry((sum.md5, sum.crc32, file.bytes_at(i, self.slice)))
                        .or_insert(Source {
                            member: rewrite.source,
                            offset: i as u64 * self.slice as u64,
                        });
                }
                start += file.checks.len();
                continue;
            }
            let input = regular(&dir.join(&file.name))?;
            let condition = file.inspect(input, block, |i, want, found| {
                if let Some(key) = found {
                    sources.entry(key).or_insert(Source {
                        member,
                        offset: i as u64 * self.slice as u64,
                    });
                }
                if found != Some(want) {
                    damaged.push((start + i, want));
                }
            })?;
            match condition {
                Condition::Intact => (),
                Condition::Appended(extra) => {
                    // Only aligned bytes within the declared length entered
                    // the index. Never scan the suffix for displaced slices.
                    // Missing slices still require verified sources or rows.
                    let original_len = file.size + extra;
                    ensure!(
                        damaged.len() == before || !swaps.unresolved_sizes.contains(&original_len),
                        "possible unresolved PAR2 file swap"
                    );
                    allowance = allowance
                        .checked_sub(extra)
                        .context("excessive PAR2 trailing data")?;
                    plan.rewrites.insert(
                        member,
                        Rewrite {
                            source: member,
                            original_len,
                        },
                    );
                }
                Condition::Damaged => regions.push(displaced::Region {
                    member,
                    start: (damaged[before].0 - start) as u64 * self.slice as u64,
                    end: (damaged[damaged.len() - 1].0 + 1 - start) as u64 * self.slice as u64,
                }),
            }
            ensure!(
                regions.len() + plan.rewrites.len() <= MAX_STAGED_FILES,
                "too many PAR2 repair outputs"
            );
            start += file.checks.len();
        }
        if !damaged.is_empty() {
            displaced::find(self, dir, block, &regions, &damaged, &mut sources)?;
        }
        for (index, want) in damaged {
            let source = sources.get(&want).copied();
            if source.is_none() {
                plan.missing.push(index);
            }
            plan.changes.insert(index, source);
        }
        Ok(plan)
    }

    // Count independent equations, not merely distinct exponent fields.
    // Choose an alternative row if a damaged volume leaves a singular subset.
    fn independent_rows(&self, missing: &[usize]) -> Result<Vec<u32>> {
        if missing.is_empty() || self.rows.len() < missing.len() {
            return Ok(Vec::new());
        }
        ensure!(
            missing.len() <= MAX_ROWS && missing.len() * self.slice <= MAX_ROW_BYTES,
            "PAR2 repair exceeds worker budget"
        );
        let constants = par2_input_constants(self.count);
        let mut basis: Vec<Option<Vec<u16>>> = vec![None; missing.len()];
        let mut selected = Vec::new();
        for (attempt, &exponent) in self.rows.keys().enumerate() {
            ensure!(
                attempt < 4 * MAX_ROWS,
                "PAR2 row selection exceeds worker budget"
            );
            let mut row: Vec<_> = missing
                .iter()
                .map(|&idx| gf::pow(constants[idx], exponent))
                .collect();
            for (i, pivot) in basis.iter_mut().enumerate() {
                if row[i] == 0 {
                    continue;
                }
                if let Some(pivot) = pivot {
                    let factor = row[i];
                    for j in i..row.len() {
                        row[j] ^= gf::mul(factor, pivot[j]);
                    }
                } else {
                    let inverse = gf::inv(row[i]);
                    for value in &mut row[i..] {
                        *value = gf::mul(*value, inverse);
                    }
                    *pivot = Some(row);
                    selected.push(exponent);
                    break;
                }
            }
            if selected.len() == missing.len() {
                break;
            }
        }
        Ok(selected)
    }

    fn row(&self, exponent: u32) -> Result<RecoveryBlock> {
        let row = &self.rows[&exponent];
        let mut input = regular(&row.path)?.context("missing PAR2 recovery volume")?;
        input.seek(SeekFrom::Start(row.offset))?;
        let mut data = vec![0; self.slice];
        input.read_exact(&mut data)?;
        let actual: Id = Md5::new()
            .chain_update(self.id)
            .chain_update(b"PAR 2.0\0RecvSlic")
            .chain_update(exponent.to_le_bytes())
            .chain_update(&data)
            .finalize()
            .into();
        ensure!(actual == row.hash, "changed PAR2 recovery block");
        Ok(RecoveryBlock { exponent, data })
    }

    #[cfg(unix)]
    fn file_id(meta: &fs::Metadata) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }

    fn open_staged(path: &Path, expected: Option<(u64, u64)>) -> Result<File> {
        let mut opts = File::options();
        opts.read(true).write(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "non-regular staged PAR2 output");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(meta.nlink() == 1, "linked staged PAR2 output");
            if let Some(id) = expected {
                ensure!(Self::file_id(&meta) == id, "staged PAR2 output changed");
            }
        }
        #[cfg(not(unix))]
        let _ = expected;
        Ok(file)
    }

    fn repair(&self, dir: &Path, plan: &Plan, rows: &[u32], block: &mut [u8]) -> Result<()> {
        let original_len = |index| plan.rewrites.get(&index).map(|r| r.original_len);
        let recovery = rows
            .iter()
            .map(|&e| self.row(e))
            .collect::<Result<Vec<_>>>()?;
        let mut repair = Repair::new_owning(recovery, self.slice, self.count)?;
        let mut index = 0;
        let mut staged = Vec::new();
        let mut reader = None;
        for (member_index, member) in self.files.iter().enumerate() {
            let start = index;
            let end = start + member.checks.len();
            let rewrite = plan.rewrites.get(&member_index);
            let changed = rewrite.is_some() || plan.changes.range(start..end).next().is_some();
            let mut output = changed
                .then(|| tempfile::NamedTempFile::new_in(dir))
                .transpose()?;
            for (i, expected) in member.checks.iter().enumerate() {
                let n = member.bytes_at(i, self.slice);
                let offset = i as u64 * self.slice as u64;
                let origin = plan.changes.get(&index).copied().unwrap_or(Some(Source {
                    member: rewrite.map_or(member_index, |r| r.source),
                    offset,
                }));
                if let Some(origin) = origin {
                    // Keep one input open. Re-read and verify every source
                    // before feeding it at its *destination* matrix index.
                    if !matches!(reader, Some((id, _, _)) if id == origin.member) {
                        let input = self.files[origin.member]
                            .reopen(dir, original_len(origin.member))?
                            .context("PAR2 input disappeared")?;
                        reader = Some((origin.member, input, 0));
                    }
                    let (_, input, cursor) = reader.as_mut().context("PAR2 input disappeared")?;
                    if *cursor != origin.offset {
                        input.seek(SeekFrom::Start(origin.offset))?;
                    }
                    input.read_exact(&mut block[..n])?;
                    *cursor = origin.offset + n as u64;
                    ensure!(
                        SliceHasher::checksum(&block[..n], self.slice as u64) == *expected,
                        "PAR2 input changed"
                    );
                    repair.feed(index, &block[..n])?;
                    if let Some(output) = &mut output {
                        output.write_all(&block[..n])?;
                    }
                } else if let Some(output) = &mut output {
                    output.seek(SeekFrom::Start(offset + n as u64))?;
                }
                index += 1;
            }
            if let Some(mut output) = output {
                output.flush()?;
                #[cfg(unix)]
                let id = Some(Self::file_id(&output.as_file().metadata()?));
                #[cfg(not(unix))]
                let id = None;
                staged.push((member_index, start, output.into_temp_path(), id));
            }
        }
        drop(reader);
        let solved = repair.solve(&plan.missing)?;
        drop(repair);
        for (member_index, start, path, id) in &staged {
            let member = &self.files[*member_index];
            let mut output = Self::open_staged(path, *id)?;
            for i in 0..member.checks.len() {
                if let Some(data) = solved.get(&(*start + i)) {
                    let n = member.bytes_at(i, self.slice);
                    output.seek(SeekFrom::Start(i as u64 * self.slice as u64))?;
                    output.write_all(&data[..n])?;
                }
            }
            output.flush()?;
            output.rewind()?;
            ensure!(
                matches!(
                    member.inspect(Some(output), block, |_, _, _| {})?,
                    Condition::Intact
                ),
                "PAR2 reconstruction checksum mismatch"
            );
        }
        // All outputs must verify before a single replacement in scratch.
        // The parent re-verifies the set before it publishes any files.
        for &(member_index, _, _, _) in &staged {
            self.files[member_index].reopen(dir, original_len(member_index))?;
        }
        for (member_index, _, path, _) in staged {
            let member = &self.files[member_index];
            member.reopen(dir, original_len(member_index))?;
            path.persist(dir.join(&member.name)).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

/// Exit 0 for intact or successfully repaired, 1 for repairable damage
/// (including displaced slices), 2 for insufficient data. Other errors fail closed.
pub fn run(dir: &Path, args: &[String]) -> Result<u8> {
    let [op, quiet, memory, seed] = args else {
        bail!("unsupported PAR2 command");
    };
    ensure!(
        matches!(op.as_str(), "verify" | "repair") && quiet == "-q" && memory == "-m256",
        "unsupported PAR2 command"
    );
    let set = load(dir, seed)?;
    let mut block = vec![0; set.slice];
    let plan = set.plan(dir, &mut block)?;
    if plan.changes.is_empty() && plan.rewrites.is_empty() {
        return Ok(0);
    }
    let selected = set.independent_rows(&plan.missing)?;
    if selected.len() != plan.missing.len() {
        return Ok(2);
    }
    if op == "verify" {
        return Ok(1);
    }
    // Use a bounded pool even on hosts whose CPU count exceeds the
    // container's process limit or the daemon's admission budget.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()?
        .install(|| set.repair(dir, &plan, &selected, &mut block))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn packet(set: Id, kind: &[u8; 16], mut body: Vec<u8>) -> Vec<u8> {
        body.resize(body.len().next_multiple_of(4), 0);
        let mut data = set.to_vec();
        data.extend(kind);
        data.extend(body);
        let mut packet = b"PAR2\0PKT".to_vec();
        packet.extend((32 + data.len() as u64).to_le_bytes());
        packet.extend(md5(&data));
        packet.extend(data);
        packet
    }

    const ORIGINAL: &[u8] = b"01234567abc";
    fn fixture(name: &str, slice: u64, bad_row: bool) -> Vec<u8> {
        let hash = md5(ORIGINAL);
        let mut identity = hash.to_vec();
        identity.extend((ORIGINAL.len() as u64).to_le_bytes());
        identity.extend(name.as_bytes());
        let id = md5(&identity);
        let mut main = slice.to_le_bytes().to_vec();
        main.extend(1u32.to_le_bytes());
        main.extend(id);
        let set = md5(&main);
        let mut desc = id.to_vec();
        desc.extend(hash);
        desc.extend(identity);
        let mut checks = id.to_vec();
        let mut row = [0; 8];
        for part in ORIGINAL.chunks(8) {
            let mut block = [0u8; 8];
            block[..part.len()].copy_from_slice(part);
            checks.extend(md5(&block));
            checks.extend(crc32fast::hash(&block).to_le_bytes());
            for (a, b) in row.iter_mut().zip(block) {
                *a ^= b;
            }
        }
        // Exponent zero is XOR. A valid packet checksum alone must never
        // allow an incorrect repair result to replace the input.
        row[0] ^= u8::from(bad_row);
        let mut recovery = 0u32.to_le_bytes().to_vec();
        recovery.extend(row);
        [
            packet(set, b"PAR 2.0\0IFSC\0\0\0\0", checks),
            packet(set, b"PAR 2.0\0Main\0\0\0\0", main),
            packet(set, b"PAR 2.0\0FileDesc", desc),
            packet(set, b"PAR 2.0\0RecvSlic", recovery),
        ]
        .concat()
    }

    fn args(op: &str) -> Vec<String> {
        [op, "-q", "-m256", "set.par2"].map(String::from).into()
    }

    #[test]
    fn repairs_truncated_tail_and_refuses_unverified_replacement() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let input = dir.join("sample.bin");
        let seed = dir.join("set.par2");
        fs::write(&input, &ORIGINAL[..8])?;
        fs::write(&seed, fixture("sample.bin", 8, true))?;
        assert!(run(dir, &args("repair")).is_err());
        assert_eq!(fs::read(&input)?, &ORIGINAL[..8]);
        fs::write(&seed, fixture("sample.bin", 8, false))?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(fs::read(&input)?, &ORIGINAL[..8]);
        assert_eq!(run(dir, &args("repair"))?, 0);
        assert_eq!(fs::read(&input)?, ORIGINAL);
        assert_eq!(run(dir, &args("verify"))?, 0);
        fs::remove_file(&input)?;
        fs::copy(&seed, dir.join("duplicate.vol0+1.par2"))?;
        assert_eq!(run(dir, &args("repair"))?, 2);
        assert!(!input.exists());
        Ok(())
    }

    #[test]
    fn verifies_shorter_copy_and_reconstructs_damaged_prefix_before_replacement() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let input = dir.join("sample.bin");
        fs::write(dir.join("set.par2"), fixture("sample.bin", 8, false))?;
        let mut extra = [ORIGINAL, b"trailing bytes"].concat();
        fs::write(&input, &extra)?;
        let mut old = File::open(&input)?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(fs::read(&input)?, extra);
        assert_eq!(run(dir, &args("repair"))?, 0);
        assert_eq!(run(dir, &args("verify"))?, 0);
        assert_eq!(fs::read(&input)?, ORIGINAL);
        let mut previous = vec![];
        old.read_to_end(&mut previous)?;
        assert_eq!(previous, extra);

        // A stale plan must reject new damage. A fresh verification may
        // repair the short tail, but only with a correct recovery row.
        fs::write(&input, &extra)?;
        let set = load(dir, "set.par2")?;
        let mut block = [0; 8];
        let plan = set.plan(dir, &mut block)?;
        extra[10] ^= 1;
        fs::write(&input, &extra)?;
        assert!(set.repair(dir, &plan, &[], &mut block).is_err());
        fs::write(dir.join("set.par2"), fixture("sample.bin", 8, true))?;
        assert!(run(dir, &args("repair")).is_err());
        assert_eq!(fs::read(&input)?, extra);
        fs::write(dir.join("set.par2"), fixture("sample.bin", 8, false))?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(fs::read(&input)?, extra);
        let plan = set.plan(dir, &mut block)?;
        extra.push(0);
        fs::write(&input, &extra)?;
        assert!(set.repair(dir, &plan, &[0], &mut block).is_err());
        assert_eq!(fs::read(&input)?, extra);
        assert_eq!(run(dir, &args("repair"))?, 0);
        assert_eq!(fs::read(&input)?, ORIGINAL);

        // The full first slice straddles the declared EOF. Counting it
        // would incorrectly make two broken slices repairable with one row.
        let crossing = b"xxxxxxx01234567abc";
        fs::write(&input, crossing)?;
        assert_eq!(run(dir, &args("verify"))?, 2);
        assert_eq!(run(dir, &args("repair"))?, 2);
        assert_eq!(fs::read(&input)?, crossing);

        // A sparse extension exceeds the cap without writing a large file.
        let mut file = File::create(&input)?;
        file.write_all(ORIGINAL)?;
        let over = MAX_APPENDED + ORIGINAL.len() as u64 + 1;
        file.set_len(over)?;
        assert!(run(dir, &args("repair")).is_err());
        assert_eq!(fs::metadata(&input)?.len(), over);
        Ok(())
    }

    #[test]
    fn swapped_sources_support_reuse_but_must_be_unique_and_unchanged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let a = root.join("a.bin");
        let b = root.join("b.bin");
        let c = root.join("c.bin");
        let short = b"abc";
        let long = b"0123456789abc";
        let member = |name: &str, data: &[u8]| Member {
            name: name.into(),
            size: data.len() as u64,
            hash: md5(data),
            prefix: md5(data),
            checks: data
                .chunks(8)
                .map(|s| SliceHasher::checksum(s, 8))
                .collect(),
        };
        let set = Set {
            id: [0; 16],
            files: vec![
                member("a.bin", short),
                member("b.bin", long),
                member("c.bin", long),
            ],
            slice: 8,
            count: 5,
            rows: BTreeMap::new(),
        };
        fs::write(&a, long)?;
        fs::write(&b, short)?;
        fs::write(&c, short)?;
        let mut block = [0; 8];
        // Either short input could be the partner. Never guess.
        assert!(set.plan(root, &mut block).is_err());
        fs::remove_file(&c)?;
        let plan = set.plan(root, &mut block)?;
        assert!(plan.missing.is_empty());
        // Changing the second source after verify cannot publish the first.
        fs::write(&a, b"0123456789abX")?;
        assert!(set.repair(root, &plan, &[], &mut block).is_err());
        assert_eq!(fs::read(&a)?, b"0123456789abX");
        assert_eq!(fs::read(&b)?, short);
        assert!(!c.exists());
        fs::write(&a, long)?;
        set.repair(root, &plan, &[], &mut block)?;
        assert_eq!(fs::read(a)?, short);
        assert_eq!(fs::read(b)?, long);
        assert_eq!(fs::read(c)?, long);
        Ok(())
    }

    #[test]
    fn relocated_tail_must_match_unpadded_length_and_survive_reread() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let input = dir.join("sample.bin");
        fs::write(dir.join("set.par2"), fixture("sample.bin", 8, false))?;
        // Same padded hashes as the tail, but one byte too long.
        fs::write(&input, b"abc\0")?;
        assert_eq!(run(dir, &args("repair"))?, 2);
        assert_eq!(fs::read(&input)?, b"abc\0");
        fs::write(&input, b"abc")?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        let set = load(dir, "set.par2")?;
        let mut block = [0; 8];
        let plan = set.plan(dir, &mut block)?;
        fs::write(&input, b"xyz")?;
        assert!(set.repair(dir, &plan, &[0], &mut block).is_err());
        assert_eq!(fs::read(&input)?, b"xyz");
        fs::write(&input, b"abc")?;
        assert_eq!(run(dir, &args("repair"))?, 0);
        assert_eq!(fs::read(&input)?, ORIGINAL);
        Ok(())
    }

    #[test]
    fn rejects_invalid_checksums_paths_and_allocation_claims() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let mut malformed = fixture("sample.bin", 8, false);
        malformed[16] ^= 1;
        for data in [
            malformed,
            [
                fixture("sample.bin", 8, false),
                fixture("other.bin", 8, false),
            ]
            .concat(),
            fixture("../escape", 8, false),
            fixture("sample.bin", u64::MAX - 3, false),
        ] {
            fs::write(dir.join("set.par2"), data)?;
            assert!(run(dir, &args("repair")).is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_hardlinks_and_symlinks_before_repair() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        fs::write(dir.join("set.par2"), fixture("sample.bin", 8, false))?;
        let target = dir.join("target");
        let link = dir.join("sample.bin");
        fs::write(&target, &ORIGINAL[..8])?;
        fs::hard_link(&target, &link)?;
        assert!(run(dir, &args("repair")).is_err());
        fs::remove_file(&link)?;
        symlink(&target, &link)?;
        assert!(run(dir, &args("repair")).is_err());
        assert_eq!(fs::read(target)?, &ORIGINAL[..8]);
        Ok(())
    }

    #[test]
    fn repair_stages_256_members_without_holding_all_fds_open() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut files = Vec::with_capacity(MAX_STAGED_FILES);
        let mut expected = Vec::with_capacity(MAX_STAGED_FILES);
        for i in 0..MAX_STAGED_FILES {
            let name = format!("m{i:03}.bin");
            let data = format!("payload-{i:03}").into_bytes();
            let check = SliceHasher::checksum(&data, 16);
            files.push(Member {
                name,
                size: data.len() as u64,
                hash: md5(&data),
                prefix: md5(&data),
                checks: vec![check],
            });
            expected.push(data);
        }
        // Swap each pair so all 256 members require staged reconstruction without recovery rows.
        for i in (0..MAX_STAGED_FILES).step_by(2) {
            fs::write(root.join(&files[i].name), &expected[i + 1])?;
            fs::write(root.join(&files[i + 1].name), &expected[i])?;
        }
        let set = Set {
            id: [0; 16],
            files,
            slice: 16,
            count: MAX_STAGED_FILES,
            rows: BTreeMap::new(),
        };
        let mut block = [0u8; 16];
        let plan = set.plan(root, &mut block)?;
        assert!(plan.missing.is_empty());
        assert_eq!(plan.changes.len(), MAX_STAGED_FILES);
        set.repair(root, &plan, &[], &mut block)?;
        for (i, member) in set.files.iter().enumerate() {
            assert_eq!(fs::read(root.join(&member.name))?, expected[i]);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires the par2cmdline reference executable"]
    fn real_par2cmdline_recovers_displaced_slices_across_members_and_byte_offsets() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let reference = std::env::var_os("PAR2_BIN").unwrap_or_else(|| "par2".into());
        let a = dir.join("alpha.bin");
        let b = dir.join("beta.bin");
        let alpha = [&[1; 1024][..], &[2; 1024], &[3; 1024], &[4; 57]].concat();
        let beta = [[5; 1024], [6; 1024]].concat();
        fs::write(&a, &alpha)?;
        fs::write(&b, &beta)?;
        ensure!(
            Command::new(&reference)
                .args([
                    "create",
                    "-q",
                    "-s1024",
                    "-c1",
                    "set.par2",
                    "alpha.bin",
                    "beta.bin"
                ])
                .current_dir(dir)
                .status()?
                .success(),
            "reference fixture creation failed"
        );
        let check = || -> Result<()> {
            assert_eq!(fs::read(&a)?, alpha);
            assert_eq!(fs::read(&b)?, beta);
            ensure!(
                Command::new(&reference)
                    .args(["verify", "-q", "set.par2"])
                    .current_dir(dir)
                    .status()?
                    .success(),
                "reference re-verification failed"
            );
            Ok(())
        };
        let volume = fs::read_dir(dir)?
            .filter_map(|entry| entry.ok())
            .find(|entry| entry.file_name().to_string_lossy().contains(".vol"))
            .context("missing reference volume")?
            .path();
        let hidden = dir.join("unused.bin");
        fs::rename(&volume, &hidden)?;
        assert!(load(dir, "set.par2")?.rows.is_empty());
        // Exchange entire unequal files, including a short final slice.
        // No recovery data is available and verification is read-only.
        fs::write(&a, &beta)?;
        fs::write(&b, &alpha)?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(fs::read(&a)?, beta);
        assert_eq!(fs::read(&b)?, alpha);
        assert_eq!(run(dir, &args("repair"))?, 0);
        check()?;
        // Cross-file swap and a second in-file swap with no recovery rows.
        let mut moved_a = alpha.clone();
        let mut moved_b = beta.clone();
        moved_a[..1024].swap_with_slice(&mut moved_b[1024..]);
        moved_a[1024..3072].rotate_left(1024);
        fs::write(&a, &moved_a)?;
        fs::write(&b, &moved_b)?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(fs::read(&a)?, moved_a);
        assert_eq!(fs::read(&b)?, moved_b);
        assert_eq!(run(dir, &args("repair"))?, 0);
        check()?;
        // One deletion displaces a full block and the 57-byte final tail.
        let short = [&alpha[..1024], &alpha[2048..]].concat();
        fs::write(&a, &short)?;
        assert_eq!(run(dir, &args("verify"))?, 2);
        assert_eq!(run(dir, &args("repair"))?, 2);
        assert_eq!(fs::read(&a)?, short);
        fs::rename(&hidden, &volume)?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(fs::read(&a)?, short);
        assert_eq!(run(dir, &args("repair"))?, 0);
        check()?;
        // Deleting 37 bytes in block one shifts the entire remaining
        // suffix, including the short final slice, away from block edges.
        let deleted = [&alpha[..350], &alpha[387..]].concat();
        // A rotation keeps the file length unchanged. Only the rolling
        // search can locate the two complete interior slices in this case.
        let mut rotated = alpha.clone();
        rotated[..3072].rotate_left(117);
        for displaced in [deleted, rotated] {
            fs::write(&a, &displaced)?;
            assert_eq!(run(dir, &args("verify"))?, 1);
            assert_eq!(fs::read(&a)?, displaced);
            assert_eq!(run(dir, &args("repair"))?, 0);
            check()?;
        }
        let oversized = [&[1], alpha.as_slice()].concat();
        fs::write(&a, &oversized)?;
        // With the suffix excluded, one row cannot restore this insertion.
        assert_eq!(run(dir, &args("verify"))?, 2);
        assert_eq!(run(dir, &args("repair"))?, 2);
        assert_eq!(fs::read(&a)?, oversized);
        Ok(())
    }

    #[test]
    #[ignore = "requires the par2cmdline reference executable"]
    fn real_par2cmdline() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let reference = std::env::var_os("PAR2_BIN").unwrap_or_else(|| "par2".into());
        let a: Vec<u8> = (0..=255).cycle().take(20_001).collect();
        let b = b"independent short file";
        fs::write(dir.join("alpha.bin"), &a)?;
        fs::write(dir.join("beta.bin"), b)?;
        ensure!(
            Command::new(&reference)
                .args([
                    "create",
                    "-q",
                    "-s1024",
                    "-c3",
                    "set.par2",
                    "alpha.bin",
                    "beta.bin"
                ])
                .current_dir(dir)
                .status()?
                .success(),
            "reference fixture creation failed"
        );
        assert_eq!(run(dir, &args("verify"))?, 0);
        let mut corrupt = a.clone();
        corrupt[1024] ^= 1;
        corrupt[19_999] ^= 1;
        fs::write(dir.join("alpha.bin"), &corrupt)?;
        fs::remove_file(dir.join("beta.bin"))?;
        assert_eq!(run(dir, &args("verify"))?, 1);
        assert_eq!(run(dir, &args("repair"))?, 0);
        assert_eq!(fs::read(dir.join("alpha.bin"))?, a);
        assert_eq!(fs::read(dir.join("beta.bin"))?, b);
        ensure!(
            Command::new(reference)
                .args(["verify", "-q", "set.par2"])
                .current_dir(dir)
                .status()?
                .success(),
            "reference re-verification failed"
        );
        Ok(())
    }
}
