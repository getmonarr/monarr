#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UI_CRATE="$ROOT_DIR/crates/monarr-ui"
DIST_DIR="$ROOT_DIR/crates/monarr-web/src/ui/dist"
GLOBE_JS="$ROOT_DIR/crates/monarr-web/src/ui/globe.js"
WASM_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target-wasm}"

HAS_WASM_OPT=0
if command -v wasm-opt >/dev/null 2>&1; then
  HAS_WASM_OPT=1
elif [[ "${MONARR_ALLOW_UNOPT_WASM:-0}" != "1" ]]; then
  echo "ERROR: wasm-opt not found; install Binaryen with 'brew install binaryen' (or set MONARR_ALLOW_UNOPT_WASM=1 to bypass)" >&2
  exit 1
fi

CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
export CARGO_TARGET_DIR="$WASM_TARGET_DIR"
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }--cfg=erase_components --remap-path-prefix=$HOME= --remap-path-prefix=$ROOT_DIR= --remap-path-prefix=/rustc=r --remap-path-prefix=${CARGO_HOME_DIR}=c --remap-path-prefix=${CARGO_HOME_DIR}/registry/src=c"
if [[ -n "${SSL_CERT_FILE:-}" && -z "${CARGO_HTTP_CAINFO:-}" ]]; then
  export CARGO_HTTP_CAINFO="$SSL_CERT_FILE"
fi

echo "==> Building monarr-ui (wasm32-unknown-unknown --release --locked)"
cargo build --locked --manifest-path "$UI_CRATE/Cargo.toml" --target wasm32-unknown-unknown --release

mkdir -p "$DIST_DIR"
rm -f "$DIST_DIR"/monarr_ui* "$DIST_DIR"/monarr_boot.js "$DIST_DIR"/index.html "$DIST_DIR"/globe.min.js

echo "==> Running wasm-bindgen"
wasm-bindgen \
  --target web \
  --no-typescript \
  --omit-default-module-path \
  --out-dir "$DIST_DIR" \
  --out-name monarr_ui \
  "$WASM_TARGET_DIR/wasm32-unknown-unknown/release/monarr-ui.wasm"

if [[ "$HAS_WASM_OPT" -eq 1 ]]; then
  echo "==> Running wasm-opt -Oz"
  wasm-opt -Oz \
    -tnh \
    --duplicate-function-elimination \
    --merge-similar-functions \
    --converge \
    --low-memory-unused \
    --zero-filled-memory \
    --strip-debug \
    --strip-producers \
    --strip-dwarf \
    --enable-bulk-memory \
    --enable-nontrapping-float-to-int \
    --enable-sign-ext \
    --enable-mutable-globals \
    --enable-reference-types \
    --enable-multivalue \
    "$DIST_DIR/monarr_ui_bg.wasm" -o "$DIST_DIR/monarr_ui_bg.wasm.opt"
  mv "$DIST_DIR/monarr_ui_bg.wasm.opt" "$DIST_DIR/monarr_ui_bg.wasm"
else
  echo "==> WARNING: wasm-opt not found; skipping post-link binaryen pass (MONARR_ALLOW_UNOPT_WASM=1)" >&2
fi

echo "==> Concatenating & minifying CSS token stylesheets"
python3 - \
  "$UI_CRATE/styles/00-tokens.css" \
  "$UI_CRATE/styles/01-reset.css" \
  "$UI_CRATE/styles/02-layout.css" \
  "$UI_CRATE/styles/03-components.css" \
  "$UI_CRATE/styles/04-views.css" \
  "$UI_CRATE/styles/05-globe.css" \
  "$UI_CRATE/styles/06-portal.css" \
  "$UI_CRATE/styles/07-responsive.css" \
  "$DIST_DIR/monarr_ui.css" << 'PYEOF'
import sys

def strip_css(src: str) -> str:
    out = []
    i = 0
    n = len(src)
    in_ws = False
    while i < n:
        ch = src[i]
        if ch in ('"', "'"):
            if in_ws and out and out[-1] not in '{};,:(':
                out.append(' ')
            in_ws = False
            q = ch
            out.append(ch)
            i += 1
            while i < n:
                c = src[i]
                out.append(c)
                i += 1
                if c == '\\' and i < n:
                    out.append(src[i])
                    i += 1
                elif c == q:
                    break
            continue
        if ch == '/' and i + 1 < n and src[i + 1] == '*':
            end = src.find('*/', i + 2)
            i = n if end == -1 else end + 2
            in_ws = True
            continue
        if ch in ' \t\r\n\f':
            in_ws = True
            i += 1
            continue
        if ch in '{};,':
            if ch == '}' and out and out[-1] == ';':
                out.pop()
            out.append(ch)
            in_ws = False
            i += 1
            continue
        if ch == ':':
            if in_ws and out and out[-1] not in '{};,:(':
                out.append(' ')
            out.append(':')
            in_ws = False
            i += 1
            continue
        if in_ws and out and out[-1] not in '{};,:':
            out.append(' ')
        in_ws = False
        out.append(ch)
        i += 1
    return ''.join(out).strip()

raw = "\n".join(open(p, "r", encoding="utf-8").read() for p in sys.argv[1:-1])
with open(sys.argv[-1], "w", encoding="utf-8") as f:
    f.write(strip_css(raw))
PYEOF

cat > "$DIST_DIR/monarr_boot.js" << 'EOF'
import init from '/assets/monarr-ui.js?v=__WASM_JS_V__';

(async () => {
  try {
    try {
      const savedTheme = localStorage.getItem('monarr_theme');
      document.documentElement.dataset.theme = savedTheme === 'light' ? 'light' : 'dark';
      const savedDensity = localStorage.getItem('monarr_density');
      document.documentElement.dataset.density = savedDensity === 'compact' ? 'compact' : 'comfortable';
      const savedScale = localStorage.getItem('monarr_ui_scale');
      document.documentElement.dataset.scale =
        savedScale === '90' || savedScale === '110' || savedScale === '125' ? savedScale : '100';
      const savedIncognito = localStorage.getItem('monarr_incognito');
      if (savedIncognito === 'true') {
        document.documentElement.dataset.incognito = 'true';
      }
    } catch (_) {}

    await init({ module_or_path: '/assets/monarr-ui.wasm?v=__WASM_V__' });
    const bootEl = document.getElementById('monarr-boot-splash');
    if (bootEl) bootEl.remove();
  } catch (err) {
    console.error('Monarr WASM UI boot failed:', err);
    const root = document.getElementById('app') || document.body;
    root.replaceChildren();
    const box = document.createElement('div');
    box.className = 'boot-error-box';
    const h = document.createElement('h2');
    h.className = 'boot-error-title';
    h.textContent = 'Monarr UI failed to initialize';
    const p = document.createElement('p');
    p.className = 'boot-error-msg';
    p.textContent = String(err && err.message ? err.message : err);
    box.appendChild(h);
    box.appendChild(p);
    root.appendChild(box);
  }
})();
EOF

cat > "$DIST_DIR/index.html" << 'EOF'
<!doctype html>
<html lang="en" data-theme="dark" data-density="comfortable" data-scale="100">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
  <meta name="theme-color" content="#0f141e" />
  <meta name="apple-mobile-web-app-capable" content="yes" />
  <meta name="apple-mobile-web-app-status-bar-style" content="black-translucent" />
  <title>Monarr — Media &amp; Acquisition Control Plane</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.ico" />
  <link rel="manifest" href="/manifest.webmanifest" />
  <link rel="stylesheet" href="/assets/monarr-ui.css?v=__CSS_V__" />
</head>
<body>
  <div id="monarr-boot-splash" class="auth-gate">
    <div class="auth-card boot-splash-card">
      <div class="brand-title">MONARR</div>
      <div class="field-hint">Loading WebAssembly interface...</div>
    </div>
  </div>
  <div id="app"></div>
  <script src="/assets/globe.js?v=__GLOBE_V__"></script>
  <script type="module" src="/assets/monarr-boot.js?v=__BOOT_V__"></script>
</body>
</html>
EOF

echo "==> Minifying globe.js -> dist/globe.min.js and monarr_ui.js"
python3 - "$GLOBE_JS" "$DIST_DIR/globe.min.js" "$DIST_DIR/monarr_ui.js" "$DIST_DIR/monarr_boot.js" << 'PYEOF'
import sys

REGEX_PREV_IDENTS = frozenset({
    "return", "throw", "case", "delete", "void", "typeof",
    "in", "instanceof", "new", "else", "do", "yield", "await", "of",
})
REGEX_PREV_PUNC = frozenset("([,{;:?=")
NO_ASI_PREV_PUNC = frozenset("([,{;:?=+-*/%&|^~!<>.")
NO_ASI_PREV_OPS = frozenset({
    "=>", "&&", "||", "??", "?.", "**", "==", "!=", "===", "!==",
    "<=", ">=", "<<", ">>", ">>>", "+=", "-=", "*=", "/=", "%=",
    "**=", "&=", "|=", "^=", "&&=", "||=", "??=", "<<=", ">>=", ">>>=", "...",
})
NO_ASI_PREV_IDENTS = frozenset({
    "else", "do", "case", "in", "of", "instanceof", "typeof", "void", "delete", "new",
})
NO_ASI_CUR_PUNC = frozenset(")}],;:?.&|=<>+-*/%^")
NO_ASI_CUR_OPS = frozenset({"&&", "||", "??", "?.", "=>", "===", "!==", "==", "!=", "<=", ">="})
NO_ASI_CUR_IDENTS = frozenset({"else", "catch", "finally", "instanceof", "in"})

MULTI_OPS = (
    ">>>=", "&&=", "||=", "??=", "<<=", ">>=", "===", "!==", ">>>", "**=",
    "...", "=>", "++", "--", "&&", "||", "??", "?.", "**", "==", "!=",
    "<=", ">=", "<<", ">>", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
)

def is_ident_start(ch: str) -> bool:
    return ch.isalpha() or ch in "_$"

def is_ident_part(ch: str) -> bool:
    return ch.isalnum() or ch in "_$"

def can_start_regex(prev_kind, prev_val) -> bool:
    if prev_kind is None:
        return True
    if prev_kind == "punc":
        return prev_val in REGEX_PREV_PUNC or prev_val not in (")", "]", "}")
    if prev_kind == "op":
        return prev_val not in ("++", "--")
    if prev_kind == "ident":
        return prev_val in REGEX_PREV_IDENTS
    return False

def minify_glsl(src: str) -> str:
    lines = src.splitlines()
    out = []
    for line in lines:
        idx = line.find("//")
        if idx != -1:
            line = line[:idx]
        s = line.strip()
        if not s:
            continue
        if s.startswith("#"):
            if out and not out[-1].endswith("\n"):
                out.append("\n")
            out.append(s + "\n")
            continue
        # Collapse horizontal spaces while keeping ident separations
        buf = []
        i = 0
        n = len(s)
        ws = False
        while i < n:
            c = s[i]
            if c in " \t":
                ws = True
                i += 1
                continue
            if ws and buf:
                prev = buf[-1]
                if is_ident_part(prev) and is_ident_part(c):
                    buf.append(" ")
            ws = False
            buf.append(c)
            i += 1
        out.append("".join(buf))
        if not out[-1].endswith((";", "{", "}", ",")):
            out.append(" ")
    return "".join(out).strip()

def minify_js(src: str, is_globe: bool = False) -> str:
    out = []
    i = 0
    n = len(src)
    prev_kind = None
    prev_val = ""
    had_ws = False
    had_nl = False

    def emit(kind: str, val: str):
        nonlocal prev_kind, prev_val, had_ws, had_nl
        if prev_kind is not None:
            need_nl = False
            need_sp = False
            if had_nl:
                prev_blocks_asi = (
                    (prev_kind == "punc" and prev_val in NO_ASI_PREV_PUNC)
                    or (prev_kind == "op" and prev_val in NO_ASI_PREV_OPS)
                    or (prev_kind == "ident" and prev_val in NO_ASI_PREV_IDENTS)
                )
                cur_continues = (
                    (kind == "punc" and prev_val != "}" and val in NO_ASI_CUR_PUNC)
                    or (kind == "op" and val in NO_ASI_CUR_OPS)
                    or (kind == "ident" and val in NO_ASI_CUR_IDENTS)
                )
                if prev_val == "}" and ((kind == "punc" and val in ")}],;:") or (kind == "ident" and val in NO_ASI_CUR_IDENTS)):
                    cur_continues = True
                if not prev_blocks_asi and not cur_continues:
                    need_nl = True
            if not need_nl:
                p_last = prev_val[-1]
                c_first = val[0]
                if is_ident_part(p_last) and is_ident_part(c_first):
                    need_sp = True
                elif (p_last in "+-" and c_first == p_last) or (p_last == "/" and c_first in "/*"):
                    need_sp = True
                elif prev_val == "<" and val in ("!", "/", "-"):
                    need_sp = True
                elif had_ws and kind == "ident" and val in NO_ASI_CUR_IDENTS and is_ident_part(p_last):
                    need_sp = True
            if need_nl:
                out.append("\n")
            elif need_sp:
                out.append(" ")
        out.append(val)
        prev_kind = kind
        prev_val = val
        had_ws = False
        had_nl = False

    def scan_template(start_idx: int):
        j = start_idx + 1
        parts = ["`"]
        raw_chunks = []
        has_expr = False
        while j < n:
            c = src[j]
            if c == "\\":
                seg = src[j:j+2]
                parts.append(seg)
                raw_chunks.append(seg)
                j += 2
                continue
            if c == "`":
                parts.append("`")
                j += 1
                break
            if c == "$" and j + 1 < n and src[j + 1] == "{":
                has_expr = True
                parts.append("${")
                j += 2
                depth = 1
                expr_start = j
                while j < n and depth > 0:
                    ec = src[j]
                    if ec in ("'", '"'):
                        q = ec
                        j += 1
                        while j < n:
                            sc = src[j]
                            j += 1
                            if sc == "\\":
                                j += 1
                            elif sc == q:
                                break
                    elif ec == "`":
                        _, j = scan_template(j)
                    elif ec == "/" and j + 1 < n and src[j + 1] == "/":
                        nl = src.find("\n", j + 2)
                        j = n if nl == -1 else nl + 1
                    elif ec == "/" and j + 1 < n and src[j + 1] == "*":
                        end = src.find("*/", j + 2)
                        j = n if end == -1 else end + 2
                    elif ec == "{":
                        depth += 1
                        j += 1
                    elif ec == "}":
                        depth -= 1
                        if depth == 0:
                            inner = minify_js(src[expr_start:j], is_globe=is_globe)
                            parts.append(inner)
                            parts.append("}")
                            j += 1
                            break
                        j += 1
                    else:
                        j += 1
                continue
            parts.append(c)
            raw_chunks.append(c)
            j += 1
        joined = "".join(parts)
        if is_globe and not has_expr and joined.startswith("`#version 300 es"):
            inner_glsl = minify_glsl(joined[1:-1])
            return "`" + inner_glsl + "`", j
        return joined, j

    while i < n:
        ch = src[i]
        if ch in " \t\r\f\v":
            had_ws = True
            i += 1
            continue
        if ch == "\n":
            had_ws = True
            had_nl = True
            i += 1
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            i = n if nl == -1 else nl
            had_ws = True
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            end = src.find("*/", i + 2)
            comment_body = src[i:] if end == -1 else src[i:end+2]
            if "\n" in comment_body:
                had_nl = True
            had_ws = True
            i = n if end == -1 else end + 2
            continue
        if ch in ("'", '"'):
            start = i
            q = ch
            i += 1
            while i < n:
                c = src[i]
                i += 1
                if c == "\\":
                    i += 1
                elif c == q:
                    break
            emit("str", src[start:i])
            continue
        if ch == "`":
            tok, i = scan_template(i)
            emit("tpl", tok)
            continue
        if ch == "/" and can_start_regex(prev_kind, prev_val):
            start = i
            i += 1
            in_cls = False
            while i < n:
                c = src[i]
                i += 1
                if c == "\\":
                    i += 1
                elif c == "[":
                    in_cls = True
                elif c == "]" and in_cls:
                    in_cls = False
                elif c == "/" and not in_cls:
                    break
            while i < n and src[i].isalpha():
                i += 1
            emit("regex", src[start:i])
            continue
        if ch.isdigit() or (ch == "." and i + 1 < n and src[i + 1].isdigit()):
            start = i
            if src[i:i+2] in ("0x", "0X", "0b", "0B", "0o", "0O"):
                i += 2
                while i < n and (src[i].isalnum() or src[i] == "_"):
                    i += 1
            else:
                while i < n and (src[i].isdigit() or src[i] in "_."):
                    i += 1
                if i < n and src[i] in "eE":
                    i += 1
                    if i < n and src[i] in "+-":
                        i += 1
                    while i < n and (src[i].isdigit() or src[i] == "_"):
                        i += 1
                if i < n and src[i] == "n":
                    i += 1
            emit("num", src[start:i])
            continue
        if is_ident_start(ch):
            start = i
            i += 1
            while i < n and is_ident_part(src[i]):
                i += 1
            emit("ident", src[start:i])
            continue
        matched_op = None
        for op in MULTI_OPS:
            if op == "?." and i + 2 < n and src[i + 2].isdigit():
                continue
            if src.startswith(op, i):
                matched_op = op
                break
        if matched_op:
            i += len(matched_op)
            emit("op", matched_op)
            continue
        i += 1
        emit("punc", ch)

    return "".join(out).strip()

def mangle_globe_iife(min_src: str) -> str:
    """Safely mangle strictly internal identifiers & alias hot globals inside globe.js's IIFE.

    Preserves all DOM IDs, dataset attributes, CSS class names, string/template literals,
    object property keys, shorthand literals, class public APIs, WebGL/DOM APIs, and
    window.MonarrGlobe / window.leaveGlobe globals.
    """
    import collections, re

    if "'use strict';" not in min_src:
        return min_src

    js_kw = frozenset({
        "const", "let", "var", "function", "class", "return", "if", "else", "for", "while",
        "do", "switch", "case", "default", "break", "continue", "try", "catch", "finally",
        "throw", "new", "delete", "typeof", "void", "in", "of", "instanceof", "this", "super",
        "true", "false", "null", "undefined", "async", "await", "yield", "static", "get", "set",
        "extends", "import", "export", "from", "as", "NaN", "Infinity", "arguments", "with", "eval",
    })
    keep_globals = frozenset({
        "window", "document", "Math", "Number", "String", "Boolean", "Array", "Object", "Map",
        "Set", "WeakMap", "WeakSet", "Date", "RegExp", "Error", "TypeError", "RangeError",
        "Promise", "JSON", "URL", "URLSearchParams", "WebSocket", "Float32Array", "Float64Array",
        "Uint8Array", "Uint16Array", "Uint32Array", "Int8Array", "Int16Array", "Int32Array",
        "Uint8ClampedArray", "ArrayBuffer", "DataView", "TextDecoder", "TextEncoder", "Image",
        "ImageData", "CanvasRenderingContext2D", "WebGL2RenderingContext", "ResizeObserver",
        "MutationObserver", "IntersectionObserver", "AbortController", "Headers", "Request",
        "Response", "fetch", "localStorage", "sessionStorage", "navigator", "location",
        "performance", "console", "requestAnimationFrame", "cancelAnimationFrame", "setTimeout",
        "clearTimeout", "setInterval", "clearInterval", "encodeURIComponent", "decodeURIComponent",
        "isFinite", "isNaN", "parseInt", "parseFloat", "devicePixelRatio", "getComputedStyle",
        "matchMedia", "atob", "btoa", "structuredClone", "globalThis", "Symbol", "BigInt",
        "Proxy", "Reflect", "Intl", "crypto", "HTMLElement", "Element", "Node", "Event",
        "CustomEvent", "DOMParser", "Path2D", "OffscreenCanvas", "Blob", "FileReader",
    })

    def tok_js(s: str):
        toks = []
        i = 0
        n = len(s)
        pk = None
        pv = ""
        hws = False
        hnl = False
        while i < n:
            ch = s[i]
            if ch in " \t\r\f\v":
                hws = True
                i += 1
                continue
            if ch == "\n":
                hws = True
                hnl = True
                i += 1
                continue
            if ch in ("'", '"'):
                st = i
                q = ch
                i += 1
                while i < n:
                    c = s[i]
                    i += 1
                    if c == "\\":
                        i += 1
                    elif c == q:
                        break
                v = s[st:i]
                toks.append(("str", v, hws, hnl))
                pk, pv, hws, hnl = "str", v, False, False
                continue
            if ch == "`":
                st = i
                i += 1
                while i < n:
                    c = s[i]
                    if c == "\\":
                        i += 2
                        continue
                    if c == "`":
                        i += 1
                        break
                    if c == "$" and i + 1 < n and s[i + 1] == "{":
                        i += 2
                        d = 1
                        while i < n and d > 0:
                            ec = s[i]
                            if ec in ("'", '"'):
                                q = ec
                                i += 1
                                while i < n:
                                    sc = s[i]
                                    i += 1
                                    if sc == "\\":
                                        i += 1
                                    elif sc == q:
                                        break
                            elif ec == "`":
                                i += 1
                                while i < n:
                                    sc = s[i]
                                    if sc == "\\":
                                        i += 2
                                    elif sc == "`":
                                        i += 1
                                        break
                                    else:
                                        i += 1
                            elif ec == "{":
                                d += 1
                                i += 1
                            elif ec == "}":
                                d -= 1
                                i += 1
                            else:
                                i += 1
                        continue
                    i += 1
                v = s[st:i]
                toks.append(("tpl", v, hws, hnl))
                pk, pv, hws, hnl = "tpl", v, False, False
                continue
            if ch == "/" and can_start_regex(pk, pv):
                st = i
                i += 1
                ic = False
                while i < n:
                    c = s[i]
                    i += 1
                    if c == "\\":
                        i += 1
                    elif c == "[":
                        ic = True
                    elif c == "]" and ic:
                        ic = False
                    elif c == "/" and not ic:
                        break
                while i < n and s[i].isalpha():
                    i += 1
                v = s[st:i]
                toks.append(("regex", v, hws, hnl))
                pk, pv, hws, hnl = "regex", v, False, False
                continue
            if ch.isdigit() or (ch == "." and i + 1 < n and s[i + 1].isdigit()):
                st = i
                if s[i:i+2] in ("0x", "0X", "0b", "0B", "0o", "0O"):
                    i += 2
                    while i < n and (s[i].isalnum() or s[i] == "_"):
                        i += 1
                else:
                    while i < n and (s[i].isdigit() or s[i] in "_."):
                        i += 1
                    if i < n and s[i] in "eE":
                        i += 1
                        if i < n and s[i] in "+-":
                            i += 1
                        while i < n and (s[i].isdigit() or s[i] == "_"):
                            i += 1
                    if i < n and s[i] == "n":
                        i += 1
                v = s[st:i]
                toks.append(("num", v, hws, hnl))
                pk, pv, hws, hnl = "num", v, False, False
                continue
            if is_ident_start(ch):
                st = i
                i += 1
                while i < n and is_ident_part(s[i]):
                    i += 1
                v = s[st:i]
                toks.append(("ident", v, hws, hnl))
                pk, pv, hws, hnl = "ident", v, False, False
                continue
            mo = None
            for op in MULTI_OPS:
                if op == "?." and i + 2 < n and s[i + 2].isdigit():
                    continue
                if s.startswith(op, i):
                    mo = op
                    break
            if mo:
                i += len(mo)
                toks.append(("op", mo, hws, hnl))
                pk, pv, hws, hnl = "op", mo, False, False
                continue
            i += 1
            toks.append(("punc", ch, hws, hnl))
            pk, pv, hws, hnl = "punc", ch, False, False
        return toks

    toks = tok_js(min_src)
    # Bail out safely if eval/with is ever introduced
    if any(k == "ident" and v in ("eval", "with") for k, v, _, _ in toks):
        return min_src

    all_idents = {v for k, v, _, _ in toks if k == "ident"}
    str_blob = "\n".join(v for k, v, _, _ in toks if k == "str")
    tpl_idents = set()
    for k, v, _, _ in toks:
        if k == "tpl" and "${" in v:
            tpl_idents.update(re.findall(r"[A-Za-z_$][A-Za-z0-9_$]*", v))

    ident_freq = collections.Counter(v for k, v, _, _ in toks if k == "ident")
    priv_counts = collections.Counter()
    decl_names = set()
    unsafe_locals = set()

    nt = len(toks)
    for idx, (k, v, _, hnl) in enumerate(toks):
        if k != "ident":
            continue
        prev_v = toks[idx - 1][1] if idx > 0 else ""
        next_v = toks[idx + 1][1] if idx + 1 < nt else ""
        if v.startswith("_") and not v.startswith("__") and len(v) >= 4:
            if v not in str_blob and v not in tpl_idents:
                priv_counts[v] += 1
        if prev_v in ("const", "let", "var", "function", "class") and next_v in ("=", ";", ",", "of", "in", "(", "{"):
            decl_names.add(v)
        if prev_v in (".", "?."):
            unsafe_locals.add(v)
        if next_v == ":" and (prev_v in ("{", ",", ";", "}") or hnl):
            unsafe_locals.add(v)
        if prev_v in ("{", ",") and next_v in ("}", ",", "="):
            unsafe_locals.add(v)
        if next_v == "(" and prev_v in ("}", "{", ";", "async", "static", "get", "set"):
            unsafe_locals.add(v)

    safe_locals = [
        v for v in decl_names
        if len(v) >= 4
        and not v.startswith("_")
        and v not in unsafe_locals
        and v not in js_kw
        and v not in keep_globals
        and v not in tpl_idents
        and v not in str_blob
    ]
    safe_locals.sort(key=lambda x: (-ident_freq[x] * len(x), x))

    used = set(all_idents) | tpl_idents | js_kw | keep_globals
    alpha0 = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
    alpha1 = alpha0 + "0123456789"

    def gen_short(prefix: str = ""):
        if not prefix:
            for c in alpha0:
                if c not in used:
                    used.add(c)
                    yield c
            for c1 in alpha0:
                for c2 in alpha1:
                    cand = c1 + c2
                    if cand not in used:
                        used.add(cand)
                        yield cand
        else:
            for c in alpha1:
                cand = prefix + c
                if cand not in used:
                    used.add(cand)
                    yield cand
            for c1 in alpha1:
                for c2 in alpha1:
                    cand = prefix + c1 + c2
                    if cand not in used:
                        used.add(cand)
                        yield cand

    g_priv = gen_short("_")
    g_id = gen_short("")
    rename = {}
    for v, _ in priv_counts.most_common():
        cand = next(g_priv)
        if len(cand) < len(v):
            rename[v] = cand
    for v in safe_locals:
        cand = next(g_id)
        if len(cand) < len(v):
            rename[v] = cand

    d_alias = next(g_id)
    m_alias = next(g_id)
    g_alias = next(g_id)
    c_alias = next(g_id)

    def push_tok(buf, val, hws, hnl):
        if hnl:
            buf.append("\n")
        elif buf:
            pl = buf[-1][-1]
            cf = val[0]
            if is_ident_part(pl) and is_ident_part(cf):
                buf.append(" ")
            elif (pl in "+-" and cf == pl) or (pl == "/" and cf in "/*"):
                buf.append(" ")
            elif buf[-1].endswith("<") and val in ("!", "/", "-"):
                buf.append(" ")
        buf.append(val)

    out = []
    i = 0
    while i < nt:
        k, v, hws, hnl = toks[i]
        prev_v = toks[i - 1][1] if i > 0 else ""
        next_v = toks[i + 1][1] if i + 1 < nt else ""
        if k == "ident" and v == "document" and prev_v not in (".", "?.") and not (next_v == ":" and prev_v in ("{", ",")):
            if i + 3 < nt and toks[i + 1][1] == "." and toks[i + 2][1] == "getElementById" and toks[i + 3][1] == "(":
                push_tok(out, g_alias + "(", hws, hnl)
                i += 4
                continue
            if i + 3 < nt and toks[i + 1][1] == "." and toks[i + 2][1] == "createElement" and toks[i + 3][1] == "(":
                push_tok(out, c_alias + "(", hws, hnl)
                i += 4
                continue
            v = d_alias
        elif k == "ident" and v == "Math" and prev_v not in (".", "?.") and not (next_v == ":" and prev_v in ("{", ",")):
            v = m_alias
        elif k == "ident" and v in rename:
            v = rename[v]
        push_tok(out, v, hws, hnl)
        i += 1

    joined = "".join(out)
    prolog = f"'use strict';const {d_alias}=document,{m_alias}=Math,{g_alias}=x=>{d_alias}.getElementById(x),{c_alias}=x=>{d_alias}.createElement(x);"
    return joined.replace("'use strict';", prolog, 1)

globe_src = open(sys.argv[1], "r", encoding="utf-8").read()
with open(sys.argv[2], "w", encoding="utf-8") as f:
    f.write(mangle_globe_iife(minify_js(globe_src, is_globe=True)))

for p in sys.argv[3:]:
    s = open(p, "r", encoding="utf-8").read()
    with open(p, "w", encoding="utf-8") as f:
        f.write(minify_js(s, is_globe=False))
PYEOF

if command -v node >/dev/null 2>&1; then
  node --check "$GLOBE_JS"
  node --check "$DIST_DIR/globe.min.js"
  node --input-type=module --check < "$DIST_DIR/monarr_ui.js"
  node --input-type=module --check < "$DIST_DIR/monarr_boot.js"
fi

GZ_WASM=$(gzip -9 -c "$DIST_DIR/monarr_ui_bg.wasm" | wc -c | tr -d ' ')
GZ_JS=$(gzip -9 -c "$DIST_DIR/monarr_ui.js" | wc -c | tr -d ' ')
GZ_CSS=$(gzip -9 -c "$DIST_DIR/monarr_ui.css" | wc -c | tr -d ' ')
GZ_BOOT=$(gzip -9 -c "$DIST_DIR/monarr_boot.js" | wc -c | tr -d ' ')
GZ_GLOBE=$(gzip -9 -c "$DIST_DIR/globe.min.js" | wc -c | tr -d ' ')
GZ_TOTAL=$((GZ_WASM + GZ_JS + GZ_CSS + GZ_BOOT + GZ_GLOBE))

echo "==> Gzipped bundle breakdown:"
echo "    monarr_ui_bg.wasm.gz : ${GZ_WASM} B"
echo "    monarr_ui.js.gz      : ${GZ_JS} B"
echo "    monarr_ui.css.gz     : ${GZ_CSS} B"
echo "    monarr_boot.js.gz    : ${GZ_BOOT} B"
echo "    globe.min.js.gz      : ${GZ_GLOBE} B"
echo "    TOTAL                : ${GZ_TOTAL} B / 1048576 B"

if [[ "$GZ_TOTAL" -gt 1048576 ]]; then
  echo "ERROR: Combined gzipped WASM UI bundle (${GZ_TOTAL} B) exceeds 1 MiB limit!" >&2
  exit 1
fi
if [[ "$GZ_TOTAL" -gt 921600 ]]; then
  echo "WARNING: Combined gzipped WASM UI bundle (${GZ_TOTAL} B) exceeds 900 KiB (921600 B) headroom threshold!" >&2
fi
echo "==> UI WASM bundle OK"
