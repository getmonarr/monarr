use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use std::io::Write;

pub fn compress_gzip(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 3), Compression::best());
    enc.write_all(raw).expect("gzip compress ui asset");
    let gzip = enc.finish().expect("finish gzip ui asset");

    // The WASM and globe loader have separate wire budgets. Use one extra
    // pass on large assets only and keep the smaller representation.
    if raw.len() >= 32 * 1024 {
        let options = zopfli::Options {
            iteration_count: std::num::NonZeroU64::MIN,
            ..Default::default()
        };
        let mut optimized = Vec::with_capacity(gzip.len());
        zopfli::compress(options, zopfli::Format::Gzip, raw, &mut optimized)
            .expect("gzip compress large UI WASM");
        if optimized.len() < gzip.len() {
            return optimized;
        }
    }
    gzip
}

pub fn short_hash(raw: &[u8]) -> String {
    let digest = Sha256::digest(raw);
    let mut hex_out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex_out, "{b:02x}");
    }
    hex_out
}

pub fn render_boot(boot_raw: &str, wasm_js_v: &str, player_v: &str, wasm_v: &str) -> String {
    boot_raw
        .replace("__WASM_JS_V__", wasm_js_v)
        .replace("__PLAYER_V__", player_v)
        .replace("__WASM_V__", wasm_v)
}

/// Render `monarr_boot.js` with cache-busting hashes for all on-demand UI modules.
pub fn render_boot_with_modules(
    boot_raw: &str,
    wasm_js_v: &str,
    player_v: &str,
    reader_v: &str,
    backlog_v: &str,
    wasm_v: &str,
) -> String {
    render_boot(boot_raw, wasm_js_v, player_v, wasm_v)
        .replace("__READER_V__", reader_v)
        .replace("__BACKLOG_V__", backlog_v)
}

/// Render `monarr_boot.js` with cache-busting hashes for all on-demand UI modules including `workflows.js`.
pub fn render_boot_with_all_modules(
    boot_raw: &str,
    wasm_js_v: &str,
    player_v: &str,
    reader_v: &str,
    backlog_v: &str,
    workflows_v: &str,
    wasm_v: &str,
) -> String {
    render_boot_with_modules(boot_raw, wasm_js_v, player_v, reader_v, backlog_v, wasm_v)
        .replace("__WORKFLOWS_V__", workflows_v)
}

/// Render `monarr_boot.js` with cache-busting hashes including the lazy `monarr-swarm` WASM module.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn render_boot_with_swarm(
    boot_raw: &str,
    wasm_js_v: &str,
    player_v: &str,
    reader_v: &str,
    backlog_v: &str,
    workflows_v: &str,
    swarm_js_v: &str,
    swarm_wasm_v: &str,
    wasm_v: &str,
) -> String {
    render_boot_with_all_modules(
        boot_raw,
        wasm_js_v,
        player_v,
        reader_v,
        backlog_v,
        workflows_v,
        wasm_v,
    )
    .replace("__SWARM_JS_V__", swarm_js_v)
    .replace("__SWARM_WASM_V__", swarm_wasm_v)
}

/// Render `monarr_boot.js` with cache-busting hashes including the lazy `monarr-swarm` WASM module and CSS.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn render_boot_with_swarm_css(
    boot_raw: &str,
    wasm_js_v: &str,
    player_v: &str,
    reader_v: &str,
    backlog_v: &str,
    workflows_v: &str,
    swarm_css_v: &str,
    swarm_js_v: &str,
    swarm_wasm_v: &str,
    wasm_v: &str,
) -> String {
    render_boot_with_swarm(
        boot_raw,
        wasm_js_v,
        player_v,
        reader_v,
        backlog_v,
        workflows_v,
        swarm_js_v,
        swarm_wasm_v,
        wasm_v,
    )
    .replace("__SWARM_CSS_V__", swarm_css_v)
}

#[allow(dead_code)]
pub const ON_DEMAND_SWARM_CSS: &str = "/assets/monarr-swarm.css";
#[allow(dead_code)]
pub const ON_DEMAND_SWARM_JS: &str = "/assets/monarr-swarm.js";
#[allow(dead_code)]
pub const ON_DEMAND_SWARM_WASM: &str = "/assets/monarr-swarm.wasm";

pub fn render_globe(source: &str, js: &str, wasm: &str) -> String {
    source
        .replace("__GLOBE_JS_V__", js)
        .replace("__GLOBE_WASM_V__", wasm)
}

pub const ON_DEMAND_UI_MODULES: &[&str] = &[
    "/assets/monarr-player.js",
    "/assets/monarr-reader.js",
    "/assets/monarr-backlog.js",
    "/assets/monarr-workflows.js",
];

#[derive(Debug, Clone, Copy)]
enum JsTok {
    Ident(usize, usize),
    Str {
        start: usize,
        end: usize,
        inner_start: usize,
        inner_end: usize,
    },
    Punct(u8, usize),
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn scan_js_tokens(src: &str) -> Vec<JsTok> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // String / template literal
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            let inner_start = i;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == quote {
                    break;
                }
                i += 1;
            }
            let inner_end = i.min(len);
            if i < len && bytes[i] == quote {
                i += 1;
            }
            out.push(JsTok::Str {
                start,
                end: i,
                inner_start,
                inner_end,
            });
            continue;
        }
        if is_js_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_js_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(JsTok::Ident(start, i));
            continue;
        }
        out.push(JsTok::Punct(b, i));
        i += 1;
    }
    out
}

/// Fail-closed verification that every on-demand UI module in `ON_DEMAND_UI_MODULES`:
/// 1. Appears at least once in `boot_js`.
/// 2. Appears ONLY inside a string literal immediately preceded by dynamic `import(`.
/// 3. Appears ONLY inside an `addEventListener('click', ...)` handler body (`brace_depth >= 1`)
///    that is not immediately invoked (IIFE) during listener registration.
pub fn ensure_on_demand_modules_lazy(boot_js: &str) -> Result<(), String> {
    let toks = scan_js_tokens(boot_js);
    let mut click_bodies: Vec<(usize, usize)> = Vec::new();

    // 1. Collect valid `addEventListener('click', <handler>)` body byte spans.
    let mut idx = 0;
    while idx + 4 < toks.len() {
        let is_add_listener =
            matches!(toks[idx], JsTok::Ident(s, e) if &boot_js[s..e] == "addEventListener");
        let has_open_paren = matches!(toks[idx + 1], JsTok::Punct(b'(', _));
        let is_click_str = matches!(
            toks[idx + 2],
            JsTok::Str { inner_start, inner_end, .. } if &boot_js[inner_start..inner_end] == "click"
        );
        let has_comma = matches!(toks[idx + 3], JsTok::Punct(b',', _));
        if is_add_listener && has_open_paren && is_click_str && has_comma {
            // Find matching ')' for addEventListener(
            let mut paren_depth: usize = 1;
            let mut j = idx + 2;
            let mut call_end = None;
            while j < toks.len() {
                match toks[j] {
                    JsTok::Punct(b'(', _) => paren_depth += 1,
                    JsTok::Punct(b')', _) => {
                        paren_depth -= 1;
                        if paren_depth == 0 {
                            call_end = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if let Some(end_tok) = call_end {
                // Scan the second argument (handler) until top-level comma or call_end.
                let mut h = idx + 4;
                let mut h_paren: usize = 0;
                let mut h_brace: usize = 0;
                let mut body_open: Option<usize> = None;
                let mut candidate_span: Option<(usize, usize)> = None;
                let mut has_iife = false;
                while h < end_tok {
                    match toks[h] {
                        JsTok::Punct(b',', _) if h_paren == 0 && h_brace == 0 => break,
                        JsTok::Punct(b'(', _) => {
                            h_paren += 1;
                        }
                        JsTok::Punct(b')', _) => {
                            h_paren = h_paren.saturating_sub(1);
                            if h_brace == 0
                                && h + 1 < end_tok
                                && matches!(toks[h + 1], JsTok::Punct(b'(', _))
                            {
                                has_iife = true;
                            }
                        }
                        JsTok::Punct(b'{', pos) => {
                            if h_brace == 0 && body_open.is_none() {
                                body_open = Some(pos);
                            }
                            h_brace += 1;
                        }
                        JsTok::Punct(b'}', pos) if h_brace > 0 => {
                            h_brace -= 1;
                            if h_brace == 0 {
                                if h + 1 < end_tok && matches!(toks[h + 1], JsTok::Punct(b'(', _)) {
                                    has_iife = true;
                                } else if let Some(open_pos) = body_open {
                                    if candidate_span.is_none() {
                                        candidate_span = Some((open_pos, pos));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    h += 1;
                }
                if !has_iife {
                    if let Some(span) = candidate_span {
                        click_bodies.push(span);
                    }
                }
            }
        }
        idx += 1;
    }

    // 2. Verify every occurrence of every on-demand UI module is a dynamic import() inside a click handler body.
    let mut counts = vec![0usize; ON_DEMAND_UI_MODULES.len()];
    for (ti, tok) in toks.iter().enumerate() {
        let JsTok::Str {
            start,
            end,
            inner_start,
            inner_end,
        } = *tok
        else {
            continue;
        };
        let literal = &boot_js[inner_start..inner_end];
        for (mi, prefix) in ON_DEMAND_UI_MODULES.iter().enumerate() {
            if !literal.contains(prefix) {
                continue;
            }
            counts[mi] += 1;
            let preceded_by_dynamic_import = ti >= 2
                && matches!(toks[ti - 1], JsTok::Punct(b'(', _))
                && matches!(toks[ti - 2], JsTok::Ident(s, e) if &boot_js[s..e] == "import")
                && !(ti >= 3 && matches!(toks[ti - 3], JsTok::Punct(b'.', _)));
            if !preceded_by_dynamic_import {
                return Err(format!(
                    "on-demand UI module '{prefix}' must only be loaded via dynamic import()"
                ));
            }
            let inside_click = click_bodies
                .iter()
                .any(|&(b_start, b_end)| b_start < start && end <= b_end);
            if !inside_click {
                return Err(format!(
                    "eager startup import of on-demand UI module '{prefix}' outside click handler is forbidden"
                ));
            }
        }
    }

    for (mi, prefix) in ON_DEMAND_UI_MODULES.iter().enumerate() {
        if counts[mi] == 0 {
            return Err(format!(
                "missing on-demand UI module dynamic import for '{prefix}' in monarr_boot.js"
            ));
        }
    }
    Ok(())
}

/// Fail-closed verification that the lazy `monarr-swarm` WASM module is never eagerly imported
/// at startup: `/assets/monarr-swarm.js` and `/assets/monarr-swarm.wasm` may appear ONLY inside
/// the body of `window.monarrLoadSwarm = async (...) => { ... }`, and `.js` must only be loaded
/// via dynamic `import()`.
#[allow(dead_code)]
pub fn ensure_swarm_module_lazy(boot_js: &str) -> Result<(), String> {
    let toks = scan_js_tokens(boot_js);
    let mut loader_bodies: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0;
    while idx + 5 < toks.len() {
        let is_window = matches!(toks[idx], JsTok::Ident(s, e) if &boot_js[s..e] == "window");
        let is_dot = matches!(toks[idx + 1], JsTok::Punct(b'.', _));
        let is_name =
            matches!(toks[idx + 2], JsTok::Ident(s, e) if &boot_js[s..e] == "monarrLoadSwarm");
        let is_eq = matches!(toks[idx + 3], JsTok::Punct(b'=', _));
        if is_window && is_dot && is_name && is_eq {
            let mut j = idx + 4;
            let mut depth = 0usize;
            let mut open_pos = None;
            let mut close_pos = None;
            while j < toks.len() {
                match toks[j] {
                    JsTok::Punct(b'{', pos) => {
                        if depth == 0 {
                            open_pos = Some(pos);
                        }
                        depth += 1;
                    }
                    JsTok::Punct(b'}', pos) if depth > 0 => {
                        depth -= 1;
                        if depth == 0 {
                            close_pos = Some(pos);
                            // Reject immediately invoked arrow/function expressions, including `(async () => { ... })()`.
                            let mut k = j + 1;
                            while k < toks.len() && matches!(toks[k], JsTok::Punct(b')', _)) {
                                k += 1;
                            }
                            if k < toks.len() && matches!(toks[k], JsTok::Punct(b'(', _)) {
                                return Err(
                                    "window.monarrLoadSwarm must not be immediately invoked at startup"
                                        .to_string(),
                                );
                            }
                            break;
                        }
                    }
                    JsTok::Punct(b';', _) if depth == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            if let (Some(o), Some(c)) = (open_pos, close_pos) {
                loader_bodies.push((o, c));
            }
        }
        idx += 1;
    }

    let mut css_count = 0usize;
    let mut js_count = 0usize;
    let mut wasm_count = 0usize;
    for (ti, tok) in toks.iter().enumerate() {
        let JsTok::Str {
            start,
            end,
            inner_start,
            inner_end,
        } = *tok
        else {
            continue;
        };
        let literal = &boot_js[inner_start..inner_end];
        if literal.contains(ON_DEMAND_SWARM_CSS) {
            css_count += 1;
            let inside_loader = loader_bodies
                .iter()
                .any(|&(b_start, b_end)| b_start < start && end <= b_end);
            if !inside_loader {
                return Err(
                    "eager startup reference to '/assets/monarr-swarm.css' outside window.monarrLoadSwarm is forbidden"
                        .to_string(),
                );
            }
        }
        if literal.contains(ON_DEMAND_SWARM_JS) {
            js_count += 1;
            let preceded_by_dynamic_import = ti >= 2
                && matches!(toks[ti - 1], JsTok::Punct(b'(', _))
                && matches!(toks[ti - 2], JsTok::Ident(s, e) if &boot_js[s..e] == "import")
                && !(ti >= 3 && matches!(toks[ti - 3], JsTok::Punct(b'.', _)));
            if !preceded_by_dynamic_import {
                return Err(
                    "on-demand swarm module '/assets/monarr-swarm.js' must only be loaded via dynamic import()"
                        .to_string(),
                );
            }
            let inside_loader = loader_bodies
                .iter()
                .any(|&(b_start, b_end)| b_start < start && end <= b_end);
            if !inside_loader {
                return Err(
                    "eager startup import of '/assets/monarr-swarm.js' outside window.monarrLoadSwarm is forbidden"
                        .to_string(),
                );
            }
        }
        if literal.contains(ON_DEMAND_SWARM_WASM) {
            wasm_count += 1;
            let inside_loader = loader_bodies
                .iter()
                .any(|&(b_start, b_end)| b_start < start && end <= b_end);
            if !inside_loader {
                return Err(
                    "eager startup reference to '/assets/monarr-swarm.wasm' outside window.monarrLoadSwarm is forbidden"
                        .to_string(),
                );
            }
        }
    }

    if css_count == 0 || js_count == 0 || wasm_count == 0 {
        return Err(
            "missing lazy window.monarrLoadSwarm reference to '/assets/monarr-swarm.{css,js,wasm}'"
                .to_string(),
        );
    }
    Ok(())
}
