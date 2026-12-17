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

fn sizes(ui: &Path, dist: &Path) -> Result<(Sizes, Sizes)> {
    let mut sizes = Sizes::new();
    let mut lazy = Sizes::new();
    let asset = |sizes: &mut Sizes, name| -> Result<String> {
        let raw = fs::read(dist.join(name)).with_context(|| format!("reading {name}"))?;
        ensure!(!raw.is_empty(), "empty asset {name}");
        sizes.insert(name, compress_gzip(&raw).len());
        Ok(short_hash(&raw))
    };
    let wasm = asset(&mut sizes, "monarr_ui_bg.wasm")?;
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
    Ok((sizes, lazy))
}

fn check_budgets(
    assets: &BTreeMap<&'static str, usize>,
    lazy: &BTreeMap<&'static str, usize>,
) -> Result<(usize, usize, usize)> {
    let total = assets.values().sum::<usize>();
    let limit = 1_048_576;
    let served_total_with_loader = lazy.values().sum::<usize>();
    let geometry = served_total_with_loader - lazy.get("globe.min.js").copied().unwrap_or(0);
    let geometry_limit = 65_536;
    println!(
        "{}",
        json!({
            "gzip_bytes": assets,
            "total": total,
            "limit": limit,
            "globe_on_demand": {
                "gzip_bytes": lazy,
                "total": geometry,
                "served_total_with_loader": served_total_with_loader,
                "limit": geometry_limit
            }
        })
    );
    ensure!(total <= limit, "gzipped startup bundle exceeds 1 MiB");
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
    let (assets, lazy) = sizes(ui, staged_dist.unwrap_or(&ui.join("dist")))?;
    check_budgets(&assets, &lazy)?;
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

        let (assets, lazy) = sizes(&ui, &ui.join("dist")).expect("valid fixture bundle");
        assert!(lazy.contains_key("monarr_globe.js"));
        assert!(lazy.contains_key("monarr_globe_bg.wasm"));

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
            assets["monarr_boot.js"],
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
    fn check_budgets_enforces_served_total_with_loader_cap() {
        let mut assets = BTreeMap::new();
        assets.insert("monarr_ui_bg.wasm", 500_000);
        let mut lazy = BTreeMap::new();
        lazy.insert("globe.min.js", 32_000);
        lazy.insert("monarr_globe.js", 3_000);
        lazy.insert("monarr_globe_bg.wasm", 30_536);
        let (_, _, served) = check_budgets(&assets, &lazy).expect("exact 64 KiB limit must pass");
        assert_eq!(served, 65_536);

        lazy.insert("globe.min.js", 32_001);
        let err = check_budgets(&assets, &lazy).expect_err("65537 B combined globe must fail");
        assert!(err.to_string().contains("with loader"), "{err}");
    }
}
