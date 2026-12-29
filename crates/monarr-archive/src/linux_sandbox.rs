//! Linux archive-only policy, installed by a single-threaded disposable child
//! before it reads any decoder input. Never apply this to the daemon or hooks.
use anyhow::{ensure, Result};
use landlock::{
    Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, ABI,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

/// Landlock filters future opens. Refuse inherited handles other than the
/// parent's three pipes/null devices. The directory iterator has closed its
/// own fd by the time the collected paths are checked.
fn check_process(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    ensure!(
        fs::read_dir("/proc/self/task")?.count() == 1,
        "archive sandbox requires a single thread"
    );
    let handles = fs::read_dir("/proc/self/fd")?
        .take(5)
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    for path in handles {
        let fd: u32 = path
            .file_name()
            .and_then(|p| p.to_str())
            .unwrap_or("")
            .parse()?;
        if fd <= 2 {
            let info = path.metadata()?;
            ensure!(
                info.file_type().is_fifo()
                    || (info.file_type().is_char_device()
                        && info.rdev() == fs::metadata("/dev/null")?.rdev()),
                "expected private worker pipes or null devices"
            );
        } else {
            ensure!(
                path.symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                "unexpected inherited worker handle"
            );
        }
    }
    // A hard link into the job would turn an allowed path into access to
    // someone else's data. Reject it before the policy starts or a file opens.
    let uid = dir.symlink_metadata()?.uid();
    for (index, entry) in fs::read_dir(dir)?.enumerate() {
        ensure!(index < crate::stream::MAX_ENTRIES, "too many staged files");
        let meta = entry?.path().symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.uid() == uid,
            "non-private archive input"
        );
    }
    Ok(())
}

/// The dedicated worker already runs inside an isolated container. A single
/// ABI 3 right distinguishes older kernels before installing any policy.
/// Once selected, all setup errors are terminal, including seccomp denial.
pub(super) fn sidecar_supported() -> Result<bool> {
    use landlock::{
        AccessError, CompatError, HandleAccessError, HandleAccessesError, RulesetError,
    };
    match Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::Truncate)
    {
        Ok(_) => Ok(true),
        Err(RulesetError::HandleAccesses(HandleAccessesError::Fs(HandleAccessError::Compat(
            CompatError::Access(AccessError::Incompatible { .. }),
        )))) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn restrict(dir: &Path, repair: bool) -> Result<()> {
    check_process(dir)?;
    let filter = policy(repair)?;
    let mut access = AccessFs::ReadDir | AccessFs::ReadFile;
    if repair {
        access |=
            AccessFs::MakeReg | AccessFs::RemoveFile | AccessFs::WriteFile | AccessFs::Truncate;
    }
    // ABI 3 is the minimum that restricts truncation. No compatibility
    // downgrade, no execute or cross-directory refer rights, no other root.
    let result = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V3))?
        .create()?
        .add_rule(PathBeneath::new(PathFd::new(dir)?, access))?
        .restrict_self()?;
    ensure!(
        result.ruleset == RulesetStatus::FullyEnforced && result.no_new_privs,
        "archive filesystem confinement unavailable"
    );
    seccompiler::apply_filter(&filter)?;
    Ok(())
}

/// Deny by default, including sockets, exec, ptrace, signals to other
/// processes, mounts, chmod/chown, io_uring and all namespace operations.
fn policy(repair: bool) -> Result<BpfProgram> {
    use libc::*;
    let mut calls: BTreeMap<i64, Vec<SeccompRule>> = [
        SYS_read,
        SYS_readv,
        SYS_pread64,
        SYS_write,
        SYS_writev,
        SYS_pwrite64,
        SYS_close,
        SYS_lseek,
        SYS_getdents64,
        SYS_fstat,
        SYS_getcwd,
        SYS_mmap,
        SYS_munmap,
        SYS_mremap,
        SYS_mprotect,
        SYS_madvise,
        SYS_brk,
        SYS_getrandom,
        SYS_futex,
        SYS_sched_yield,
        SYS_rt_sigaction,
        SYS_rt_sigprocmask,
        SYS_rt_sigreturn,
        SYS_sigaltstack,
        SYS_getpid,
        SYS_gettid,
        SYS_getuid,
        SYS_geteuid,
        SYS_getgid,
        SYS_getegid,
        SYS_clock_gettime,
        SYS_gettimeofday,
        SYS_nanosleep,
        SYS_clock_nanosleep,
        SYS_exit,
        SYS_exit_group,
    ]
    .into_iter()
    .map(|sys| (sys, Vec::new()))
    .collect();
    // Path-based stat and O_PATH do not check Landlock read permission.
    // Only metadata on a descriptor opened with real access is permitted.
    for (sys, argument) in [
        (SYS_openat, 2),
        #[cfg(target_arch = "x86_64")]
        (SYS_open, 1),
    ] {
        calls.insert(
            sys,
            vec![SeccompRule::new(vec![SeccompCondition::new(
                argument,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(O_PATH as u64),
                0,
            )?])?],
        );
    }
    if repair {
        for sys in [
            SYS_renameat2,
            SYS_unlinkat,
            SYS_ftruncate,
            SYS_fsync,
            SYS_fdatasync,
            SYS_set_robust_list,
            SYS_rseq,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            SYS_renameat,
            #[cfg(target_arch = "x86_64")]
            SYS_rename,
            #[cfg(target_arch = "x86_64")]
            SYS_unlink,
        ] {
            calls.insert(sys, Vec::new());
        }
        // PAR2 uses a single Rayon thread. Permit only pthread-style clone
        // sharing this process and policy. ENOSYS for clone3 makes glibc
        // use clone, whose flags seccomp can inspect.
        let required = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
        let optional = CLONE_SYSVSEM
            | CLONE_SETTLS
            | CLONE_PARENT_SETTID
            | CLONE_CHILD_CLEARTID
            | CLONE_CHILD_SETTID
            | CLONE_DETACHED;
        calls.insert(
            SYS_clone,
            vec![SeccompRule::new(vec![SeccompCondition::new(
                0,
                SeccompCmpArgLen::Qword,
                SeccompCmpOp::MaskedEq(!(optional as u64)),
                required as u64,
            )?])?],
        );
    }
    let arch = std::env::consts::ARCH.try_into()?;
    Ok(SeccompFilter::new(
        calls,
        SeccompAction::Errno(ENOSYS as u32),
        SeccompAction::Allow,
        arch,
    )?
    .try_into()?)
}

/// Invoked in a disposable probe directory. Require real positive and negative
/// checks for both read-only verification and the write-enabled repair policy.
pub(super) fn probe(dir: &Path, repair: bool) -> Result<()> {
    use std::os::unix::net::UnixDatagram;
    let input = dir.join("probe");
    fs::File::create_new(&input)?.write_all(b"check")?;
    fs::File::open("/proc/self/status")?;
    restrict(dir, repair)?;
    ensure!(
        fs::File::open(&input)?.metadata()?.len() == 5,
        "invalid staged metadata"
    );
    ensure!(
        fs::metadata("/proc/self/status").is_err(),
        "archive sandbox allowed outside metadata"
    );
    ensure!(
        fs::read_dir(dir)?.next().transpose()?.is_some(),
        "cannot list staged files"
    );
    ensure!(fs::read(&input)? == b"check", "cannot read staged input");
    use std::os::unix::fs::OpenOptionsExt;
    ensure!(
        fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open("/proc/self/status")
            .is_err(),
        "archive sandbox allowed an outside handle"
    );
    ensure!(
        fs::File::open("/proc/self/status")
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied),
        "archive sandbox allowed an outside read"
    );
    ensure!(
        UnixDatagram::unbound().is_err_and(|e| e.raw_os_error() == Some(libc::ENOSYS)),
        "archive sandbox allowed a socket"
    );
    if repair {
        let target = dir.join("replacement");
        std::thread::Builder::new()
            .spawn(move || {
                fs::File::create_new(&target)?.write_all(b"repaired")?;
                fs::rename(&target, &input)
            })?
            .join()
            .map_err(|_| anyhow::anyhow!("repair thread unavailable"))??;
    } else {
        ensure!(
            fs::File::options()
                .write(true)
                .open(&input)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied),
            "read-only archive sandbox allowed writes"
        );
    }
    Ok(())
}
