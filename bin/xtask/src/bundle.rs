//! Measure the same versioned bytes and gzip implementation as monarr-web.
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::Path};

#[path = "../../../crates/monarr-web/ui_bundle.rs"]
mod ui_bundle;
use ui_bundle::{
    compress_gzip, ensure_on_demand_modules_lazy, render_boot_with_all_modules, render_globe,
    short_hash,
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

pub const STARTUP_BUNDLE_LIMIT: usize = 1_048_576;
pub const GLOBE_ON_DEMAND_LIMIT: usize = 65_536;
pub const ADMIN_WASM_LIMIT: usize = 524_288;
pub const ON_DEMAND_JS_TOTAL_LIMIT: usize = 65_536;
pub const ON_DEMAND_JS_MODULE_LIMIT: usize = 32_768;

#[derive(Debug, Clone)]
struct BundleSizes {
    startup: Sizes,
    globe_lazy: Sizes,
    admin_wasm_gz: usize,
    js_on_demand: Sizes,
}

fn sizes(ui: &Path, dist: &Path) -> Result<BundleSizes> {
    let mut sizes = Sizes::new();
    let mut lazy = Sizes::new();
    let mut js_on_demand = Sizes::new();
    let asset = |sizes: &mut Sizes, name| -> Result<String> {
        let raw = fs::read(dist.join(name)).with_context(|| format!("reading {name}"))?;
        ensure!(!raw.is_empty(), "empty asset {name}");
        sizes.insert(name, compress_gzip(&raw).len());
        Ok(short_hash(&raw))
    };
    let wasm = asset(&mut sizes, "monarr_ui_bg.wasm")?;
    let admin_raw =
        fs::read(dist.join("monarr_admin.wasm")).context("reading monarr_admin.wasm")?;
    ensure!(!admin_raw.is_empty(), "empty asset monarr_admin.wasm");
    let admin_wasm_gz = compress_gzip(&admin_raw).len();
    let ui_js_raw =
        fs::read_to_string(dist.join("monarr_ui.js")).context("reading monarr_ui.js")?;
    ensure!(!ui_js_raw.is_empty(), "empty asset monarr_ui.js");
    ensure_no_unresolved_placeholders("monarr_ui.js", &ui_js_raw)?;
    sizes.insert("monarr_ui.js", compress_gzip(ui_js_raw.as_bytes()).len());
    let js = short_hash(ui_js_raw.as_bytes());
    asset(&mut sizes, "monarr_ui.css")?;
    let globe_raw = fs::read_to_string(dist.join("globe.min.js"))?;
    ensure!(
        globe_raw.contains("__GLOBE_JS_V__") && globe_raw.contains("__GLOBE_WASM_V__"),
        "missing globe module version placeholders"
    );
    let globe = render_globe(
        &globe_raw,
        &asset(&mut lazy, "monarr_globe.js")?,
        &asset(&mut lazy, "monarr_globe_bg.wasm")?,
    );
    ensure_no_unresolved_placeholders("globe.min.js", &globe)?;
    let index = fs::read_to_string(dist.join("index.html"))?;
    ensure!(
        index.contains(r#"data-globe-src="/assets/globe.js?v=__GLOBE_V__""#)
            && !index.contains(r#" src="/assets/globe.js"#),
        "globe renderer must be loaded on demand"
    );
    lazy.insert("globe.min.js", compress_gzip(globe.as_bytes()).len());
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
    js_on_demand.insert("player.js", compress_gzip(&player).len());
    js_on_demand.insert("reader.js", compress_gzip(&reader).len());
    js_on_demand.insert("backlog.js", compress_gzip(&backlog).len());
    js_on_demand.insert("workflows.js", compress_gzip(&workflows).len());
    let rendered = render_boot_with_all_modules(
        &boot,
        &js,
        &short_hash(&player),
        &short_hash(&reader),
        &short_hash(&backlog),
        &short_hash(&workflows),
        &wasm,
    );
    ensure_no_unresolved_placeholders("monarr_boot.js", &rendered)?;
    ensure_on_demand_modules_lazy(&rendered).map_err(|e| anyhow::anyhow!(e))?;
    sizes.insert("monarr_boot.js", compress_gzip(rendered.as_bytes()).len());
    Ok(BundleSizes {
        startup: sizes,
        globe_lazy: lazy,
        admin_wasm_gz,
        js_on_demand,
    })
}

fn check_budgets(measured: &BundleSizes) -> Result<(usize, usize, usize)> {
    let assets = &measured.startup;
    let lazy = &measured.globe_lazy;
    let total = assets.values().sum::<usize>();
    let limit = STARTUP_BUNDLE_LIMIT;
    let served_total_with_loader = lazy.values().sum::<usize>();
    let geometry = served_total_with_loader - lazy.get("globe.min.js").copied().unwrap_or(0);
    let geometry_limit = GLOBE_ON_DEMAND_LIMIT;
    let js_on_demand_total = measured.js_on_demand.values().sum::<usize>();
    println!(
        "{}",
        json!({
            "gzip_bytes": assets,
            "total": total,
            "limit": limit,
            "headroom_bytes": limit.saturating_sub(total),
            "admin_on_demand": {
                "monarr_admin.wasm": measured.admin_wasm_gz,
                "limit": ADMIN_WASM_LIMIT,
                "headroom_bytes": ADMIN_WASM_LIMIT.saturating_sub(measured.admin_wasm_gz),
            },
            "js_on_demand": {
                "gzip_bytes": measured.js_on_demand,
                "total": js_on_demand_total,
                "limit": ON_DEMAND_JS_TOTAL_LIMIT,
                "module_limit": ON_DEMAND_JS_MODULE_LIMIT,
                "headroom_bytes": ON_DEMAND_JS_TOTAL_LIMIT.saturating_sub(js_on_demand_total),
            },
            "globe_on_demand": {
                "gzip_bytes": lazy,
                "total": geometry,
                "served_total_with_loader": served_total_with_loader,
                "limit": geometry_limit,
                "headroom_bytes": geometry_limit.saturating_sub(served_total_with_loader),
            }
        })
    );
    ensure!(total <= limit, "gzipped startup bundle exceeds 1 MiB");
    ensure!(
        measured.admin_wasm_gz <= ADMIN_WASM_LIMIT,
        "gzipped on-demand monarr_admin.wasm ({} B) exceeds 512 KiB ({ADMIN_WASM_LIMIT} B)",
        measured.admin_wasm_gz
    );
    for (module, &bytes) in &measured.js_on_demand {
        ensure!(
            bytes <= ON_DEMAND_JS_MODULE_LIMIT,
            "gzipped on-demand JS module {module} ({bytes} B) exceeds 32 KiB ({ON_DEMAND_JS_MODULE_LIMIT} B)"
        );
    }
    ensure!(
        js_on_demand_total <= ON_DEMAND_JS_TOTAL_LIMIT,
        "gzipped on-demand JS bundle total ({js_on_demand_total} B) exceeds 64 KiB ({ON_DEMAND_JS_TOTAL_LIMIT} B)"
    );
    ensure!(
        geometry <= geometry_limit,
        "gzipped on-demand globe exceeds 64 KiB"
    );
    ensure!(
        served_total_with_loader <= geometry_limit,
        "gzipped on-demand globe with loader exceeds 64 KiB"
    );
    if total > 921_600 {
        eprintln!("warning: startup bundle exceeds 900 KiB");
    }
    Ok((total, geometry, served_total_with_loader))
}

pub fn run(staged_dist: Option<&Path>) -> Result<()> {
    let ui = Path::new("crates/monarr-web/src/ui");
    let measured = sizes(ui, staged_dist.unwrap_or(&ui.join("dist")))?;
    check_budgets(&measured)?;
    Ok(())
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

        let measured = sizes(&ui, &ui.join("dist")).expect("valid fixture bundle");
        assert!(measured.globe_lazy.contains_key("monarr_globe.js"));
        assert!(measured.globe_lazy.contains_key("monarr_globe_bg.wasm"));
        assert!(measured.admin_wasm_gz > 0);
        assert_eq!(measured.js_on_demand.len(), 4);

        let dist = ui.join("dist");
        let expected_boot = render_boot_with_all_modules(
            &fs::read_to_string(dist.join("monarr_boot.js")).unwrap(),
            &short_hash(&fs::read(dist.join("monarr_ui.js")).unwrap()),
            &short_hash(&fs::read(ui.join("player.js")).unwrap()),
            &short_hash(&fs::read(ui.join("reader.js")).unwrap()),
            &short_hash(&fs::read(ui.join("backlog.js")).unwrap()),
            &short_hash(&fs::read(ui.join("workflows.js")).unwrap()),
            &short_hash(&fs::read(dist.join("monarr_ui_bg.wasm")).unwrap()),
        );
        assert_eq!(find_unresolved_placeholder(&expected_boot), None);
        assert_eq!(
            measured.startup["monarr_boot.js"],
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

            let err = sizes(&ui, &ui.join("dist")).expect_err("must reject eager on-demand import");
            assert!(
                err.to_string().contains("/assets/monarr-workflows.js"),
                "unexpected error for {tag}: {err}"
            );
            let _ = fs::remove_dir_all(&ui);
        }
    }

    #[test]
    fn check_budgets_enforces_served_total_with_loader_and_on_demand_caps() {
        let mut startup = BTreeMap::new();
        startup.insert("monarr_ui_bg.wasm", 500_000);
        let mut globe_lazy = BTreeMap::new();
        globe_lazy.insert("globe.min.js", 32_000);
        globe_lazy.insert("monarr_globe.js", 3_000);
        globe_lazy.insert("monarr_globe_bg.wasm", 30_536);
        let mut js_on_demand = BTreeMap::new();
        js_on_demand.insert("workflows.js", 24_000);
        js_on_demand.insert("player.js", 12_000);
        js_on_demand.insert("backlog.js", 5_000);
        js_on_demand.insert("reader.js", 4_000);

        let mut measured = BundleSizes {
            startup,
            globe_lazy,
            admin_wasm_gz: ADMIN_WASM_LIMIT,
            js_on_demand,
        };
        let (_, _, served) = check_budgets(&measured).expect("exact limits must pass");
        assert_eq!(served, 65_536);

        measured.globe_lazy.insert("globe.min.js", 32_001);
        let err = check_budgets(&measured).expect_err("65537 B combined globe must fail");
        assert!(err.to_string().contains("with loader"), "{err}");
        measured.globe_lazy.insert("globe.min.js", 32_000);

        measured.admin_wasm_gz = ADMIN_WASM_LIMIT + 1;
        let admin_err = check_budgets(&measured).expect_err("oversized admin wasm must fail");
        assert!(
            admin_err.to_string().contains("monarr_admin.wasm"),
            "{admin_err}"
        );
        measured.admin_wasm_gz = ADMIN_WASM_LIMIT;

        measured
            .js_on_demand
            .insert("workflows.js", ON_DEMAND_JS_MODULE_LIMIT + 1);
        let js_err = check_budgets(&measured).expect_err("oversized on-demand JS module must fail");
        assert!(js_err.to_string().contains("workflows.js"), "{js_err}");
    }
}
