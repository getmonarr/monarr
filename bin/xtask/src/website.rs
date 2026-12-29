use anyhow::{ensure, Context, Result};
use regex::Regex;
use std::{fs, io::Write, path::Path};
const PUBLIC_FILES: &[&str] = &[
    "index.html",
    "architecture.html",
    "brand.html",
    "404.html",
    "_headers",
    "robots.txt",
    "sitemap.xml",
    "site.webmanifest",
];
const PUBLIC_DIRS: &[&str] = &["css", "js", "assets"];
const EXPECTED_BRAND_ASSETS: &[&str] = &[
    "monarr-mark.svg",
    "monarr-mark-light.svg",
    "monarr-mark-mono-light.svg",
    "monarr-mark-mono-dark.svg",
    "monarr-wordmark-dark.svg",
    "monarr-wordmark-light.svg",
    "monarr-lockup-horizontal-dark.svg",
    "monarr-lockup-horizontal-light.svg",
    "monarr-lockup-stacked-dark.svg",
    "monarr-lockup-stacked-light.svg",
    "monarr-app-icon.svg",
    "monarr-library.svg",
    "monarr-og-card.svg",
    "monarr-github-banner.svg",
    "monarr-email-badge.svg",
    "monarr-architecture-diagram.svg",
    "favicon.ico",
    "favicon-16.png",
    "favicon-32.png",
    "apple-touch-icon.png",
    "icon-192.png",
    "icon-512.png",
    "og-image.png",
    "github-social-preview.png",
];
const HEADER_RULES: &[&str] = &[
    "Content-Security-Policy:",
    "default-src 'self'",
    "script-src 'self'",
    "style-src 'self'",
    "connect-src 'none'",
    "X-Frame-Options: DENY",
    "X-Content-Type-Options: nosniff",
    "Referrer-Policy: no-referrer",
    "/assets/brand/*",
    "! Cross-Origin-Resource-Policy",
    "Cross-Origin-Resource-Policy: cross-origin",
];
#[derive(Default)]
struct Stats {
    files: usize,
    size: usize,
    gzip: u64,
}

fn stage(src: &Path, dst: &Path, stats: &mut Stats, paths: &Regex) -> Result<()> {
    let meta = src.symlink_metadata()?;
    if meta.is_dir() {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            stage(&entry.path(), &dst.join(entry.file_name()), stats, paths)?;
        }
        return Ok(());
    }
    ensure!(meta.is_file(), "Refusing link or special file");
    let ext = src
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    ensure!(
        !matches!(ext.as_str(), "jsonc" | "ts" | "mjs" | "toml" | "lock"),
        "Non-public website artifact"
    );
    let data = fs::read(src)?;
    if !data.contains(&0) {
        for m in paths.captures_iter(&String::from_utf8_lossy(&data)) {
            ensure!(
                matches!(m.get(1).map(|v| v.as_str()), Some("runner" | "alice")),
                "Private path in website asset"
            );
        }
    }
    if ext == "html" {
        let html = std::str::from_utf8(&data)?;
        ensure!(
            !Regex::new(r"(?i)\s(?:on[a-z]+|style)\s*=")?.is_match(html),
            "Inline event or style"
        );
        let canonical = Regex::new(r#"(?i)^<link\b[^>]*\brel=["']canonical["']"#)?;
        let external = Regex::new(r#"(?i)\b(?:src|href)\s*=\s*["']?\s*(?:https?:)?//"#)?;
        let script = Regex::new(r#"(?i)\bsrc=["'][^"']+["']"#)?;
        for tag in Regex::new(r"(?i)<(?:link|img|script)\b[^>]*>")?.find_iter(html) {
            let t = tag.as_str();
            ensure!(
                !t.to_ascii_lowercase().starts_with("<script") || script.is_match(t),
                "Inline website script"
            );
            ensure!(
                canonical.is_match(t) || !external.is_match(t),
                "External website resource"
            );
        }
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(&data)?;
    stats.gzip += gz.finish()?.len() as u64;
    stats.size += data.len();
    stats.files += 1;
    fs::write(dst, data)?;
    Ok(())
}

fn verify_picker(root: &Path, out: &Path) -> Result<()> {
    let manifest =
        fs::read_to_string(root.join("bin/monarr/Cargo.toml"))?.parse::<toml::Value>()?;
    let html = fs::read_to_string(out.join("index.html"))?;
    let js = fs::read_to_string(out.join("js/main.js"))?;
    let arch = fs::read_to_string(out.join("architecture.html"))?;
    let profile = |name: &str| -> Result<Vec<&str>> {
        let mut v = manifest["features"][name]
            .as_array()
            .context("Missing Cargo feature")?
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|n| crate::bundle::is_runtime_module(n))
            .collect::<Vec<_>>();
        v.sort();
        Ok(v)
    };
    let quoted = Regex::new(r#"['"]([a-z0-9-]+)['"]"#)?;
    let list = |key: &str| -> Result<Vec<&str>> {
        let body = js
            .split_once(key)
            .and_then(|(_, s)| s.split_once(']'))
            .context("Missing feature picker")?
            .0;
        let mut v = quoted
            .captures_iter(body)
            .map(|m| m.get(1).unwrap().as_str())
            .collect::<Vec<_>>();
        v.sort();
        Ok(v)
    };
    let flags = |name: &str| manifest["features"][name].as_array().map_or(0, Vec::len);
    let full = profile("full")?;
    let nas = profile("nas-mediacenter")?;
    let mut chips = Regex::new(r#"data-feature-chip="([^"]+)""#)?
        .captures_iter(&html)
        .map(|m| m.get(1).unwrap().as_str())
        .collect::<Vec<_>>();
    chips.sort();
    ensure!(
        full == chips
            && full == list("const ALL_FEATURES = [")?
            && nas == list("'nas-mediacenter': [")?
            && html.contains(&format!(
                "Full Stack ({} modules · {} flags)",
                full.len(),
                flags("full")
            ))
            && html.contains(&format!(
                "NAS MediaCenter ({} modules · {} flags)",
                nas.len(),
                flags("nas-mediacenter")
            ))
            && arch.contains(&format!(
                "{} companion features",
                profile("arr-ecosystem")?.len()
            )),
        "Website picker differs from Cargo"
    );
    Ok(())
}

pub fn run() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = root.join("deploy/website");
    let staging = tempfile::tempdir_in(&dir)?;
    let out = staging.path().join("dist");
    fs::create_dir(&out)?;
    let mut stats = Stats::default();
    let private = Regex::new(
        r"/(?:Users/([a-zA-Z0-9._-]+)|Volumes/|share/ZFS[0-9]+_DATA)|\.(?:qpkg|container-private)/",
    )?;
    for name in PUBLIC_FILES.iter().chain(PUBLIC_DIRS) {
        stage(
            &root.join("site").join(name),
            &out.join(name),
            &mut stats,
            &private,
        )
        .with_context(|| format!("Checking {name}"))?;
    }
    verify_picker(&root, &out)?;
    for name in EXPECTED_BRAND_ASSETS {
        let sub = if name.ends_with(".svg") {
            "svg"
        } else {
            "exports"
        };
        ensure!(
            fs::read(root.join("brand").join(sub).join(name))?
                == fs::read(out.join("assets/brand").join(name))?,
            "Brand asset mismatch {name}"
        );
    }
    let headers = fs::read_to_string(out.join("_headers"))?;
    for rule in HEADER_RULES {
        ensure!(headers.contains(rule), "Missing website header {rule}");
    }
    let dest = dir.join("dist");
    let old = staging.path().join("previous");
    if dest.try_exists()? {
        fs::rename(&dest, &old)?;
    }
    if let Err(e) = fs::rename(out, &dest) {
        if old.exists() && fs::rename(&old, &dest).is_err() {
            let _ = staging.keep();
        }
        return Err(e.into());
    }
    println!(
        "{}",
        serde_json::json!({"ok":true,"files":stats.files,"brandAssetsVerified":EXPECTED_BRAND_ASSETS.len(),"totalBytes":stats.size,"totalGzipBytes":stats.gzip,"distDir":"deploy/website/dist"})
    );
    Ok(())
}
