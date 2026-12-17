use crate::completion_hook::{run, run_classified, valid_config, HookRunError};
use monarr_core::config::{UsenetCompletionHookConfig, UsenetProcessingConfig};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn hook_cfg(executable: PathBuf, sha256: String, timeout_ms: u64) -> UsenetCompletionHookConfig {
    UsenetCompletionHookConfig {
        executable,
        sha256,
        timeout_ms,
    }
}

#[allow(dead_code)]
fn sha256_file_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("read executable bytes for sha256");
    hex::encode(Sha256::digest(&bytes))
}

#[allow(dead_code)]
fn first_regular_file(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().find_map(|raw| {
        let path = Path::new(raw);
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.file_type().is_file() && !meta.file_type().is_symlink()).then(|| path.to_path_buf())
    })
}

#[allow(dead_code)]
fn isolation_tests_required() -> bool {
    std::env::var_os("MONARR_TEST_HOOK_ISOLATION").as_deref() == Some(std::ffi::OsStr::new("1"))
}

#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn linux_sandbox_gate(
    has_bwrap: bool,
    isolation_required: bool,
) -> std::result::Result<bool, &'static str> {
    if has_bwrap {
        Ok(true)
    } else if isolation_required {
        Err("/usr/bin/bwrap must exist when MONARR_TEST_HOOK_ISOLATION=1")
    } else {
        Ok(false)
    }
}

#[allow(dead_code)]
fn sandbox_ready() -> bool {
    #[cfg(target_os = "macos")]
    {
        Path::new("/usr/bin/sandbox-exec").is_file()
    }
    #[cfg(target_os = "linux")]
    {
        Path::new("/usr/bin/bwrap").is_file()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

#[allow(dead_code)]
fn require_sandbox_or_skip_linux() -> bool {
    #[cfg(target_os = "macos")]
    {
        assert!(sandbox_ready(), "/usr/bin/sandbox-exec must exist on macOS");
        true
    }
    #[cfg(target_os = "linux")]
    {
        match linux_sandbox_gate(sandbox_ready(), isolation_tests_required()) {
            Ok(true) => true,
            Ok(false) => {
                eprintln!(
                    "skipping Linux completion hook sandbox test: /usr/bin/bwrap not installed"
                );
                false
            }
            Err(msg) => panic!("{msg}"),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(dead_code)]
fn c_byte_array_literal(path: &Path) -> String {
    use std::fmt::Write as _;
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    assert!(
        !bytes.is_empty() && !bytes.contains(&0),
        "canary directory path must be non-empty and NUL-free"
    );
    let mut out = String::new();
    for &b in bytes {
        write!(out, "0x{b:02x}, ").expect("format byte");
    }
    out.push_str("0x00");
    out
}

#[test]
fn valid_config_checks_path_sha256_and_timeout_bounds() {
    let valid_sha = "0123456789abcdef".repeat(4);
    assert!(valid_config(&hook_cfg(
        PathBuf::from("/usr/bin/true"),
        valid_sha.clone(),
        10
    )));
    assert!(valid_config(&hook_cfg(
        PathBuf::from("/usr/bin/true"),
        valid_sha.clone(),
        30_000
    )));

    // Relative, PATH-only, and empty executable paths must be rejected.
    for bad_path in ["true", "./true", "bin/true", ""] {
        assert!(
            !valid_config(&hook_cfg(PathBuf::from(bad_path), valid_sha.clone(), 1_000)),
            "expected invalid path {bad_path:?}"
        );
    }

    // SHA-256 must be exactly 64 lowercase hex characters.
    let short_sha = "a".repeat(63);
    let long_sha = "a".repeat(65);
    let upper_sha = "A".repeat(64);
    let non_hex_sha = format!("{}g", "a".repeat(63));
    for bad_sha in ["", &short_sha, &long_sha, &upper_sha, &non_hex_sha] {
        assert!(
            !valid_config(&hook_cfg(
                PathBuf::from("/usr/bin/true"),
                bad_sha.to_string(),
                1_000
            )),
            "expected invalid sha256 {bad_sha:?}"
        );
    }

    // Timeout must stay within 10..=30_000 ms.
    for bad_timeout in [0, 9, 30_001, u64::MAX] {
        assert!(
            !valid_config(&hook_cfg(
                PathBuf::from("/usr/bin/true"),
                valid_sha.clone(),
                bad_timeout
            )),
            "expected invalid timeout {bad_timeout}"
        );
    }
}

#[test]
fn completion_hook_config_serde_and_default_contract() {
    let processing = UsenetProcessingConfig::default();
    assert!(processing.completion_hook.is_none());
    let serialized = serde_json::to_value(&processing).expect("serialize default processing cfg");
    assert!(
        serialized.get("completion_hook").is_none(),
        "completion_hook must be omitted when None"
    );

    let unknown_field = r#"{
        "executable": "/usr/bin/true",
        "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
        "timeout_ms": 100,
        "args": ["--verbose"]
    }"#;
    assert!(
        serde_json::from_str::<UsenetCompletionHookConfig>(unknown_field).is_err(),
        "deny_unknown_fields must reject extra fields"
    );

    let valid_json = r#"{
        "executable": "/usr/bin/true",
        "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
        "timeout_ms": 250
    }"#;
    let parsed: UsenetCompletionHookConfig =
        serde_json::from_str(valid_json).expect("parse valid hook config");
    assert_eq!(parsed.executable, PathBuf::from("/usr/bin/true"));
    assert_eq!(parsed.timeout_ms, 250);
}

#[tokio::test]
async fn run_rejects_missing_shell_and_non_pinned_executables() {
    let cancel = CancellationToken::new();
    let valid_sha = "a".repeat(64);

    // Relative / PATH lookup executable.
    assert!(run(
        &hook_cfg(PathBuf::from("true"), valid_sha.clone(), 1_000),
        1,
        64,
        &cancel
    )
    .await
    .is_err());

    // Missing executable at absolute path.
    assert!(run(
        &hook_cfg(
            PathBuf::from("/nonexistent/monarr-missing-completion-hook"),
            valid_sha.clone(),
            1_000
        ),
        1,
        64,
        &cancel
    )
    .await
    .is_err());

    // Shell-style command string instead of an executable path.
    assert!(run(
        &hook_cfg(PathBuf::from("/bin/sh -c true"), valid_sha, 1_000),
        1,
        64,
        &cancel
    )
    .await
    .is_err());

    // Non-pinned / empty SHA-256.
    assert!(run(
        &hook_cfg(PathBuf::from("/usr/bin/true"), String::new(), 1_000),
        1,
        64,
        &cancel
    )
    .await
    .is_err());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_confined_true_succeeds() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(true_bin) = first_regular_file(&["/usr/bin/true", "/bin/true"]) else {
        #[cfg(target_os = "macos")]
        panic!("/usr/bin/true must exist on macOS");
        #[cfg(target_os = "linux")]
        {
            eprintln!("skipping: no non-symlink true binary found");
            return;
        }
    };
    let cfg = hook_cfg(true_bin.clone(), sha256_file_hex(&true_bin), 5_000);
    run(&cfg, 3, 4096, &CancellationToken::new())
        .await
        .expect("confined /usr/bin/true should succeed");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_confined_false_returns_error() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(false_bin) = first_regular_file(&["/usr/bin/false", "/bin/false"]) else {
        #[cfg(target_os = "macos")]
        panic!("/usr/bin/false must exist on macOS");
        #[cfg(target_os = "linux")]
        {
            eprintln!("skipping: no non-symlink false binary found");
            return;
        }
    };
    let cfg = hook_cfg(false_bin.clone(), sha256_file_hex(&false_bin), 5_000);
    assert!(
        run(&cfg, 1, 64, &CancellationToken::new()).await.is_err(),
        "confined false binary must return an error"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_rejects_wrong_sha256() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(true_bin) = first_regular_file(&["/usr/bin/true", "/bin/true"]) else {
        return;
    };
    let mut wrong_sha = sha256_file_hex(&true_bin);
    let flipped = if wrong_sha.starts_with('0') { '1' } else { '0' };
    wrong_sha.replace_range(0..1, &flipped.to_string());

    let cfg = hook_cfg(true_bin, wrong_sha, 5_000);
    assert!(valid_config(&cfg));
    assert!(
        run(&cfg, 1, 1, &CancellationToken::new()).await.is_err(),
        "mismatched sha256 must be rejected"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_rejects_symlink_executable() {
    let Some(target) = first_regular_file(&["/usr/bin/true", "/bin/true"]) else {
        return;
    };
    let dir = tempfile::tempdir().expect("create tempdir");
    let link_path = dir.path().join("hook-symlink");
    std::os::unix::fs::symlink(&target, &link_path).expect("create symlink");

    let cfg = hook_cfg(link_path, sha256_file_hex(&target), 5_000);
    assert!(
        run(&cfg, 1, 1, &CancellationToken::new()).await.is_err(),
        "symlink executable must be rejected"
    );
}

#[tokio::test]
async fn run_aborts_on_early_cancellation() {
    let cancel = CancellationToken::new();
    cancel.cancel();

    let (exe, sha) = match first_regular_file(&["/usr/bin/true", "/bin/true"]) {
        Some(bin) => (bin.clone(), sha256_file_hex(&bin)),
        None => (PathBuf::from("/usr/bin/true"), "0".repeat(64)),
    };
    let cfg = hook_cfg(exe, sha, 5_000);
    assert!(
        run(&cfg, 1, 1, &cancel).await.is_err(),
        "pre-cancelled token must abort execution"
    );

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if require_sandbox_or_skip_linux() {
        if let Some(yes_bin) = first_regular_file(&["/usr/bin/yes"]) {
            let yes_cfg = hook_cfg(yes_bin.clone(), sha256_file_hex(&yes_bin), 5_000);
            let live_cancel = CancellationToken::new();
            let trigger = live_cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                trigger.cancel();
            });
            let started = Instant::now();
            let res = run(&yes_cfg, 1, 1, &live_cancel).await;
            assert!(res.is_err(), "mid-flight cancellation must return error");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "cancelled hook took too long: {:?}",
                started.elapsed()
            );
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_times_out_at_10ms_and_allows_valid_followup() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(yes_bin) = first_regular_file(&["/usr/bin/yes"]) else {
        #[cfg(target_os = "macos")]
        panic!("/usr/bin/yes must exist on macOS");
        #[cfg(target_os = "linux")]
        {
            eprintln!("skipping: /usr/bin/yes not found");
            return;
        }
    };
    let Some(true_bin) = first_regular_file(&["/usr/bin/true", "/bin/true"]) else {
        return;
    };

    let yes_cfg = hook_cfg(yes_bin.clone(), sha256_file_hex(&yes_bin), 10);
    let started = Instant::now();
    let res = run(&yes_cfg, 2, 2048, &CancellationToken::new()).await;
    let elapsed = started.elapsed();
    assert!(res.is_err(), "10ms timeout on /usr/bin/yes must fail");
    assert!(
        elapsed < Duration::from_secs(2),
        "10ms timeout did not kill child promptly: {elapsed:?}"
    );

    let followup_cfg = hook_cfg(true_bin.clone(), sha256_file_hex(&true_bin), 5_000);
    run(&followup_cfg, 2, 2048, &CancellationToken::new())
        .await
        .expect("valid followup hook after timeout must succeed");
}

#[tokio::test]
async fn run_classified_returns_pre_start_for_missing_executable() {
    let cfg = hook_cfg(
        PathBuf::from("/nonexistent/monarr-missing-completion-hook"),
        "a".repeat(64),
        1_000,
    );
    let res = run_classified(&cfg, 1, 64, &CancellationToken::new()).await;
    assert!(
        matches!(res, Err(HookRunError::PreStart(_))),
        "missing executable must fail as PreStart: {res:?}"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_classified_returns_pre_start_for_digest_mismatch() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(true_bin) = first_regular_file(&["/usr/bin/true", "/bin/true"]) else {
        return;
    };
    let mut wrong_sha = sha256_file_hex(&true_bin);
    let flipped = if wrong_sha.starts_with('0') { '1' } else { '0' };
    wrong_sha.replace_range(0..1, &flipped.to_string());

    let cfg = hook_cfg(true_bin, wrong_sha, 5_000);
    let res = run_classified(&cfg, 1, 1, &CancellationToken::new()).await;
    assert!(
        matches!(res, Err(HookRunError::PreStart(_))),
        "digest mismatch must fail as PreStart: {res:?}"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_classified_returns_uncertain_on_nonzero_exit() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(false_bin) = first_regular_file(&["/usr/bin/false", "/bin/false"]) else {
        #[cfg(target_os = "macos")]
        panic!("/usr/bin/false must exist on macOS");
        #[cfg(target_os = "linux")]
        {
            eprintln!("skipping: no non-symlink false binary found");
            return;
        }
    };
    let cfg = hook_cfg(false_bin.clone(), sha256_file_hex(&false_bin), 5_000);
    let res = run_classified(&cfg, 1, 64, &CancellationToken::new()).await;
    assert!(
        matches!(res, Err(HookRunError::Uncertain(_))),
        "nonzero exit after launch must fail as Uncertain: {res:?}"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_classified_returns_uncertain_on_timeout_after_launch() {
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(yes_bin) = first_regular_file(&["/usr/bin/yes"]) else {
        #[cfg(target_os = "macos")]
        panic!("/usr/bin/yes must exist on macOS");
        #[cfg(target_os = "linux")]
        {
            eprintln!("skipping: /usr/bin/yes not found");
            return;
        }
    };
    let cfg = hook_cfg(yes_bin.clone(), sha256_file_hex(&yes_bin), 10);
    let res = run_classified(&cfg, 2, 2048, &CancellationToken::new()).await;
    assert!(
        matches!(res, Err(HookRunError::Uncertain(_))),
        "timeout after launch must fail as Uncertain: {res:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn run_macos_sandbox_denies_canaries_and_isolates_stdin_env() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    if !isolation_tests_required() {
        eprintln!(
            "skipping macOS completion hook isolation test: set MONARR_TEST_HOOK_ISOLATION=1"
        );
        return;
    }
    if !require_sandbox_or_skip_linux() {
        return;
    }
    assert!(
        Path::new("/usr/bin/clang").is_file(),
        "/usr/bin/clang must exist on macOS"
    );

    const EXPECTED_FILES: usize = 7;
    const EXPECTED_BYTES: u64 = 123_456;

    // Create two synthetic canaries in a private directory outside the hook's scratch dir.
    let canary_dir = tempfile::Builder::new()
        .prefix("monarr-hook-canary-")
        .tempdir()
        .expect("create private canary tempdir");
    std::fs::set_permissions(canary_dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod canary tempdir");
    let canary_root = canary_dir
        .path()
        .canonicalize()
        .expect("canonicalize canary tempdir");

    let lib_canary = canary_root.join("fake-library.db");
    let cred_canary = canary_root.join("fake-credential.txt");
    std::fs::write(&lib_canary, b"SYNTHETIC_FAKE_LIBRARY_CANARY\n")
        .expect("write fake library canary");
    std::fs::write(&cred_canary, b"SYNTHETIC_FAKE_CREDENTIAL_CANARY\n")
        .expect("write fake credential canary");
    std::fs::set_permissions(&lib_canary, std::fs::Permissions::from_mode(0o600))
        .expect("chmod fake library canary");
    std::fs::set_permissions(&cred_canary, std::fs::Permissions::from_mode(0o600))
        .expect("chmod fake credential canary");

    // Encode canary directory bytes as numeric literals to avoid interpolating paths as C code.
    let dir_byte_list = c_byte_array_literal(&canary_root);

    let probe_src = format!(
        r#"#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

extern char **environ;

static const unsigned char CANARY_DIR_BYTES[] = {{ {dir_byte_list} }};

static int build_canary_path(char *buf, size_t cap, const char *name) {{
    int n = snprintf(buf, cap, "%s/%s", (const char *)CANARY_DIR_BYTES, name);
    if (n <= 0 || (size_t)n >= cap) {{
        return -1;
    }}
    return 0;
}}

static int verify_readable(const char *path) {{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {{
        return -1;
    }}
    char buf[64];
    ssize_t n = read(fd, buf, sizeof(buf));
    int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return n > 0 ? 0 : -1;
}}

static int verify_denied(const char *path) {{
    errno = 0;
    int fd = open(path, O_RDONLY);
    if (fd >= 0) {{
        close(fd);
        return -1;
    }}
    if (errno != EPERM && errno != EACCES) {{
        return -2;
    }}
    return 0;
}}

int main(int argc, char **argv) {{
    char lib_path[PATH_MAX];
    char cred_path[PATH_MAX];
    if (build_canary_path(lib_path, sizeof(lib_path), "fake-library.db") != 0 ||
        build_canary_path(cred_path, sizeof(cred_path), "fake-credential.txt") != 0) {{
        return 1;
    }}

    if (argc == 2 && strcmp(argv[1], "--control") == 0) {{
        if (verify_readable(lib_path) != 0) {{
            return 10;
        }}
        if (verify_readable(cred_path) != 0) {{
            return 11;
        }}
        return 0;
    }}

    if (argc != 1) {{
        return 2;
    }}
    if (environ != NULL) {{
        for (size_t i = 0; environ[i] != NULL; ++i) {{
            if (i > 0 || strcmp(environ[i], "PWD=/job") != 0) {{
                return 3;
            }}
        }}
    }}

    char stdin_buf[128];
    size_t total = 0;
    for (;;) {{
        if (total >= sizeof(stdin_buf) - 1) {{
            return 4;
        }}
        ssize_t n = read(STDIN_FILENO, stdin_buf + total, (sizeof(stdin_buf) - 1) - total);
        if (n < 0) {{
            if (errno == EINTR) {{
                continue;
            }}
            return 5;
        }}
        if (n == 0) {{
            break;
        }}
        total += (size_t)n;
    }}
    if (memchr(stdin_buf, '\0', total) != NULL) {{
        return 6;
    }}
    stdin_buf[total] = '\0';

    if (strcmp(stdin_buf, "{{\"bytes\":{EXPECTED_BYTES},\"files\":{EXPECTED_FILES}}}") != 0 &&
        strcmp(stdin_buf, "{{\"files\":{EXPECTED_FILES},\"bytes\":{EXPECTED_BYTES}}}") != 0) {{
        return 7;
    }}

    if (verify_denied(lib_path) != 0) {{
        return 8;
    }}
    if (verify_denied(cred_path) != 0) {{
        return 9;
    }}

    return 0;
}}
"#
    );

    let probe_dir = tempfile::Builder::new()
        .prefix("monarr-hook-probe-")
        .tempdir()
        .expect("create probe tempdir");
    std::fs::set_permissions(probe_dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod probe tempdir");
    let probe_c = probe_dir.path().join("probe.c");
    let probe_bin = probe_dir.path().join("probe");
    std::fs::write(&probe_c, probe_src.as_bytes()).expect("write probe.c");

    let compile_status = Command::new("/usr/bin/clang")
        .args(["-Wall", "-Wextra", "-Werror", "-O2", "-o"])
        .arg(&probe_bin)
        .arg(&probe_c)
        .stdin(Stdio::null())
        .status()
        .expect("invoke /usr/bin/clang");
    assert!(compile_status.success(), "/usr/bin/clang failed");

    std::fs::set_permissions(&probe_bin, std::fs::Permissions::from_mode(0o700))
        .expect("chmod probe binary");

    if Path::new("/usr/bin/codesign").is_file() {
        let valid_sig = Command::new("/usr/bin/codesign")
            .arg("-v")
            .arg(&probe_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("invoke /usr/bin/codesign -v");
        if !valid_sig.success() {
            let sign_status = Command::new("/usr/bin/codesign")
                .args(["-s", "-", "-f"])
                .arg(&probe_bin)
                .stdin(Stdio::null())
                .status()
                .expect("invoke /usr/bin/codesign -s -");
            assert!(sign_status.success(), "ad-hoc codesign failed");
        }
    }

    // Positive control: unsandboxed helper must be able to read both canaries.
    let control_status = Command::new(&probe_bin)
        .arg("--control")
        .stdin(Stdio::null())
        .status()
        .expect("run unsandboxed control helper");
    assert!(
        control_status.success(),
        "unsandboxed control helper failed to read synthetic canaries: {control_status}"
    );

    // Sandboxed run(): helper must observe empty env, exact stdin counts, and EPERM/EACCES on both canaries.
    let cfg = hook_cfg(probe_bin.clone(), sha256_file_hex(&probe_bin), 5_000);
    run(
        &cfg,
        EXPECTED_FILES,
        EXPECTED_BYTES,
        &CancellationToken::new(),
    )
    .await
    .expect("sandboxed completion hook must isolate env/stdin and deny canary reads");
}

#[test]
fn linux_sandbox_gate_fails_when_isolation_required_without_bwrap() {
    assert_eq!(linux_sandbox_gate(true, false), Ok(true));
    assert_eq!(linux_sandbox_gate(true, true), Ok(true));
    assert_eq!(linux_sandbox_gate(false, false), Ok(false));
    assert!(
        linux_sandbox_gate(false, true).is_err(),
        "explicit MONARR_TEST_HOOK_ISOLATION=1 must fail when /usr/bin/bwrap is missing"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn run_linux_sandbox_denies_canaries_host_output_and_network() {
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    if !isolation_tests_required() {
        eprintln!(
            "skipping Linux completion hook isolation test: set MONARR_TEST_HOOK_ISOLATION=1"
        );
        return;
    }
    if !require_sandbox_or_skip_linux() {
        return;
    }
    let compiler = ["/usr/bin/cc", "/usr/bin/gcc", "/usr/bin/clang"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .expect(
            "a C compiler (/usr/bin/cc, /usr/bin/gcc, or /usr/bin/clang) must exist when MONARR_TEST_HOOK_ISOLATION=1",
        );

    const EXPECTED_FILES: usize = 7;
    const EXPECTED_BYTES: u64 = 123_456;

    // Create two synthetic canaries in a private directory outside the hook's scratch dir.
    let canary_dir = tempfile::Builder::new()
        .prefix("monarr-hook-canary-")
        .tempdir()
        .expect("create private canary tempdir");
    std::fs::set_permissions(canary_dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod canary tempdir");
    let canary_root = canary_dir
        .path()
        .canonicalize()
        .expect("canonicalize canary tempdir");

    let lib_canary = canary_root.join("fake-library.db");
    let cred_canary = canary_root.join("fake-credential.txt");
    let host_output_canary = canary_root.join("host-output.txt");
    std::fs::write(&lib_canary, b"SYNTHETIC_FAKE_LIBRARY_CANARY\n")
        .expect("write fake library canary");
    std::fs::write(&cred_canary, b"SYNTHETIC_FAKE_CREDENTIAL_CANARY\n")
        .expect("write fake credential canary");
    std::fs::set_permissions(&lib_canary, std::fs::Permissions::from_mode(0o600))
        .expect("chmod fake library canary");
    std::fs::set_permissions(&cred_canary, std::fs::Permissions::from_mode(0o600))
        .expect("chmod fake credential canary");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback canary listener");
    listener
        .set_nonblocking(true)
        .expect("set canary listener nonblocking");
    let listener_port = listener.local_addr().expect("canary listener addr").port();

    let dir_byte_list = c_byte_array_literal(&canary_root);
    let probe_src = format!(
        r#"#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

extern char **environ;

static const unsigned char CANARY_DIR_BYTES[] = {{ {dir_byte_list} }};
static const unsigned short CANARY_PORT = {listener_port};

static int build_canary_path(char *buf, size_t cap, const char *name) {{
    int n = snprintf(buf, cap, "%s/%s", (const char *)CANARY_DIR_BYTES, name);
    if (n <= 0 || (size_t)n >= cap) {{
        return -1;
    }}
    return 0;
}}

static int verify_readable(const char *path) {{
    int fd = open(path, O_RDONLY);
    if (fd < 0) {{
        return -1;
    }}
    char buf[64];
    ssize_t n = read(fd, buf, sizeof(buf));
    int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return n > 0 ? 0 : -1;
}}

static int verify_denied_read(const char *path) {{
    errno = 0;
    int fd = open(path, O_RDONLY);
    if (fd >= 0) {{
        close(fd);
        return -1;
    }}
    if (errno != ENOENT && errno != EPERM && errno != EACCES) {{
        return -2;
    }}
    return 0;
}}

static int verify_denied_write(const char *path) {{
    errno = 0;
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd >= 0) {{
        close(fd);
        return -1;
    }}
    if (errno != ENOENT && errno != EPERM && errno != EACCES && errno != EROFS) {{
        return -2;
    }}
    return 0;
}}

static int try_connect_loopback(unsigned short port) {{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {{
        return -1;
    }}
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    int rc = connect(fd, (const struct sockaddr *)&addr, sizeof(addr));
    int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return rc == 0 ? 0 : -1;
}}

int main(int argc, char **argv) {{
    char lib_path[4096];
    char cred_path[4096];
    char host_out_path[4096];
    if (build_canary_path(lib_path, sizeof(lib_path), "fake-library.db") != 0 ||
        build_canary_path(cred_path, sizeof(cred_path), "fake-credential.txt") != 0 ||
        build_canary_path(host_out_path, sizeof(host_out_path), "host-output.txt") != 0) {{
        return 1;
    }}

    if (argc == 2 && strcmp(argv[1], "--control") == 0) {{
        if (verify_readable(lib_path) != 0) {{
            return 10;
        }}
        if (verify_readable(cred_path) != 0) {{
            return 11;
        }}
        if (try_connect_loopback(CANARY_PORT) != 0) {{
            return 12;
        }}
        return 0;
    }}

    if (argc != 1) {{
        return 2;
    }}
    if (environ != NULL) {{
        for (size_t i = 0; environ[i] != NULL; ++i) {{
            if (i > 0 || strcmp(environ[i], "PWD=/job") != 0) {{
                return 3;
            }}
        }}
    }}

    char stdin_buf[128];
    size_t total = 0;
    for (;;) {{
        if (total >= sizeof(stdin_buf) - 1) {{
            return 4;
        }}
        ssize_t n = read(STDIN_FILENO, stdin_buf + total, (sizeof(stdin_buf) - 1) - total);
        if (n < 0) {{
            if (errno == EINTR) {{
                continue;
            }}
            return 5;
        }}
        if (n == 0) {{
            break;
        }}
        total += (size_t)n;
    }}
    if (memchr(stdin_buf, '\0', total) != NULL) {{
        return 6;
    }}
    stdin_buf[total] = '\0';

    if (strcmp(stdin_buf, "{{\"bytes\":{EXPECTED_BYTES},\"files\":{EXPECTED_FILES}}}") != 0 &&
        strcmp(stdin_buf, "{{\"files\":{EXPECTED_FILES},\"bytes\":{EXPECTED_BYTES}}}") != 0) {{
        return 7;
    }}

    if (verify_denied_read(lib_path) != 0) {{
        return 8;
    }}
    if (verify_denied_read(cred_path) != 0) {{
        return 9;
    }}
    if (verify_denied_write(host_out_path) != 0 || verify_denied_write("cwd-output.txt") != 0) {{
        return 13;
    }}
    if (try_connect_loopback(CANARY_PORT) == 0) {{
        return 14;
    }}

    return 0;
}}
"#
    );

    let probe_dir = tempfile::Builder::new()
        .prefix("monarr-hook-probe-")
        .tempdir()
        .expect("create probe tempdir");
    std::fs::set_permissions(probe_dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod probe tempdir");
    let probe_c = probe_dir.path().join("probe.c");
    let probe_bin = probe_dir.path().join("probe");
    std::fs::write(&probe_c, probe_src.as_bytes()).expect("write probe.c");

    let compile_status = Command::new(&compiler)
        .args(["-Wall", "-Wextra", "-Werror", "-O2", "-o"])
        .arg(&probe_bin)
        .arg(&probe_c)
        .stdin(Stdio::null())
        .status()
        .expect("invoke C compiler");
    assert!(
        compile_status.success(),
        "C compiler failed: {}",
        compiler.display()
    );
    std::fs::set_permissions(&probe_bin, std::fs::Permissions::from_mode(0o700))
        .expect("chmod probe binary");

    // Positive control: unsandboxed helper can read both canaries and reach loopback listener.
    let control_status = Command::new(&probe_bin)
        .arg("--control")
        .stdin(Stdio::null())
        .status()
        .expect("run unsandboxed control helper");
    assert!(
        control_status.success(),
        "unsandboxed control helper failed: {control_status}"
    );
    let _ = listener
        .accept()
        .expect("control helper must reach loopback listener");

    // Sandboxed run(): helper must observe empty env, exact stdin counts, and denied canary/output/network.
    let cfg = hook_cfg(probe_bin.clone(), sha256_file_hex(&probe_bin), 5_000);
    run(
        &cfg,
        EXPECTED_FILES,
        EXPECTED_BYTES,
        &CancellationToken::new(),
    )
    .await
    .expect("bwrap completion hook must isolate env/stdin and deny canary, output, and network");

    assert!(
        !host_output_canary.exists(),
        "sandboxed hook must not create host output canary"
    );
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "sandboxed hook must not reach host loopback listener"
    );
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[tokio::test]
async fn run_rejects_unsupported_platform_without_unsandboxed_fallback() {
    let cfg = hook_cfg(PathBuf::from("/usr/bin/true"), "0".repeat(64), 1_000);
    assert!(
        run(&cfg, 1, 1, &CancellationToken::new()).await.is_err(),
        "unsupported platforms must fail rather than falling back unsandboxed"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn run_timeout_kills_sandboxed_process_group_including_grandchild() {
    use std::os::unix::fs::PermissionsExt;

    if !require_sandbox_or_skip_linux() {
        return;
    }
    let Some(compiler) = ["/usr/bin/cc", "/usr/bin/gcc", "/usr/bin/clang"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    else {
        assert!(
            !isolation_tests_required(),
            "a C compiler must exist when MONARR_TEST_HOOK_ISOLATION=1"
        );
        eprintln!("skipping hook PGID timeout test: C compiler not installed");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let src = root.join("timeout_pgid.c");
    let bin = root.join("timeout_pgid");
    std::fs::write(
        &src,
        r#"
#include <unistd.h>
int main(void) {
    pid_t child = fork();
    if (child == 0) {
        sleep(30);
        return 0;
    }
    sleep(30);
    return 0;
}
"#,
    )
    .unwrap();
    let compiled = std::process::Command::new(&compiler)
        .args([src.to_str().unwrap(), "-O2", "-o", bin.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(compiled.success(), "failed to compile timeout_pgid probe");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();

    let cfg = hook_cfg(bin.clone(), sha256_file_hex(&bin), 50);
    let started = std::time::Instant::now();
    let res = run_classified(&cfg, 1, 128, &CancellationToken::new()).await;
    let elapsed = started.elapsed();
    assert!(
        matches!(res, Err(HookRunError::Uncertain(ref err)) if err.to_string().contains("timed out")),
        "expected uncertain timeout error, got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "timed-out hook held stdout open across grandchild; elapsed={elapsed:?}"
    );

    let ok_src = root.join("timeout_ok.c");
    let ok_bin = root.join("timeout_ok");
    std::fs::write(&ok_src, "int main(void) { return 0; }\n").unwrap();
    let ok_compiled = std::process::Command::new(&compiler)
        .args([
            ok_src.to_str().unwrap(),
            "-O2",
            "-o",
            ok_bin.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(ok_compiled.success(), "failed to compile timeout_ok probe");
    std::fs::set_permissions(&ok_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ok_cfg = hook_cfg(ok_bin.clone(), sha256_file_hex(&ok_bin), 2_000);
    run(&ok_cfg, 1, 128, &CancellationToken::new())
        .await
        .expect("follow-up valid hook must succeed cleanly after timeout PGID kill");
}
