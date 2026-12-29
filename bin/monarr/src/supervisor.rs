//! Run before Tokio starts. Only namespace PID 1 owns all orphaned children.
use anyhow::Result;
use nix::sys::{
    signal::{kill, Signal},
    wait::{waitpid, WaitPidFlag, WaitStatus},
};
use nix::unistd::Pid;
use signal_hook::{consts::signal::*, iterator::Signals};
use std::process::Command;

pub fn run() -> Result<i32> {
    let mut signals = Signals::new([
        SIGCHLD, SIGINT, SIGTERM, SIGQUIT, SIGHUP, SIGUSR1, SIGUSR2, SIGWINCH, SIGCONT,
    ])?;
    let child = Command::new(std::env::current_exe()?)
        .args(std::env::args_os().skip(1))
        .spawn()?;
    let main = Pid::from_raw(child.id() as i32);
    for signal in signals.forever() {
        if signal != SIGCHLD {
            match kill(main, Signal::try_from(signal)?) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => (),
                Err(e) => return Err(e.into()),
            }
        }
        // Standard signals coalesce. Drain all waitable children on each wake.
        loop {
            match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(pid, code)) if pid == main => return Ok(code),
                Ok(WaitStatus::Signaled(pid, sig, _)) if pid == main => return Ok(128 + sig as i32),
                Ok(WaitStatus::StillAlive) => break,
                Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    anyhow::bail!("container supervisor signal stream closed")
}
