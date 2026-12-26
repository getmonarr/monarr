mod ui_bundle;
use std::{env, fs, path::Path};
use ui_bundle::{
    compress_gzip, ensure_on_demand_modules_lazy, ensure_swarm_module_lazy,
    render_boot_with_swarm_css, render_globe, short_hash,
};

fn emit_asset(
    out_dir: &Path,
    meta: &mut String,
    const_name: &str,
    out_name: &str,
    raw: &[u8],
) -> String {
    let gz = compress_gzip(raw);
    fs::write(out_dir.join(out_name), &gz).expect("write compressed ui asset");
    let hash = short_hash(raw);
    let etag = format!("\"{hash}\"");
    use std::fmt::Write as _;
    let _ = writeln!(meta, "pub(crate) const {const_name}: &str = {etag:?};");
    hash
}

fn main() {
    println!("cargo:rerun-if-changed=ui_bundle.rs");
    let ui_dir = Path::new("src/ui");
    let dist_dir = ui_dir.join("dist");

    for file in [
        "dist/globe.min.js",
        "dist/monarr_globe.js",
        "dist/monarr_globe_bg.wasm",
        "dist/monarr_swarm.css",
        "dist/monarr_swarm.js",
        "dist/monarr_swarm_bg.wasm",
        "world_land.bin",
        "world_borders.bin",
        "world_fiber.bin",
        "dist/index.html",
        "dist/monarr_ui.css",
        "dist/monarr_ui.js",
        "dist/monarr_ui_bg.wasm",
        "dist/monarr_admin.wasm",
        "dist/monarr_settings.wasm",
        "dist/monarr_boot.js",
        "player.js",
        "reader.js",
        "backlog.js",
        "workflows.js",
    ] {
        println!("cargo:rerun-if-changed=src/ui/{file}");
    }

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR set by Cargo");
    let out_path = Path::new(&out_dir);
    let mut meta = String::new();

    let geometry_js = emit_asset(
        out_path,
        &mut meta,
        "GEOMETRY_JS_ETAG",
        "monarr_globe.js.gz",
        &fs::read(dist_dir.join("monarr_globe.js")).expect("read ui/dist/monarr_globe.js"),
    );
    let geometry_wasm = emit_asset(
        out_path,
        &mut meta,
        "GEOMETRY_WASM_ETAG",
        "monarr_globe_bg.wasm.gz",
        &fs::read(dist_dir.join("monarr_globe_bg.wasm"))
            .expect("read ui/dist/monarr_globe_bg.wasm"),
    );
    // Hash the importer after pinning the exact module pair. A change to
    // either file invalidates globe.js and then its dashboard reference.
    let globe_raw =
        fs::read_to_string(dist_dir.join("globe.min.js")).expect("read ui/dist/globe.min.js");
    let globe_js = render_globe(&globe_raw, &geometry_js, &geometry_wasm);
    let globe_v = emit_asset(
        out_path,
        &mut meta,
        "GLOBE_JS_ETAG",
        "globe.js.gz",
        globe_js.as_bytes(),
    );

    let world_land = fs::read(ui_dir.join("world_land.bin")).expect("read ui/world_land.bin");
    emit_asset(
        out_path,
        &mut meta,
        "WORLD_LAND_ETAG",
        "world_land.bin.gz",
        &world_land,
    );

    let world_borders =
        fs::read(ui_dir.join("world_borders.bin")).expect("read ui/world_borders.bin");
    emit_asset(
        out_path,
        &mut meta,
        "WORLD_BORDERS_ETAG",
        "world_borders.bin.gz",
        &world_borders,
    );

    let world_fiber = fs::read(ui_dir.join("world_fiber.bin")).expect("read ui/world_fiber.bin");
    emit_asset(
        out_path,
        &mut meta,
        "WORLD_FIBER_ETAG",
        "world_fiber.bin.gz",
        &world_fiber,
    );

    let ui_css = fs::read(dist_dir.join("monarr_ui.css")).expect("read ui/dist/monarr_ui.css");
    let css_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_UI_CSS_ETAG",
        "monarr_ui.css.gz",
        &ui_css,
    );

    let ui_js = fs::read(dist_dir.join("monarr_ui.js")).expect("read ui/dist/monarr_ui.js");
    let wasm_js_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_UI_JS_ETAG",
        "monarr_ui.js.gz",
        &ui_js,
    );

    let ui_wasm =
        fs::read(dist_dir.join("monarr_ui_bg.wasm")).expect("read ui/dist/monarr_ui_bg.wasm");
    let wasm_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_UI_WASM_ETAG",
        "monarr_ui_bg.wasm.gz",
        &ui_wasm,
    );

    let admin =
        fs::read(dist_dir.join("monarr_admin.wasm")).expect("read ui/dist/monarr_admin.wasm");
    let admin_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_ADMIN_WASM_ETAG",
        "monarr_admin.wasm.gz",
        &admin,
    );
    let settings =
        fs::read(dist_dir.join("monarr_settings.wasm")).expect("read ui/dist/monarr_settings.wasm");
    let settings_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_SETTINGS_WASM_ETAG",
        "monarr_settings.wasm.gz",
        &settings,
    );
    let boot_raw = fs::read_to_string(dist_dir.join("monarr_boot.js")).expect("read boot script");
    assert!(
        boot_raw.contains(&format!("/assets/monarr-admin.wasm?v={admin_v}")),
        "mismatched admin module"
    );
    assert!(
        boot_raw.contains(&format!("/assets/monarr-settings.wasm?v={settings_v}")),
        "mismatched settings module"
    );

    let player = fs::read(ui_dir.join("player.js")).expect("read ui/player.js");
    let player_v = emit_asset(
        out_path,
        &mut meta,
        "PLAYER_JS_ETAG",
        "player.js.gz",
        &player,
    );
    let reader = fs::read(ui_dir.join("reader.js")).expect("read ui/reader.js");
    let reader_v = emit_asset(
        out_path,
        &mut meta,
        "READER_JS_ETAG",
        "reader.js.gz",
        &reader,
    );
    let backlog = fs::read(ui_dir.join("backlog.js")).expect("read ui/backlog.js");
    let backlog_v = emit_asset(
        out_path,
        &mut meta,
        "BACKLOG_JS_ETAG",
        "backlog.js.gz",
        &backlog,
    );
    let workflows = fs::read(ui_dir.join("workflows.js")).expect("read ui/workflows.js");
    let workflows_v = emit_asset(
        out_path,
        &mut meta,
        "WORKFLOWS_JS_ETAG",
        "workflows.js.gz",
        &workflows,
    );
    let swarm_css =
        fs::read(dist_dir.join("monarr_swarm.css")).expect("read ui/dist/monarr_swarm.css");
    let swarm_css_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_SWARM_CSS_ETAG",
        "monarr_swarm.css.gz",
        &swarm_css,
    );
    let swarm_js =
        fs::read(dist_dir.join("monarr_swarm.js")).expect("read ui/dist/monarr_swarm.js");
    let swarm_js_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_SWARM_JS_ETAG",
        "monarr_swarm.js.gz",
        &swarm_js,
    );
    let swarm_wasm =
        fs::read(dist_dir.join("monarr_swarm_bg.wasm")).expect("read ui/dist/monarr_swarm_bg.wasm");
    let swarm_wasm_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_SWARM_WASM_ETAG",
        "monarr_swarm_bg.wasm.gz",
        &swarm_wasm,
    );
    let boot_js = render_boot_with_swarm_css(
        &boot_raw,
        &wasm_js_v,
        &player_v,
        &reader_v,
        &backlog_v,
        &workflows_v,
        &swarm_css_v,
        &swarm_js_v,
        &swarm_wasm_v,
        &wasm_v,
    );
    ensure_on_demand_modules_lazy(&boot_js).expect("ensure on-demand UI modules stay lazy");
    ensure_swarm_module_lazy(&boot_js).expect("ensure monarr-swarm module stays lazy");
    let boot_v = emit_asset(
        out_path,
        &mut meta,
        "MONARR_BOOT_JS_ETAG",
        "monarr_boot.js.gz",
        boot_js.as_bytes(),
    );

    let index_raw =
        fs::read_to_string(dist_dir.join("index.html")).expect("read ui/dist/index.html");
    let rendered_dashboard = index_raw
        .replace("__CSS_V__", &css_v)
        .replace("__GLOBE_V__", &globe_v)
        .replace("__BOOT_V__", &boot_v);
    emit_asset(
        out_path,
        &mut meta,
        "DASHBOARD_HTML_ETAG",
        "dashboard.html.gz",
        rendered_dashboard.as_bytes(),
    );

    fs::write(out_path.join("ui_assets_meta.rs"), meta).expect("write ui_assets_meta.rs");
}
