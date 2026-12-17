use std::path::PathBuf;
use std::process::Command;

fn git_short_sha() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn git_path(rel: &str) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--git-path", rel])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

fn utc_build_timestamp() -> String {
    if let Ok(out) = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
    {
        if out.status.success() {
            if let Ok(s) = String::from_utf8(out.stdout) {
                let t = s.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
    }
    "unknown".to_string()
}

fn main() {
    println!("cargo:rerun-if-env-changed=MONARR_GIT_SHA");
    println!("cargo:rerun-if-env-changed=MONARR_BUILD_UTC");
    if let Some(head) = git_path("HEAD") {
        if head.exists() {
            println!("cargo:rerun-if-changed={}", head.display());
        }
    }
    if let Some(refs) = git_path("refs/heads") {
        if refs.exists() {
            println!("cargo:rerun-if-changed={}", refs.display());
        }
    }

    let sha = std::env::var("MONARR_GIT_SHA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(git_short_sha)
        .unwrap_or_else(|| "unknown".to_string());
    let build_utc = std::env::var("MONARR_BUILD_UTC")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(utc_build_timestamp);

    println!("cargo:rustc-env=MONARR_GIT_SHA={sha}");
    println!("cargo:rustc-env=MONARR_BUILD_UTC={build_utc}");
}
