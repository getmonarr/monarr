//! Native process operations used by supervisors and media workers.
#[cfg(unix)]
use rustix::process::{self, Pid, Signal};

#[cfg(unix)]
fn pid(id: u32) -> Option<Pid> {
    Pid::from_raw(i32::try_from(id).ok()?)
}

/// Only for children started with process_group(0), before the leader is reaped.
#[cfg(unix)]
pub fn kill_child_group(id: u32) {
    if let Some(group) = pid(id).filter(|_| id > 1) {
        let _ = process::kill_process_group(group, Signal::KILL);
    }
}

#[cfg(unix)]
pub fn terminate_managed_process(id: u32) -> std::io::Result<()> {
    let target = pid(id)
        .filter(|_| id > 1)
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    Ok(process::kill_process(target, Signal::TERM)?)
}

#[cfg(unix)]
pub fn is_alive(id: u32) -> bool {
    pid(id).is_some_and(|p| {
        matches!(
            process::test_kill_process(p),
            Ok(()) | Err(rustix::io::Errno::PERM)
        )
    })
}

#[cfg(not(target_os = "linux"))]
pub fn rss_bytes() -> Option<u64> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let pid = Pid::from_u32(std::process::id());
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    Some(system.process(pid)?.memory())
}

/// Preserve argv boundaries, including spaces in profile directories.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn find_by_argument(id: Option<u32>, marker: &str) -> Option<u32> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let ids = id.map(|n| [Pid::from_u32(n)]);
    let targets = match &ids {
        Some(ids) => ProcessesToUpdate::Some(ids),
        None => ProcessesToUpdate::All,
    };
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        targets,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    system.processes().iter().find_map(|(pid, process)| {
        let argv = process.cmd();
        let name = std::path::Path::new(argv.first()?).file_name()?;
        (pid.as_u32() > 1 && name != "setsid" && argv.iter().any(|arg| arg == marker))
            .then_some(pid.as_u32())
    })
}
