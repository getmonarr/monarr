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

fn git_symbolic_ref() -> Option<String> {
    let out = Command::new("git")
        .args(["symbolic-ref", "-q", "HEAD"])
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
    // Test the target, since a macOS host may be building a static Linux image.
    if std::env::var_os("CARGO_FEATURE_NATIVE_SPEECH").is_some()
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
    {
        println!("cargo:rustc-link-lib=framework=Accelerate");
    }
    println!("cargo:rerun-if-env-changed=MONARR_GIT_SHA");
    println!("cargo:rerun-if-env-changed=MONARR_BUILD_UTC");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    if let Some(head) = git_path("HEAD") {
        if head.exists() {
            println!("cargo:rerun-if-changed={}", head.display());
        }
    }
    // Watch only the active branch ref and packed-refs (not all of refs/heads),
    // so commits on unrelated worktree branches do not trigger a monarr relink.
    if let Some(sym) = git_symbolic_ref() {
        if let Some(ref_path) = git_path(&sym) {
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
    }
    if let Some(packed) = git_path("packed-refs") {
        if packed.exists() {
            println!("cargo:rerun-if-changed={}", packed.display());
        }
    }

    let profile = std::env::var("PROFILE").unwrap_or_default();
    let sha = std::env::var("MONARR_GIT_SHA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(git_short_sha)
        .unwrap_or_else(|| "unknown".to_string());
    let build_utc = std::env::var("MONARR_BUILD_UTC")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("SOURCE_DATE_EPOCH")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!("epoch:{s}"))
        })
        .unwrap_or_else(|| {
            if profile == "release" {
                utc_build_timestamp()
            } else {
                "dev".to_string()
            }
        });

    println!("cargo:rustc-env=MONARR_GIT_SHA={sha}");
    println!("cargo:rustc-env=MONARR_BUILD_UTC={build_utc}");
}
