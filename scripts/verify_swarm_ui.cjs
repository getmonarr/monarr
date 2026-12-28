// Standalone Playwright verification for Monarr Mycelium (lazy WASM UI).
// Serves crates/monarr-web/src/ui/dist over loopback HTTP with strict CSP headers.
// Usage:
//   NODE_PATH=<playwright-core-dir> CHROME_BIN=<chrome-bin> \
//   SWARM_SCREENSHOT_DIR=<dir> node scripts/verify_swarm_ui.cjs
'use strict';

const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require('playwright-core');

const ROOT_DIR = path.resolve(__dirname, '..');
const UI_DIR = path.join(ROOT_DIR, 'crates/monarr-web/src/ui');
const DIST_DIR = path.join(UI_DIR, 'dist');
const SHOT_DIR = process.env.SWARM_SCREENSHOT_DIR || path.join(os.tmpdir(), 'monarr-swarm-shots');
const CHROME_BIN =
  process.env.CHROME_BIN ||
  ['/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', '/usr/bin/chromium', '/usr/bin/google-chrome'].find(p =>
    fs.existsSync(p),
  );

function shortHash(buf) {
  return crypto.createHash('sha256').update(buf).digest('hex').slice(0, 16);
}

function buildAssets() {
  const readDist = f => fs.readFileSync(path.join(DIST_DIR, f));
  const readUi = f => fs.readFileSync(path.join(UI_DIR, f));

  const css = readDist('monarr_ui.css');
  const uiJs = readDist('monarr_ui.js');
  const uiWasm = readDist('monarr_ui_bg.wasm');
  const adminWasm = readDist('monarr_admin.wasm');
  const settingsWasm = readDist('monarr_settings.wasm');
  const globeJsRaw = readDist('globe.min.js').toString('utf8');
  const geoJs = readDist('monarr_globe.js');
  const geoWasm = readDist('monarr_globe_bg.wasm');
  const swarmCss = readDist('monarr_swarm.css');
  const swarmJs = readDist('monarr_swarm.js');
  const swarmWasm = readDist('monarr_swarm_bg.wasm');
  const player = readUi('player.js');
  const reader = readUi('reader.js');
  const backlog = readUi('backlog.js');
  const workflows = readUi('workflows.js');
  const worldLand = readUi('world_land.bin');
  const worldBorders = readUi('world_borders.bin');
  const worldFiber = readUi('world_fiber.bin');

  const globeJs = Buffer.from(
    globeJsRaw
      .replaceAll('__GLOBE_JS_V__', shortHash(geoJs))
      .replaceAll('__GLOBE_WASM_V__', shortHash(geoWasm)),
    'utf8',
  );
  const bootRaw = readDist('monarr_boot.js').toString('utf8');
  const bootJs = Buffer.from(
    bootRaw
      .replaceAll('__WASM_JS_V__', shortHash(uiJs))
      .replaceAll('__PLAYER_V__', shortHash(player))
      .replaceAll('__READER_V__', shortHash(reader))
      .replaceAll('__BACKLOG_V__', shortHash(backlog))
      .replaceAll('__WORKFLOWS_V__', shortHash(workflows))
      .replaceAll('__SWARM_CSS_V__', shortHash(swarmCss))
      .replaceAll('__SWARM_JS_V__', shortHash(swarmJs))
      .replaceAll('__SWARM_WASM_V__', shortHash(swarmWasm))
      .replaceAll('__WASM_V__', shortHash(uiWasm)),
    'utf8',
  );
  const htmlRaw = readDist('index.html').toString('utf8');
  const html = Buffer.from(
    htmlRaw
      .replaceAll('__CSS_V__', shortHash(css))
      .replaceAll('__GLOBE_V__', shortHash(globeJs))
      .replaceAll('__BOOT_V__', shortHash(bootJs)),
    'utf8',
  );

  const map = new Map([
    ['/assets/monarr-ui.css', { body: css, ct: 'text/css; charset=utf-8' }],
    ['/assets/monarr-ui.js', { body: uiJs, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-ui.wasm', { body: uiWasm, ct: 'application/wasm' }],
    ['/assets/monarr-admin.wasm', { body: adminWasm, ct: 'application/wasm' }],
    ['/assets/monarr-settings.wasm', { body: settingsWasm, ct: 'application/wasm' }],
    ['/assets/monarr-boot.js', { body: bootJs, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/globe.js', { body: globeJs, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-globe.js', { body: geoJs, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-globe.wasm', { body: geoWasm, ct: 'application/wasm' }],
    ['/assets/monarr-swarm.css', { body: swarmCss, ct: 'text/css; charset=utf-8' }],
    ['/assets/monarr-swarm.js', { body: swarmJs, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-swarm.wasm', { body: swarmWasm, ct: 'application/wasm' }],
    ['/assets/monarr-player.js', { body: player, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-reader.js', { body: reader, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-backlog.js', { body: backlog, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/monarr-workflows.js', { body: workflows, ct: 'application/javascript; charset=utf-8' }],
    ['/assets/world_land.bin', { body: worldLand, ct: 'application/octet-stream' }],
    ['/assets/world_borders.bin', { body: worldBorders, ct: 'application/octet-stream' }],
    ['/assets/world_fiber.bin', { body: worldFiber, ct: 'application/octet-stream' }],
    [
      '/favicon.ico',
      { body: Buffer.from('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"/>'), ct: 'image/svg+xml' },
    ],
    ['/manifest.webmanifest', { body: Buffer.from('{"name":"Monarr"}'), ct: 'application/manifest+json' }],
  ]);
  for (const entry of map.values()) entry.etag = `"${shortHash(entry.body)}"`;
  return { html, map };
}

function makeFixtureState() {
  return {
    isAdmin: true,
    urgentCount: 2,
    autoPublishEnabled: false,
    autoCrossSeedEnabled: false,
    maxPerHour: 6,
    minHeightPx: 720,
    confirmTokens: new Map(),
    appliedActions: [],
    swarmAssetRequests: [],
    swarmApiRequests: [],
  };
}

function jsonResp(res, code, data) {
  res.writeHead(code, { 'Content-Type': 'application/json; charset=utf-8' });
  res.end(JSON.stringify(data));
}

function readBody(req) {
  return new Promise(resolve => {
    let data = '';
    req.on('data', chunk => (data += chunk));
    req.on('end', () => {
      try {
        resolve(data ? JSON.parse(data) : {});
      } catch {
        resolve({});
      }
    });
  });
}

function startServer(assets, state) {
  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url || '/', 'http://127.0.0.1');
    const host = req.headers.host || '127.0.0.1';
    const csp =
      `default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; ` +
      `img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self' ws://${host} wss://${host}; ` +
      `font-src 'self' data:; manifest-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'`;
    res.setHeader('Content-Security-Policy', csp);
    res.setHeader('X-Content-Type-Options', 'nosniff');

    const p = url.pathname;
    if (p.startsWith('/assets/monarr-swarm.')) state.swarmAssetRequests.push(p);
    if (p.startsWith('/api/v1/swarm/')) {
      state.swarmApiRequests.push(p);
      if (!state.isAdmin) return jsonResp(res, 403, { error: 'admin_required' });
    }

    if (p === '/requests/sw.js') {
      res.writeHead(200, {
        'Content-Type': 'application/javascript; charset=utf-8',
        'Service-Worker-Allowed': '/requests',
      });
      res.end('self.addEventListener("fetch",()=>{});');
      return;
    }

    if (assets.map.has(p)) {
      const a = assets.map.get(p);
      if (req.headers['if-none-match'] === a.etag) {
        res.writeHead(304, { ETag: a.etag });
        res.end();
        return;
      }
      res.writeHead(200, { 'Content-Type': a.ct, ETag: a.etag, 'Cache-Control': 'no-cache' });
      res.end(a.body);
      return;
    }

    if (p === '/api/v1/auth/me') {
      return jsonResp(res, 200, {
        authenticated: true,
        auth_required: true,
        is_admin: state.isAdmin,
        kind: state.isAdmin ? 'admin' : 'user',
        role: state.isAdmin ? 'admin' : 'requester',
        username: state.isAdmin ? 'operator' : 'guest',
        suggestions_available: false,
      });
    }
    if (p === '/api/v1/auth/ws-ticket') return jsonResp(res, 200, { ticket: 'fixture' });
    if (p === '/api/v1/modules') {
      return jsonResp(res, 200, {
        modules: [
          { id: 'swarm', compiled: true, enabled: true, state: 'running' },
          { id: 'bt-external', compiled: true, enabled: false, state: 'disabled' },
          { id: 'usenet', compiled: true, enabled: false, state: 'disabled' },
          { id: 'guardian', compiled: true, enabled: false, state: 'disabled' },
          { id: 'indexers', compiled: true, enabled: false, state: 'disabled' },
        ],
      });
    }
    if (p === '/api/v1/status') {
      return jsonResp(res, 200, { running_modules: 1, compiled_modules: 5, version: '0.1.3' });
    }
    if (p === '/api/v1/events') return jsonResp(res, 200, { events: [] });
    if (p === '/api/v1/tv-alerts') return jsonResp(res, 200, { alerts: [] });
    if (p === '/api/v1/buckets') return jsonResp(res, 200, { buckets: [] });
    if (p === '/api/v1/library') return jsonResp(res, 200, { total: 0, items: [], tv_tags: [], movie_tags: [] });
    if (p === '/api/v1/transfers') {
      return jsonResp(res, 200, {
        total: 0,
        active: 0,
        blocked: 0,
        download_rate_bps: 0,
        upload_rate_bps: 0,
        arriving: [],
        attention: [],
      });
    }
    if (p === '/api/v1/transfers/wall') return jsonResp(res, 200, { titles: [], transfers: [] });
    if (p === '/api/v1/qbit/instances') return jsonResp(res, 200, { instances: [] });
    if (p === '/api/v1/transition/status') return jsonResp(res, 200, { phase: 'complete', first_boot_recommended: false });
    if (p === '/api/v1/readiness') return jsonResp(res, 200, { checks: [], lock_runtime_mutations: false });
    if (p === '/api/v1/requests') return jsonResp(res, 200, { requests: [], total: 0 });
    if (p === '/api/v1/tracking') return jsonResp(res, 200, { items: [], total: 0 });
    if (p === '/api/v1/discover' || p.startsWith('/api/v1/discover/')) return jsonResp(res, 200, { results: [] });
    if (p === '/api/v1/issues') return jsonResp(res, 200, { issues: [], total: 0 });
    if (p === '/api/v1/web/telemetry/client-error') return jsonResp(res, 200, { ok: true });
    if (p === '/api/v1/web/telemetry') return jsonResp(res, 200, { process_rss_bytes: 0 });
    if (p === '/api/v1/globe/snapshot') {
      return jsonResp(res, 200, {
        home: { lat: 40.71, lon: -74.01, label: 'Home' },
        stats: {
          mapped_peers: 0,
          active_torrents: 0,
          total_dl_bps: 0,
          total_ul_bps: 0,
          private_peers: 0,
          unmapped_peers: 0,
          private_swarm_peers: 3,
        },
        private_swarm_peers: 3,
        backends: [],
        torrents: [],
        peers: [],
        pulses: [],
      });
    }

    // Swarm read endpoints
    if (req.method === 'GET' && p === '/api/v1/swarm/status') {
      return jsonResp(res, 200, {
        module: 'swarm',
        compiled: true,
        enabled: true,
        opened: true,
        peer_transport_available: false,
        urgent_count: state.urgentCount,
        standing_state: state.urgentCount > 0 ? 2 : 0,
        standing_label: state.urgentCount > 0 ? 'Urgent Action Required' : 'Good Standing',
        lease_ttl_secs: 86400 * 3 + 3600,
        psk_ttl_secs: 43200,
        catalog_sync_age_secs: 18,
        pos_wake_margin_ms: 420,
        ignition_bucket: '450-454',
        private_swarm_peers: 3,
        auto_ingest_paused_reason: '',
        cryo_active: false,
        observed_at: '2026-12-26T08:00:00Z',
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/file-repairs') {
      const applied = state.appliedActions.some(a => a.path === p);
      return jsonResp(res, 200, { repairs: [{
        info_hash: 'a'.repeat(40), generation: applied ? 'second' : 'first',
        name: 'Local repair fixture', can_rebuild: !applied,
        repair_status: applied ? 'finished' : null, operation_id: applied ? 'second' : null,
      }] });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/standing') {
      return jsonResp(res, 200, {
        standing_state: state.urgentCount > 0 ? 1 : 0,
        standing_label: state.urgentCount > 0 ? 'Caution' : 'Good Standing',
        lease_ttl_secs: 86400 * 3 + 3600,
        psk_ttl_secs: 43200,
        catalog_sync_age_secs: 18,
        pos_wake_margin_ms: 420,
        ignition_bucket: '450-454',
        balance_mbp: 2_450_000,
        unpaid_clawback_debt_mbp: 0,
        activation_proof_claimed: true,
        self_retract_count_90d: 0,
        cryo_active: false,
        has_pending_voucher: !!state.voucherPending,
        obligations: [
          {
            info_hash_v1: 'a'.repeat(40),
            release_title: 'Alpine.Drift.2026.2160p.WEB-DL.mkv',
            status: 'seeding',
            verified_seed_secs: 129600,
            required_seed_secs: 259200,
            window_deadline_at: '2026-12-30T12:00:00Z',
            last_pos_wake_ms: 310,
            last_pos_burst_ms: 85,
          },
        ],
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/ignition') {
      return jsonResp(res, 200, {
        ignition_bucket: '450-454',
        strikes_paused: true,
        supernode_cohort: 'Cohort 1 ($0 Y1)',
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/tree') {
      return jsonResp(res, 200, {
        max_depth: 4,
        summary: { node_count: 5, frozen_count: 1, e_v: 1, b_v: 12, risk_ratio: 0.083 },
        edges: [
          { member_id: 'node-alpha', is_local: true, parent_id: '', cluster_supernode_id: 'node-alpha', tree_depth: 0, standing: 'ok', adopted_at: '2026-12-01T00:00:00Z', bv_exclusion_until: '' },
          { member_id: 'node-beta', parent_id: 'node-alpha', cluster_supernode_id: 'node-alpha', tree_depth: 1, standing: 'ok', adopted_at: '2026-12-02T00:00:00Z', bv_exclusion_until: '' },
          { member_id: 'node-gamma', parent_id: 'node-beta', cluster_supernode_id: 'node-alpha', tree_depth: 2, standing: 'caution', adopted_at: '2026-12-05T00:00:00Z', bv_exclusion_until: '' },
          { member_id: 'node-delta', parent_id: 'node-gamma', cluster_supernode_id: 'node-alpha', tree_depth: 3, standing: 'frozen', adopted_at: '2026-12-08T00:00:00Z', bv_exclusion_until: '2027-01-08T00:00:00Z' },
          { member_id: 'node-epsilon', parent_id: 'node-delta', cluster_supernode_id: 'node-alpha', tree_depth: 4, standing: 'ok', adopted_at: '2026-12-10T00:00:00Z', bv_exclusion_until: '' },
        ],
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/requests') {
      return jsonResp(res, 200, {
        requests: [
          {
            request_id: 'req-001',
            requester_id: 'node-beta',
            media_kind: 'movie',
            title: 'Harbor Signal (2025)',
            fenced_peer_notes: '<<<UNTRUSTED_DATA>>>\nPrefer HDR10 with English subtitles\n<<</UNTRUSTED_DATA>>>',
            escrow_mbp: 1_500_000,
            burn_mbp: 0,
            status: 'open',
            filled_info_hash: '',
            filler_id: '',
            expires_at: '2027-03-20T00:00:00Z',
          },
        ],
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/bounties') {
      return jsonResp(res, 200, {
        bounties: [
          {
            info_hash_v1: 'b'.repeat(40),
            title: 'North Sea Archive S01',
            bounty_multiplier: 2.5,
            effective_seeders_subnets: 1,
            fulfills_request_id: 'req-001',
            local_release: true,
            quarantined_state: 'active',
            is_freeleech: true,
          },
          {
            info_hash_v1: 'd'.repeat(40),
            title: 'Another member’s release',
            local_release: false,
            fulfills_request_id: 'req-001',
            quarantined_state: 'active',
          },
        ],
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/flags') {
      return jsonResp(res, 200, {
        flags: [
          {
            flag_id: 'flg-1',
            info_hash_v1: 'c'.repeat(40),
            reason_code: 'manifest_mismatch',
            severity_class: 'defect',
            bond_mbp: 100_000,
            status: 'open',
            ruling: '',
            created_at: '2026-12-25T18:00:00Z',
          },
        ],
        member_state: 'ok',
      });
    }
    if (req.method === 'GET' && p === '/api/v1/swarm/ingest/policy') {
      return jsonResp(res, 200, {
        auto_publish_enabled: state.autoPublishEnabled,
        auto_cross_seed_enabled: state.autoCrossSeedEnabled,
        allowed_source_backends: ['local_import'],
        allowed_media_kinds: ['movie', 'tv'],
        require_probe_ok: true,
        min_height_px: state.minHeightPx,
        max_auto_publishes_per_hour: state.maxPerHour,
        hard_max_auto_publishes_per_hour: 10,
        recent_auto_publishes_1h: 2,
        circuit_breaker_paused_reason: '',
        walls: ['BTN/PTP Domain Denylist', 'Exclusive Source Gate', 'Probe Integrity Gate', 'Circuit Breaker'],
      });
    }

    // 2-phase swarm POST mutations
    if (req.method === 'POST' && p.startsWith('/api/v1/swarm/')) {
      const body = await readBody(req);
      if (p === '/api/v1/swarm/ingest/preview') {
        return jsonResp(res, 200, {
          dry_run: true,
          preview: { count: 2, items: [
            {media_file_id: 'test-1', disposition: 'publish', reason: 'Eligible'},
            {media_file_id: 'test-2', disposition: 'blocked_exclusive_source', reason: 'Exclusive source'}
          ] },
        });
      }
      if (body.dry_run !== false) {
        const tok = 'ct_' + crypto.randomBytes(8).toString('hex');
        state.confirmTokens.set(tok, { path: p, body });
        return jsonResp(res, 200, {
          dry_run: true,
          action: p.replace('/api/v1/swarm/', ''),
          confirm_token: tok,
          expires_in_secs: 120,
          preview: p === '/api/v1/swarm/file-repairs' ? {
            file_count: 2, name: 'Local repair fixture', destination: '/fixture/private/seed',
            required_bytes: 1048576, free_bytes: 8388608, can_rebuild: true,
          } : p === '/api/v1/swarm/flags' ? { bond_mbp: 100_000 } : { path: p, fields: body },
        });
      }
      assert.ok(body.confirm_token && state.confirmTokens.has(body.confirm_token), 'valid confirm_token required');
      state.confirmTokens.delete(body.confirm_token);
      state.appliedActions.push({ path: p, body });
      if (p === '/api/v1/swarm/file-repairs') {
        assert.equal(body.generation, 'first');
        // Commit succeeded but the response was lost.
        res.writeHead(200, { 'Content-Type': 'application/json' });
        return res.end('{');
      }
      if (p === '/api/v1/swarm/ingest/policy') {
        state.autoPublishEnabled = Boolean(body.auto_publish_enabled);
        state.autoCrossSeedEnabled = Boolean(body.auto_cross_seed_enabled);
        state.maxPerHour = Number(body.max_auto_publishes_per_hour || state.maxPerHour);
        state.minHeightPx = Number(body.min_height_px || state.minHeightPx);
      }
      return jsonResp(res, 200, { ok: true, applied: p });
    }

    if (p.startsWith('/api/')) return jsonResp(res, 200, {});

    // SPA shell fallback
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-cache' });
    res.end(assets.html);
  });
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server)));
}

async function main() {
  assert.ok(CHROME_BIN, 'CHROME_BIN or installed Google Chrome required');
  fs.mkdirSync(SHOT_DIR, { recursive: true });
  const assets = buildAssets();
  const state = makeFixtureState();
  const server = await startServer(assets, state);
  const { port } = server.address();
  const base = `http://127.0.0.1:${port}`;
  const browser = await chromium.launch({
    executablePath: CHROME_BIN,
    headless: true,
    args: ['--use-mock-keychain', '--password-store=basic', '--no-sandbox', '--disable-dev-shm-usage', '--use-gl=angle', '--use-angle=swiftshader-webgl', '--enable-unsafe-swiftshader'],
  });

  const errors = [];
  const checkForbiddenText = async page => {
    const txt = await page.locator('body').innerText();
    for (const bad of ['is_founder', 'Swarm_Root_SK', 'sequential_seat', 'seat_number']) {
      assert.ok(!txt.toLowerCase().includes(bad.toLowerCase()), `forbidden leak in DOM: ${bad}`);
    }
  };
  const setPrefs = async (page, theme, density, incognito = false) => {
    await page.evaluate(
      ({ theme, density, incognito }) => {
        const ds = document.documentElement.dataset;
        ds.theme = theme;
        ds.density = density;
        if (incognito) ds.incognito = 'true';
        else delete ds.incognito;
        localStorage.setItem('monarr_theme', theme);
        localStorage.setItem('monarr_density', density);
        localStorage.setItem('monarr_incognito', String(incognito));
      },
      { theme, density, incognito },
    );
  };
  const attachMonitors = page => {
    page.on('console', msg => {
      if (msg.type() === 'error') errors.push(`console.error: ${msg.text()}`);
    });
    page.on('pageerror', err => errors.push(`pageerror: ${err.message}`));
    page.addInitScript(() => {
      window.__cspViolations = [];
      document.addEventListener('securitypolicyviolation', e => {
        window.__cspViolations.push(`${e.violatedDirective}: ${e.blockedURI}`);
      });
    });
  };
  const checkNoCsp = async page => {
    const v = await page.evaluate(() => window.__cspViolations || []);
    assert.deepEqual(v, [], `CSP violations detected: ${v.join(', ')}`);
  };

  try {
    // 1. Admin swarm-only mode: lazy load check + urgent alert card + 7 landmarks
    const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await ctx.newPage();
    attachMonitors(page);
    await page.routeWebSocket(/\/ws\/events/, () => {});
    await page.routeWebSocket(/\/ws\/globe/, ws => {
      ws.send(
        JSON.stringify({
          type: 'snapshot',
          data: {
            home: { lat: 40.71, lon: -74.01, label: 'Home' },
            stats: {
              mapped_peers: 0,
              active_torrents: 0,
              total_dl_bps: 0,
              total_ul_bps: 0,
              private_peers: 0,
              unmapped_peers: 0,
              private_swarm_peers: 3,
            },
            private_swarm_peers: 3,
            backends: [],
            torrents: [],
            peers: [],
            pulses: [],
          },
        }),
      );
    });
    await page.goto(base + '/overview', { waitUntil: 'networkidle' });
    await page.waitForSelector('.top-nav a.nav-link');
    assert.equal(await page.locator('.top-nav a.nav-link').count(), 7, 'must preserve 7 top-level landmarks');
    assert.equal(state.swarmAssetRequests.length, 0, 'monarr-swarm must NOT load eagerly on /overview');
    const overviewTxt = await page.locator('body').innerText();
    assert.ok(overviewTxt.includes('2 urgent Mycelium alerts'), 'urgent Mycelium card should show on /overview');
    await checkForbiddenText(page);
    await checkNoCsp(page);

    // Zero orange noise when healthy (urgent_count = 0)
    state.urgentCount = 0;
    await page.reload({ waitUntil: 'networkidle' });
    await page.waitForSelector('.top-nav a.nav-link');
    const healthyTxt = await page.locator('body').innerText();
    assert.ok(!healthyTxt.includes('urgent Mycelium'), '0 urgent Mycelium alerts when healthy');

    // Navigate to /pipeline/swarm -> lazy load fires
    await page.goto(base + '/pipeline/swarm', { waitUntil: 'networkidle' });
    await page.waitForSelector('.swarm-shell');
    await page.waitForSelector('.swarm-clock');
    assert.ok(
      state.swarmAssetRequests.some(u => u.includes('monarr-swarm.css')) &&
        state.swarmAssetRequests.some(u => u.includes('monarr-swarm.js')) &&
        state.swarmAssetRequests.some(u => u.includes('monarr-swarm.wasm')),
      'lazy swarm assets (css/js/wasm) must load on /pipeline/swarm',
    );
    await checkForbiddenText(page);
    await checkNoCsp(page);

    await page.getByRole('button', { name: 'Review rebuild' }).click();
    await page.waitForSelector('.swarm-confirm');
    const repair = await page.locator('.swarm-confirm').innerText();
    assert.ok(repair.includes('1 MiB') && repair.includes('/fixture/private/seed') && repair.includes('stays paused'));
    await page.getByRole('button', { name: 'Rebuild files', exact: true }).click();
    await page.waitForSelector('text=Files rebuilt and checked');
    await page.reload({ waitUntil: 'networkidle' });
    await page.waitForSelector('text=Files rebuilt and checked');
    assert.equal(await page.getByRole('button', { name: 'Review rebuild' }).count(), 0);
    assert.equal(state.appliedActions.filter(a => a.path === '/api/v1/swarm/file-repairs').length, 1);

    // Standing screenshot + honest P2P status + Voucher input clears + Reconcile dry-run preview
    const standingTxt = await page.locator('.swarm-shell').innerText();
    assert.ok(
      standingTxt.includes('Peers offline · New transfers wait here'),
      'standing panel must honestly display offline P2P transport status',
    );
    await setPrefs(page, 'dark', 'comfortable', false);
    await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_desktop_dark_standing.png'), fullPage: true });
    const estimateChecks = () => state.swarmApiRequests.filter(p => p === '/api/v1/swarm/ignition').length;
    await page.getByText('Connection details and activity checks', { exact: true }).click();
    assert.equal(estimateChecks(), 0, 'loading status and opening details must not query hosted billing');
    await page.getByRole('button', { name: 'Check member estimate' }).click();
    await page.getByText(/Activated members · 450-454/).waitFor();
    assert.equal(estimateChecks(), 1, 'only an explicit estimate check may query hosted billing');
    assert.equal(await page.getByRole('button', { name: 'Review voucher check' }).count(), 0);
    await page.getByText('Redeem a voucher', { exact: true }).click();
    await page.locator('input[type="password"]').fill('svch1.test-voucher-value');
    await page.getByRole('button', { name: 'Review voucher' }).click();
    await page.waitForSelector('.swarm-confirm');
    assert.ok(!(await page.locator('.swarm-confirm').textContent()).includes('svch1.test-voucher-value'), 'echoed voucher must not reach the confirmation');
    assert.equal(await page.locator('input[type="password"]').inputValue(), '', 'voucher input must clear after preview');
    await page.getByRole('button', { name: 'Cancel' }).click();
    state.voucherPending = true;
    await page.locator('.swarm-shell').getByRole('button', { name: 'Refresh', exact: true }).click();
    await page.getByText('Voucher awaiting confirmation').waitFor();
    assert.equal(estimateChecks(), 1, 'refresh must not repeat the billing check');
    assert.equal(await page.locator('.swarm-shell input[type=password]').count(), 0);
    await page.getByRole('button', { name: 'Review voucher check' }).click();
    await page.waitForSelector('.swarm-confirm');
    const recTxt = await page.locator('.swarm-confirm').innerText();
    assert.ok(recTxt.includes('Check pending voucher') && !recTxt.includes('confirm_token'), 'reconcile button must trigger 2-phase voucher reconcile preview');
    await page.getByRole('button', { name: 'Cancel' }).click();

    // Members & invites panel (light theme screenshot) + 2-phase confirm
    await page.getByRole('tab', { name: 'Members & invites' }).click();
    await page.waitForSelector('.swarm-depth-4');
    assert.equal(await page.getByRole('button', { name: 'Review new sponsor' }).count(), 1);
    await setPrefs(page, 'light', 'comfortable', false);
    await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_desktop_light_tree.png'), fullPage: true });
    const freeze = page.getByRole('button', { name: 'Review invite freeze' }).first();
    await freeze.click();
    await page.waitForSelector('text=Paste signed JSON matching this member');
    assert.equal(await page.locator('.swarm-confirm').count(), 0);
    const order = { signature_b64: 'fixture', payload: { target_cert_id: 'node-alpha' } };
    await page.getByLabel('Signed order or certificate (JSON)').fill(JSON.stringify(order));
    await freeze.click();
    await page.waitForSelector('.swarm-confirm');
    await page.getByRole('button', { name: 'Freeze invitations' }).click();
    await page.waitForTimeout(300);
    const appliedFreeze = state.appliedActions.find(a => a.path === '/api/v1/swarm/subtree-freeze');
    assert.ok(appliedFreeze, 'confirmed freeze must apply');
    assert.equal(appliedFreeze.body.member_id, 'node-alpha');
    assert.deepEqual(appliedFreeze.body.order, order);

    // Requests & rewards panel
    await setPrefs(page, 'dark', 'comfortable', false);
    await page.getByRole('tab', { name: 'Requests & rewards' }).click();
    await page.waitForSelector('.swarm-fenced');
    const fencedTxt = await page.locator('.swarm-fenced').first().innerText();
    assert.ok(fencedTxt.includes('<<<UNTRUSTED_DATA>>>'), 'peer notes must remain fenced');
    await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_desktop_dark_bounties.png'), fullPage: true });

    assert.equal(await page.getByRole('button', { name: 'Review submission' }).count(), 1);
    assert.equal(await page.getByRole('button', { name: 'Review withdrawal' }).count(), 0);
    await page.getByText('Request a title with points', { exact: true }).click();
    assert.equal(await page.getByRole('combobox', { name: 'Media type' }).locator('option').count(), 5);
    await page.getByText('Report a release problem', { exact: true }).click();
    await page.getByLabel('Release ID (info hash)').fill('b'.repeat(40));
    await page.getByRole('combobox', { name: 'What went wrong?' }).selectOption({ label: 'Poor audio quality' });
    await page.getByRole('button', { name: 'Review report' }).click();
    const report = await page.locator('.swarm-confirm').innerText();
    assert.ok(report.includes('Poor audio quality') && report.includes('100 BP'), 'confirm the chosen problem and bond');
    // A change after review must withdraw the old confirmation without a POST.
    const appliedBeforeEdit = state.appliedActions.filter(c => c.path === '/api/v1/swarm/flags').length;
    await page.getByLabel('Release ID (info hash)').fill('c'.repeat(40));
    await page.getByText('Details changed. Review the updated values before confirming.').waitFor();
    assert.equal(await page.locator('.swarm-confirm').count(), 0);
    assert.equal(state.appliedActions.filter(c => c.path === '/api/v1/swarm/flags').length, appliedBeforeEdit);
    // Sharing rules panel + dry-run batch preview
    await page.getByRole('tab', { name: 'Sharing rules' }).click();
    await page.getByText('How private sources stay separate', { exact: true }).click();
    await page.getByText('Exclusive Source Gate', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Check imported files' }).click();
    await page.getByText('2 checked · 1 potentially eligible · 1 skipped in this check').waitFor();
    await page.getByText('File decisions and reasons').click();
    await page.getByText(/test-2 · Exclusive source/).waitFor();
    await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_desktop_dark_ingest.png'), fullPage: true });

    // A hidden item must stay hidden on hover, in the accessible tree and on copy.
    await setPrefs(page, 'dark', 'comfortable', true);
    const masked = page.locator('.swarm-shell .sensitive-text').filter({hasText: 'test-2'}).first();
    const box = await masked.evaluate(el => {
      const r = el.getBoundingClientRect();
      return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
    });
    await page.mouse.move(box.x, box.y);
    assert.equal(await masked.evaluate(el => getComputedStyle(el).visibility), 'hidden');
    assert.ok(!(await page.locator('.swarm-shell').ariaSnapshot()).includes('test-2'));
    assert.equal(await page.evaluate(() => document.dispatchEvent(new Event('copy', {cancelable: true}))), false);
    await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_private.png'), fullPage: true });
    await setPrefs(page, 'dark', 'comfortable', false);

    // Viewport x Theme x Density matrix (1440x900, 390x844, 375x812 x dark/light x comfortable/compact)
    state.voucherPending = false;
    await page.getByRole('tab', { name: 'Status & repairs' }).click();
    await page.waitForSelector('.swarm-clock');
    for (const vp of [
      { width: 1440, height: 900 },
      { width: 390, height: 844 },
      { width: 375, height: 812 },
    ]) {
      await page.setViewportSize(vp);
      for (const theme of ['dark', 'light']) {
        for (const density of ['comfortable', 'compact']) {
          await setPrefs(page, theme, density, false);
          await page.waitForTimeout(80);
          const overflow = await page.evaluate(
            () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
          );
          assert.ok(overflow <= 1, `horizontal overflow ${overflow}px at ${vp.width}x${vp.height} ${theme} ${density}`);
          if (vp.width <= 390) {
            const tiny = await page.evaluate(() => {
              const bad = [];
              for (const el of document.querySelectorAll('.swarm-shell button, .swarm-shell input')) {
                if (el.type === 'checkbox') continue;
                const r = el.getBoundingClientRect();
                if (r.width > 0 && r.height > 0 && r.height < 43.5) bad.push(`${el.tagName}:${el.textContent?.trim()}:${r.height}`);
              }
              return bad;
            });
            assert.deepEqual(tiny, [], `touch target < 44px at ${vp.width}x${vp.height} ${theme} ${density}: ${tiny.join(', ')}`);
          }
          if (vp.width === 390 && theme === 'dark' && density === 'comfortable') {
            await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_mobile_390_dark.png'), fullPage: false });
          }
        }
      }
    }

    // Enter from Mycelium using the phone's Activity picker. Only the private count belongs on the map.
    await page.setViewportSize({ width: 375, height: 812 });
    await page.getByRole('combobox', { name: 'Activity', exact: true }).selectOption({ label: 'Swarm globe' });
    await page.waitForURL(base + '/globe');
    const globe = page.locator('#globe-stage[data-bt="false"][data-swarm="true"]');
    const swarmCount = globe.locator('#globe-stat-swarm').filter({ hasText: /^Private Swarm: 3$/ });
    await swarmCount.waitFor({ timeout: 10000 });
    await globe.getByText('Private swarm connected', { exact: true }).waitFor();
    await globe.getByRole('button', { name: 'Map controls', exact: true }).click();
    await globe.locator('#globe-map-key').waitFor();
    await globe.getByRole('button', { name: 'Hide controls', exact: true }).click();
    await globe.locator('#globe-map-key').waitFor({ state: 'hidden' });

    await page.setViewportSize({ width: 1440, height: 900 });
    await swarmCount.waitFor({ timeout: 10000 });
    assert.deepEqual(await globe.locator('.globe-kpi:visible').allInnerTexts(), ['Private Swarm: 3']);
    await page.screenshot({ path: path.join(SHOT_DIR, 'swarm_globe_kpi.png'), fullPage: false });

    // The table is populated only when open. Require the real table body before counting rows.
    await globe.getByRole('button', { name: 'Peers', exact: true }).click();
    const drawer = globe.locator('#globe-table-drawer');
    await drawer.waitFor();
    const peers = drawer.locator('#globe-peer-tbody');
    assert.equal(await peers.count(), 1, 'connected peers table must exist');
    assert.equal(await peers.locator('tr').count(), 0, 'private swarm peers must produce 0 GeoIP markers/rows');
    await drawer.getByRole('button', { name: 'Hide', exact: true }).click();
    await drawer.waitFor({ state: 'hidden' });
    await globe.locator('#globe-exit-btn').click();
    await page.waitForURL(base + '/pipeline/swarm');
    await page.locator('.swarm-shell').waitFor();
    await checkNoCsp(page);
    await ctx.close();

    // FIX-001 regression: localStorage-only token (Remember Me, empty sessionStorage) must authenticate /pipeline/swarm.
    const lsCtx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
    const lsPage = await lsCtx.newPage();
    attachMonitors(lsPage);
    await lsPage.routeWebSocket(/\/ws\/events/, () => {});
    await lsPage.addInitScript(() => {
      try {
        localStorage.setItem('monarr_token', 'test-admin-token');
        sessionStorage.removeItem('monarr_token');
        sessionStorage.removeItem('monarr_bearer');
      } catch (_) {}
    });
    const authSeen = [];
    lsPage.on('request', req => {
      if (req.url().includes('/api/v1/swarm/standing')) {
        authSeen.push(req.headers()['authorization'] || '');
      }
    });
    await lsPage.goto(base + '/pipeline/swarm', { waitUntil: 'networkidle' });
    await lsPage.waitForTimeout(400);
    assert.ok(
      authSeen.some(h => h === 'Bearer test-admin-token'),
      `expected monarr-swarm to send Bearer token from localStorage, got: ${JSON.stringify(authSeen)}`,
    );
    await lsCtx.close();

    // 2. Non-admin /requests PWA isolation: 403 on swarm API, zero swarm assets or labels
    state.isAdmin = false;
    state.swarmAssetRequests = [];
    state.swarmApiRequests = [];
    const reqCtx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const reqPage = await reqCtx.newPage();
    attachMonitors(reqPage);
    await reqPage.routeWebSocket(/\/ws\/events/, () => {});
    await reqPage.goto(base + '/requests', { waitUntil: 'networkidle' });
    await reqPage.waitForTimeout(600);
    const reqTxt = await reqPage.locator('body').innerText();
    assert.ok(!/mycelium|escrow mycelium bounty/i.test(reqTxt), 'non-admin /requests PWA must hide all swarm references');
    assert.equal(state.swarmAssetRequests.length, 0, 'non-admin /requests must never load monarr-swarm assets');
    const apiResp = await reqCtx.request.get(base + '/api/v1/swarm/status');
    assert.equal(apiResp.status(), 403, 'non-admin /requests must receive 403 on /api/v1/swarm/status');
    await reqPage.screenshot({ path: path.join(SHOT_DIR, 'swarm_requests_isolated.png'), fullPage: false });
    await checkNoCsp(reqPage);
    await reqCtx.close();

    assert.deepEqual(errors, [], `browser errors detected:\n${errors.join('\n')}`);
    console.log(JSON.stringify({ ok: true, shots: SHOT_DIR, applied: state.appliedActions.length }, null, 2));
  } finally {
    await browser.close();
    server.close();
  }
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
