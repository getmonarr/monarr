//! One operator-selected assignment only. A ready marker is permission to
//! try that exact, already verified job. It supplies neither an address nor
//! signing authority, and can never repair a previous attempt.
use super::{control, files, held, read, run, Plan};
use crate::local;
use chrono::{DateTime, Utc};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::{strict_swarm_bt_config, validate_swarm_metainfo, SwarmConfig, SwarmPaths};
use serde_json::Value;
use std::{
    fs::{self, File, Metadata},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant},
};
use tokio::signal::unix::{signal, SignalKind};

const POLL: Duration = Duration::from_millis(100);

pub async fn scheduled(dir: &Path, id: &str, wait_ready_seconds: u64) -> io::Result<Value> {
    if !(1..=300).contains(&wait_ready_seconds) || !control::valid_id(id) {
        return Err(held());
    }
    let wait = Instant::now() + Duration::from_secs(wait_ready_seconds);
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        biased;
        _ = term.recv() => Err(held()),
        _ = interrupt.recv() => Err(held()),
        result = armed(dir, id, wait) => result,
    }
}

async fn armed(dir: &Path, id: &str, wait: Instant) -> io::Result<Value> {
    let dir = files::directory(dir)?;
    let pins = Inputs::pin(&dir, id)?;
    let plan = Plan::load(&dir, id)?;
    let job = &plan.job.payload;
    // Both the one-use responder and a strict review require a signed
    // manifest commitment. Never consume a scheduled job without one.
    if job.manifest_sha256.is_none() {
        return Err(held());
    }
    let cfg = strict_swarm_bt_config(&SwarmPaths::new(dir.clone()), &SwarmConfig::default());
    let meta = validate_swarm_metainfo(&plan.metainfo, &cfg).map_err(|_| held())?;
    job.probe().validate_metainfo(&meta).map_err(|_| held())?;
    drop(meta);
    let window = Window::new(wait, job.issued_at, job.expires_at)?;
    let ready = pins.wait(&dir, id, &plan.job_digest, window).await?;
    // Let queued termination win before the one-use claim. There is no
    // background task left to retry or connect after cancellation.
    tokio::task::yield_now().await;
    ready.check(&dir, &plan.job_digest, true)?;
    run(&dir, plan, true, Some(&ready)).await
}

struct Window {
    wait: Instant,
    end: Instant,
    from: i64,
    until: i64,
}

impl Window {
    fn new(wait: Instant, from: i64, until: i64) -> io::Result<Self> {
        let start = Instant::now();
        let expires = DateTime::from_timestamp(until, 0).ok_or_else(held)?;
        let remaining = (expires - Utc::now()).to_std().map_err(|_| held())?;
        Ok(Self {
            wait,
            end: start.checked_add(remaining).ok_or_else(held)?,
            from,
            until,
        })
    }

    fn check(&self, before_dial: bool) -> io::Result<()> {
        let now = Instant::now();
        if (before_dial && now >= self.wait)
            || now >= self.end
            || !(self.from..self.until).contains(&Utc::now().timestamp())
        {
            return Err(held());
        }
        Ok(())
    }
}

// Hold the descriptors to prevent inode reuse. Revalidate path identity and
// change times even on byte-identical replacements. Full signature and digest
// validation still runs before claim, dial and publication in run().
struct Input {
    name: String,
    handle: File,
    initial: Metadata,
}

impl Input {
    fn open(dir: &Path, name: String) -> io::Result<Self> {
        let path = dir.join(&name);
        guard_legacy_path(&path)?;
        let handle = File::options()
            .read(true)
            .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as _)
            .open(&path)?;
        let initial = handle.metadata()?;
        if !initial.is_file()
            || initial.nlink() != 1
            || initial.uid() != local::uid()?
            || initial.mode() & 0o077 != 0
        {
            return Err(held());
        }
        Ok(Self {
            name,
            handle,
            initial,
        })
    }

    fn check(&self, dir: &Path) -> io::Result<()> {
        let original = &self.initial;
        for current in [
            self.handle.metadata()?,
            fs::symlink_metadata(dir.join(&self.name))?,
        ] {
            if current.dev() != original.dev()
                || current.ino() != original.ino()
                || current.mode() != original.mode()
                || current.uid() != original.uid()
                || current.nlink() != 1
                || current.len() != original.len()
                || current.ctime() != original.ctime()
                || current.ctime_nsec() != original.ctime_nsec()
                || current.mtime() != original.mtime()
                || current.mtime_nsec() != original.mtime_nsec()
            {
                return Err(held());
            }
        }
        Ok(())
    }
}

struct Inputs {
    directory: File,
    files: Vec<Input>,
}

impl Inputs {
    fn pin(dir: &Path, id: &str) -> io::Result<Self> {
        let directory = File::options()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW).bits() as _,
            )
            .open(dir)?;
        let names = [
            "observer.pk8",
            "witness.pk8",
            "public.json",
            "trust.json",
            "standing.scap",
            "epoch.key",
            "metainfo.torrent",
        ];
        let mut files = names
            .into_iter()
            .map(|name| Input::open(dir, name.to_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        files.push(Input::open(dir, format!("job-{id}.json"))?);
        // Never reinterpret a claimed job as fresh if a marker disappears
        // during the wait. An incomplete result remains terminal.
        let claim = format!("claim-{id}.sha256");
        let check = format!("check-{id}.json");
        let receipt = format!("receipt-{id}.json");
        let archive = super::snapshot::filename(id);
        match fs::symlink_metadata(dir.join(&claim)) {
            Ok(_) => {
                for name in [claim, check, receipt, archive] {
                    files.push(Input::open(dir, name)?);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                for name in [check, receipt, archive] {
                    if !fs::symlink_metadata(dir.join(name))
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    {
                        return Err(held());
                    }
                }
            }
            Err(error) => return Err(error),
        }
        let inputs = Self { directory, files };
        inputs.check(dir)?;
        Ok(inputs)
    }

    fn check(&self, dir: &Path) -> io::Result<()> {
        files::directory(dir)?;
        let pinned = self.directory.metadata()?;
        let current = fs::symlink_metadata(dir)?;
        if current.dev() != pinned.dev() || current.ino() != pinned.ino() {
            return Err(held());
        }
        for file in &self.files {
            file.check(dir)?;
        }
        Ok(())
    }

    async fn wait(self, dir: &Path, id: &str, digest: &str, window: Window) -> io::Result<Ready> {
        let name = format!("ready-{id}.sha256");
        loop {
            self.check(dir)?;
            window.check(true)?;
            match fs::symlink_metadata(dir.join(&name)) {
                Ok(_) => {
                    let marker = Input::open(dir, name)?;
                    let ready = Ready {
                        inputs: self,
                        marker,
                        window,
                    };
                    ready.check(dir, digest, true)?;
                    return Ok(ready);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let deadline = window.wait.min(window.end);
            tokio::time::sleep_until(deadline.min(Instant::now() + POLL).into()).await;
        }
    }
}

pub(super) struct Ready {
    inputs: Inputs,
    marker: Input,
    window: Window,
}

impl Ready {
    pub(super) fn check(&self, dir: &Path, digest: &str, before_dial: bool) -> io::Result<()> {
        self.inputs.check(dir)?;
        self.marker.check(dir)?;
        if read(dir, &self.marker.name, 64)?.as_slice() != digest.as_bytes() {
            return Err(held());
        }
        self.marker.check(dir)?;
        self.window.check(before_dial)
    }
}

#[cfg(test)]
mod tests;
