#!/usr/bin/env bash
set -euo pipefail

SKIP_XTASK_BUNDLE=0
for arg in "$@"; do
  case "$arg" in
    --skip-xtask-bundle) SKIP_XTASK_BUNDLE=1 ;;
    *)
      echo "ERROR: unknown option '$arg' (supported: --skip-xtask-bundle)" >&2
      exit 1
      ;;
  esac
done

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
UI_CRATE="$ROOT_DIR/crates/monarr-ui"
FINAL_DIST="$ROOT_DIR/crates/monarr-web/src/ui/dist"
GLOBE_JS="$ROOT_DIR/crates/monarr-web/src/ui/globe.js"
WASM_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target-wasm}"

sha256_stream() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | cut -d' ' -f1
  else
    shasum -a 256 | cut -d' ' -f1
  fi
}

build_cached_helper() {
  local name="$1" src="$2"
  local cache_dir="$WASM_TARGET_DIR/helper-bin"
  mkdir -p "$cache_dir"
  local key bin tmp
  key="$({ rustc --version; cat "$src"; } | sha256_stream | cut -c1-24)"
  bin="$cache_dir/${name}-${key}"
  if [[ ! -x "$bin" ]]; then
    tmp="$(mktemp "$cache_dir/.${name}.XXXXXXXX")"
    if rustc --edition=2021 "$src" -o "$tmp" >&2; then
      chmod +x "$tmp"
      mv -f "$tmp" "$bin"
    else
      rm -f "$tmp"
      return 1
    fi
  fi
  printf '%s\n' "$bin"
}

for tool in wasm-opt wasm-split; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "ERROR: $tool is required to package the on-demand views. Install Binaryen." >&2
    exit 1
  fi
done

CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
EXTRA_REMAP=""
if [[ -d "${CARGO_HOME_DIR}/registry/src" ]]; then
  for reg_dir in "${CARGO_HOME_DIR}/registry/src/"*; do
    if [[ -d "$reg_dir" ]]; then
      EXTRA_REMAP+=" --remap-path-prefix=${reg_dir}=r"
    fi
  done
fi
export CARGO_TARGET_DIR="$WASM_TARGET_DIR"
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }--cfg=erase_components --remap-path-prefix=$HOME= --remap-path-prefix=$ROOT_DIR= --remap-path-prefix=$UI_CRATE/src= --remap-path-prefix=src= --remap-path-prefix=/rustc=r --remap-path-prefix=/usr/local/rustup=u --remap-path-prefix=/src= --remap-path-prefix=${CARGO_HOME_DIR}=c --remap-path-prefix=${CARGO_HOME_DIR}/registry/src=c${EXTRA_REMAP}"
if [[ -n "${SSL_CERT_FILE:-}" && -z "${CARGO_HTTP_CAINFO:-}" ]]; then
  export CARGO_HTTP_CAINFO="$SSL_CERT_FILE"
fi

echo "==> Building monarr-ui (wasm32-unknown-unknown --release --locked)"
cargo build --locked --bins --manifest-path "$UI_CRATE/Cargo.toml" --target wasm32-unknown-unknown --release

# Validate both outputs before replacing assets used by concurrent web builds.
mkdir -p "$FINAL_DIST"
DIST_DIR="$(mktemp -d "$FINAL_DIST/.build.XXXXXXXX")"
trap 'rm -rf "$DIST_DIR"' EXIT

package_wasm_module() {
  local binary="$1" name="$2"
  echo "==> Running wasm-bindgen on $binary"
  wasm-bindgen \
    --target web \
    --no-typescript \
    --omit-default-module-path \
    --out-dir "$DIST_DIR" \
    --out-name "$name" \
    "$WASM_TARGET_DIR/wasm32-unknown-unknown/release/$binary.wasm"

  echo "==> Running wasm-opt -Oz"
  local -a symbols=(--strip-debug)
  if [[ "$binary" == "monarr-ui" ]]; then
    # Retain names until the admin-only view closures have been separated.
    symbols=(-g "--symbolmap=$DIST_DIR/symbols")
  fi
  # Restructure control flow and fold duplicate functions before grouping by name for gzip locality.
  local -a flow=(--flatten --rereloop -Oz
    --merge-similar-functions --duplicate-function-elimination --dae-optimizing -Oz
    --reorder-functions-by-name --optimize-stack-ir)
  wasm-opt -Oz \
    -tnh \
    --duplicate-function-elimination \
    --merge-similar-functions \
    --vacuum \
    --dce \
    ${flow[@]+"${flow[@]}"} \
    --converge \
    --low-memory-unused \
    --zero-filled-memory \
    "${symbols[@]}" \
    --strip-producers \
    --strip-dwarf \
    --enable-bulk-memory \
    --enable-nontrapping-float-to-int \
    --enable-sign-ext \
    --enable-mutable-globals \
    --enable-reference-types \
    --enable-multivalue \
    "$DIST_DIR/${name}_bg.wasm" -o "$DIST_DIR/${name}_bg.wasm.opt"
  mv "$DIST_DIR/${name}_bg.wasm.opt" "$DIST_DIR/${name}_bg.wasm"
}
package_wasm_module monarr-ui monarr_ui
package_wasm_module monarr-globe monarr_globe
package_wasm_module monarr-swarm monarr_swarm

# Split only closures owned by pages gated in main.rs. Shared functions,
# shell actions and the reusable Setup module controls stay in the primary.
echo "==> Packaging the on-demand Operations and Settings views"
JS_TOOL="$(build_cached_helper monarr-js "$ROOT_DIR/scripts/monarr_js.rs")"
"$JS_TOOL" --split-functions "$DIST_DIR"
{
  printf 'monarr_admin\n'
  cat "$DIST_DIR/admin-functions"
  printf '\nmonarr_settings\n'
  cat "$DIST_DIR/settings-functions"
} > "$DIST_DIR/split-manifest"
wasm-split --multi-split --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
  --enable-mutable-globals --enable-reference-types --enable-multivalue \
  --no-placeholders --import-namespace=primary \
  --manifest="$DIST_DIR/split-manifest" --out-prefix="$DIST_DIR/" \
  --output="$DIST_DIR/primary.wasm" \
  "$DIST_DIR/monarr_ui_bg.wasm"
mv "$DIST_DIR/primary.wasm" "$DIST_DIR/monarr_ui_bg.wasm"
rm "$DIST_DIR/split-manifest"
wasm-opt -Oz -tnh --duplicate-function-elimination --merge-similar-functions \
  --vacuum --dce --optimize-stack-ir --converge \
  --low-memory-unused --zero-filled-memory \
  --strip-debug --strip-producers --strip-dwarf \
  --enable-bulk-memory --enable-nontrapping-float-to-int \
  --enable-sign-ext --enable-mutable-globals \
  --enable-reference-types --enable-multivalue \
  "$DIST_DIR/monarr_ui_bg.wasm" -o "$DIST_DIR/monarr_ui_bg.wasm.opt"
mv "$DIST_DIR/monarr_ui_bg.wasm.opt" "$DIST_DIR/monarr_ui_bg.wasm"
for split_mod in monarr_admin monarr_settings; do
  wasm-opt -Oz -tnh --duplicate-function-elimination --merge-similar-functions \
    --vacuum --dce --optimize-stack-ir --converge \
    --strip-debug --strip-producers --strip-dwarf \
    --enable-bulk-memory --enable-nontrapping-float-to-int \
    --enable-sign-ext --enable-mutable-globals \
    --enable-reference-types --enable-multivalue \
    "$DIST_DIR/${split_mod}.wasm" -o "$DIST_DIR/${split_mod}.wasm.opt"
  mv "$DIST_DIR/${split_mod}.wasm.opt" "$DIST_DIR/${split_mod}.wasm"
done
rm "$DIST_DIR/symbols" "$DIST_DIR/admin-functions" "$DIST_DIR/settings-functions"
if command -v sha256sum >/dev/null; then
  ADMIN_HASH=$(sha256sum "$DIST_DIR/monarr_admin.wasm" | cut -c1-16)
  SETTINGS_HASH=$(sha256sum "$DIST_DIR/monarr_settings.wasm" | cut -c1-16)
else
  ADMIN_HASH=$(shasum -a 256 "$DIST_DIR/monarr_admin.wasm" | cut -c1-16)
  SETTINGS_HASH=$(shasum -a 256 "$DIST_DIR/monarr_settings.wasm" | cut -c1-16)
fi

echo "==> Concatenating & minifying CSS token stylesheets"
CSS_TOOL="$(build_cached_helper monarr-css "$ROOT_DIR/scripts/monarr_css.rs")"
"$CSS_TOOL" \
  "$UI_CRATE/styles/00-tokens.css" \
  "$UI_CRATE/styles/01-reset.css" \
  "$UI_CRATE/styles/02-layout.css" \
  "$UI_CRATE/styles/03-components.css" \
  "$UI_CRATE/styles/04-views.css" \
  "$UI_CRATE/styles/05-globe.css" \
  "$UI_CRATE/styles/06-portal.css" \
  "$UI_CRATE/styles/08-workspaces.css" \
  "$UI_CRATE/styles/09-overview-ops.css" \
  "$UI_CRATE/styles/10-library-requests.css" \
  "$UI_CRATE/styles/11-pipeline.css" \
  "$UI_CRATE/styles/12-sheet.css" \
  "$UI_CRATE/styles/13-livetv.css" \
  "$UI_CRATE/styles/07-responsive.css" \
  "$DIST_DIR/monarr_ui.css"
"$CSS_TOOL" \
  "$UI_CRATE/styles/13-swarm.css" \
  "$DIST_DIR/monarr_swarm.css"

cat > "$DIST_DIR/monarr_boot.js" << 'EOF'
import init from '/assets/monarr-ui.js?v=__WASM_JS_V__';
const D = document, Q = s => D.querySelector(s);
const M = (t, c, x) => { const n = D.createElement(t); n.className = c; if (x) n.textContent = x; return n; };
EOF
cat "$ROOT_DIR/crates/monarr-web/src/ui/shell.js" >> "$DIST_DIR/monarr_boot.js"
cat >> "$DIST_DIR/monarr_boot.js" << 'EOF'

D.addEventListener('click', async e => {
  const b = e.target.closest('button[data-play],button[data-read],button[data-backlog],button[data-workflow]');
  if (!b) return;
  e.stopPropagation();
  const d = b.dataset, k = 'play' in d ? 'player' : 'read' in d ? 'reader' : 'workflow' in d ? 'workflow' : 'backlog';
  try {
    if (k === 'player') await (await import('/assets/monarr-player.js?v=__PLAYER_V__')).openPlayer(d);
    else if (k === 'reader') await (await import('/assets/monarr-reader.js?v=__READER_V__')).openReader(d);
    else if (k === 'workflow') await (await import('/assets/monarr-workflows.js?v=__WORKFLOWS_V__')).openWorkflow(d);
    else await (await import('/assets/monarr-backlog.js?v=__BACKLOG_V__')).openBacklog(d);
  } catch (err) {
    const msg = 'Could not open ' + k + ': ' + err.message;
    if (window.monarrGlobeNotice) window.monarrGlobeNotice('danger', msg);
    else {
      const s = Q('.toast-stack') || M('div', 'toast-stack'), t = M('div', 'toast danger sensitive-text', msg);
      t.setAttribute('role', 'alert');
      s.append(t);
      if (!s.isConnected) D.body.append(s);
      setTimeout(() => t.remove(), 5000);
    }
  }
}, true);

(async () => {
  try {
    try {
      const g = k => localStorage.getItem('monarr_' + k), ds = D.documentElement.dataset, sc = g('ui_scale');
      ds.theme = g('theme') === 'light' ? 'light' : 'dark';
      ds.density = g('density') === 'compact' ? 'compact' : 'comfortable';
      ds.scale = sc === '90' || sc === '110' || sc === '125' ? sc : '100';
      if (g('incognito') === 'true') ds.incognito = 'true';
    } catch (_) {}

    const primary = init({ module_or_path: '/assets/monarr-ui.wasm?v=__WASM_V__' });
    let adminLoad, settingsLoad;
    const loadSplit = async (u, h) => {
      const p = await primary, r = await fetch(u);
      if (!r.ok) throw new Error('Administration tools changed. Refresh the page.');
      const raw = (r.headers.get('ETag') || '').trim(), etag = raw.replace(/^[Ww][/]/, '').trim();
      const ct = (r.headers.get('Content-Type') || '').split(';')[0].trim().toLowerCase();
      if (raw === h && ct === 'application/wasm' && WebAssembly.instantiateStreaming) {
        await WebAssembly.instantiateStreaming(r, { primary: p });
        return;
      }
      const buf = await r.arrayBuffer();
      if (etag !== h) {
        if (!crypto?.subtle) throw new Error('Administration tools changed. Refresh the page.');
        const dig = new Uint8Array(await crypto.subtle.digest('SHA-256', buf));
        let hex = '';
        for (let i = 0; i < 8; i++) hex += dig[i].toString(16).padStart(2, '0');
        if ('"' + hex + '"' !== h) throw new Error('Administration tools changed. Refresh the page.');
      }
      await WebAssembly.instantiate(buf, { primary: p });
    };
    window.monarrLoadAdmin = () => (adminLoad ||= loadSplit('/assets/monarr-admin.wasm?v=__ADMIN_HASH__', '"__ADMIN_HASH__"').catch(e => { adminLoad = null; throw e; }));
    window.monarrLoadSettings = () => (settingsLoad ||= loadSplit('/assets/monarr-settings.wasm?v=__SETTINGS_HASH__', '"__SETTINGS_HASH__"').catch(e => { settingsLoad = null; throw e; }));
    window.monarrLoadSwarm = async (sel) => {
      if (!D.getElementById('swarm-css')) {
        await new Promise(r => {
          const l = D.createElement('link');
          l.id = 'swarm-css';
          l.rel = 'stylesheet';
          l.href = '/assets/monarr-swarm.css?v=__SWARM_CSS_V__';
          l.onload = l.onerror = r;
          D.head.append(l);
        });
      }
      if (!window.__monarrSwarmMod) {
        window.__monarrSwarmMod = (async () => {
          const m = await import('/assets/monarr-swarm.js?v=__SWARM_JS_V__');
          await m.default({ module_or_path: '/assets/monarr-swarm.wasm?v=__SWARM_WASM_V__' });
          return m;
        })();
        window.__monarrSwarmMod.catch(() => { window.__monarrSwarmMod = null; });
      }
      const m = await window.__monarrSwarmMod;
      m.mount_swarm(sel);
      return m;
    };
    window.monarrUnmountSwarm = () => {
      if (window.__monarrSwarmMod) window.__monarrSwarmMod.then(m => m.unmount_swarm()).catch(() => {});
    };
    await primary;
    const sp = Q('#monarr-boot-splash');
    if (sp) sp.remove();
  } catch (err) {
    console.error(err);
    const r = Q('#app') || D.body, box = M('div', 'boot-error-box');
    r.replaceChildren();
    const retry = M('button', 'btn primary', 'Try again');
    retry.type = 'button';
    retry.addEventListener('click', () => location.reload());
    box.append(
      M('h2', 'boot-error-title', 'Couldn’t open Monarr'),
      M('p', 'boot-error-msg', 'Check your connection to the server, then try again.'),
      retry
    );
    r.append(box);
  }
})();
EOF

cat > "$DIST_DIR/index.html" << 'EOF'
<!doctype html>
<html lang="en" data-theme="dark" data-density="comfortable" data-scale="100">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
  <meta name="theme-color" content="#0c0c0c" />
  <meta name="apple-mobile-web-app-capable" content="yes" />
  <meta name="apple-mobile-web-app-status-bar-style" content="black-translucent" />
  <title>Monarr</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.ico" />
  <link rel="manifest" href="/manifest.webmanifest" />
  <link rel="stylesheet" href="/assets/monarr-ui.css?v=__CSS_V__" />
</head>
<body>
  <div id="monarr-boot-splash" class="auth-gate">
    <div class="auth-card boot-splash-card">
      <div class="brand-title">MONARR</div>
      <div class="field-hint">Opening Monarr…</div>
    </div>
  </div>
  <div id="app"></div>
  <script type="module" data-globe-src="/assets/globe.js?v=__GLOBE_V__" src="/assets/monarr-boot.js?v=__BOOT_V__"></script>
</body>
</html>
EOF

echo "==> Minifying JavaScript and compacting wasm-bindgen imports"
sed -e "s/__ADMIN_HASH__/$ADMIN_HASH/g" -e "s/__SETTINGS_HASH__/$SETTINGS_HASH/g" "$DIST_DIR/monarr_boot.js" > "$DIST_DIR/boot"
mv "$DIST_DIR/boot" "$DIST_DIR/monarr_boot.js"
"$JS_TOOL" "$GLOBE_JS" "$DIST_DIR"

if command -v node >/dev/null 2>&1; then
  node --check "$GLOBE_JS"
  node --check "$DIST_DIR/globe.min.js"
  node --input-type=module --check < "$DIST_DIR/monarr_ui.js"
  node --input-type=module --check < "$DIST_DIR/monarr_globe.js"
  node --input-type=module --check < "$DIST_DIR/monarr_swarm.js"
  node --input-type=module --check < "$DIST_DIR/monarr_boot.js"
  node --input-type=module --check < "$ROOT_DIR/crates/monarr-web/src/ui/player.js"
  for extra_js in reader.js backlog.js workflows.js; do
    if [[ -f "$ROOT_DIR/crates/monarr-web/src/ui/$extra_js" ]]; then
      node --input-type=module --check < "$ROOT_DIR/crates/monarr-web/src/ui/$extra_js"
    fi
  done
  node --input-type=module - "$DIST_DIR" << 'NODE_EOF'
import fs from 'node:fs';
const dist = process.argv[2];
const globeSrc = fs.readFileSync(dist + '/monarr_globe.js');
const globeWasm = fs.readFileSync(dist + '/monarr_globe_bg.wasm');
const swarmSrc = fs.readFileSync(dist + '/monarr_swarm.js');
const swarmWasm = fs.readFileSync(dist + '/monarr_swarm_bg.wasm');
const uiWasm = fs.readFileSync(dist + '/monarr_ui_bg.wasm');

new WebAssembly.Module(globeWasm);
const globeMod = await import('data:text/javascript;base64,' + globeSrc.toString('base64'));
globeMod.initSync({ module: globeWasm });
const cam = globeMod.Camera.create(37.7, -122.4, 2.5);
cam.free();

new WebAssembly.Module(swarmWasm);
const swarmMod = await import('data:text/javascript;base64,' + swarmSrc.toString('base64'));
swarmMod.initSync({ module: swarmWasm });
if (typeof swarmMod.mount_swarm !== 'function' || typeof swarmMod.unmount_swarm !== 'function') {
  throw new Error('monarr_swarm missing mount_swarm/unmount_swarm exports');
}

const uiMod = new WebAssembly.Module(uiWasm);
const makePrimary = () => {
  const imports = {};
  for (const imp of WebAssembly.Module.imports(uiMod)) {
    imports[imp.module] ??= {};
    if (imp.kind === 'function') imports[imp.module][imp.name] = () => 0;
    else if (imp.kind === 'memory') imports[imp.module][imp.name] = new WebAssembly.Memory({ initial: 1 });
    else if (imp.kind === 'table') imports[imp.module][imp.name] = new WebAssembly.Table({ initial: 1, element: 'anyfunc' });
    else if (imp.kind === 'global') imports[imp.module][imp.name] = new WebAssembly.Global({ value: 'i32', mutable: false }, 0);
  }
  return new WebAssembly.Instance(uiMod, imports);
};
const admin = new WebAssembly.Module(fs.readFileSync(dist + '/monarr_admin.wasm'));
const settings = new WebAssembly.Module(fs.readFileSync(dist + '/monarr_settings.wasm'));
// Verify each secondary module instantiates cleanly in isolation as well as together.
new WebAssembly.Instance(admin, { primary: makePrimary().exports });
new WebAssembly.Instance(settings, { primary: makePrimary().exports });
const inst = makePrimary();
new WebAssembly.Instance(admin, { primary: inst.exports });
new WebAssembly.Instance(settings, { primary: inst.exports });

// Verify weak-ETag normalization, streaming fast-path, and SHA-256 fallback reject tampered bytes.
const adminBytes = fs.readFileSync(dist + '/monarr_admin.wasm');
const adminDig = new Uint8Array(await crypto.subtle.digest('SHA-256', adminBytes));
let expectedHex = '';
for (let i = 0; i < 8; i++) expectedHex += adminDig[i].toString(16).padStart(2, '0');
const expectedQuoted = '"' + expectedHex + '"';
const bootText = fs.readFileSync(dist + '/monarr_boot.js', 'utf8');
if (!bootText.includes('monarrLoadAdmin') || !bootText.includes('monarrLoadSettings')) {
  throw new Error('monarr_boot.js missing decoupled split loaders');
}
const simLoad = async (headersObj, bodyBytes) => {
  const p = makePrimary().exports;
  const r = new Response(bodyBytes, { status: 200, headers: headersObj });
  const raw = (r.headers.get('ETag') || '').trim(), etag = raw.replace(/^[Ww][/]/, '').trim();
  const ct = (r.headers.get('Content-Type') || '').split(';')[0].trim().toLowerCase();
  if (raw === expectedQuoted && ct === 'application/wasm' && WebAssembly.instantiateStreaming) {
    await WebAssembly.instantiateStreaming(r, { primary: p });
    return 'stream';
  }
  const buf = await r.arrayBuffer();
  if (etag !== expectedQuoted) {
    const dig = new Uint8Array(await crypto.subtle.digest('SHA-256', buf));
    let hex = '';
    for (let i = 0; i < 8; i++) hex += dig[i].toString(16).padStart(2, '0');
    if ('"' + hex + '"' !== expectedQuoted) throw new Error('mismatch');
  }
  await WebAssembly.instantiate(buf, { primary: p });
  return etag === expectedQuoted ? 'weak' : 'sha256';
};
if (await simLoad({ ETag: expectedQuoted, 'Content-Type': 'application/wasm' }, adminBytes) !== 'stream') {
  throw new Error('strong ETag streaming path failed');
}
if (await simLoad({ ETag: 'W/' + expectedQuoted }, adminBytes) !== 'weak') {
  throw new Error('weak ETag normalization failed');
}
if (await simLoad({ ETag: '"proxy-transformed-gzip"' }, adminBytes) !== 'sha256') {
  throw new Error('SHA-256 fallback on transformed ETag failed');
}
if (await simLoad({}, adminBytes) !== 'sha256') {
  throw new Error('SHA-256 fallback on stripped ETag failed');
}
const tampered = Buffer.from(adminBytes);
tampered[tampered.length - 1] ^= 0xff;
let rejected = false;
try { await simLoad({}, tampered); } catch (_) { rejected = true; }
if (!rejected) throw new Error('tampered split WASM was not rejected by SHA-256 check');
const tbl = inst.exports.__wbindgen_externrefs;
if (!(tbl instanceof WebAssembly.Table)) throw new Error('missing __wbindgen_externrefs table');
if (tbl.length <= 1024) tbl.grow(1025 - tbl.length);
tbl.set(1024, { probe: 'ok' });
if (tbl.get(1024)?.probe !== 'ok') throw new Error('externref probe failed');
const slot = inst.exports.__externref_table_alloc();
tbl.set(slot, { alloc: 1 });
if (tbl.get(slot)?.alloc !== 1) throw new Error('alloc probe failed');
inst.exports.__externref_table_dealloc(slot);
NODE_EOF
fi

GZ_WASM=$(gzip -9 -c "$DIST_DIR/monarr_ui_bg.wasm" | wc -c | tr -d ' ')
GZ_JS=$(gzip -9 -c "$DIST_DIR/monarr_ui.js" | wc -c | tr -d ' ')
GZ_CSS=$(gzip -9 -c "$DIST_DIR/monarr_ui.css" | wc -c | tr -d ' ')
GZ_BOOT=$(gzip -9 -c "$DIST_DIR/monarr_boot.js" | wc -c | tr -d ' ')
GZ_GLOBE=$(gzip -9 -c "$DIST_DIR/globe.min.js" | wc -c | tr -d ' ')
GZ_TOTAL=$((GZ_WASM + GZ_JS + GZ_CSS + GZ_BOOT))

GZ_GEOMETRY=$(gzip -9 -c "$DIST_DIR/monarr_globe.js" "$DIST_DIR/monarr_globe_bg.wasm" | wc -c | tr -d ' ')
GZ_LAZY_GLOBE=$((GZ_GLOBE + GZ_GEOMETRY))
GZ_SWARM_CSS=$(gzip -9 -c "$DIST_DIR/monarr_swarm.css" | wc -c | tr -d ' ')
GZ_SWARM_JS=$(gzip -9 -c "$DIST_DIR/monarr_swarm.js" | wc -c | tr -d ' ')
GZ_SWARM_WASM=$(gzip -9 -c "$DIST_DIR/monarr_swarm_bg.wasm" | wc -c | tr -d ' ')
GZ_LAZY_SWARM=$((GZ_SWARM_CSS + GZ_SWARM_JS + GZ_SWARM_WASM))

echo "==> Pre-embed shell gzip -9 estimate (NON-AUTHORITATIVE — build.rs uses ui_bundle::compress_gzip + ETag substitution):"
echo "    monarr_ui_bg.wasm.gz : ${GZ_WASM} B"
echo "    monarr_ui.js.gz      : ${GZ_JS} B"
echo "    monarr_ui.css.gz     : ${GZ_CSS} B"
echo "    monarr_boot.js.gz    : ${GZ_BOOT} B"
echo "    On-demand globe.min.js.gz: ${GZ_GLOBE} B"
echo "    On-demand monarr_swarm.{css,js,wasm}.gz: ${GZ_SWARM_CSS} + ${GZ_SWARM_JS} + ${GZ_SWARM_WASM} = ${GZ_LAZY_SWARM} B / 131072 B"
echo "    TOTAL                : ${GZ_TOTAL} B / 2097152 B"

if [[ "$GZ_TOTAL" -gt 1843200 ]]; then
  echo "WARNING: Combined gzipped WASM UI bundle (${GZ_TOTAL} B) exceeds 1800 KiB (1843200 B) headroom threshold!" >&2
fi
# This module is fetched only when the globe is mounted, like the map data.
echo "    On-demand globe WASM + bindings: $GZ_GEOMETRY B / 65536 B"
echo "    Served lazy globe (globe.min.js.gz + WASM + bindings): $GZ_LAZY_GLOBE B / 65536 B"
# Measure the versioned, served bytes, including the globe loader. The
# system gzip estimate can both overshoot and undershoot the real limits.
if [[ "$SKIP_XTASK_BUNDLE" -eq 0 ]]; then
  (
    cd "$ROOT_DIR"
    unset RUSTFLAGS
    CARGO_TARGET_DIR="${MONARR_HOST_TARGET_DIR:-$ROOT_DIR/target}" cargo run --locked --quiet -p xtask -- bundle --staged-dist "$DIST_DIR"
  )
else
  echo "==> Skipping host xtask bundle check (--skip-xtask-bundle; verified in builder stage)"
fi
"$JS_TOOL" --publish "$DIST_DIR"
echo "==> UI WASM dist staged after embedded budget checks"
