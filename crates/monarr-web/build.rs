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

fn short_etag(raw: &[u8]) -> String {
    let digest = Sha256::digest(raw);
    let mut hex_out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex_out, "{b:02x}");
    }
    format!("\"{hex_out}\"")
}

fn emit_asset(out_dir: &Path, meta: &mut String, const_name: &str, out_name: &str, raw: &[u8]) {
    let gz = compress_gzip(raw);
    fs::write(out_dir.join(out_name), &gz).expect("write compressed ui asset");
    let etag = short_etag(raw);
    use std::fmt::Write as _;
    let _ = writeln!(meta, "pub(crate) const {const_name}: &str = {etag:?};");
}

fn main() {
    let ui_dir = Path::new("src/ui");
    for file in [
        "index.html",
        "app.css",
        "app.js",
        "globe.js",
        "world_land.bin",
        "world_borders.bin",
        "world_fiber.bin",
    ] {
        println!("cargo:rerun-if-changed=src/ui/{file}");
    }

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR set by Cargo");
    let out_path = Path::new(&out_dir);

    let index_html = fs::read_to_string(ui_dir.join("index.html")).expect("read ui/index.html");
    let app_css = fs::read_to_string(ui_dir.join("app.css")).expect("read ui/app.css");
    let app_js = fs::read_to_string(ui_dir.join("app.js")).expect("read ui/app.js");
    let rendered_dashboard = index_html
        .replace("/*__MONARR_CSS__*/", &app_css)
        .replace("/*__MONARR_JS__*/", &app_js);

    let mut meta = String::new();
    emit_asset(
        out_path,
        &mut meta,
        "DASHBOARD_HTML_ETAG",
        "dashboard.html.gz",
        rendered_dashboard.as_bytes(),
    );

    let globe_js = fs::read(ui_dir.join("globe.js")).expect("read ui/globe.js");
    emit_asset(out_path, &mut meta, "GLOBE_JS_ETAG", "globe.js.gz", &globe_js);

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

    fs::write(out_path.join("ui_assets_meta.rs"), meta).expect("write ui_assets_meta.rs");
}
