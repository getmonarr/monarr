//! Pin the private writer directory and, optionally, a separate read-only
//! source of approved daily epochs. No member gets to choose a filename.
use monarr_swarm::renewal::issuance::EpochPin;
use rustix::fs::{open, openat, renameat, unlinkat, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_NONCES: usize = 512;
const JOURNAL: &str = "nonces.json";
const JOURNAL_LIMIT: usize = 65536;
const ROUND: &str = "epoch-round.json";
const ROUND_LIMIT: usize = 2 * 1024 * 1024;
const DAY_LIMIT: usize = 256 * 1024;

#[cfg(test)]
mod tests;

fn denied() -> io::Error {
    io::Error::other("renewal delivery held")
}

pub struct Directory {
    dir: File,
    daily: Option<File>,
    uid: u32,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    last: i64,
    nonces: BTreeMap<Uuid, i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch: Option<EpochPin>,
}

impl Directory {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_daily(path, None)
    }

    pub fn open_with_daily(path: &Path, daily: Option<&Path>) -> io::Result<Self> {
        let uid = tokio::net::UnixStream::pair()?.0.peer_cred()?.uid();
        let dir = Self::pin(path, uid)?;
        // Single writer across relay restarts. A shared daily source can
        // already be locked by its publisher and is never opened for writing.
        dir.try_lock().map_err(|_| denied())?;
        let daily = daily.map(|path| Self::pin(path, uid)).transpose()?;
        if let Some(source) = &daily {
            let a = dir.metadata()?;
            let b = source.metadata()?;
            if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
                return Err(denied());
            }
        }
        Ok(Self { dir, daily, uid })
    }

    fn pin(path: &Path, uid: u32) -> io::Result<File> {
        let dir = File::from(open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY,
            Mode::empty(),
        )?);
        Self::check_dir(&dir, uid)?;
        Ok(dir)
    }

    fn check_dir(dir: &File, uid: u32) -> io::Result<()> {
        let meta = dir.metadata()?;
        if meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
            return Err(denied());
        }
        Ok(())
    }

    pub fn read(&self, name: &'static str, cap: usize) -> io::Result<Zeroizing<Vec<u8>>> {
        self.read_named(&self.dir, name, cap)
    }

    pub(super) fn shared_day(&self) -> bool {
        self.daily.is_some()
    }

    // Only a UTC day computed by the local service can become a filename.
    pub(super) fn epoch(&self, day: u64) -> io::Result<Zeroizing<Vec<u8>>> {
        let source = self.daily.as_ref().unwrap_or(&self.dir);
        self.read_named(source, &format!("epoch-{day}.json"), DAY_LIMIT)
    }

    fn checked_file(&self, dir: &File, name: &str, cap: usize) -> io::Result<(File, Metadata)> {
        Self::check_dir(dir, self.uid)?;
        let file = File::from(openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != self.uid
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o600
            || meta.len() == 0
            || meta.len() > cap as u64
        {
            return Err(denied());
        }
        Ok((file, meta))
    }

    fn read_named(&self, dir: &File, name: &str, cap: usize) -> io::Result<Zeroizing<Vec<u8>>> {
        let (file, meta) = self.checked_file(dir, name, cap)?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(meta.len() + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != meta.len() {
            return Err(denied());
        }
        Ok(bytes)
    }

    fn journal(&self) -> io::Result<Journal> {
        serde_json::from_slice(&self.read(JOURNAL, JOURNAL_LIMIT)?).map_err(|_| denied())
    }

    pub fn init_journal(&self) -> io::Result<()> {
        match self.journal() {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.save(&Journal::default()),
            Err(e) => Err(e),
        }
    }

    // Serialized by the service's mutex, including across simultaneous requests.
    pub fn reserve(&self, nonce: Uuid, now: i64) -> io::Result<()> {
        self.reserve_at(nonce, now, None)
    }

    pub fn reserve_poll(&self, nonce: Uuid, now: i64) -> io::Result<()> {
        self.reserve_at(nonce, now, self.journal()?.epoch)
    }

    pub fn reserve_at(&self, nonce: Uuid, now: i64, epoch: Option<EpochPin>) -> io::Result<()> {
        let mut journal = self.journal()?;
        if let Some(old) = &journal.epoch {
            if !epoch.as_ref().is_some_and(|new| old.accepts(new)) {
                return Err(denied());
            }
        }
        journal.epoch = epoch;
        if now < journal.last {
            return Err(denied());
        }
        // The signed timestamp can be 60 seconds ahead or behind the relay.
        journal
            .nonces
            .retain(|_, at| now.saturating_sub(*at) <= 120);
        if journal.nonces.len() >= MAX_NONCES || journal.nonces.insert(nonce, now).is_some() {
            return Err(denied());
        }
        journal.last = now;
        self.save(&journal)
    }

    fn save(&self, journal: &Journal) -> io::Result<()> {
        let bytes = serde_json::to_vec(journal).map_err(|_| denied())?;
        self.replace(JOURNAL, &bytes, JOURNAL_LIMIT, || Some(()))
    }

    pub(super) fn save_round(&self, bytes: &[u8]) -> io::Result<()> {
        if self.shared_day() {
            return Err(denied());
        }
        self.replace(ROUND, bytes, ROUND_LIMIT, || Some(()))
    }

    #[cfg(test)]
    pub(super) fn publish_day(&self, day: u64, bytes: &[u8]) -> io::Result<()> {
        self.publish_checked(day, bytes, || Some(()))
    }

    // The publisher verifies the signed document and monotonic revision
    // under its single-writer mutex, then checks current authority again
    // after staging the file, immediately before publication.
    pub(super) fn publish_checked(
        &self,
        day: u64,
        bytes: &[u8],
        check: impl FnOnce() -> Option<()>,
    ) -> io::Result<()> {
        if self.shared_day() {
            return Err(denied());
        }
        self.replace(&format!("epoch-{day}.json"), bytes, DAY_LIMIT, check)
    }

    fn existing(&self, name: &str, cap: usize) -> io::Result<Option<(u64, u64, u64)>> {
        match self.checked_file(&self.dir, name, cap) {
            Ok((_, m)) => Ok(Some((m.dev(), m.ino(), m.len()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    // Preserve the last complete document until the replacement is durable.
    // Refuse to overwrite an unsafe target, including one substituted during
    // the write. Only this process may write to the locked directory.
    fn replace(
        &self,
        target: &str,
        bytes: &[u8],
        cap: usize,
        check: impl FnOnce() -> Option<()>,
    ) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > cap {
            return Err(denied());
        }
        let prior = self.existing(target, cap)?;
        let name = format!(".renewal-{}", Uuid::new_v4());
        let mut file = File::from(openat(
            &self.dir,
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            check().ok_or_else(denied)?;
            let m = file.metadata()?;
            if self.existing(&name, cap)? != Some((m.dev(), m.ino(), bytes.len() as u64))
                || self.existing(target, cap)? != prior
            {
                return Err(denied());
            }
            #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
            if prior.is_none() {
                use rustix::fs::{renameat_with, RenameFlags};
                renameat_with(
                    &self.dir,
                    name.as_str(),
                    &self.dir,
                    target,
                    RenameFlags::NOREPLACE,
                )?;
                return self.dir.sync_all();
            }
            renameat(&self.dir, name.as_str(), &self.dir, target)?;
            self.dir.sync_all()
        })();
        if result.is_err() {
            let _ = unlinkat(&self.dir, name.as_str(), AtFlags::empty());
        }
        result
    }
}
