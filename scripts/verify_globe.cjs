// Offline loopback browser verification for Monarr Swarm Globe.
// Stdin JSON: { "base": "http://127.0.0.1:<port>", "token": "<admin_token>" }
// Env: CHROME_BIN=/path/to/chromium
'use strict';

const { chromium } = require('playwright-core');
const { readFileSync } = require('node:fs');
const assert = require('node:assert/strict');

const RUN_TIMEOUT_MS = 60000;
const REPEATED_OPEN_CYCLES = 2;
const RAF_MEASURE_WINDOW_MS = 350;
const HEADLESS_CHROME_ARGS = [
  '--use-mock-keychain',
  '--password-store=basic',
  '--disable-background-networking',
  '--disable-sync',
  '--no-first-run',
  '--mute-audio',
];
const BOOT_PRELOAD_ASSETS = ['/assets/monarr-boot.js'];
const ON_DEMAND_ASSETS = [
  '/assets/globe.js',
  '/assets/monarr-globe.js',
  '/assets/monarr-globe.wasm',
  '/assets/world-land.bin',
  '/assets/world-borders.bin',
  '/assets/world-fiber.bin',
];
const PRIMARY_NAV_GLOBE_SELECTOR = 'nav.top-nav[aria-label="Workspaces"]';
const ACTIVITY_SUBNAV_SELECTOR = '.subnav-tabs';

function classifyPath(pathname) {
  if (pathname === '/' || pathname === '/overview' || pathname === '/globe') {
    return pathname;
  }
  const exactMap = {
    '/api/v1/auth/me': 'api_auth_me',
    '/api/v1/auth/ws-ticket': 'api_auth_ws_ticket',
    '/api/v1/status': 'api_status',
    '/api/v1/modules': 'api_modules',
    '/api/v1/events/recent': 'api_events',
    '/api/v1/globe/status': 'api_globe_status',
    '/api/v1/globe/snapshot': 'api_globe_snapshot',
    '/api/v1/globe/history': 'api_globe_history',
    '/assets/monarr-boot.js': 'asset_boot_js',
    '/assets/monarr-ui.js': 'asset_ui_js',
    '/assets/monarr-ui.wasm': 'asset_ui_wasm',
    '/assets/monarr-ui.css': 'asset_ui_css',
    '/assets/globe.js': 'asset_globe_js',
    '/assets/monarr-globe.js': 'asset_globe_wasm_js',
    '/assets/monarr-globe.wasm': 'asset_globe_wasm',
    '/assets/world-land.bin': 'asset_world_land',
    '/assets/world-borders.bin': 'asset_world_borders',
    '/assets/world-fiber.bin': 'asset_world_fiber',
  };
  if (Object.prototype.hasOwnProperty.call(exactMap, pathname)) {
    return exactMap[pathname];
  }
  if (pathname.startsWith('/api/')) return 'api_other';
  if (pathname.startsWith('/assets/')) return 'asset_other';
  return 'other';
}

function classifyRouteFromUrl(rawUrl) {
  try {
    return classifyPath(new URL(rawUrl).pathname);
  } catch (_) {
    return 'unknown';
  }
}

function isStrictModeError(err) {
  return Boolean(
    err &&
    typeof err.message === 'string' &&
    err.message.includes('strict mode violation')
  );
}

function formatFailureLine({ stage, err, debugState, gpuReport, errors }) {
  const errName = err && err.name ? err.name : 'Error';
  const strict = isStrictModeError(err);
  const httpErrs = debugState.httpFailures.length > 0 ? debugState.httpFailures.join(',') : 'none';
  return (
    `FAIL verify_globe phase=${stage} err=${errName} strict=${strict} ` +
    `route=${debugState.route} auth=${debugState.authStatus} ` +
    `globe_btns=${debugState.visibleGlobeBtns}/${debugState.totalGlobeBtns} ` +
    `nav_btns=${debugState.navGlobeBtns} ` +
    `canvases=${debugState.visibleCanvases}/${debugState.totalCanvases} ` +
    `http=${debugState.lastHttpStatus}@${debugState.lastHttpPath} ` +
    `http_errs=${httpErrs} webgl2=${gpuReport.webgl2} ` +
    `lose_ctx_ext=${gpuReport.loseContextSupported} ` +
    `errors=${errors.join(',') || 'none'}`
  );
}

const SYNTH_HOME = {
  lat: 40.71,
  lon: -74.01,
  label: 'New York, US',
  configured: true,
};

const SYNTH_ATLAS = {
  city_loaded: true,
  asn_loaded: true,
  attribution: 'Synthetic Test Atlas',
  fallback_mode: 'none',
};

const SYNTH_TORRENT_HASH = '0123456789abcdef0123456789abcdef01234567';

const SYNTH_PEERS = [
  {
    peer_token: 'peer-de-fra-01',
    torrent_hash: SYNTH_TORRENT_HASH,
    torrent_name: 'Synthetic.Release.2026.1080p',
    area_label: 'Frankfurt, DE',
    country_code: 'DE',
    geo_key: 'DE:Frankfurt',
    lat: 50.11,
    lon: 8.68,
    dl_bps: 1024 * 512,
    ul_bps: 0,
    state: 'feeding_us',
    client: 'qBittorrent 5.0',
    backend: 'qbittorrent',
    network_label: 'AS3320 Synthetic',
    rtt_ms: 82,
  },
  {
    peer_token: 'peer-jp-tyo-02',
    torrent_hash: SYNTH_TORRENT_HASH,
    torrent_name: 'Synthetic.Release.2026.1080p',
    area_label: 'Tokyo, JP',
    country_code: 'JP',
    geo_key: 'JP:Tokyo',
    lat: 35.68,
    lon: 139.77,
    dl_bps: 0,
    ul_bps: 1024 * 256,
    state: 'we_feed',
    client: 'Transmission 4.0',
    backend: 'qbittorrent',
    network_label: 'AS2516 Synthetic',
    rtt_ms: 145,
  },
];

const SYNTH_SNAPSHOT = {
  home: SYNTH_HOME,
  atlas: SYNTH_ATLAS,
  backends: [
    {
      backend: 'qbittorrent',
      instance_id: 'qbittorrent',
      label: 'qBittorrent',
      reachable: true,
      mapped_peers: 2,
      active_torrents: 1,
    },
  ],
  stats: {
    total_peers: 2,
    mapped_peers: 2,
    private_peers: 0,
    unmapped_peers: 0,
    total_dl_bps: 1024 * 512,
    total_ul_bps: 1024 * 256,
    active_torrents: 1,
  },
  torrents: [
    {
      info_hash: SYNTH_TORRENT_HASH,
      name: 'Synthetic.Release.2026.1080p',
      peer_count: 2,
    },
  ],
  peers: SYNTH_PEERS,
  pulses: [],
};

const SYNTH_HISTORY = {
  home: SYNTH_HOME,
  total_bytes_in: 1024 * 1024 * 10,
  total_bytes_out: 1024 * 1024 * 4,
  buckets: [
    {
      bucket_ts: '2026-12-12T12:00:00Z',
      total_in: 1024 * 1024 * 10,
      total_out: 1024 * 1024 * 4,
      flows: [
        {
          geo_key: 'DE:Frankfurt',
          area_label: 'Frankfurt, DE',
          country_code: 'DE',
          lat: 50.11,
          lon: 8.68,
          bytes_in: 1024 * 1024 * 10,
          bytes_out: 0,
          have_pulses: 1,
        },
      ],
    },
  ],
  flows: [
    {
      geo_key: 'DE:Frankfurt',
      area_label: 'Frankfurt, DE',
      country_code: 'DE',
      lat: 50.11,
      lon: 8.68,
      bytes_in: 1024 * 1024 * 10,
      bytes_out: 1024 * 1024 * 4,
      have_pulses: 1,
    },
  ],
  top_sources: [
    {
      geo_key: 'DE:Frankfurt',
      area_label: 'Frankfurt, DE',
      country_code: 'DE',
      lat: 50.11,
      lon: 8.68,
      bytes_in: 1024 * 1024 * 10,
      bytes_out: 0,
    },
  ],
  top_destinations: [
    {
      geo_key: 'DE:Frankfurt',
      area_label: 'Frankfurt, DE',
      country_code: 'DE',
      lat: 50.11,
      lon: 8.68,
      bytes_in: 0,
      bytes_out: 1024 * 1024 * 4,
    },
  ],
};

let stage = 'init';
let base = '';
let token = '';
const errors = [];
const assetHits = new Map();
const bootAssetHits = new Map();
const gpuReport = {
  webgl2: false,
  loseContextSupported: false,
  contextLossRecovered: false,
};
const debugState = {
  route: 'unknown',
  authStatus: 'unknown',
  totalGlobeBtns: 0,
  visibleGlobeBtns: 0,
  navGlobeBtns: 0,
  totalCanvases: 0,
  visibleCanvases: 0,
  lastHttpStatus: 0,
  lastHttpPath: 'none',
  httpFailures: [],
};

function computePercentile(values, percentile) {
  const sorted = values
    .filter(v => typeof v === 'number' && Number.isFinite(v))
    .sort((a, b) => a - b);
  if (sorted.length === 0) return null;
  const idx = Math.min(
    sorted.length - 1,
    Math.max(0, Math.ceil((percentile / 100) * sorted.length) - 1)
  );
  return Number(sorted[idx].toFixed(2));
}

function summarizeSamples(values) {
  const valid = values.filter(v => typeof v === 'number' && Number.isFinite(v));
  return {
    count: valid.length,
    median: computePercentile(valid, 50),
    p95: computePercentile(valid, 95),
  };
}

function evaluateRafLifecycle({ baseline, reopens, postCloses }) {
  const attributed = Boolean(baseline && baseline.globeFired > 0);
  const maxPostCloseOrphans = postCloses.reduce(
    (max, s) => Math.max(max, s && typeof s.globeFired === 'number' ? s.globeFired : 0),
    0
  );
  const maxPostClosePending = postCloses.reduce(
    (max, s) => Math.max(max, s && typeof s.pendingGlobe === 'number' ? s.pendingGlobe : 0),
    0
  );
  const maxReopenConcurrent = reopens.reduce(
    (max, s) => Math.max(max, s && typeof s.maxConcurrentGlobe === 'number' ? s.maxConcurrentGlobe : 0),
    0
  );

  if (!attributed) {
    return {
      attributed: false,
      orphanAfterExit: false,
      duplicateOnReopen: false,
      maxPostCloseOrphans,
      maxPostClosePending,
      maxReopenConcurrent,
    };
  }

  const orphanAfterExit = maxPostCloseOrphans > 0 || maxPostClosePending > 0;
  const baselineRate = baseline.globeFired / Math.max(1, baseline.hostTicks);
  const duplicateOnReopen = reopens.some(reopen => {
    if (reopen.maxConcurrentGlobe > baseline.maxConcurrentGlobe) return true;
    const reopenRate = reopen.globeFired / Math.max(1, reopen.hostTicks);
    return baselineRate > 0 && reopenRate >= Math.max(2, baselineRate * 1.75);
  });

  return {
    attributed: true,
    orphanAfterExit,
    duplicateOnReopen,
    maxPostCloseOrphans,
    maxPostClosePending,
    maxReopenConcurrent,
  };
}

function formatMetricNum(value) {
  return typeof value === 'number' && Number.isFinite(value) ? String(value) : 'na';
}

function recordAssetHit(pathname, status, onDemandHits = assetHits, bootHits = bootAssetHits) {
  if (ON_DEMAND_ASSETS.includes(pathname)) {
    onDemandHits.set(pathname, status);
  } else if (BOOT_PRELOAD_ASSETS.includes(pathname)) {
    bootHits.set(pathname, status);
  }
}

function countOkAssets(assets, hits) {
  return assets.filter(asset => hits.get(asset) === 200).length;
}

function hasExactPeerLabels(actualLabels, expectedLabels) {
  if (!Array.isArray(actualLabels) || !Array.isArray(expectedLabels)) return false;
  if (actualLabels.length !== expectedLabels.length) return false;
  const counts = new Map();
  for (const label of expectedLabels) {
    counts.set(label, (counts.get(label) || 0) + 1);
  }
  for (const label of actualLabels) {
    const remaining = counts.get(label) || 0;
    if (remaining <= 0) return false;
    counts.set(label, remaining - 1);
  }
  return true;
}

function recordResponse(resp) {
  try {
    const u = new URL(resp.url());
    if (u.origin !== base) return;
    const status = resp.status();
    const pathEnum = classifyPath(u.pathname);
    debugState.lastHttpStatus = status;
    debugState.lastHttpPath = pathEnum;
    if (status >= 400 && debugState.httpFailures.length < 5) {
      debugState.httpFailures.push(`${status}@${pathEnum}`);
    }
    recordAssetHit(u.pathname, status);
  } catch (_) {}
}

async function collectFailureDebug(page) {
  if (!page || page.isClosed()) return;
  try {
    debugState.route = classifyRouteFromUrl(page.url());
  } catch (_) {}
  try {
    const allGlobeBtns = page.getByRole('button', { name: /Swarm [Gg]lobe/ });
    const total = await allGlobeBtns.count();
    let visible = 0;
    for (let i = 0; i < total; i++) {
      if (await allGlobeBtns.nth(i).isVisible().catch(() => false)) {
        visible++;
      }
    }
    debugState.totalGlobeBtns = total;
    debugState.visibleGlobeBtns = visible;
  } catch (_) {}
  try {
    debugState.navGlobeBtns = await page
      .locator(ACTIVITY_SUBNAV_SELECTOR)
      .getByRole('button', { name: 'Swarm globe' })
      .count();
  } catch (_) {}
  try {
    const canvases = page.locator('canvas');
    const totalC = await canvases.count();
    let visibleC = 0;
    for (let i = 0; i < totalC; i++) {
      if (await canvases.nth(i).isVisible().catch(() => false)) {
        visibleC++;
      }
    }
    debugState.totalCanvases = totalC;
    debugState.visibleCanvases = visibleC;
  } catch (_) {}
  try {
    const splashVis = await page.locator('#monarr-boot-splash').isVisible().catch(() => false);
    const authVis = await page.locator('.auth-gate').first().isVisible().catch(() => false);
    const adminVis = await page.locator(PRIMARY_NAV_GLOBE_SELECTOR).isVisible().catch(() => false);
    const portalVis = await page.locator('.portal-shell').isVisible().catch(() => false);
    if (splashVis) {
      debugState.authStatus = 'boot_splash';
    } else if (authVis) {
      debugState.authStatus = 'auth_gate';
    } else if (adminVis) {
      debugState.authStatus = 'unlocked_admin';
    } else if (portalVis) {
      debugState.authStatus = 'unlocked_portal';
    } else {
      debugState.authStatus = 'unknown';
    }
  } catch (_) {}
}

async function installIsolation(page) {
  // Per-page state also backs refreshes and subsequent WebSocket snapshots.
  const fixture = {
    home: { ...SYNTH_HOME }, atlas: { ...SYNTH_ATLAS },
    homePosts: [], atlasPosts: [], geocodes: 0,
  };
  const snapshot = () => ({ ...SYNTH_SNAPSHOT, home: fixture.home, atlas: fixture.atlas });
  await page.route('**/*', async route => {
    const request = route.request();
    let url;
    try {
      url = new URL(request.url());
    } catch (_) {
      errors.push('bad_url');
      return route.abort();
    }
    if (url.origin !== base) {
      errors.push('external_route');
      return route.abort();
    }

    const p = url.pathname;
    if (p === '/api/v1/auth/ws-ticket' && request.method() === 'POST') {
      let body = null;
      try {
        body = request.postDataJSON();
      } catch (_) {}
      if (body && body.scope === 'globe') {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ ticket: 'synth-globe-ticket' }),
        });
      }
    }
    if (p === '/api/v1/globe/status') {
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ home: fixture.home, atlas: fixture.atlas }),
      });
    }
    if (p === '/api/v1/globe/snapshot') {
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(snapshot()),
      });
    }
    if (p === '/api/v1/globe/history') {
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ ...SYNTH_HISTORY, home: fixture.home }),
      });
    }
    if (p === '/api/v1/globe/home' && request.method() === 'POST') {
      const payload = request.postDataJSON();
      fixture.homePosts.push(payload);
      if (payload.lookup_once) {
        if (fixture.wanPreview) return route.fulfill({ json: fixture.wanPreview });
        return route.fulfill({ status: 503, json: { error: 'Synthetic WAN unavailable' } });
      }
      fixture.home = { ...payload, configured: true };
      return route.fulfill({ json: fixture.home });
    }
    if (p === '/api/v1/globe/atlas/download' && request.method() === 'POST') {
      const payload = request.postDataJSON();
      fixture.atlasPosts.push(payload);
      if (fixture.atlasPosts.length === 1) {
        return route.fulfill({ status: 422, json: { error: 'Synthetic rejection' } });
      }
      // A successful HTTP response can still report that activation failed.
      if (fixture.atlasPosts.length > 2) {
        if (payload.kind === 'city') fixture.atlas.city_loaded = true;
        if (payload.kind === 'asn') fixture.atlas.asn_loaded = true;
      }
      return route.fulfill({ json: fixture.atlas });
    }
    if (p === '/api/v1/globe/geocode') {
      fixture.geocodes++;
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ results: [] }),
      });
    }
    if (p.startsWith('/api/v1/globe/')) {
      errors.push('unexpected_globe_request');
      return route.abort();
    }
    return route.continue();
  });

  await page.routeWebSocket('**/*', ws => {
    let wsUrl;
    try {
      wsUrl = new URL(ws.url());
    } catch (_) {
      errors.push('bad_ws_url');
      return ws.close();
    }
    if (wsUrl.origin !== base.replace(/^http:/, 'ws:')) {
      errors.push('external_ws');
      return ws.close();
    }
    if (wsUrl.pathname === '/ws/globe') {
      ws.send(JSON.stringify({ type: 'snapshot', data: snapshot() }));
      ws.onMessage(() => {
        ws.send(JSON.stringify({ type: 'snapshot', data: snapshot() }));
      });
      return;
    }
    ws.connectToServer();
  });

  await page.addInitScript(({ baseOrigin, tok }) => {
    if (location.origin === baseOrigin) {
      sessionStorage.setItem('monarr_token', tok);
    }

    if (!window.__monarrTestRafObserver) {
      const origRaf = window.requestAnimationFrame.bind(window);
      const origCancel = window.cancelAnimationFrame.bind(window);
      const pending = new Map();
      const stats = {
        globeScheduled: 0,
        globeCancelled: 0,
        globeFired: 0,
        otherFired: 0,
        maxConcurrentGlobe: 0,
        windowActive: false,
        windowGlobeFired: 0,
        windowHostTicks: 0,
        windowMaxConcurrentGlobe: 0,
      };

      function isGlobeStack(stack) {
        if (!stack || typeof stack !== 'string') return false;
        return /\/assets\/(?:monarr-)?globe\.(?:js|wasm)/i.test(stack);
      }

      function countPendingGlobe() {
        let count = 0;
        for (const entry of pending.values()) {
          if (entry.source === 'globe' && !entry.cancelled) count++;
        }
        return count;
      }

      window.requestAnimationFrame = function(cb) {
        const stack = new Error().stack || '';
        const source = isGlobeStack(stack) ? 'globe' : 'other';
        if (source === 'globe') {
          stats.globeScheduled++;
        }
        let id = 0;
        id = origRaf(ts => {
          const entry = pending.get(id);
          pending.delete(id);
          if (entry && !entry.cancelled) {
            if (entry.source === 'globe') {
              stats.globeFired++;
              if (stats.windowActive) {
                stats.windowGlobeFired++;
              }
            } else {
              stats.otherFired++;
            }
          }
          if (typeof cb === 'function') {
            return cb(ts);
          }
          return undefined;
        });
        pending.set(id, { source, cancelled: false });
        if (source === 'globe') {
          const concurrent = countPendingGlobe();
          if (concurrent > stats.maxConcurrentGlobe) {
            stats.maxConcurrentGlobe = concurrent;
          }
          if (stats.windowActive && concurrent > stats.windowMaxConcurrentGlobe) {
            stats.windowMaxConcurrentGlobe = concurrent;
          }
        }
        return id;
      };

      window.cancelAnimationFrame = function(id) {
        const entry = pending.get(id);
        if (entry && !entry.cancelled) {
          entry.cancelled = true;
          if (entry.source === 'globe') {
            stats.globeCancelled++;
          }
        }
        pending.delete(id);
        return origCancel(id);
      };

      window.__monarrTestRafObserver = {
        settleFrames(count = 2) {
          return new Promise(resolve => {
            let remaining = Math.max(1, count);
            function step() {
              remaining--;
              if (remaining <= 0) {
                resolve();
              } else {
                origRaf(step);
              }
            }
            origRaf(step);
          });
        },
        async measureWindow(durationMs) {
          stats.windowGlobeFired = 0;
          stats.windowHostTicks = 0;
          stats.windowMaxConcurrentGlobe = countPendingGlobe();
          stats.windowActive = true;
          const frameDeltasMs = [];
          await new Promise(resolve => {
            const start = performance.now();
            let last = start;
            function tick(now) {
              stats.windowHostTicks++;
              if (stats.windowHostTicks > 1) {
                frameDeltasMs.push(Number((now - last).toFixed(2)));
              }
              last = now;
              if (now - start >= durationMs) {
                resolve();
                return;
              }
              origRaf(tick);
            }
            origRaf(tick);
          });
          stats.windowActive = false;
          return {
            globeFired: stats.windowGlobeFired,
            hostTicks: stats.windowHostTicks,
            maxConcurrentGlobe: stats.windowMaxConcurrentGlobe,
            pendingGlobe: countPendingGlobe(),
            frameDeltasMs,
          };
        },
      };
    }
  }, { baseOrigin: base, tok: token });
  return fixture;
}

async function verifyGlobeSetup(page, fixture) {
  const panel = page.locator('#globe-settings-popover');
  const open = async () => {
    const status = page.waitForResponse(r => new URL(r.url()).pathname === '/api/v1/globe/status');
    await page.locator('#globe-settings-btn').click();
    await panel.waitFor({ state: 'visible' });
    await (await status).finished();
  };
  const close = () => panel.getByRole('button', { name: 'Close', exact: true }).click();
  const fields = () => panel.evaluate(el => ({
    label: el.querySelector('#globe-home-label').value,
    lat: el.querySelector('#globe-home-lat').valueAsNumber,
    lon: el.querySelector('#globe-home-lon').valueAsNumber,
  }));
  const city = { label: 'Medellín, CO', lat: 6.24, lon: -75.58 };

  stage = 'unsaved_home_draft';
  await open();
  await page.locator('#globe-home-label').fill('Unsaved pin');
  await page.locator('#globe-home-lat').fill('12.34');
  // Changing map layers redraws the controls while the draft is unfocused.
  const layers = panel.locator('.globe-layer-options summary');
  const borders = panel.locator('[data-glayer="borders"]');
  await layers.click();
  await borders.click();
  assert.deepEqual(await fields(), { label: 'Unsaved pin', lat: 12.34, lon: SYNTH_HOME.lon });
  await borders.click();
  await layers.click();
  await close();
  await open();
  assert.deepEqual({ ...await fields(), configured: true }, SYNTH_HOME);
  assert.deepEqual(fixture.homePosts, []);

  stage = 'offline_city_confirmation';
  await page.locator('#globe-home-search').fill('Medellin');
  await panel.getByRole('button', { name: 'Save location' }).click();
  await page.locator('#globe-home-feedback').filter({ hasText: 'Choose a search result' }).waitFor();
  assert.deepEqual(fixture.homePosts, [], 'never save prior coordinates for an unselected search');
  await page.locator('#globe-home-search-results').getByRole('button', { name: /Medellín, CO/ }).click();
  assert.deepEqual(await fields(), city);
  assert.equal(fixture.geocodes, 0);
  assert.deepEqual(fixture.homePosts, [], 'picking a city must only fill the draft');
  await panel.getByRole('button', { name: 'Save location' }).click();
  await panel.waitFor({ state: 'hidden' });
  assert.deepEqual(fixture.homePosts, [city]);
  await open();
  assert.deepEqual(await fields(), city);

  stage = 'online_city_confirmation';
  const search = page.locator('#globe-home-search');
  await search.fill('UnlistedPlaceQZ');
  await search.press('Enter');
  await page.locator('#globe-home-feedback').filter({ hasText: 'No local match' }).waitFor();
  assert.equal(fixture.geocodes, 0, 'Enter must keep the search local');
  await panel.getByRole('button', { name: 'Search online with OpenStreetMap' }).click();
  await page.locator('#globe-home-search-results').getByText('No matching locations found.').waitFor();
  assert.equal(fixture.geocodes, 1);
  await search.fill('');

  // The first click explains the lookup. Only a second one within 4s sends it.
  const useWan = async accept => {
    const button = page.locator('#globe-reset-wan-btn');
    await button.click();
    await page.locator('#globe-home-feedback').filter({ hasText: /sees server IP.*again/i }).waitFor();
    if (accept) await button.click();
    else await page.waitForTimeout(4200);
  };
  stage = 'wan_cancel';
  await useWan(false);
  assert.deepEqual(fixture.homePosts, [city]);
  assert.deepEqual(await fields(), city);
  stage = 'wan_lookup_failure';
  await useWan(true);
  await page.locator('#globe-home-feedback').filter({ hasText: 'Server IP lookup failed' }).waitFor();
  assert.deepEqual(fixture.homePosts, [city, { lookup_once: true }]);
  assert.deepEqual(await fields(), city);
  assert.equal(await page.locator('#globe-home-search').isEnabled(), true);
  await close();

  stage = 'wan_preview';
  await open();
  fixture.wanPreview = { label: 'Server city', lat: 12.34, lon: -56.78 };
  await useWan(true);
  await page.waitForFunction(() => document.querySelector('#globe-home-label').value === 'Server city');
  assert.deepEqual(await fields(), fixture.wanPreview);
  assert.deepEqual(fixture.home, { ...city, configured: true });
  await close();

  stage = 'map_pin_draft';
  await page.locator('#globe-proj-btn').click();
  await page.locator('#globe-2d-canvas').waitFor({ state: 'visible' });
  await open();
  assert.deepEqual(await fields(), city);
  await page.locator('#globe-droppin-btn').click();
  await page.locator('#globe-pin-prompt').waitFor({ state: 'visible' });
  const map = await page.locator('#globe-2d-canvas').boundingBox();
  assert.ok(map);
  await page.mouse.click(map.x + map.width / 2, map.y + map.height / 2);
  await panel.waitFor({ state: 'visible' });
  await page.locator('#globe-pin-prompt').waitFor({ state: 'hidden' });
  const pin = await fields();
  assert.equal(pin.label, 'Home');
  assert.ok(Math.abs(pin.lat) < 10 && Math.abs(pin.lon) < 1, 'center pin near the origin');
  await close();
  await page.locator('#globe-proj-btn').click();

  stage = 'atlas_rejection';
  fixture.atlas = { ...SYNTH_ATLAS, city_loaded: false, asn_loaded: false };
  await open();
  assert.deepEqual(await fields(), city);
  assert.deepEqual(fixture.homePosts, [city, { lookup_once: true }, { lookup_once: true }]);
  const download = page.locator('#globe-atlas-dl-btn');
  const feedback = page.locator('#globe-download-feedback');
  for (const reason of ['Synthetic rejection', 'Atlas did not activate']) {
    await download.click();
    await feedback.filter({ hasText: reason }).waitFor();
    assert.equal(await download.isEnabled(), true);
    assert.equal(await download.isVisible(), true);
    assert.match(await page.locator('#globe-atlas-status').textContent(), /Country estimates only/);
  }
  stage = 'atlas_activation';
  await download.click();
  await download.waitFor({ state: 'hidden' });
  await page.locator('#globe-atlas-status').filter({ hasText: 'City Active' }).waitFor();
  const network = page.locator('#globe-asn-dl-btn');
  await network.click();
  await network.waitFor({ state: 'hidden' });
  await page.locator('#globe-asn-status').filter({ hasText: 'ASN/ISP Active' }).waitFor();
  assert.deepEqual(fixture.atlasPosts, [{ kind: 'city' }, { kind: 'city' }, { kind: 'city' }, { kind: 'asn' }]);
  assert.deepEqual(await fields(), city);
  await close();
}

async function waitForGlobeReady(page) {
  await page.locator('#tab-globe').waitFor({ state: 'visible' });
  await page.locator('#globe-stage').waitFor({ state: 'visible' });
  await page.waitForFunction(() => {
    const el = document.getElementById('globe-stat-mapped');
    return el && el.textContent && el.textContent.includes('2 peers');
  });
}

async function assertRoute(page, expectedPath) {
  await page.waitForFunction(path => location.pathname === path, expectedPath);
  assert.equal(new URL(page.url()).pathname, expectedPath, `expected ${expectedPath} route`);
}

async function assertSelectedPeerAndRoute(page, expectedTitle, expectedRoute) {
  await page.waitForFunction(
    ({ title, route }) => {
      if (location.pathname !== route) return false;
      const insp = document.getElementById('globe-inspector');
      const titleEl = document.getElementById('globe-insp-title');
      const subEl = document.getElementById('globe-insp-sub');
      const bodyEl = document.getElementById('globe-insp-body');
      if (!insp || insp.classList.contains('hidden')) return false;
      if (!titleEl || titleEl.textContent.trim() !== title) return false;
      if (!subEl || !subEl.textContent.includes('qBittorrent')) return false;
      if (!bodyEl || !bodyEl.textContent.includes('AS3320 Synthetic')) return false;
      return true;
    },
    { title: expectedTitle, route: expectedRoute }
  );
  assert.equal(new URL(page.url()).pathname, expectedRoute, `expected ${expectedRoute} route`);
  assert.equal(await page.locator('#globe-inspector').isVisible(), true, 'expected #globe-inspector visible');
  assert.equal(
    (await page.locator('#globe-insp-title').textContent()).trim(),
    expectedTitle,
    `expected selected peer title ${expectedTitle}`
  );
}

async function assertNoDuplicatePeersInTable(page, expectedLabels) {
  await page.locator('#globe-table-btn').click();
  await page.locator('#globe-table-drawer').waitFor({ state: 'visible' });
  await page.waitForFunction(
    expectedCount => document.querySelectorAll('#globe-peer-tbody tr').length >= expectedCount,
    expectedLabels.length
  );
  const rowLabels = await page.locator('#globe-peer-tbody tr').evaluateAll(rows =>
    rows.map(tr => {
      const firstCell = tr.querySelector('td');
      return firstCell ? firstCell.textContent.trim() : '';
    })
  );
  assert.equal(
    hasExactPeerLabels(rowLabels, expectedLabels),
    true,
    `expected exact peer rows [${expectedLabels.join(', ')}], got [${rowLabels.join(', ')}]`
  );
  await page.locator('#globe-table-btn').click();
  await page.locator('#globe-table-drawer').waitFor({ state: 'hidden' });
}

async function sampleMemory(page, cdp, missingCapabilities) {
  let gcForced = false;
  if (cdp) {
    try {
      await cdp.send('HeapProfiler.collectGarbage');
      gcForced = true;
    } catch (_) {
      missingCapabilities.add('cdp_heap_gc');
    }
  } else {
    missingCapabilities.add('cdp_session');
  }

  let cdpMetrics = null;
  if (cdp) {
    try {
      const res = await cdp.send('Performance.getMetrics');
      const map = Object.create(null);
      for (const m of (res && res.metrics) || []) {
        map[m.name] = m.value;
      }
      if (typeof map.JSHeapUsedSize === 'number') {
        cdpMetrics = {
          jsHeapUsedBytes: map.JSHeapUsedSize,
          jsHeapTotalBytes: typeof map.JSHeapTotalSize === 'number' ? map.JSHeapTotalSize : null,
          domNodes: typeof map.Nodes === 'number' ? map.Nodes : null,
          jsEventListeners: typeof map.JSEventListeners === 'number' ? map.JSEventListeners : null,
        };
      } else {
        missingCapabilities.add('cdp_js_heap_metric');
      }
    } catch (_) {
      missingCapabilities.add('cdp_performance_metrics');
    }
  }

  const perfMem = await page.evaluate(() => {
    const m = typeof performance !== 'undefined' && performance.memory;
    if (!m || typeof m.usedJSHeapSize !== 'number') return null;
    return {
      jsHeapUsedBytes: m.usedJSHeapSize,
      jsHeapTotalBytes: typeof m.totalJSHeapSize === 'number' ? m.totalJSHeapSize : null,
    };
  }).catch(() => null);

  if (!perfMem) {
    missingCapabilities.add('window_performance_memory');
  }

  if (cdpMetrics) {
    return {
      source: 'cdp_performance_metrics',
      gcForced,
      ...cdpMetrics,
    };
  }
  if (perfMem) {
    return {
      source: 'window_performance_memory',
      gcForced,
      ...perfMem,
      domNodes: null,
      jsEventListeners: null,
    };
  }
  return {
    source: 'unavailable',
    gcForced,
    jsHeapUsedBytes: null,
    jsHeapTotalBytes: null,
    domNodes: null,
    jsEventListeners: null,
  };
}

async function settleAndMeasureWindow(page, settleFrames, durationMs) {
  return page.evaluate(
    async ({ frames, ms }) => {
      const obs = window.__monarrTestRafObserver;
      if (!obs) return null;
      await obs.settleFrames(frames);
      return obs.measureWindow(ms);
    },
    { frames: settleFrames, ms: durationMs }
  );
}

function runSelfTest() {
  assert.ok(HEADLESS_CHROME_ARGS.includes('--use-mock-keychain'));
  assert.ok(HEADLESS_CHROME_ARGS.includes('--password-store=basic'));
  assert.equal(ON_DEMAND_ASSETS.includes('/assets/globe.js'), true);
  assert.equal(BOOT_PRELOAD_ASSETS.includes('/assets/globe.js'), false);

  const testOnDemandHits = new Map();
  const testBootHits = new Map();
  for (const asset of BOOT_PRELOAD_ASSETS) {
    recordAssetHit(asset, 200, testOnDemandHits, testBootHits);
  }
  for (const asset of ON_DEMAND_ASSETS) {
    recordAssetHit(asset, 200, testOnDemandHits, testBootHits);
  }
  assert.equal(testBootHits.size, BOOT_PRELOAD_ASSETS.length);
  assert.equal(testOnDemandHits.size, ON_DEMAND_ASSETS.length);
  assert.equal(countOkAssets(ON_DEMAND_ASSETS, testOnDemandHits), ON_DEMAND_ASSETS.length);
  recordAssetHit(ON_DEMAND_ASSETS[0], 404, testOnDemandHits, testBootHits);
  assert.equal(countOkAssets(ON_DEMAND_ASSETS, testOnDemandHits), ON_DEMAND_ASSETS.length - 1);

  assert.equal(classifyPath('/overview'), '/overview');
  assert.equal(classifyPath('/globe'), '/globe');
  assert.equal(classifyPath('/api/v1/auth/me'), 'api_auth_me');
  assert.equal(classifyPath('/api/v1/secret?token=abc'), 'api_other');
  assert.equal(classifyRouteFromUrl('http://127.0.0.1:8080/overview?foo=bar'), '/overview');
  assert.equal(hasExactPeerLabels(['Frankfurt, DE', 'Tokyo, JP'], ['Frankfurt, DE', 'Tokyo, JP']), true);
  assert.equal(hasExactPeerLabels(['Tokyo, JP', 'Frankfurt, DE'], ['Frankfurt, DE', 'Tokyo, JP']), true);
  assert.equal(
    hasExactPeerLabels(['Frankfurt, DE', 'Tokyo, JP', 'Frankfurt, DE'], ['Frankfurt, DE', 'Tokyo, JP']),
    false
  );
  assert.equal(hasExactPeerLabels(['Frankfurt, DE'], ['Frankfurt, DE', 'Tokyo, JP']), false);

  const strictErr = new Error(
    "locator.waitFor: Error: strict mode violation: getByRole('button', { name: 'Swarm Globe' }) resolved to 2 elements"
  );
  assert.equal(isStrictModeError(strictErr), true);

  const line = formatFailureLine({
    stage: 'boot_overview_nav_ready',
    err: strictErr,
    debugState: {
      route: '/overview',
      authStatus: 'unlocked_admin',
      visibleGlobeBtns: 2,
      totalGlobeBtns: 2,
      navGlobeBtns: 1,
      visibleCanvases: 0,
      totalCanvases: 0,
      lastHttpStatus: 200,
      lastHttpPath: 'api_auth_me',
      httpFailures: [],
    },
    gpuReport: { webgl2: false, loseContextSupported: false },
    errors: [],
  });
  assert.ok(line.includes('strict=true'));
  assert.ok(line.includes('route=/overview'));
  assert.ok(line.includes('auth=unlocked_admin'));
  assert.ok(line.includes('globe_btns=2/2'));
  assert.ok(!line.includes('http://'));

  const latSummary = summarizeSamples([10, 20, 30, 40, 50, 100]);
  assert.equal(latSummary.count, 6);
  assert.equal(latSummary.median, 30);
  assert.equal(latSummary.p95, 100);
  assert.deepEqual(summarizeSamples([]), { count: 0, median: null, p95: null });

  const cleanRaf = evaluateRafLifecycle({
    baseline: { globeFired: 20, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 },
    reopens: [
      { globeFired: 21, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 },
      { globeFired: 19, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 },
    ],
    postCloses: [
      { globeFired: 0, hostTicks: 20, maxConcurrentGlobe: 0, pendingGlobe: 0 },
      { globeFired: 0, hostTicks: 20, maxConcurrentGlobe: 0, pendingGlobe: 0 },
    ],
  });
  assert.equal(cleanRaf.attributed, true);
  assert.equal(cleanRaf.orphanAfterExit, false);
  assert.equal(cleanRaf.duplicateOnReopen, false);

  const orphanRaf = evaluateRafLifecycle({
    baseline: { globeFired: 20, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 },
    reopens: [{ globeFired: 20, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 }],
    postCloses: [{ globeFired: 3, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 }],
  });
  assert.equal(orphanRaf.orphanAfterExit, true);

  const dupRaf = evaluateRafLifecycle({
    baseline: { globeFired: 20, hostTicks: 20, maxConcurrentGlobe: 1, pendingGlobe: 1 },
    reopens: [{ globeFired: 40, hostTicks: 20, maxConcurrentGlobe: 2, pendingGlobe: 2 }],
    postCloses: [{ globeFired: 0, hostTicks: 20, maxConcurrentGlobe: 0, pendingGlobe: 0 }],
  });
  assert.equal(dupRaf.duplicateOnReopen, true);

  console.log('PASS verify_globe_self_test');
}

if (process.argv.includes('--self-test')) {
  runSelfTest();
} else {
  const input = JSON.parse(readFileSync(0, 'utf8'));
  base = input.base;
  token = input.token;
  assert.match(base, /^http:\/\/127\.0\.0\.1:\d+$/);
  assert.equal(typeof token, 'string');
  assert.ok(token.length > 0, 'token required');
  assert.ok(process.env.CHROME_BIN, 'CHROME_BIN required');

  (async () => {
    stage = 'launch_browser';
    const browser = await chromium.launch({
      executablePath: process.env.CHROME_BIN,
      headless: true,
      args: HEADLESS_CHROME_ARGS,
    });

    const timeoutGuard = setTimeout(() => {
      errors.push('overall_timeout');
      browser.close().catch(() => {});
    }, RUN_TIMEOUT_MS);
    timeoutGuard.unref();

    let activePage = null;
    try {
      const page = await browser.newPage({
        serviceWorkers: 'block',
        viewport: { width: 1280, height: 800 },
        hasTouch: true,
      });
      activePage = page;
      page.setDefaultTimeout(10000);
      page.on('pageerror', err => errors.push(`pageerror:${err && err.name ? err.name : 'Error'}`));
      page.on('response', recordResponse);

      stage = 'install_isolation';
      const fixture = await installIsolation(page);

      stage = 'boot_overview_goto';
      await page.goto(base + '/overview');

      stage = 'boot_overview_route';
      await page.waitForFunction(() => location.pathname === '/overview');
      assert.equal(new URL(page.url()).pathname, '/overview', 'expected /overview initial route');

      stage = 'boot_overview_nav_ready';
      const activityNavLink = page
        .locator(PRIMARY_NAV_GLOBE_SELECTOR)
        .getByRole('link', { name: 'Activity' });
      await activityNavLink.waitFor({ state: 'visible' });

      const missingCapabilities = new Set();
      let cdp = null;
      try {
        cdp = await page.context().newCDPSession(page);
        await cdp.send('Performance.enable');
      } catch (_) {
        cdp = null;
        missingCapabilities.add('cdp_session');
      }

      const openLatenciesMs = [];
      const frameLatenciesMs = [];
      const reopenRafWindows = [];
      const postCloseRafWindows = [];
      const postCloseMemories = [];

      stage = 'boot_overview_preload_check';
      for (const asset of ON_DEMAND_ASSETS) {
        assert.equal(
          assetHits.has(asset),
          false,
          `on-demand asset requested before globe entry: ${asset}`
        );
      }

      stage = 'activity_nav_click';
      await activityNavLink.click();
      await assertRoute(page, '/pipeline/transfers');
      const navGlobeBtn = page
        .locator(ACTIVITY_SUBNAV_SELECTOR)
        .getByRole('button', { name: 'Swarm globe' });
      await navGlobeBtn.waitFor({ state: 'visible' });

      stage = 'activity_preload_check';
      for (const asset of ON_DEMAND_ASSETS) {
        assert.equal(
          assetHits.has(asset),
          false,
          `on-demand asset requested before globe entry: ${asset}`
        );
      }

      stage = 'baseline_memory';
      const baselineMemory = await sampleMemory(page, cdp, missingCapabilities);

      stage = 'globe_enter_click';
      const open1Start = performance.now();
      await navGlobeBtn.click();
      stage = 'globe_enter_ready';
      await waitForGlobeReady(page);
      await assertRoute(page, '/globe');
      await page.evaluate(() => window.__monarrTestRafObserver.settleFrames(1));
      openLatenciesMs.push(Number((performance.now() - open1Start).toFixed(2)));

      stage = 'on_demand_assets';
      for (const asset of ON_DEMAND_ASSETS) {
        assert.equal(
          assetHits.get(asset),
          200,
          `expected 200 for on-demand asset ${asset}`
        );
      }

      stage = 'baseline_frame_latency';
      const baselineRafWindow = await settleAndMeasureWindow(page, 2, RAF_MEASURE_WINDOW_MS);
      assert.ok(baselineRafWindow, 'expected baseline rAF observation window');
      frameLatenciesMs.push(...baselineRafWindow.frameDeltasMs);

      stage = 'rendered_peers_table';
      await page.locator('#globe-table-btn').click();
      await page.locator('#globe-table-drawer').waitFor({ state: 'visible' });
      await page.locator('#globe-peer-tbody').getByText('Frankfurt, DE').waitFor();
      await page.locator('#globe-peer-tbody').getByText('Tokyo, JP').waitFor();
      await page.locator('#globe-table-btn').click();
      await page.locator('#globe-table-drawer').waitFor({ state: 'hidden' });

      stage = 'keyboard_interactions';
      await page.keyboard.press('m');
      await page.waitForFunction(() => {
        const btn = document.getElementById('globe-proj-btn');
        const c2d = document.getElementById('globe-2d-canvas');
        return btn && btn.textContent === '3D Globe' && c2d && c2d.style.display === 'block';
      });
      await page.keyboard.press('m');
      await page.waitForFunction(() => {
        const btn = document.getElementById('globe-proj-btn');
        return btn && btn.textContent === '2D Map';
      });

      await page.keyboard.press('p');
      await page.waitForFunction(() => {
        const btn = document.getElementById('globe-priv-btn');
        return btn && btn.getAttribute('aria-pressed') === 'true' && btn.textContent === 'Show details';
      });
      await page.keyboard.press('p');
      await page.waitForFunction(() => {
        const btn = document.getElementById('globe-priv-btn');
        return btn && btn.getAttribute('aria-pressed') === 'false' && btn.textContent === 'Hide details';
      });
      // The local shortcut cannot override the global privacy switch.
      const privacy = page.locator('#globe-priv-btn');
      await page.evaluate(() => { document.documentElement.dataset.incognito = 'true'; });
      await page.waitForFunction(() => document.getElementById('globe-priv-btn').disabled);
      await page.keyboard.press('p');
      assert.equal(await privacy.getAttribute('aria-pressed'), 'true');
      await page.evaluate(() => { document.documentElement.dataset.incognito = 'false'; });
      await page.waitForFunction(() => !document.getElementById('globe-priv-btn').disabled);


      await page.locator('#globe-settings-btn').click();
      await page.locator('#globe-settings-popover').waitFor({ state: 'visible' });
      await page.keyboard.press('Escape');
      await page.locator('#globe-settings-popover').waitFor({ state: 'hidden' });

      await verifyGlobeSetup(page, fixture);

      stage = 'pointer_and_touch';
      const box = await page.locator('#globe-stage').boundingBox();
      assert.ok(box && box.width > 100 && box.height > 100, 'globe stage dimensions');
      const cx = box.x + box.width * 0.5;
      const cy = box.y + box.height * 0.5;
      await page.mouse.move(cx, cy);
      await page.mouse.down();
      await page.mouse.move(cx + 80, cy + 30, { steps: 5 });
      await page.mouse.up();
      await page.mouse.wheel(0, -120);
      await page.touchscreen.tap(cx, cy);

      stage = 'pick_frankfurt_peer';
      await page.locator('#globe-table-btn').click();
      await page.locator('#globe-table-drawer').waitFor({ state: 'visible' });
      const frankfurtRow = page.locator('#globe-peer-tbody tr').filter({ hasText: 'Frankfurt, DE' });
      await frankfurtRow.waitFor({ state: 'visible' });
      await frankfurtRow.click();
      await page.locator('#globe-peer-tbody tr.active-row').filter({ hasText: 'Frankfurt, DE' }).waitFor({ state: 'visible' });
      await page.locator('#globe-table-btn').click();
      await page.locator('#globe-table-drawer').waitFor({ state: 'hidden' });
      await assertSelectedPeerAndRoute(page, 'Frankfurt, DE', '/globe');

      stage = 'webgl_context_loss';
      const glProbe = await page.evaluate(() => {
        const glCanvas = document.getElementById('globe-canvas');
        if (!glCanvas) return { hasCanvas: false, hasGl: false, hasLoseExt: false };
        const gl = glCanvas.getContext('webgl2');
        if (!gl) return { hasCanvas: true, hasGl: false, hasLoseExt: false };
        const ext = gl.getExtension('WEBGL_lose_context');
        if (!ext) return { hasCanvas: true, hasGl: true, hasLoseExt: false };
        window.__monarrTestLoseExt = ext;
        return { hasCanvas: true, hasGl: true, hasLoseExt: true };
      });

      gpuReport.webgl2 = glProbe.hasGl;
      gpuReport.loseContextSupported = glProbe.hasLoseExt;

      if (!glProbe.hasGl) {
        await page.waitForFunction(() => {
          const c2d = document.getElementById('globe-2d-canvas');
          return c2d && c2d.style.display === 'block';
        });
        await assertSelectedPeerAndRoute(page, 'Frankfurt, DE', '/globe');
      } else if (glProbe.hasLoseExt) {
        await assertSelectedPeerAndRoute(page, 'Frankfurt, DE', '/globe');
        await page.evaluate(() => window.__monarrTestLoseExt.loseContext());
        await page.waitForFunction(() => {
          const glC = document.getElementById('globe-canvas');
          const c2d = document.getElementById('globe-2d-canvas');
          return glC && glC.style.display === 'none' && c2d && c2d.style.display === 'block';
        });
        await page.evaluate(() => window.__monarrTestLoseExt.restoreContext());
        await page.waitForFunction(() => {
          const glC = document.getElementById('globe-canvas');
          const c2d = document.getElementById('globe-2d-canvas');
          return glC && glC.style.display === 'block' && c2d && c2d.style.display === 'none';
        });
        await assertSelectedPeerAndRoute(page, 'Frankfurt, DE', '/globe');
        gpuReport.contextLossRecovered = true;
      }

      stage = 'globe_exit';
      await page.locator('#globe-exit-btn').click();
      await page.locator('#tab-globe').waitFor({ state: 'detached' });
      await navGlobeBtn.waitFor({ state: 'visible' });
      await assertRoute(page, '/pipeline/transfers');
      const firstExitRafWindow = await settleAndMeasureWindow(page, 2, RAF_MEASURE_WINDOW_MS);
      assert.ok(firstExitRafWindow, 'expected post-exit rAF observation window');
      postCloseRafWindows.push(firstExitRafWindow);
      postCloseMemories.push(await sampleMemory(page, cdp, missingCapabilities));

      for (let cycle = 0; cycle < REPEATED_OPEN_CYCLES; cycle++) {
        stage = `globe_reopen_${cycle + 1}`;
        const reopenStart = performance.now();
        await navGlobeBtn.click();
        await waitForGlobeReady(page);
        await assertRoute(page, '/globe');
        await page.evaluate(() => window.__monarrTestRafObserver.settleFrames(1));
        openLatenciesMs.push(Number((performance.now() - reopenStart).toFixed(2)));

        const reopenCanvasOk = await page.evaluate(() => {
          const glC = document.getElementById('globe-canvas');
          const c2d = document.getElementById('globe-2d-canvas');
          const active = glC && glC.style.display !== 'none' ? glC : c2d;
          return Boolean(active && active.width > 0 && active.height > 0);
        });
        assert.equal(reopenCanvasOk, true, `expected active canvas after reopen cycle ${cycle + 1}`);

        const reopenRafWindow = await settleAndMeasureWindow(page, 2, RAF_MEASURE_WINDOW_MS);
        assert.ok(reopenRafWindow, `expected reopen rAF observation window ${cycle + 1}`);
        reopenRafWindows.push(reopenRafWindow);
        frameLatenciesMs.push(...reopenRafWindow.frameDeltasMs);

        await assertNoDuplicatePeersInTable(
          page,
          SYNTH_PEERS.map(p => p.area_label)
        );

        stage = `globe_reclose_${cycle + 1}`;
        await page.locator('#globe-exit-btn').click();
        await page.locator('#tab-globe').waitFor({ state: 'detached' });
        await navGlobeBtn.waitFor({ state: 'visible' });
        await assertRoute(page, '/pipeline/transfers');

        const closeRafWindow = await settleAndMeasureWindow(page, 2, RAF_MEASURE_WINDOW_MS);
        assert.ok(closeRafWindow, `expected post-close rAF observation window ${cycle + 1}`);
        postCloseRafWindows.push(closeRafWindow);
        postCloseMemories.push(await sampleMemory(page, cdp, missingCapabilities));
      }

      stage = 'raf_lifecycle_verify';
      const rafCheck = evaluateRafLifecycle({
        baseline: baselineRafWindow,
        reopens: reopenRafWindows,
        postCloses: postCloseRafWindows,
      });
      if (!rafCheck.attributed) {
        missingCapabilities.add('globe_raf_attribution');
      } else {
        assert.equal(
          rafCheck.orphanAfterExit,
          false,
          `orphan globe animation frames detected post-exit (fires=${rafCheck.maxPostCloseOrphans}, pending=${rafCheck.maxPostClosePending})`
        );
        assert.equal(
          rafCheck.duplicateOnReopen,
          false,
          `duplicate globe render loop detected on reopen (baseline_concurrent=${baselineRafWindow.maxConcurrentGlobe}, reopen_concurrent=${rafCheck.maxReopenConcurrent})`
        );
      }

      if (cdp) {
        await cdp.detach().catch(() => {});
      }
      await page.close();

      stage = 'reduced_motion';
      for (const route of ['/globe', '/#globe', '/#/globe']) {
        const rmPage = await browser.newPage({
          serviceWorkers: 'block',
          viewport: { width: 1280, height: 800 },
          reducedMotion: 'reduce',
        });
        activePage = rmPage;
        rmPage.setDefaultTimeout(10000);
        rmPage.on('pageerror', err => errors.push(`rm_pageerror:${err && err.name ? err.name : 'Error'}`));
        rmPage.on('response', recordResponse);
        await installIsolation(rmPage);
        await rmPage.goto(base + route);
        await waitForGlobeReady(rmPage);
        await rmPage.locator('#monarr-workflows-bar').waitFor({ state: 'hidden' });
        await rmPage.locator('#globe-orbit-btn').click();
        const orbitActive = await rmPage.evaluate(() => {
          const btn = document.getElementById('globe-orbit-btn');
          return Boolean(btn && btn.classList.contains('active'));
        });
        assert.equal(orbitActive, false, 'auto-orbit must remain inactive under reduced motion');
        await rmPage.close();
      }

      assert.deepEqual(errors, []);
      stage = 'done';
      const onDemandOkCount = countOkAssets(ON_DEMAND_ASSETS, assetHits);
      const openSummary = summarizeSamples(openLatenciesMs);
      const frameSummary = summarizeSamples(frameLatenciesMs);
      const missingList = missingCapabilities.size > 0
        ? Array.from(missingCapabilities).sort().join(',')
        : 'none';
      const postCloseHeapList = postCloseMemories
        .map(m => formatMetricNum(m.jsHeapUsedBytes))
        .join(',');
      const postCloseDomList = postCloseMemories
        .map(m => formatMetricNum(m.domNodes))
        .join(',');
      const lastPostCloseMem = postCloseMemories[postCloseMemories.length - 1];
      const deltaHeapBytes =
        baselineMemory.jsHeapUsedBytes !== null &&
        lastPostCloseMem &&
        lastPostCloseMem.jsHeapUsedBytes !== null
          ? lastPostCloseMem.jsHeapUsedBytes - baselineMemory.jsHeapUsedBytes
          : null;

      console.log(
        `METRIC verify_globe scope=synthetic_isolated_loopback opens=${openLatenciesMs.length} ` +
        `closes=${postCloseMemories.length} webgl2=${gpuReport.webgl2} ` +
        `lose_ctx_ext=${gpuReport.loseContextSupported} missing_capabilities=${missingList}`
      );
      console.log(
        `METRIC verify_globe_open_latency_ms samples=${openSummary.count} ` +
        `median=${formatMetricNum(openSummary.median)} p95=${formatMetricNum(openSummary.p95)} ` +
        `values=${openLatenciesMs.join(',')}`
      );
      console.log(
        `METRIC verify_globe_frame_latency_ms samples=${frameSummary.count} ` +
        `median=${formatMetricNum(frameSummary.median)} p95=${formatMetricNum(frameSummary.p95)}`
      );
      console.log(
        `METRIC verify_globe_raf_lifecycle attributed=${rafCheck.attributed} ` +
        `baseline_globe_fires=${baselineRafWindow.globeFired} ` +
        `baseline_max_concurrent=${baselineRafWindow.maxConcurrentGlobe} ` +
        `reopen_max_concurrent=${rafCheck.maxReopenConcurrent} ` +
        `post_close_orphan_fires=${rafCheck.maxPostCloseOrphans} ` +
        `post_close_pending_globe=${rafCheck.maxPostClosePending}`
      );
      console.log(
        `METRIC verify_globe_memory source=${baselineMemory.source} gc_forced=${baselineMemory.gcForced} ` +
        `baseline_js_heap_bytes=${formatMetricNum(baselineMemory.jsHeapUsedBytes)} ` +
        `post_close_js_heap_bytes=${postCloseHeapList} ` +
        `delta_last_vs_baseline_bytes=${formatMetricNum(deltaHeapBytes)} ` +
        `baseline_dom_nodes=${formatMetricNum(baselineMemory.domNodes)} ` +
        `post_close_dom_nodes=${postCloseDomList}`
      );
      console.log(
        `PASS verify_globe phase=${stage} assets=${onDemandOkCount}/${ON_DEMAND_ASSETS.length} ` +
        `webgl2=${gpuReport.webgl2} lose_ctx_ext=${gpuReport.loseContextSupported} ` +
        `ctx_recovered=${gpuReport.contextLossRecovered}`
      );
    } catch (e) {
      await collectFailureDebug(activePage);
      throw e;
    } finally {
      clearTimeout(timeoutGuard);
      await browser.close();
    }
  })().catch(e => {
    console.error(formatFailureLine({ stage, err: e, debugState, gpuReport, errors }));
    process.exitCode = 1;
  });
}
