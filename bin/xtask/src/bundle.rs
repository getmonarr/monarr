//! Measure the same versioned bytes and gzip implementation as monarr-web,
//! enforce split bundle budgets, and gate CSP/XSS & site/brand parity.
use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[path = "../../../crates/monarr-web/ui_bundle.rs"]
mod ui_bundle;
use ui_bundle::{
    compress_gzip, ensure_on_demand_modules_lazy, ensure_swarm_module_lazy,
    render_boot_with_swarm_css, render_globe, short_hash,
};

type Sizes = BTreeMap<&'static str, usize>;

fn find_unresolved_placeholder(text: &str) -> Option<&str> {
    let mut offset = 0;
    while let Some(rel) = text[offset..].find("__") {
        let start = offset + rel;
        let after = &text[start + 2..];
        let run_len = after
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        let run = &after[..run_len];
        if let Some(end_rel) = run.find("_V__") {
            if end_rel > 0 {
                return Some(&text[start..start + 2 + end_rel + 4]);
            }
        }
        offset = start + 2;
    }
    None
}

fn ensure_no_unresolved_placeholders(name: &str, text: &str) -> Result<()> {
    if let Some(token) = find_unresolved_placeholder(text) {
        anyhow::bail!("unresolved version placeholder {token} in {name}");
    }
    Ok(())
}

const STARTUP_LIMIT_BYTES: usize = 2_097_152;
const STARTUP_WARN_BYTES: usize = 1_843_200;
const LAZY_GLOBE_LIMIT_BYTES: usize = 65_536;
const ADMIN_WASM_LIMIT_BYTES: usize = 524_288;
const LAZY_JS_LIMIT_BYTES: usize = 65_536;
const LAZY_JS_MODULE_LIMIT_BYTES: usize = 32_768;
const LAZY_SWARM_LIMIT_BYTES: usize = 131_072;

#[derive(Debug)]
struct BundleMetrics {
    startup: Sizes,
    lazy_globe: Sizes,
    admin_wasm: usize,
    settings_wasm: usize,
    lazy_js: Sizes,
    lazy_swarm: Sizes,
}

fn sizes(ui: &Path, dist: &Path) -> Result<BundleMetrics> {
    let mut startup = Sizes::new();
    let mut lazy_globe = Sizes::new();
    let mut lazy_js = Sizes::new();
    let mut lazy_swarm = Sizes::new();
    let asset = |sizes: &mut Sizes, name| -> Result<String> {
        let raw = fs::read(dist.join(name)).with_context(|| format!("reading {name}"))?;
        ensure!(!raw.is_empty(), "empty asset {name}");
        sizes.insert(name, compress_gzip(&raw).len());
        Ok(short_hash(&raw))
    };
    let wasm = asset(&mut startup, "monarr_ui_bg.wasm")?;
    let admin_raw =
        fs::read(dist.join("monarr_admin.wasm")).context("reading monarr_admin.wasm")?;
    ensure!(!admin_raw.is_empty(), "empty asset monarr_admin.wasm");
    let admin_wasm = compress_gzip(&admin_raw).len();
    let settings_raw =
        fs::read(dist.join("monarr_settings.wasm")).context("reading monarr_settings.wasm")?;
    ensure!(!settings_raw.is_empty(), "empty asset monarr_settings.wasm");
    let settings_wasm = compress_gzip(&settings_raw).len();
    let ui_js_raw =
        fs::read_to_string(dist.join("monarr_ui.js")).context("reading monarr_ui.js")?;
    ensure!(!ui_js_raw.is_empty(), "empty asset monarr_ui.js");
    ensure_no_unresolved_placeholders("monarr_ui.js", &ui_js_raw)?;
    startup.insert("monarr_ui.js", compress_gzip(ui_js_raw.as_bytes()).len());
    let js = short_hash(ui_js_raw.as_bytes());
    asset(&mut startup, "monarr_ui.css")?;
    let globe_raw = fs::read_to_string(dist.join("globe.min.js"))?;
    ensure!(
        globe_raw.contains("__GLOBE_JS_V__") && globe_raw.contains("__GLOBE_WASM_V__"),
        "missing globe module version placeholders"
    );
    let globe = render_globe(
        &globe_raw,
        &asset(&mut lazy_globe, "monarr_globe.js")?,
        &asset(&mut lazy_globe, "monarr_globe_bg.wasm")?,
    );
    ensure_no_unresolved_placeholders("globe.min.js", &globe)?;
    let index = fs::read_to_string(dist.join("index.html"))?;
    ensure!(
        index.contains(r#"data-globe-src="/assets/globe.js?v=__GLOBE_V__""#)
            && !index.contains(r#" src="/assets/globe.js"#),
        "globe renderer must be loaded on demand"
    );
    scan_html_csp_source("dist/index.html", &index)?;
    lazy_globe.insert("globe.min.js", compress_gzip(globe.as_bytes()).len());
    let player = fs::read(ui.join("player.js")).context("reading player.js")?;
    let reader = fs::read(ui.join("reader.js")).context("reading reader.js")?;
    let backlog = fs::read(ui.join("backlog.js")).context("reading backlog.js")?;
    let workflows = fs::read(ui.join("workflows.js")).context("reading workflows.js")?;
    let boot = fs::read_to_string(dist.join("monarr_boot.js")).context("reading monarr_boot.js")?;
    ensure!(
        !player.is_empty()
            && !reader.is_empty()
            && !backlog.is_empty()
            && !workflows.is_empty()
            && !boot.is_empty(),
        "empty player, reader, backlog, workflows, or boot script"
    );
    for (name, bytes) in [
        ("workflows.js", &workflows),
        ("player.js", &player),
        ("backlog.js", &backlog),
        ("reader.js", &reader),
    ] {
        lazy_js.insert(name, compress_gzip(bytes).len());
    }
    let swarm_css_v = asset(&mut lazy_swarm, "monarr_swarm.css")?;
    let swarm_js_v = asset(&mut lazy_swarm, "monarr_swarm.js")?;
    let swarm_wasm_v = asset(&mut lazy_swarm, "monarr_swarm_bg.wasm")?;
    let rendered = render_boot_with_swarm_css(
        &boot,
        &js,
        &short_hash(&player),
        &short_hash(&reader),
        &short_hash(&backlog),
        &short_hash(&workflows),
        &swarm_css_v,
        &swarm_js_v,
        &swarm_wasm_v,
        &wasm,
    );
    ensure_no_unresolved_placeholders("monarr_boot.js", &rendered)?;
    ensure_on_demand_modules_lazy(&rendered).map_err(|e| anyhow::anyhow!(e))?;
    ensure_swarm_module_lazy(&rendered).map_err(|e| anyhow::anyhow!(e))?;
    scan_js_csp_source("dist/monarr_boot.js", &rendered)?;
    scan_js_csp_source("dist/globe.min.js", &globe)?;
    startup.insert("monarr_boot.js", compress_gzip(rendered.as_bytes()).len());
    Ok(BundleMetrics {
        startup,
        lazy_globe,
        admin_wasm,
        settings_wasm,
        lazy_js,
        lazy_swarm,
    })
}

fn check_budgets(metrics: &BundleMetrics) -> Result<(usize, usize, usize, usize, usize, usize)> {
    let total = metrics.startup.values().sum::<usize>();
    let served_total_with_loader = metrics.lazy_globe.values().sum::<usize>();
    let geometry =
        served_total_with_loader - metrics.lazy_globe.get("globe.min.js").copied().unwrap_or(0);
    let lazy_js_total = metrics.lazy_js.values().sum::<usize>();
    let lazy_swarm_total = metrics.lazy_swarm.values().sum::<usize>();
    println!(
        "{}",
        json!({
            "gzip_bytes": metrics.startup,
            "total": total,
            "limit": STARTUP_LIMIT_BYTES,
            "headroom_bytes": STARTUP_LIMIT_BYTES.saturating_sub(total),
            "globe_on_demand": {
                "gzip_bytes": metrics.lazy_globe,
                "total": geometry,
                "served_total_with_loader": served_total_with_loader,
                "limit": LAZY_GLOBE_LIMIT_BYTES,
                "headroom_bytes": LAZY_GLOBE_LIMIT_BYTES.saturating_sub(served_total_with_loader),
            },
            "admin_on_demand": {
                "monarr_admin.wasm": metrics.admin_wasm,
                "monarr_settings.wasm": metrics.settings_wasm,
                "limit": ADMIN_WASM_LIMIT_BYTES,
                "headroom_bytes": ADMIN_WASM_LIMIT_BYTES.saturating_sub(metrics.admin_wasm),
                "settings_headroom_bytes": ADMIN_WASM_LIMIT_BYTES.saturating_sub(metrics.settings_wasm),
            },
            "lazy_js_on_demand": {
                "gzip_bytes": metrics.lazy_js,
                "total": lazy_js_total,
                "limit": LAZY_JS_LIMIT_BYTES,
                "module_limit": LAZY_JS_MODULE_LIMIT_BYTES,
                "headroom_bytes": LAZY_JS_LIMIT_BYTES.saturating_sub(lazy_js_total),
            },
            "lazy_swarm_on_demand": {
                "gzip_bytes": metrics.lazy_swarm,
                "total": lazy_swarm_total,
                "limit": LAZY_SWARM_LIMIT_BYTES,
                "headroom_bytes": LAZY_SWARM_LIMIT_BYTES.saturating_sub(lazy_swarm_total),
            }
        })
    );
    ensure!(
        total <= STARTUP_LIMIT_BYTES,
        "gzipped startup bundle ({total} B) exceeds 2 MiB ({STARTUP_LIMIT_BYTES} B)"
    );
    ensure!(
        geometry <= LAZY_GLOBE_LIMIT_BYTES,
        "gzipped on-demand globe ({geometry} B) exceeds 64 KiB ({LAZY_GLOBE_LIMIT_BYTES} B)"
    );
    ensure!(
        served_total_with_loader <= LAZY_GLOBE_LIMIT_BYTES,
        "gzipped on-demand globe with loader ({served_total_with_loader} B) exceeds 64 KiB ({LAZY_GLOBE_LIMIT_BYTES} B)"
    );
    ensure!(
        metrics.admin_wasm <= ADMIN_WASM_LIMIT_BYTES,
        "gzipped monarr_admin.wasm ({} B) exceeds 512 KiB ({ADMIN_WASM_LIMIT_BYTES} B)",
        metrics.admin_wasm
    );
    ensure!(
        metrics.settings_wasm <= ADMIN_WASM_LIMIT_BYTES,
        "gzipped monarr_settings.wasm ({} B) exceeds 512 KiB ({ADMIN_WASM_LIMIT_BYTES} B)",
        metrics.settings_wasm
    );
    for (module, &bytes) in &metrics.lazy_js {
        ensure!(
            bytes <= LAZY_JS_MODULE_LIMIT_BYTES,
            "gzipped lazy JS module {module} ({bytes} B) exceeds 32 KiB ({LAZY_JS_MODULE_LIMIT_BYTES} B)"
        );
    }
    ensure!(
        lazy_js_total <= LAZY_JS_LIMIT_BYTES,
        "gzipped lazy JS modules ({lazy_js_total} B) exceed 64 KiB ({LAZY_JS_LIMIT_BYTES} B)"
    );
    ensure!(
        lazy_swarm_total <= LAZY_SWARM_LIMIT_BYTES,
        "gzipped lazy swarm module ({lazy_swarm_total} B) exceeds 128 KiB ({LAZY_SWARM_LIMIT_BYTES} B)"
    );
    if total > STARTUP_WARN_BYTES {
        eprintln!("warning: startup bundle exceeds 1,800 KiB");
    }
    Ok((
        total,
        geometry,
        served_total_with_loader,
        metrics.admin_wasm,
        lazy_js_total,
        lazy_swarm_total,
    ))
}

/// Fail-closed check ensuring distributed JS/WASM/HTML assets never leak forbidden founder/seat identifiers.
fn scan_dist_no_founder_leak(dist: &Path) -> Result<()> {
    const FORBIDDEN: &[&str] = &[
        "is_founder",
        "Swarm_Root_SK",
        "sequential_seat",
        "seat_number",
    ];
    let mut files = Vec::new();
    for ext in ["js", "wasm", "html"] {
        collect_files_with_ext(dist, ext, false, &mut files)?;
    }
    ensure!(
        !files.is_empty(),
        "no dist assets found under {}",
        dist.display()
    );
    for path in files {
        let raw = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let text = String::from_utf8_lossy(&raw);
        let lower = text.to_ascii_lowercase();
        for needle in FORBIDDEN {
            if lower.contains(&needle.to_ascii_lowercase()) {
                bail!(
                    "{}: forbidden founder/seat identifier `{needle}` leaked in dist asset",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Strip `//` and `/* ... */` comments while preserving string literals and line numbers.
fn strip_c_like_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            // Distinguish Rust lifetime `'a` from char/JS single-quoted literal.
            if quote == b'\'' {
                let next_is_ident = bytes
                    .get(i + 1)
                    .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_');
                let close_char = bytes.get(i + 2) == Some(&b'\'');
                if next_is_ident && !close_char {
                    out.push(b);
                    i += 1;
                    continue;
                }
            }
            out.push(quote);
            i += 1;
            while i < bytes.len() {
                let ch = bytes[i];
                out.push(ch);
                i += 1;
                if ch == b'\\' && i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                } else if ch == quote {
                    break;
                }
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'$')
}

fn contains_token(haystack: &str, token: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let tb = token.as_bytes();
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(token) {
        let idx = offset + rel;
        let before_ok = idx == 0 || !is_ident_byte(hb[idx - 1]);
        let after_idx = idx + tb.len();
        let after_ok = after_idx == hb.len() || !is_ident_byte(hb[after_idx]);
        if before_ok && after_ok {
            return Some(1 + hb[..idx].iter().filter(|&&c| c == b'\n').count());
        }
        offset = idx + 1;
    }
    None
}

fn find_set_attribute_style(cleaned: &str) -> Option<usize> {
    for api in ["setAttribute", "set_attribute"] {
        let mut offset = 0;
        while let Some(rel) = cleaned[offset..].find(api) {
            let idx = offset + rel;
            let rest = cleaned[idx + api.len()..].trim_start();
            if let Some(args) = rest.strip_prefix('(') {
                let args = args.trim_start();
                for q in ['"', '\'', '`'] {
                    if let Some(inner) = args.strip_prefix(q) {
                        if inner
                            .get(..5)
                            .is_some_and(|s| s.eq_ignore_ascii_case("style"))
                            && inner[5..].starts_with(q)
                        {
                            let line = 1 + cleaned.as_bytes()[..idx]
                                .iter()
                                .filter(|&&c| c == b'\n')
                                .count();
                            return Some(line);
                        }
                    }
                }
            }
            offset = idx + api.len();
        }
    }
    None
}

/// Detect whole-attribute `style=...` (which is silently blocked by `style-src 'self'`),
/// while allowing Leptos per-property `style:prop=...` / `style:--var=...` and Rust `let style =`.
fn find_whole_style_attr_in_rust(cleaned: &str) -> Option<usize> {
    let bytes = cleaned.as_bytes();
    let mut offset = 0;
    while let Some(rel) = cleaned[offset..].find("style") {
        let idx = offset + rel;
        let before_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let after = idx + 5;
        let after_ok = after == bytes.len() || !is_ident_byte(bytes[after]);
        if before_ok && after_ok && bytes.get(after) != Some(&b':') {
            let mut j = after;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'=') && bytes.get(j + 1) != Some(&b'=') {
                let prefix = cleaned[..idx].trim_end();
                let is_let_binding = prefix.ends_with("let") || prefix.ends_with("mut");
                if !is_let_binding {
                    let line = 1 + bytes[..idx].iter().filter(|&&c| c == b'\n').count();
                    return Some(line);
                }
            }
        }
        offset = after;
    }
    None
}

fn find_inline_style_in_html_tags(src: &str) -> Option<(usize, &'static str)> {
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end) = src[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            }
            break;
        }
        if bytes[i] == b'<' && bytes.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic()) {
            let tag_start = i;
            i += 1;
            let name_start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let tag_name = &src[name_start..i];
            if tag_name.eq_ignore_ascii_case("style") {
                let line = 1 + bytes[..tag_start].iter().filter(|&&c| c == b'\n').count();
                return Some((line, "inline <style> element violates style-src 'self'"));
            }
            let mut quote = 0u8;
            while i < bytes.len() {
                let c = bytes[i];
                if quote != 0 {
                    if c == quote {
                        quote = 0;
                    }
                    i += 1;
                    continue;
                }
                if c == b'"' || c == b'\'' {
                    quote = c;
                    i += 1;
                    continue;
                }
                if c == b'>' {
                    i += 1;
                    break;
                }
                if is_ident_byte(c) || c == b':' {
                    let attr_start = i;
                    while i < bytes.len() && (is_ident_byte(bytes[i]) || bytes[i] == b':') {
                        i += 1;
                    }
                    let attr = &src[attr_start..i];
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'=') && attr.eq_ignore_ascii_case("style") {
                        let line = 1 + bytes[..attr_start].iter().filter(|&&c| c == b'\n').count();
                        return Some((line, "whole-attribute style= violates style-src 'self'"));
                    }
                    continue;
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    None
}

fn scan_rust_csp_source(path: &str, src: &str) -> Result<()> {
    let cleaned = strip_c_like_comments(src);
    for sink in [
        "inner_html",
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "cssText",
    ] {
        if let Some(line) = contains_token(&cleaned, sink) {
            bail!("{path}:{line}: forbidden DOM/CSP sink `{sink}`");
        }
    }
    if let Some(line) = find_set_attribute_style(&cleaned) {
        bail!("{path}:{line}: forbidden setAttribute(\"style\", ...) under style-src 'self'");
    }
    if let Some(line) = find_whole_style_attr_in_rust(&cleaned) {
        bail!(
            "{path}:{line}: forbidden whole-attribute `style=` under style-src 'self' (use `style:prop=`)"
        );
    }
    Ok(())
}

fn scan_js_csp_source(path: &str, src: &str) -> Result<()> {
    let cleaned = strip_c_like_comments(src);
    for sink in ["innerHTML", "outerHTML", "insertAdjacentHTML", "cssText"] {
        if let Some(line) = contains_token(&cleaned, sink) {
            bail!("{path}:{line}: forbidden DOM/CSP sink `{sink}`");
        }
    }
    if let Some(line) = find_set_attribute_style(&cleaned) {
        bail!("{path}:{line}: forbidden setAttribute(\"style\", ...) under style-src 'self'");
    }
    if let Some((line, why)) = find_inline_style_in_html_tags(&cleaned) {
        bail!("{path}:{line}: {why}");
    }
    Ok(())
}

fn scan_html_csp_source(path: &str, src: &str) -> Result<()> {
    if let Some((line, why)) = find_inline_style_in_html_tags(src) {
        bail!("{path}:{line}: {why}");
    }
    Ok(())
}

fn collect_files_with_ext(
    dir: &Path,
    ext: &str,
    recursive: bool,
    out: &mut Vec<PathBuf>,
) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if recursive {
                collect_files_with_ext(&path, ext, true, out)?;
            }
        } else if ty.is_file() && path.extension().and_then(|s| s.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    Ok(())
}

fn verify_csp_and_dom_sinks(root: &Path, require_site_html: bool) -> Result<()> {
    let mut rs_files = Vec::new();
    collect_files_with_ext(
        &root.join("crates/monarr-ui/src"),
        "rs",
        true,
        &mut rs_files,
    )?;
    ensure!(
        !rs_files.is_empty(),
        "no Rust files found under crates/monarr-ui/src"
    );
    for path in rs_files {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let src = fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
        scan_rust_csp_source(&rel, &src)?;
    }

    let mut js_files = Vec::new();
    collect_files_with_ext(
        &root.join("crates/monarr-web/src/ui"),
        "js",
        false,
        &mut js_files,
    )?;
    ensure!(
        !js_files.is_empty(),
        "no JS files found under crates/monarr-web/src/ui"
    );
    for path in js_files {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let src = fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
        scan_js_csp_source(&rel, &src)?;
    }

    if require_site_html {
        let mut html_files = Vec::new();
        collect_files_with_ext(&root.join("site"), "html", true, &mut html_files)?;
        ensure!(!html_files.is_empty(), "no HTML files found under site/");
        for path in html_files {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            let src = fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
            scan_html_csp_source(&rel, &src)?;
        }
    }
    Ok(())
}

fn parse_js_string_array<'a>(src: &'a str, marker: &str) -> Result<Vec<&'a str>> {
    let start = src
        .find(marker)
        .with_context(|| format!("missing `{marker}` in site/js/main.js"))?;
    let after = &src[start + marker.len()..];
    let open = after.find('[').context("missing `[` after marker")?;
    let close = after[open..].find(']').context("missing `]` for array")?;
    let body = &after[open + 1..open + close];
    let mut items = Vec::new();
    let mut rest = body;
    while let Some(q1) = rest.find('\'') {
        let tail = &rest[q1 + 1..];
        let q2 = tail.find('\'').context("unterminated string in JS array")?;
        items.push(&tail[..q2]);
        rest = &tail[q2 + 1..];
    }
    Ok(items)
}

/// These Cargo flags add build capabilities without registering a separate
/// runtime module. The website and bundle checks must use the same list.
pub(super) fn is_runtime_module(flag: &str) -> bool {
    !matches!(
        flag,
        "archive" | "edge" | "maker" | "media-library" | "native-speech" | "reader-check"
    )
}

fn verify_site_and_brand_parity(root: &Path) -> Result<()> {
    let cargo_toml_str = fs::read_to_string(root.join("bin/monarr/Cargo.toml"))
        .context("reading bin/monarr/Cargo.toml")?;
    let cargo_toml: toml::Value =
        toml::from_str(&cargo_toml_str).context("parsing bin/monarr/Cargo.toml")?;
    let features = cargo_toml["features"]
        .as_table()
        .context("missing [features] in bin/monarr/Cargo.toml")?;
    let full_flags: BTreeSet<&str> = features["full"]
        .as_array()
        .context("missing features.full")?
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let nas_flags: BTreeSet<&str> = features["nas-mediacenter"]
        .as_array()
        .context("missing features.nas-mediacenter")?
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    ensure!(
        full_flags.len() == 31 && nas_flags.len() == 26,
        "unexpected Cargo feature counts: full={}, nas-mediacenter={} (expected 31 and 26)",
        full_flags.len(),
        nas_flags.len()
    );

    let main_js =
        fs::read_to_string(root.join("site/js/main.js")).context("reading site/js/main.js")?;
    let site_all = parse_js_string_array(&main_js, "const ALL_FEATURES =")?;
    let site_nas = parse_js_string_array(&main_js, "'nas-mediacenter':")?;
    ensure!(
        site_all.len() == 27,
        "site/js/main.js ALL_FEATURES has {} modules, expected 27 runtime modules",
        site_all.len()
    );
    ensure!(
        site_nas.len() == 22,
        "site/js/main.js nas-mediacenter preset has {} modules, expected 22 runtime modules",
        site_nas.len()
    );
    let expected_all: BTreeSet<&str> = full_flags
        .iter()
        .copied()
        .filter(|f| is_runtime_module(f))
        .collect();
    let expected_nas: BTreeSet<&str> = nas_flags
        .iter()
        .copied()
        .filter(|f| is_runtime_module(f))
        .collect();
    ensure!(
        site_all.iter().copied().collect::<BTreeSet<_>>() == expected_all,
        "site/js/main.js ALL_FEATURES drifted from bin/monarr/Cargo.toml runtime modules"
    );
    ensure!(
        site_nas.iter().copied().collect::<BTreeSet<_>>() == expected_nas,
        "site/js/main.js nas-mediacenter drifted from bin/monarr/Cargo.toml"
    );

    let index_html =
        fs::read_to_string(root.join("site/index.html")).context("reading site/index.html")?;
    let chip_count = index_html.matches("data-feature-chip=\"").count();
    ensure!(
        chip_count == 27,
        "site/index.html has {chip_count} data-feature-chip buttons, expected 27"
    );

    for svg in [
        "monarr-architecture-diagram.svg",
        "monarr-og-card.svg",
        "monarr-github-banner.svg",
    ] {
        let a = fs::read_to_string(root.join("brand/svg").join(svg))
            .with_context(|| format!("reading brand/svg/{svg}"))?;
        let b = fs::read_to_string(root.join("site/assets/brand").join(svg))
            .with_context(|| format!("reading site/assets/brand/{svg}"))?;
        ensure!(
            a == b,
            "SVG drift between brand/svg/{svg} and site/assets/brand/{svg}"
        );
    }

    let banned = [
        "monarr-bt",
        "Dual-Mode BT",
        "dual-mode BitTorrent",
        "SwarmPolicy::derive",
        "ensure_no_symlink_escape",
        "min_free_disk_gib",
        "fsync_on_complete",
        "low_disk_space_auto_pause",
        "25 Compile-Time Cargo Features",
        "24 compile-time Cargo",
        "24 modular capabilities",
    ];
    let mut doc_files = Vec::new();
    for ext in ["html", "js", "md", "svg"] {
        collect_files_with_ext(&root.join("site"), ext, true, &mut doc_files)?;
        collect_files_with_ext(&root.join("brand"), ext, true, &mut doc_files)?;
    }
    for path in doc_files {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let text = fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
        for needle in banned {
            if text.contains(needle) {
                bail!("{rel}: stale post-monarr-bt or feature-count string `{needle}`");
            }
        }
    }
    Ok(())
}

fn run_at(root: &Path, staged_dist: Option<&Path>) -> Result<()> {
    // `.dockerignore` excludes `site/` and `brand/` from container build contexts,
    // where `scripts/build_ui_wasm.sh` invokes `xtask bundle --staged-dist <dir>`.
    // Keep `site/` + `brand/` mandatory on normal `xtask bundle` runs and whenever
    // either directory is present on disk.
    let skip_public_site_brand =
        staged_dist.is_some() && !root.join("site").exists() && !root.join("brand").exists();
    verify_csp_and_dom_sinks(root, !skip_public_site_brand)?;
    if !skip_public_site_brand {
        verify_site_and_brand_parity(root)?;
    }
    let ui = root.join("crates/monarr-web/src/ui");
    let dist = ui.join("dist");
    let target_dist = staged_dist.unwrap_or(&dist);
    scan_dist_no_founder_leak(target_dist)?;
    let metrics = sizes(&ui, target_dist)?;
    check_budgets(&metrics)?;
    Ok(())
}

pub fn run(staged_dist: Option<&Path>) -> Result<()> {
    run_at(Path::new("."), staged_dist)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_ui_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "monarr-xtask-bundle-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join("dist")).unwrap();
        dir
    }

    fn seed_valid_ui(ui: &Path) {
        let dist = ui.join("dist");
        fs::write(dist.join("monarr_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        fs::write(dist.join("monarr_admin.wasm"), b"\0asm\x01\0\0\0a").unwrap();
        fs::write(dist.join("monarr_settings.wasm"), b"\0asm\x01\0\0\0s").unwrap();
        fs::write(
            dist.join("monarr_ui.js"),
            "export default function init(){}",
        )
        .unwrap();
        fs::write(dist.join("monarr_ui.css"), ":root{--bg:#000}").unwrap();
        fs::write(
            dist.join("index.html"),
            r#"<script data-globe-src="/assets/globe.js?v=__GLOBE_V__"></script>"#,
        )
        .unwrap();
        fs::write(dist.join("monarr_globe.js"), "export function g(){}").unwrap();
        fs::write(dist.join("monarr_globe_bg.wasm"), b"\0asm\x01\0\0\0g").unwrap();
        fs::write(dist.join("monarr_swarm.css"), ".swarm-shell{gap:1rem}").unwrap();
        fs::write(
            dist.join("monarr_swarm.js"),
            "export function mount_swarm(){} export function unmount_swarm(){}",
        )
        .unwrap();
        fs::write(dist.join("monarr_swarm_bg.wasm"), b"\0asm\x01\0\0\0s").unwrap();
        fs::write(
            dist.join("globe.min.js"),
            "const a='/assets/monarr-globe.js?v=__GLOBE_JS_V__',b='/assets/monarr-globe.wasm?v=__GLOBE_WASM_V__';",
        )
        .unwrap();
        fs::write(ui.join("player.js"), "export function openPlayer(){}").unwrap();
        fs::write(ui.join("reader.js"), "export function openReader(){}").unwrap();
        fs::write(ui.join("backlog.js"), "export function openBacklog(){}").unwrap();
        fs::write(ui.join("workflows.js"), "export function openWorkflow(){}").unwrap();
        fs::write(
            dist.join("monarr_boot.js"),
            "import i from'/assets/monarr-ui.js?v=__WASM_JS_V__';\
             document.addEventListener('click',async e=>{\
             if('play'in e)await import('/assets/monarr-player.js?v=__PLAYER_V__');\
             else if('read'in e)await import('/assets/monarr-reader.js?v=__READER_V__');\
             else if('workflow'in e)await import('/assets/monarr-workflows.js?v=__WORKFLOWS_V__');\
             else await import('/assets/monarr-backlog.js?v=__BACKLOG_V__');\
             },!0);\
             window.monarrLoadSwarm=async s=>{const c='/assets/monarr-swarm.css?v=__SWARM_CSS_V__';void c;const m=await import('/assets/monarr-swarm.js?v=__SWARM_JS_V__');await m.default({module_or_path:'/assets/monarr-swarm.wasm?v=__SWARM_WASM_V__'});m.mount_swarm(s);};\
             i('/assets/monarr-ui.wasm?v=__WASM_V__');",
        )
        .unwrap();
    }

    #[test]
    fn placeholder_scanner_detects_version_tokens_and_ignores_wasm_symbols() {
        assert_eq!(
            find_unresolved_placeholder("url='/a?v=__READER_V__'"),
            Some("__READER_V__")
        );
        assert_eq!(
            find_unresolved_placeholder("x='__GLOBE_WASM_V__'"),
            Some("__GLOBE_WASM_V__")
        );
        assert_eq!(
            find_unresolved_placeholder("function __wbg_init(){return __proto__;}"),
            None
        );
    }

    #[test]
    fn sizes_matches_render_boot_with_modules_byte_for_byte_and_resolves_all_placeholders() {
        let ui = temp_ui_dir("parity");
        seed_valid_ui(&ui);

        let metrics = sizes(&ui, &ui.join("dist")).expect("valid fixture bundle");
        assert!(metrics.lazy_globe.contains_key("monarr_globe.js"));
        assert!(metrics.lazy_globe.contains_key("monarr_globe_bg.wasm"));
        assert!(metrics.admin_wasm > 0);
        assert_eq!(metrics.lazy_js.len(), 4);

        let dist = ui.join("dist");
        let expected_boot = render_boot_with_swarm_css(
            &fs::read_to_string(dist.join("monarr_boot.js")).unwrap(),
            &short_hash(&fs::read(dist.join("monarr_ui.js")).unwrap()),
            &short_hash(&fs::read(ui.join("player.js")).unwrap()),
            &short_hash(&fs::read(ui.join("reader.js")).unwrap()),
            &short_hash(&fs::read(ui.join("backlog.js")).unwrap()),
            &short_hash(&fs::read(ui.join("workflows.js")).unwrap()),
            &short_hash(&fs::read(dist.join("monarr_swarm.css")).unwrap()),
            &short_hash(&fs::read(dist.join("monarr_swarm.js")).unwrap()),
            &short_hash(&fs::read(dist.join("monarr_swarm_bg.wasm")).unwrap()),
            &short_hash(&fs::read(dist.join("monarr_ui_bg.wasm")).unwrap()),
        );
        assert_eq!(find_unresolved_placeholder(&expected_boot), None);
        assert_eq!(
            metrics.startup["monarr_boot.js"],
            compress_gzip(expected_boot.as_bytes()).len()
        );

        let _ = fs::remove_dir_all(&ui);
    }

    #[test]
    fn sizes_rejects_unresolved_placeholders_in_boot_globe_or_ui_js() {
        for (file, extra) in [
            ("monarr_boot.js", "const x='__UNKNOWN_V__';"),
            ("globe.min.js", "const x='__GLOBE_EXTRA_V__';"),
            ("monarr_ui.js", "const x='__WASM_EXTRA_V__';"),
        ] {
            let ui = temp_ui_dir(file.trim_end_matches(".js"));
            seed_valid_ui(&ui);
            let path = ui.join("dist").join(file);
            let mut content = fs::read_to_string(&path).unwrap();
            content.push_str(extra);
            fs::write(&path, content).unwrap();

            let err = sizes(&ui, &ui.join("dist")).expect_err("must reject unresolved placeholder");
            assert!(
                err.to_string().contains("unresolved version placeholder"),
                "unexpected error for {file}: {err}"
            );
            let _ = fs::remove_dir_all(&ui);
        }
    }

    #[test]
    fn sizes_rejects_eager_startup_import_of_on_demand_modules() {
        for (tag, mutate) in [
            (
                "eager-iife",
                "(async()=>{await import('/assets/monarr-workflows.js?v=__WORKFLOWS_V__');})();",
            ),
            (
                "static-import",
                "import w from'/assets/monarr-workflows.js?v=__WORKFLOWS_V__';",
            ),
            (
                "listener-iife",
                "document.addEventListener('click',(()=>{import('/assets/monarr-workflows.js?v=__WORKFLOWS_V__');return()=>{};})(),!0);",
            ),
        ] {
            let ui = temp_ui_dir(tag);
            seed_valid_ui(&ui);
            let path = ui.join("dist").join("monarr_boot.js");
            let mut content = fs::read_to_string(&path).unwrap();
            if tag == "static-import" {
                content = format!("{mutate}{content}");
            } else {
                content.push_str(mutate);
            }
            fs::write(&path, content).unwrap();

            let err =
                sizes(&ui, &ui.join("dist")).expect_err("must reject eager on-demand import");
            assert!(
                err.to_string().contains("/assets/monarr-workflows.js"),
                "unexpected error for {tag}: {err}"
            );
            let _ = fs::remove_dir_all(&ui);
        }
    }

    #[test]
    fn check_budgets_enforces_startup_globe_admin_and_lazy_js_caps() {
        let mut startup = BTreeMap::new();
        startup.insert("monarr_ui_bg.wasm", 500_000);
        let mut lazy_globe = BTreeMap::new();
        lazy_globe.insert("globe.min.js", 32_000);
        lazy_globe.insert("monarr_globe.js", 3_000);
        lazy_globe.insert("monarr_globe_bg.wasm", 30_536);
        let mut lazy_js = BTreeMap::new();
        lazy_js.insert("workflows.js", 25_000);
        lazy_js.insert("player.js", 12_000);
        let mut lazy_swarm = BTreeMap::new();
        lazy_swarm.insert("monarr_swarm.js", 10_000);
        lazy_swarm.insert("monarr_swarm_bg.wasm", LAZY_SWARM_LIMIT_BYTES - 10_000);
        let mut metrics = BundleMetrics {
            startup,
            lazy_globe,
            admin_wasm: ADMIN_WASM_LIMIT_BYTES,
            settings_wasm: ADMIN_WASM_LIMIT_BYTES,
            lazy_js,
            lazy_swarm,
        };
        let (_, _, served, admin, js_sum, swarm_sum) =
            check_budgets(&metrics).expect("exact limits must pass");
        assert_eq!(served, LAZY_GLOBE_LIMIT_BYTES);
        assert_eq!(admin, ADMIN_WASM_LIMIT_BYTES);
        assert_eq!(js_sum, 37_000);
        assert_eq!(swarm_sum, LAZY_SWARM_LIMIT_BYTES);

        metrics
            .lazy_swarm
            .insert("monarr_swarm_bg.wasm", LAZY_SWARM_LIMIT_BYTES - 9_999);
        let err = check_budgets(&metrics).expect_err("131073 B lazy swarm must fail");
        assert!(err.to_string().contains("lazy swarm"), "{err}");
        metrics
            .lazy_swarm
            .insert("monarr_swarm_bg.wasm", LAZY_SWARM_LIMIT_BYTES - 10_000);

        metrics
            .startup
            .insert("monarr_ui_bg.wasm", STARTUP_LIMIT_BYTES);
        check_budgets(&metrics).expect("exact 2 MiB startup limit must pass");
        metrics
            .startup
            .insert("monarr_ui_bg.wasm", STARTUP_LIMIT_BYTES + 1);
        let err = check_budgets(&metrics).expect_err("2097153 B startup bundle must fail");
        assert!(err.to_string().contains("exceeds 2 MiB"), "{err}");
        metrics.startup.insert("monarr_ui_bg.wasm", 500_000);

        metrics.lazy_globe.insert("globe.min.js", 32_001);
        let err = check_budgets(&metrics).expect_err("65537 B combined globe must fail");
        assert!(err.to_string().contains("with loader"), "{err}");
        metrics.lazy_globe.insert("globe.min.js", 32_000);

        metrics.admin_wasm = ADMIN_WASM_LIMIT_BYTES + 1;
        let err = check_budgets(&metrics).expect_err("524289 B admin wasm must fail");
        assert!(err.to_string().contains("monarr_admin.wasm"), "{err}");
        metrics.admin_wasm = ADMIN_WASM_LIMIT_BYTES;

        metrics.settings_wasm = ADMIN_WASM_LIMIT_BYTES + 1;
        let err = check_budgets(&metrics).expect_err("524289 B settings wasm must fail");
        assert!(err.to_string().contains("monarr_settings.wasm"), "{err}");
        metrics.settings_wasm = ADMIN_WASM_LIMIT_BYTES;

        metrics
            .lazy_js
            .insert("workflows.js", LAZY_JS_MODULE_LIMIT_BYTES + 1);
        let err = check_budgets(&metrics).expect_err("32769 B single lazy JS module must fail");
        assert!(err.to_string().contains("workflows.js"), "{err}");
        metrics.lazy_js.insert("workflows.js", 25_000);
        metrics.lazy_js.insert("backlog.js", 20_000);
        metrics.lazy_js.insert("reader.js", 10_000);
        let err = check_budgets(&metrics).expect_err("67000 B total lazy_js must fail");
        assert!(err.to_string().contains("lazy JS"), "{err}");
    }

    #[test]
    fn csp_and_dom_sink_scanner_rejects_inline_style_and_html_sinks() {
        assert!(scan_html_csp_source("bad.html", r#"<div style="top:1px"></div>"#).is_err());
        assert!(scan_html_csp_source("bad.html", "<style>body{}</style>").is_err());
        assert!(scan_html_csp_source(
            "ok.html",
            r#"<div class="card"><code>innerHTML</code> is forbidden</div>"#
        )
        .is_ok());

        assert!(
            scan_rust_csp_source("bad.rs", r#"view! { <div style="top:1px"></div> }"#).is_err()
        );
        assert!(scan_rust_csp_source("bad.rs", r#"view! { <div inner_html=raw></div> }"#).is_err());
        assert!(
            scan_rust_csp_source("bad.rs", r#"el.set_attribute("style", "top:1px");"#).is_err()
        );
        assert!(scan_rust_csp_source(
            "ok.rs",
            r#"
            // Comment mentioning style="top:1px" and inner_html
            let style = el.style();
            let _ = style.set_property("top", "1px");
            view! { <div style:top="1px" style:--queue-row="44px"></div> }
            "#
        )
        .is_ok());

        assert!(scan_js_csp_source("bad.js", "el.innerHTML = x;").is_err());
        assert!(scan_js_csp_source("bad.js", "el.outerHTML = x;").is_err());
        assert!(scan_js_csp_source("bad.js", "el.insertAdjacentHTML('beforeend', x);").is_err());
        assert!(scan_js_csp_source("bad.js", "el.style.cssText = 'top:1px';").is_err());
        assert!(scan_js_csp_source("bad.js", "el.setAttribute('style', 'top:1px');").is_err());
        assert!(scan_js_csp_source("bad.js", r#"el.setAttribute("style", "top:1px");"#).is_err());
        assert!(scan_js_csp_source(
            "ok.js",
            "// innerHTML is forbidden\nel.style.setProperty('top', '1px');\nel.textContent = x;"
        )
        .is_ok());
    }

    #[test]
    fn repository_sources_pass_csp_and_site_brand_parity_gates() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        verify_csp_and_dom_sinks(&root, true).expect("repository CSP/DOM sink scan must pass");
        verify_site_and_brand_parity(&root).expect("site/ and brand/ parity check must pass");
    }

    #[test]
    fn docker_staged_dist_without_site_or_brand_still_enforces_ui_csp_and_budgets() {
        let root = temp_ui_dir("docker-context");
        let rust_src = root.join("crates/monarr-ui/src");
        let ui = root.join("crates/monarr-web/src/ui");
        fs::create_dir_all(&rust_src).unwrap();
        fs::create_dir_all(ui.join("dist")).unwrap();
        seed_valid_ui(&ui);
        fs::write(
            rust_src.join("lib.rs"),
            r#"pub fn ok() { let _ = "style:top"; }"#,
        )
        .unwrap();
        let staged_dist = ui.join("dist");

        // Docker `ui-builder` excludes `site/` and `brand/` via `.dockerignore` and passes `--staged-dist`.
        run_at(&root, Some(&staged_dist))
            .expect("staged_dist build without site/ and brand/ must pass");

        // Without `--staged-dist`, missing `site/` and `brand/` must still fail closed.
        let err = run_at(&root, None).expect_err("normal bundle check must require site/ & brand/");
        assert!(
            err.to_string().contains("no HTML files found under site/"),
            "unexpected error: {err}"
        );

        // Partial presence (`site/` without `brand/`) must still fail closed even with `--staged-dist`.
        fs::create_dir_all(root.join("site")).unwrap();
        let err = run_at(&root, Some(&staged_dist))
            .expect_err("partial site/ directory must not bypass parity check");
        assert!(
            err.to_string().contains("no HTML files found under site/"),
            "unexpected error: {err}"
        );
        fs::remove_dir_all(root.join("site")).unwrap();

        // Rust/JS CSP violations in `ui-builder` must still fail closed when `site/` & `brand/` are absent.
        fs::write(
            rust_src.join("lib.rs"),
            r#"pub fn bad() { view! { <div style="top:1px"></div> }; }"#,
        )
        .unwrap();
        let err = run_at(&root, Some(&staged_dist))
            .expect_err("CSP violation in monarr-ui must fail closed in Docker context");
        assert!(
            err.to_string().contains("whole-attribute `style=`"),
            "unexpected error: {err}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn founder_leak_scanner_and_swarm_lazy_gate_fail_closed() {
        let ui = temp_ui_dir("swarm-gate");
        seed_valid_ui(&ui);
        scan_dist_no_founder_leak(&ui.join("dist")).expect("clean dist must pass");
        fs::write(
            ui.join("dist/monarr_swarm.js"),
            "const x = 'Swarm_Root_SK';",
        )
        .unwrap();
        let err = scan_dist_no_founder_leak(&ui.join("dist")).expect_err("must reject leak");
        assert!(err.to_string().contains("Swarm_Root_SK"), "{err}");
        assert!(ensure_swarm_module_lazy("import '/assets/monarr-swarm.js?v=1';").is_err());
        assert!(ensure_swarm_module_lazy(
            "const l='/assets/monarr-swarm.css?v=0';window.monarrLoadSwarm=async s=>{const m=await import('/assets/monarr-swarm.js?v=1');await m.default({module_or_path:'/assets/monarr-swarm.wasm?v=2'});};"
        )
        .is_err());
        assert!(ensure_swarm_module_lazy(
            "window.monarrLoadSwarm=async s=>{const c='/assets/monarr-swarm.css?v=0';const m=await import('/assets/monarr-swarm.js?v=1');await m.default({module_or_path:'/assets/monarr-swarm.wasm?v=2'});};"
        )
        .is_ok());
        assert!(ensure_swarm_module_lazy(
            "window.monarrLoadSwarm=(async s=>{const c='/assets/monarr-swarm.css?v=0';const m=await import('/assets/monarr-swarm.js?v=1');await m.default({module_or_path:'/assets/monarr-swarm.wasm?v=2'});})();"
        )
        .is_err());
        let _ = fs::remove_dir_all(&ui);
    }
}
