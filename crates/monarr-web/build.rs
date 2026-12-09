use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;

fn compress_gzip(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 3), Compression::best());
    enc.write_all(raw).expect("gzip compress ui asset");
    enc.finish().expect("finish gzip ui asset")
}

fn short_hash(raw: &[u8]) -> String {
    let digest = Sha256::digest(raw);
    let mut hex_out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex_out, "{b:02x}");
    }
    hex_out
}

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
    let ui_dir = Path::new("src/ui");
    let dist_dir = ui_dir.join("dist");

    for file in [
        "dist/globe.min.js",
        "world_land.bin",
        "world_borders.bin",
        "world_fiber.bin",
        "dist/index.html",
        "dist/monarr_ui.css",
        "dist/monarr_ui.js",
        "dist/monarr_ui_bg.wasm",
        "dist/monarr_boot.js",
    ] {
        println!("cargo:rerun-if-changed=src/ui/{file}");
    }

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR set by Cargo");
    let out_path = Path::new(&out_dir);
    let mut meta = String::new();

    let globe_js = fs::read(dist_dir.join("globe.min.js")).expect("read ui/dist/globe.min.js");
    let globe_v = emit_asset(
        out_path,
        &mut meta,
        "GLOBE_JS_ETAG",
        "globe.js.gz",
        &globe_js,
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

    let boot_raw =
        fs::read_to_string(dist_dir.join("monarr_boot.js")).expect("read ui/dist/monarr_boot.js");
    let boot_js = boot_raw
        .replace("__WASM_JS_V__", &wasm_js_v)
        .replace("__WASM_V__", &wasm_v);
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
