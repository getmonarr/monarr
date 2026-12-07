#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UI_CRATE="$ROOT_DIR/crates/monarr-ui"
DIST_DIR="$ROOT_DIR/crates/monarr-web/src/ui/dist"
GLOBE_JS="$ROOT_DIR/crates/monarr-web/src/ui/globe.js"
WASM_TARGET_DIR="${CARGO_TARGET_DIR:-/path/to/monarr/target-wasm}"

HAS_WASM_OPT=0
if command -v wasm-opt >/dev/null 2>&1; then
  HAS_WASM_OPT=1
elif [[ "${MONARR_ALLOW_UNOPT_WASM:-0}" != "1" ]]; then
  echo "ERROR: wasm-opt not found; install Binaryen with 'brew install binaryen' (or set MONARR_ALLOW_UNOPT_WASM=1 to bypass)" >&2
  exit 1
fi

export CARGO_TARGET_DIR="$WASM_TARGET_DIR"
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }--cfg=erase_components --remap-path-prefix=$HOME= --remap-path-prefix=$ROOT_DIR="
if [[ -n "${SSL_CERT_FILE:-}" && -z "${CARGO_HTTP_CAINFO:-}" ]]; then
  export CARGO_HTTP_CAINFO="$SSL_CERT_FILE"
fi

echo "==> Building monarr-ui (wasm32-unknown-unknown --release)"
cargo build --manifest-path "$UI_CRATE/Cargo.toml" --target wasm32-unknown-unknown --release

mkdir -p "$DIST_DIR"
rm -f "$DIST_DIR"/monarr_ui* "$DIST_DIR"/monarr_boot.js "$DIST_DIR"/index.html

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
    box.style.cssText = 'max-width:520px;margin:64px auto;padding:20px;border-radius:10px;background:#1e222b;color:#f1f5f9;border:1px solid #ef4444;font-family:system-ui,sans-serif;';
    const h = document.createElement('h2');
    h.textContent = 'Monarr UI failed to initialize';
    h.style.margin = '0 0 8px 0';
    const p = document.createElement('p');
    p.textContent = String(err && err.message ? err.message : err);
    p.style.cssText = 'margin:0;color:#fca5a5;font-size:13px;word-break:break-word;';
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
    <div class="auth-card" style="max-width:340px;text-align:center;">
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

GZ_WASM=$(gzip -9 -c "$DIST_DIR/monarr_ui_bg.wasm" | wc -c | tr -d ' ')
GZ_JS=$(gzip -9 -c "$DIST_DIR/monarr_ui.js" | wc -c | tr -d ' ')
GZ_CSS=$(gzip -9 -c "$DIST_DIR/monarr_ui.css" | wc -c | tr -d ' ')
GZ_BOOT=$(gzip -9 -c "$DIST_DIR/monarr_boot.js" | wc -c | tr -d ' ')
GZ_GLOBE=$(gzip -9 -c "$GLOBE_JS" | wc -c | tr -d ' ')
GZ_TOTAL=$((GZ_WASM + GZ_JS + GZ_CSS + GZ_BOOT + GZ_GLOBE))

echo "==> Gzipped bundle breakdown:"
echo "    monarr_ui_bg.wasm.gz : ${GZ_WASM} B"
echo "    monarr_ui.js.gz      : ${GZ_JS} B"
echo "    monarr_ui.css.gz     : ${GZ_CSS} B"
echo "    monarr_boot.js.gz    : ${GZ_BOOT} B"
echo "    globe.js.gz          : ${GZ_GLOBE} B"
echo "    TOTAL                : ${GZ_TOTAL} B / 1048576 B"

if [[ "$GZ_TOTAL" -gt 1048576 ]]; then
  echo "ERROR: Combined gzipped WASM UI bundle (${GZ_TOTAL} B) exceeds 1 MiB limit!" >&2
  exit 1
fi
if [[ "$GZ_TOTAL" -gt 921600 ]]; then
  echo "WARNING: Combined gzipped WASM UI bundle (${GZ_TOTAL} B) exceeds 900 KiB (921600 B) headroom threshold!" >&2
fi
echo "==> UI WASM bundle OK"
