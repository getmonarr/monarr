// Offline loopback browser verification for native catalog direct entry and detail drawer.
// Env: MONARR_TEST_URL=http://127.0.0.1:<port> MONARR_TEST_TOKEN=<token> CHROME_BIN=/path/to/chromium
// Set MONARR_TEST_BROWSER=webkit to run in Safari's engine, with PLAYWRIGHT_BROWSERS_PATH for its folder.
// Optional env: MONARR_TEST_ASSETS=/path/to/ui/dist (one complete UI build)
// Optional env: MONARR_UI_TV_PILOT=1 (run TV interactive-search & grab pilot instead of music)
// Stdin fallback (when env vars omitted): { "base": "http://127.0.0.1:<port>", "token": "<token>" }
'use strict';

const { chromium, webkit } = require('playwright-core');
const { readFileSync, statSync } = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');

const RUN_TIMEOUT_MS = 60000;
const MANUAL_TAB_RE = /^(Manual Native Item|Add manually)$/;
const MEDIA_TYPE_SELECT_RE = /^(Catalog kind|Media type)$/;
const CREATE_ITEM_BTN_RE = /^(Create Native Item|Add to library|Add and monitor)$/;
const ADD_CHILD_SUMMARY_RE = /^(\+ Register Child Node \/ Occurrence|Add to this title|Add an episode or season|Add a track, album or edition|Add an edition or work|Add a chapter or edition|Add an issue or collection|Add a chapter or collection)$/;
const ENTRY_TYPE_SELECT_RE = /^(Child node kind|Entry type)$/;
const PARENT_SELECT_RE = /^(Parent node|Parent)$/;
const ADD_CHILD_BTN_RE = /^(Add Node|Add entry)$/;
const FAILURE_KINDS = new Set([
  'strict_multiple',
  'timeout',
  'not_visible',
  'intercepted',
  'assertion',
  'unknown',
]);
const EXTERNAL_ORIGIN_KINDS = new Set([
  'ytimg',
  'image.tmdb.org',
  'thetvdb_fanart',
  'loopback_other',
  'data:',
  'browser_internal',
  'blob',
  'unknown',
]);
const ALLOWED_RESOURCE_TYPES = new Set([
  'document',
  'stylesheet',
  'image',
  'media',
  'font',
  'script',
  'texttrack',
  'xhr',
  'fetch',
  'eventsource',
  'websocket',
  'manifest',
  'other',
]);
const ALLOWED_PHASES = new Set([
  'launch_browser',
  'install_isolation',
  'open_library',
  'open_find_add',
  'find_add_dialog',
  'open_direct_entry',
  'direct_music_create',
  'detail_drawer_open',
  'add_edition_node',
  'add_track_node',
  'toggle_monitor',
  'verify_api',
  'verify_reload',
  'toggle_remonitor',
  'drawer_header_delete',
  'bulk_delete_review',
  'bulk_select',
  'bulk_incomplete',
  'bulk_partial',
  'bulk_apply',
  'direct_tv_create',
  'series_detail_open',
  'add_tv_episode',
  'interactive_search',
  'review_approved_release',
  'grab_release',
  'poll_provenance',
  'playback_prepare',
  'playback_open',
  'playback_hls_start',
  'playback_range_check',
  'playback_seek_captions',
  'playback_seek_into_cue',
  'playback_subtitle_picker',
  'playback_cue_before_seek',
  'playback_seek_ranges',
  'playback_seek_landing',
  'playback_cue_after_seek',
  'playback_progress_save',
  'playback_hls_stop',
  'playback_resume',
  'done',
  'unknown',
]);
const MAX_EXTERNAL_ROUTE_TAGS = 12;
const STATE_MUTATION_METHODS = new Set(['POST', 'PUT', 'PATCH', 'DELETE']);
const ORIGIN_KINDS = new Set(['base', 'null', 'missing', 'other']);
const REFERER_KINDS = new Set(['base_root', 'same_origin_path', 'missing', 'other', 'invalid']);
const HEADLESS_CHROME_ARGS = [
  '--use-mock-keychain',
  '--password-store=basic',
  '--disable-background-networking',
  '--disable-sync',
  '--no-first-run',
  '--mute-audio',
];
// All of one build or none of it: the parts loaded later must match the first.
const OVERRIDE_ASSET_FILES = {
  '/assets/monarr-admin.wasm': {
    file: 'monarr_admin.wasm',
    contentType: 'application/wasm',
  },
  '/assets/monarr-settings.wasm': {
    file: 'monarr_settings.wasm',
    contentType: 'application/wasm',
  },
  '/assets/monarr-boot.js': {
    file: 'monarr_boot.js',
    contentType: 'application/javascript; charset=utf-8',
  },
  '/assets/monarr-ui.css': {
    file: 'monarr_ui.css',
    contentType: 'text/css; charset=utf-8',
  },
  '/assets/monarr-ui.js': {
    file: 'monarr_ui.js',
    contentType: 'application/javascript; charset=utf-8',
  },
  '/assets/monarr-ui.wasm': {
    file: 'monarr_ui_bg.wasm',
    contentType: 'application/wasm',
  },
};

// A first-use walk also opens the globe and Mycelium. Keep the normal
// catalog-only fixture compatible with its smaller six-file overlay.
const MAP_AND_SWARM_ASSETS = {
  '/assets/globe.js': { file: 'globe.min.js', contentType: 'application/javascript; charset=utf-8' },
  '/assets/monarr-globe.js': { file: 'monarr_globe.js', contentType: 'application/javascript; charset=utf-8' },
  '/assets/monarr-globe.wasm': { file: 'monarr_globe_bg.wasm', contentType: 'application/wasm' },
  '/assets/monarr-swarm.css': { file: 'monarr_swarm.css', contentType: 'text/css; charset=utf-8' },
  '/assets/monarr-swarm.js': { file: 'monarr_swarm.js', contentType: 'application/javascript; charset=utf-8' },
  '/assets/monarr-swarm.wasm': { file: 'monarr_swarm_bg.wasm', contentType: 'application/wasm' },
};

function parseLoopbackBase(raw) {
  assert.equal(typeof raw, 'string', 'MONARR_TEST_URL required');
  const trimmed = raw.trim().replace(/\/+$/, '');
  const u = new URL(trimmed);
  assert.equal(u.protocol, 'http:', 'http loopback URL required');
  assert.ok(
    u.hostname === '127.0.0.1' || u.hostname === '[::1]',
    'numeric loopback host required'
  );
  assert.ok(/^\d+$/.test(u.port), 'explicit numeric port required');
  assert.equal(u.username, '', 'URL credentials not allowed');
  assert.equal(u.password, '', 'URL credentials not allowed');
  assert.equal(u.pathname, '/', 'base URL must not include path');
  assert.equal(u.search, '', 'base URL must not include query');
  assert.equal(u.hash, '', 'base URL must not include hash');
  return u.origin;
}

function loadOverrideAssets(dirRaw, { includeMapAndSwarm = false } = {}) {
  if (!dirRaw || !dirRaw.trim()) return null;
  const dir = path.resolve(dirRaw.trim());
  assert.ok(statSync(dir).isDirectory(), 'MONARR_TEST_ASSETS must be a directory');
  const loaded = Object.create(null);
  const files = includeMapAndSwarm ? { ...OVERRIDE_ASSET_FILES, ...MAP_AND_SWARM_ASSETS } : OVERRIDE_ASSET_FILES;
  for (const [routePath, spec] of Object.entries(files)) {
    const fullPath = path.join(dir, spec.file);
    assert.ok(statSync(fullPath).isFile(), `missing override asset: ${spec.file}`);
    const body = readFileSync(fullPath);
    loaded[routePath] = {
      contentType: spec.contentType,
      body,
      etag: `"${createHash('sha256').update(body).digest('hex').slice(0, 16)}"`,
    };
  }
  return loaded;
}

function readConfigFromEnvOrStdin(options = {}) {
  let rawBase = process.env.MONARR_TEST_URL || '';
  let rawToken = process.env.MONARR_TEST_TOKEN || '';
  if ((!rawBase || !rawToken) && !process.stdin.isTTY) {
    const rawStdin = readFileSync(0, 'utf8').trim();
    if (rawStdin) {
      const parsed = JSON.parse(rawStdin);
      if (!rawBase && typeof parsed.base === 'string') rawBase = parsed.base;
      if (!rawToken && typeof parsed.token === 'string') rawToken = parsed.token;
    }
  }
  const base = parseLoopbackBase(rawBase);
  assert.equal(typeof rawToken, 'string', 'MONARR_TEST_TOKEN required');
  const token = rawToken.trim();
  assert.ok(token.length > 0, 'MONARR_TEST_TOKEN required');
  const browserKind = (options.browser || process.env.MONARR_TEST_BROWSER) === 'webkit' ? 'webkit' : 'chromium';
  if (browserKind === 'chromium') {
    assert.ok(process.env.CHROME_BIN, 'CHROME_BIN required');
  }
  const assets = loadOverrideAssets(process.env.MONARR_TEST_ASSETS || '', options);
  return { base, token, assets, browserKind };
}

function classifyPath(pathname) {
  if (/^\/api\/v1\/library\/[^/]+\/provenance\/?$/.test(pathname)) return 'api_library_provenance';
  if (/^\/api\/v1\/library\/[^/]+\/nodes(?:\/[^/]+)?\/?$/.test(pathname)) return 'api_library_nodes';
  if (/^\/api\/v1\/library\/[^/]+\/interactive-search\/?$/.test(pathname)) {
    return 'api_library_interactive_search';
  }
  if (/^\/api\/v1\/library\/[^/]+\/grab\/?$/.test(pathname)) return 'api_library_grab';
  if (/^\/media\/Videos\/[^/]+\/media-info\/?$/.test(pathname)) return 'media_info';
  if (/^\/media\/Videos\/[^/]+\/stream\/?$/.test(pathname)) return 'media_stream';
  if (/^\/media\/Videos\/[^/]+\/subtitles(?:\/[^/]+)?\/?$/.test(pathname)) return 'media_subtitles';
  if (/^\/media\/Videos\/[^/]+\/hls\/start\/?$/.test(pathname)) return 'media_hls_start';
  if (/^\/media\/Videos\/[^/]+\/hls\/master\.m3u8\/?$/.test(pathname)) return 'media_hls_master';
  if (/^\/media\/Videos\/[^/]+\/hls\/[^/]+\/?$/.test(pathname)) return 'media_hls_segment';
  if (/^\/media\/hls\/sessions\/[^/]+\/stop\/?$/.test(pathname)) return 'media_hls_stop';
  if (/^\/media\/hls\/sessions(?:\/[^/]+)?\/?$/.test(pathname)) return 'media_hls_sessions';
  if (/^\/media\/progress\/[^/]+\/?$/.test(pathname)) return 'media_progress';
  if (pathname.startsWith('/api/v1/library')) return 'api_library';
  if (pathname.startsWith('/api/v1/auth/')) return 'api_auth';
  if (pathname.startsWith('/api/')) return 'api_other';
  if (pathname.startsWith('/assets/')) return 'asset';
  if (pathname.startsWith('/library')) return '/library';
  return 'other';
}

function isTvPilotMode(env = process.env) {
  return Boolean(env && env.MONARR_UI_TV_PILOT === '1');
}

function sanitizeHttpMethod(rawMethod) {
  if (typeof rawMethod !== 'string') return 'NONE';
  const upper = rawMethod.trim().toUpperCase();
  return /^[A-Z]+$/.test(upper) ? upper : 'NONE';
}

function classifyExternalOrigin(urlOrString) {
  let u = null;
  if (urlOrString && typeof urlOrString === 'object' && typeof urlOrString.protocol === 'string') {
    u = urlOrString;
  } else if (typeof urlOrString === 'string') {
    try {
      u = new URL(urlOrString);
    } catch (_) {
      return 'unknown';
    }
  } else {
    return 'unknown';
  }
  const proto = String(u.protocol || '').toLowerCase();
  if (proto === 'data:') return 'data:';
  if (proto === 'blob:') return 'blob';
  if (
    proto === 'chrome:' ||
    proto === 'chrome-extension:' ||
    proto === 'devtools:' ||
    proto === 'about:' ||
    proto === 'edge:'
  ) {
    return 'browser_internal';
  }
  const host = String(u.hostname || '').toLowerCase();
  if (host === '127.0.0.1' || host === '::1' || host === '[::1]' || host === 'localhost') {
    return 'loopback_other';
  }
  if (host === 'ytimg.com' || host.endsWith('.ytimg.com')) return 'ytimg';
  if (host === 'image.tmdb.org' || host.endsWith('.tmdb.org')) return 'image.tmdb.org';
  if (
    host === 'thetvdb.com' ||
    host.endsWith('.thetvdb.com') ||
    host === 'fanart.tv' ||
    host.endsWith('.fanart.tv')
  ) {
    return 'thetvdb_fanart';
  }
  return 'unknown';
}

function sanitizeResourceType(rawType) {
  if (typeof rawType !== 'string') return 'unknown';
  const normalized = rawType.trim().toLowerCase();
  return ALLOWED_RESOURCE_TYPES.has(normalized) ? normalized : 'unknown';
}

function sanitizePhase(rawPhase) {
  if (typeof rawPhase !== 'string') return 'unknown';
  const normalized = rawPhase.trim();
  return ALLOWED_PHASES.has(normalized) ? normalized : 'unknown';
}

function recordExternalRoute(debugState, tag) {
  if (!debugState || !tag) return;
  if (!debugState.externalRoutes || typeof debugState.externalRoutes !== 'object') {
    debugState.externalRoutes = Object.create(null);
  }
  const origin = EXTERNAL_ORIGIN_KINDS.has(tag.originKind) ? tag.originKind : 'unknown';
  const resType = sanitizeResourceType(tag.resourceType);
  const phase = sanitizePhase(tag.phase);
  const key = `${origin}:${resType}@${phase}`;
  const currentKeys = Object.keys(debugState.externalRoutes);
  if (Object.prototype.hasOwnProperty.call(debugState.externalRoutes, key)) {
    debugState.externalRoutes[key] += 1;
  } else if (currentKeys.length < MAX_EXTERNAL_ROUTE_TAGS) {
    debugState.externalRoutes[key] = 1;
  }
}

function formatExternalRoutes(externalRoutes) {
  if (!externalRoutes || typeof externalRoutes !== 'object') return 'none';
  const entries = Object.entries(externalRoutes);
  if (entries.length === 0) return 'none';
  return entries
    .map(([key, count]) => (count > 1 ? `${key}*${count}` : key))
    .join(',');
}

function evaluateRouteRequest(rawUrl, base, resourceType, currentPhase) {
  let u;
  try {
    u = new URL(rawUrl);
  } catch (_) {
    return { action: 'abort', error: 'bad_url', tag: null };
  }
  if (u.origin !== base) {
    return {
      action: 'abort',
      error: 'external_route',
      tag: {
        originKind: classifyExternalOrigin(u),
        resourceType: sanitizeResourceType(resourceType),
        phase: sanitizePhase(currentPhase),
      },
    };
  }
  return { action: 'allow', pathname: u.pathname };
}

function classifyFailureKind(err) {
  if (!err) return 'unknown';
  const name = typeof err.name === 'string' ? err.name : '';
  const code = typeof err.code === 'string' ? err.code : '';
  const msg = typeof err.message === 'string' ? err.message : '';
  if (name === 'AssertionError' || code === 'ERR_ASSERTION') {
    return 'assertion';
  }
  if (/strict mode violation|resolved to \d+ elements/i.test(msg)) {
    return 'strict_multiple';
  }
  if (name === 'TimeoutError' || /\btimeout\b|timed out/i.test(msg)) {
    return 'timeout';
  }
  if (/intercepts pointer events|not receiving pointer/i.test(msg)) {
    return 'intercepted';
  }
  if (/not visible|element is hidden|detached from the dom/i.test(msg)) {
    return 'not_visible';
  }
  return 'unknown';
}

function formatControlCounts(counts) {
  if (!counts || typeof counts !== 'object') return 'none';
  const keys = ['find_add_all', 'find_add_toolbar', 'find_add_dialog', 'manual_tab', 'drawer'];
  return keys
    .map(k => {
      const v = Number.isInteger(counts[k]) ? counts[k] : -1;
      return `${k}=${v}`;
    })
    .join(',');
}

async function collectControlCounts(page) {
  const counts = {
    find_add_all: -1,
    find_add_toolbar: -1,
    find_add_dialog: -1,
    manual_tab: -1,
    drawer: -1,
  };
  if (!page || page.isClosed()) return counts;
  const safeCount = async locator => {
    try {
      return await locator.count();
    } catch (_) {
      return -1;
    }
  };
  counts.find_add_all = await safeCount(page.getByRole('button', { name: 'Find & Add' }));
  counts.find_add_toolbar = await safeCount(
    page.locator('.toolbar').getByRole('button', { name: 'Find & Add' })
  );
  counts.find_add_dialog = await safeCount(page.getByRole('dialog', { name: 'Find and Add Media' }));
  counts.manual_tab = await safeCount(page.getByRole('tab', { name: MANUAL_TAB_RE }));
  counts.drawer = await safeCount(page.locator('aside.drawer-panel[role="dialog"]'));
  return counts;
}

function formatFailureLine({ stage, err, debugState, errors, controlCounts }) {
  const safeStage = sanitizePhase(stage);
  const errName = err && err.name ? String(err.name).replace(/[^A-Za-z0-9_]/g, '_') : 'Error';
  const errKind = classifyFailureKind(err);
  assert.ok(FAILURE_KINDS.has(errKind));
  const safeMethod = sanitizeHttpMethod(debugState.lastHttpMethod);
  const httpErrs = debugState.httpFailures.length > 0 ? debugState.httpFailures.join(',') : 'none';
  const countsStr = formatControlCounts(controlCounts);
  const extRoutes = formatExternalRoutes(debugState.externalRoutes);
  return (
    `FAIL verify_catalog_ui phase=${safeStage} err=${errName} kind=${errKind} ` +
    `method=${safeMethod} http=${debugState.lastHttpStatus}@${debugState.lastHttpPath} ` +
    `http_errs=${httpErrs} counts=${countsStr} ext_routes=${extRoutes} ` +
    `errors=${errors.join(',') || 'none'}`
  );
}

function getHeaderCaseInsensitive(headers, name) {
  if (!headers || typeof headers !== 'object') return undefined;
  const target = String(name).toLowerCase();
  for (const [k, v] of Object.entries(headers)) {
    if (String(k).toLowerCase() === target) {
      return v;
    }
  }
  return undefined;
}

function classifyRequestOrigin(headers, base) {
  const raw = getHeaderCaseInsensitive(headers, 'origin');
  if (raw === undefined || raw === null) return 'missing';
  const trimmed = String(raw).trim();
  if (!trimmed) return 'missing';
  if (trimmed.toLowerCase() === 'null') return 'null';
  if (trimmed === base) return 'base';
  return 'other';
}

function classifyRequestReferer(headers, base) {
  const raw = getHeaderCaseInsensitive(headers, 'referer');
  if (raw === undefined || raw === null) return 'missing';
  const trimmed = String(raw).trim();
  if (!trimmed) return 'missing';
  let u;
  try {
    u = new URL(trimmed);
  } catch (_) {
    return 'invalid';
  }
  if (u.origin !== base) return 'other';
  if (u.username !== '' || u.password !== '') return 'same_origin_path';
  if (u.pathname !== '/' || u.search !== '' || u.hash !== '') return 'same_origin_path';
  return 'base_root';
}

function evaluateMutationRequestHeaders(method, rawUrl, base, headers) {
  const safeMethod = sanitizeHttpMethod(method);
  if (!STATE_MUTATION_METHODS.has(safeMethod)) {
    return { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] };
  }
  let u;
  try {
    u = new URL(rawUrl);
  } catch (_) {
    return { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] };
  }
  if (u.origin !== base) {
    return { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] };
  }
  const originKind = classifyRequestOrigin(headers, base);
  const safeOriginKind = ORIGIN_KINDS.has(originKind) ? originKind : 'other';
  if (safeOriginKind === 'missing') {
    return { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] };
  }
  const refererKind = classifyRequestReferer(headers, base);
  const safeRefererKind = REFERER_KINDS.has(refererKind) ? refererKind : 'invalid';
  const pathLabel = classifyPath(u.pathname);
  const errors = [];
  if (safeOriginKind !== 'base') {
    errors.push(`mutation_origin_${safeOriginKind}@${pathLabel}`);
  }
  if (safeRefererKind !== 'missing' && safeRefererKind !== 'base_root') {
    errors.push(`mutation_referer_${safeRefererKind}@${pathLabel}`);
  }
  return {
    checked: true,
    originKind: safeOriginKind,
    refererKind: safeRefererKind,
    errors,
  };
}

async function installRoutesAndAuth(page, base, token, assets, errors, debugState) {
  await page.route('**/*', async route => {
    const req = route.request();
    const decision = evaluateRouteRequest(
      req.url(),
      base,
      typeof req.resourceType === 'function' ? req.resourceType() : '',
      debugState && debugState.currentPhase
    );
    if (decision.action === 'abort') {
      errors.push(decision.error);
      if (decision.tag) {
        recordExternalRoute(debugState, decision.tag);
      }
      return route.abort();
    }
    const reqHeaders = typeof req.headers === 'function' ? req.headers() : {};
    const mutCheck = evaluateMutationRequestHeaders(req.method(), req.url(), base, reqHeaders);
    if (mutCheck.errors.length > 0) {
      errors.push(...mutCheck.errors);
    }
    if (assets && Object.prototype.hasOwnProperty.call(assets, decision.pathname)) {
      const hit = assets[decision.pathname];
      return route.fulfill({
        status: 200,
        contentType: hit.contentType,
        headers: { ETag: hit.etag },
        body: hit.body,
      });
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
    ws.connectToServer();
  });

  page.on('response', resp => {
    try {
      const u = new URL(resp.url());
      if (u.origin !== base) return;
      const status = resp.status();
      const p = classifyPath(u.pathname);
      const method = sanitizeHttpMethod(resp.request().method());
      debugState.lastHttpStatus = status;
      debugState.lastHttpPath = p;
      debugState.lastHttpMethod = method;
      if (status >= 400 && debugState.httpFailures.length < 5) {
        debugState.httpFailures.push(`${method}:${status}@${p}`);
      }
    } catch (_) {}
  });

  await page.addInitScript(({ baseOrigin, tok }) => {
    if (location.origin === baseOrigin) {
      sessionStorage.setItem('monarr_token', tok);
    }
  }, { baseOrigin: base, tok: token });
}

function runSelfTest() {
  assert.ok(HEADLESS_CHROME_ARGS.includes('--use-mock-keychain'));
  assert.ok(HEADLESS_CHROME_ARGS.includes('--password-store=basic'));
  assert.equal(parseLoopbackBase('http://127.0.0.1:8080/'), 'http://127.0.0.1:8080');
  assert.equal(parseLoopbackBase('http://[::1]:8080'), 'http://[::1]:8080');
  assert.throws(() => parseLoopbackBase('http://localhost:8080'));
  assert.throws(() => parseLoopbackBase('https://127.0.0.1:8080'));
  assert.throws(() => parseLoopbackBase('http://127.0.0.1:8080/api'));
  assert.throws(() => parseLoopbackBase('http://user:pass@127.0.0.1:8080'));
  assert.equal(loadOverrideAssets(''), null);
  assert.deepEqual(Object.keys(OVERRIDE_ASSET_FILES).sort(), [
    '/assets/monarr-admin.wasm',
    '/assets/monarr-boot.js',
    '/assets/monarr-settings.wasm',
    '/assets/monarr-ui.css',
    '/assets/monarr-ui.js',
    '/assets/monarr-ui.wasm',
  ]);

  assert.equal(classifyPath('/api/v1/library'), 'api_library');
  assert.equal(classifyPath('/api/v1/library/item-123/provenance'), 'api_library_provenance');
  assert.equal(classifyPath('/api/v1/library/item-123/nodes'), 'api_library_nodes');
  assert.equal(classifyPath('/api/v1/library/item-123/nodes/node-456'), 'api_library_nodes');
  assert.equal(
    classifyPath('/api/v1/library/item-123/interactive-search'),
    'api_library_interactive_search'
  );
  assert.equal(classifyPath('/api/v1/library/item-123/grab'), 'api_library_grab');
  assert.equal(classifyPath('/media/Videos/file-123/media-info'), 'media_info');
  assert.equal(classifyPath('/media/Videos/file-123/stream'), 'media_stream');
  assert.equal(classifyPath('/media/Videos/file-123/subtitles/0'), 'media_subtitles');
  assert.equal(classifyPath('/media/Videos/file-123/hls/start'), 'media_hls_start');
  assert.equal(classifyPath('/media/Videos/file-123/hls/master.m3u8'), 'media_hls_master');
  assert.equal(classifyPath('/media/Videos/file-123/hls/seg_000.ts'), 'media_hls_segment');
  assert.equal(classifyPath('/media/hls/sessions/monarr-hls-1/stop'), 'media_hls_stop');
  assert.equal(classifyPath('/media/hls/sessions/monarr-hls-1'), 'media_hls_sessions');
  assert.equal(classifyPath('/media/hls/sessions'), 'media_hls_sessions');
  assert.equal(classifyPath('/media/progress/file-123'), 'media_progress');
  assert.equal(isTvPilotMode({}), false);
  assert.equal(isTvPilotMode({ MONARR_UI_TV_PILOT: '0' }), false);
  assert.equal(isTvPilotMode({ MONARR_UI_TV_PILOT: '1' }), true);
  assert.equal(sanitizeHttpMethod('get'), 'GET');
  assert.equal(sanitizeHttpMethod('POST /bad'), 'NONE');

  const failLine = formatFailureLine({
    stage: 'direct_music_create',
    err: new Error('secret-token-should-not-appear http://127.0.0.1:8080 <div>dom</div>'),
    debugState: {
      lastHttpStatus: 500,
      lastHttpPath: 'api_library',
      lastHttpMethod: 'POST',
      httpFailures: ['POST:500@api_library', 'GET:403@api_library_provenance', 'POST:400@api_library_nodes'],
    },
    errors: ['external_route'],
    controlCounts: { find_add_all: 2, find_add_toolbar: 1, find_add_dialog: 0, manual_tab: 0, drawer: 0 },
  });
  assert.ok(failLine.includes('phase=direct_music_create'));
  assert.ok(failLine.includes('kind=unknown'));
  assert.ok(failLine.includes('method=POST'));
  assert.ok(failLine.includes('http=500@api_library'));
  assert.ok(failLine.includes('http_errs=POST:500@api_library,GET:403@api_library_provenance,POST:400@api_library_nodes'));
  assert.ok(failLine.includes('counts=find_add_all=2,find_add_toolbar=1,find_add_dialog=0,manual_tab=0,drawer=0'));
  assert.ok(!failLine.includes('secret-token-should-not-appear'));
  assert.ok(!failLine.includes('http://'));
  assert.ok(!failLine.includes('<div>'));

  assert.equal(
    classifyFailureKind(new Error('strict mode violation: locator resolved to 2 elements')),
    'strict_multiple'
  );
  const timeoutErr = new Error('waiting for locator');
  timeoutErr.name = 'TimeoutError';
  assert.equal(classifyFailureKind(timeoutErr), 'timeout');
  assert.equal(classifyFailureKind(new Error('element is not visible')), 'not_visible');
  assert.equal(classifyFailureKind(new Error('subtree intercepts pointer events')), 'intercepted');
  const assertErr = new assert.AssertionError({ message: 'bad', actual: 1, expected: 2 });
  assert.equal(classifyFailureKind(assertErr), 'assertion');

  const strictFailLine = formatFailureLine({
    stage: 'open_find_add',
    err: new Error('strict mode violation: resolved to 2 elements'),
    debugState: { lastHttpStatus: 200, lastHttpPath: 'api_other', httpFailures: [] },
    errors: [],
    controlCounts: { find_add_all: 2, find_add_toolbar: 1, find_add_dialog: 0, manual_tab: 0, drawer: 0 },
  });
  assert.ok(strictFailLine.includes('kind=strict_multiple'));
  assert.ok(strictFailLine.includes('http=200@api_other'));
  assert.ok(!strictFailLine.includes('resolved to 2 elements'));

  assert.ok(MANUAL_TAB_RE.test('Manual Native Item'));
  assert.ok(MANUAL_TAB_RE.test('Add manually'));
  assert.ok(!MANUAL_TAB_RE.test('Search & Lookup'));
  assert.ok(MEDIA_TYPE_SELECT_RE.test('Catalog kind'));
  assert.ok(MEDIA_TYPE_SELECT_RE.test('Media type'));
  assert.ok(!MEDIA_TYPE_SELECT_RE.test('Target bucket'));
  assert.ok(CREATE_ITEM_BTN_RE.test('Create Native Item'));
  assert.ok(CREATE_ITEM_BTN_RE.test('Add to library'));
  assert.ok(CREATE_ITEM_BTN_RE.test('Add and monitor'));
  assert.ok(ADD_CHILD_SUMMARY_RE.test('+ Register Child Node / Occurrence'));
  assert.ok(ADD_CHILD_SUMMARY_RE.test('Add to this title'));
  assert.ok(ENTRY_TYPE_SELECT_RE.test('Child node kind'));
  assert.ok(ENTRY_TYPE_SELECT_RE.test('Entry type'));
  assert.ok(!ENTRY_TYPE_SELECT_RE.test('Media type'));
  assert.ok(PARENT_SELECT_RE.test('Parent node'));
  assert.ok(PARENT_SELECT_RE.test('Parent'));
  assert.ok(!PARENT_SELECT_RE.test('No Parent'));
  assert.ok(ADD_CHILD_BTN_RE.test('Add Node'));
  assert.ok(ADD_CHILD_BTN_RE.test('Add entry'));

  assert.equal(classifyExternalOrigin('https://i.ytimg.com/vi/abc123/hqdefault.jpg'), 'ytimg');
  assert.equal(classifyExternalOrigin('https://image.tmdb.org/t/p/w500/secret-poster.jpg'), 'image.tmdb.org');
  assert.equal(classifyExternalOrigin('https://artworks.thetvdb.com/banners/123.jpg'), 'thetvdb_fanart');
  assert.equal(classifyExternalOrigin('https://assets.fanart.tv/fanart/tv/123/banner.jpg'), 'thetvdb_fanart');
  assert.equal(classifyExternalOrigin('http://127.0.0.1:9999/other'), 'loopback_other');
  assert.equal(classifyExternalOrigin('http://localhost:3000/img.png'), 'loopback_other');
  assert.equal(classifyExternalOrigin('http://[::1]:9999/img.png'), 'loopback_other');
  assert.equal(classifyExternalOrigin('data:image/png;base64,AAAA'), 'data:');
  assert.equal(classifyExternalOrigin('blob:http://127.0.0.1:8080/uuid-123'), 'blob');
  assert.equal(classifyExternalOrigin('chrome-extension://abcdef/script.js'), 'browser_internal');
  assert.equal(classifyExternalOrigin('devtools://devtools/bundled/inspector.html'), 'browser_internal');
  assert.equal(classifyExternalOrigin('https://evil.example.com/tracker?token=secret'), 'unknown');
  assert.equal(classifyExternalOrigin('not a valid url'), 'unknown');

  assert.equal(sanitizeResourceType('image'), 'image');
  assert.equal(sanitizeResourceType('script'), 'script');
  assert.equal(sanitizeResourceType('fetch'), 'fetch');
  assert.equal(sanitizeResourceType('custom-secret-type'), 'unknown');
  assert.equal(sanitizePhase('verify_reload'), 'verify_reload');
  assert.equal(sanitizePhase('direct_tv_create'), 'direct_tv_create');
  assert.equal(sanitizePhase('playback_prepare'), 'playback_prepare');
  assert.equal(sanitizePhase('playback_open'), 'playback_open');
  assert.equal(sanitizePhase('playback_hls_start'), 'playback_hls_start');
  assert.equal(sanitizePhase('playback_range_check'), 'playback_range_check');
  assert.equal(sanitizePhase('playback_seek_captions'), 'playback_seek_captions');
  assert.equal(sanitizePhase('playback_seek_into_cue'), 'playback_seek_into_cue');
  assert.equal(sanitizePhase('playback_subtitle_picker'), 'playback_subtitle_picker');
  assert.equal(sanitizePhase('playback_cue_before_seek'), 'playback_cue_before_seek');
  assert.equal(sanitizePhase('playback_seek_ranges'), 'playback_seek_ranges');
  assert.equal(sanitizePhase('playback_seek_landing'), 'playback_seek_landing');
  assert.equal(sanitizePhase('playback_cue_after_seek'), 'playback_cue_after_seek');
  assert.equal(sanitizePhase('playback_progress_save'), 'playback_progress_save');
  assert.equal(sanitizePhase('playback_hls_stop'), 'playback_hls_stop');
  assert.equal(sanitizePhase('playback_resume'), 'playback_resume');
  assert.equal(sanitizePhase('http://127.0.0.1:8080/secret'), 'unknown');

  const allowDecision = evaluateRouteRequest(
    'http://127.0.0.1:8080/library/all',
    'http://127.0.0.1:8080',
    'document',
    'open_library'
  );
  assert.deepEqual(allowDecision, { action: 'allow', pathname: '/library/all' });

  const extDecision = evaluateRouteRequest(
    'https://i.ytimg.com/vi/secret-id/hqdefault.jpg?token=tok',
    'http://127.0.0.1:8080',
    'image',
    'verify_reload'
  );
  assert.deepEqual(extDecision, {
    action: 'abort',
    error: 'external_route',
    tag: { originKind: 'ytimg', resourceType: 'image', phase: 'verify_reload' },
  });

  const badUrlDecision = evaluateRouteRequest('not-a-url', 'http://127.0.0.1:8080', 'image', 'verify_reload');
  assert.deepEqual(badUrlDecision, { action: 'abort', error: 'bad_url', tag: null });

  const extDebugState = {
    lastHttpStatus: 200,
    lastHttpPath: '/library',
    lastHttpMethod: 'GET',
    httpFailures: [],
    externalRoutes: Object.create(null),
  };
  for (let i = 0; i < 8; i++) {
    recordExternalRoute(extDebugState, extDecision.tag);
  }
  recordExternalRoute(extDebugState, {
    originKind: 'image.tmdb.org',
    resourceType: 'image',
    phase: 'series_detail_open',
  });
  const extFailLine = formatFailureLine({
    stage: 'verify_reload',
    err: new assert.AssertionError({ message: 'external_route', actual: ['external_route'], expected: [] }),
    debugState: extDebugState,
    errors: ['external_route'],
    controlCounts: { find_add_all: 1, find_add_toolbar: 1, find_add_dialog: 0, manual_tab: 0, drawer: 1 },
  });
  assert.ok(extFailLine.includes('phase=verify_reload'));
  assert.ok(extFailLine.includes('ext_routes=ytimg:image@verify_reload*8,image.tmdb.org:image@series_detail_open'));
  assert.ok(!extFailLine.includes('i.ytimg.com'));
  assert.ok(!extFailLine.includes('secret-id'));
  assert.ok(!extFailLine.includes('tok'));

  assert.equal(classifyRequestOrigin({ origin: 'http://127.0.0.1:8080' }, 'http://127.0.0.1:8080'), 'base');
  assert.equal(classifyRequestOrigin({ Origin: 'null' }, 'http://127.0.0.1:8080'), 'null');
  assert.equal(classifyRequestOrigin({}, 'http://127.0.0.1:8080'), 'missing');
  assert.equal(classifyRequestOrigin({ origin: 'http://evil.example.com' }, 'http://127.0.0.1:8080'), 'other');

  assert.equal(classifyRequestReferer({}, 'http://127.0.0.1:8080'), 'missing');
  assert.equal(
    classifyRequestReferer({ Referer: 'http://127.0.0.1:8080/' }, 'http://127.0.0.1:8080'),
    'base_root'
  );
  assert.equal(
    classifyRequestReferer({ referer: 'http://127.0.0.1:8080' }, 'http://127.0.0.1:8080'),
    'base_root'
  );
  assert.equal(
    classifyRequestReferer({ referer: 'http://127.0.0.1:8080/library/all' }, 'http://127.0.0.1:8080'),
    'same_origin_path'
  );
  assert.equal(
    classifyRequestReferer({ referer: 'http://127.0.0.1:8080/?token=secret' }, 'http://127.0.0.1:8080'),
    'same_origin_path'
  );
  assert.equal(
    classifyRequestReferer({ referer: 'http://evil.example.com/' }, 'http://127.0.0.1:8080'),
    'other'
  );
  assert.equal(classifyRequestReferer({ referer: 'null' }, 'http://127.0.0.1:8080'), 'invalid');

  assert.deepEqual(
    evaluateMutationRequestHeaders('POST', 'http://127.0.0.1:8080/api/v1/library', 'http://127.0.0.1:8080', {
      origin: 'http://127.0.0.1:8080',
      referer: 'http://127.0.0.1:8080/',
    }),
    { checked: true, originKind: 'base', refererKind: 'base_root', errors: [] }
  );
  assert.deepEqual(
    evaluateMutationRequestHeaders('PATCH', 'http://127.0.0.1:8080/api/v1/library/1/nodes/2', 'http://127.0.0.1:8080', {
      Origin: 'http://127.0.0.1:8080',
    }),
    { checked: true, originKind: 'base', refererKind: 'missing', errors: [] }
  );
  assert.deepEqual(
    evaluateMutationRequestHeaders('GET', 'http://127.0.0.1:8080/api/v1/library', 'http://127.0.0.1:8080', {
      origin: 'null',
      referer: 'http://127.0.0.1:8080/library/all',
    }),
    { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] }
  );
  assert.deepEqual(
    evaluateMutationRequestHeaders('POST', 'http://127.0.0.1:8080/api/v1/library', 'http://127.0.0.1:8080', {
      authorization: 'Bearer secret-token',
    }),
    { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] }
  );
  assert.deepEqual(
    evaluateMutationRequestHeaders('POST', 'http://evil.example.com/api/v1/library', 'http://127.0.0.1:8080', {
      origin: 'null',
    }),
    { checked: false, originKind: 'missing', refererKind: 'missing', errors: [] }
  );

  const badMutationCheck = evaluateMutationRequestHeaders(
    'POST',
    'http://127.0.0.1:8080/api/v1/library/secret-item-id/grab',
    'http://127.0.0.1:8080',
    {
      origin: 'null',
      referer: 'http://127.0.0.1:8080/library/all?token=secret-tok',
    }
  );
  assert.deepEqual(badMutationCheck, {
    checked: true,
    originKind: 'null',
    refererKind: 'same_origin_path',
    errors: [
      'mutation_origin_null@api_library_grab',
      'mutation_referer_same_origin_path@api_library_grab',
    ],
  });
  const foreignMutationCheck = evaluateMutationRequestHeaders(
    'DELETE',
    'http://127.0.0.1:8080/api/v1/library/item-1/nodes/node-2',
    'http://127.0.0.1:8080',
    {
      origin: 'https://evil.example.com',
      referer: 'https://evil.example.com/secret',
    }
  );
  assert.deepEqual(foreignMutationCheck, {
    checked: true,
    originKind: 'other',
    refererKind: 'other',
    errors: [
      'mutation_origin_other@api_library_nodes',
      'mutation_referer_other@api_library_nodes',
    ],
  });
  const mutFailLine = formatFailureLine({
    stage: 'grab_release',
    err: new assert.AssertionError({ message: 'mutation headers', actual: badMutationCheck.errors, expected: [] }),
    debugState: {
      lastHttpStatus: 403,
      lastHttpPath: 'api_library_grab',
      lastHttpMethod: 'POST',
      httpFailures: ['POST:403@api_library_grab'],
      externalRoutes: Object.create(null),
    },
    errors: badMutationCheck.errors,
    controlCounts: { find_add_all: 1, find_add_toolbar: 1, find_add_dialog: 0, manual_tab: 0, drawer: 1 },
  });
  assert.ok(mutFailLine.includes('http=403@api_library_grab'));
  assert.ok(mutFailLine.includes('errors=mutation_origin_null@api_library_grab,mutation_referer_same_origin_path@api_library_grab'));
  assert.ok(!mutFailLine.includes('secret-item-id'));
  assert.ok(!mutFailLine.includes('secret-tok'));
  assert.ok(!mutFailLine.includes('http://'));

  console.log('PASS verify_catalog_ui_self_test');
}

function makeWaitLibraryResponse(page, base) {
  return (pathLabel, method) =>
    page.waitForResponse(resp => {
      try {
        const u = new URL(resp.url());
        return (
          u.origin === base &&
          classifyPath(u.pathname) === pathLabel &&
          sanitizeHttpMethod(resp.request().method()) === method
        );
      } catch (_) {
        return false;
      }
    });
}

async function openFindAndAddManualTab({ page, base, setStage }) {
  setStage('open_library');
  await page.goto(`${base}/library/all`);
  const findAddBtn = page.locator('.toolbar').getByRole('button', { name: 'Find & Add' });
  await findAddBtn.waitFor({ state: 'visible' });
  assert.equal(await findAddBtn.isEnabled(), true, 'toolbar Find & Add button must be enabled');

  setStage('open_find_add');
  await findAddBtn.click();

  setStage('find_add_dialog');
  const addDialog = page.getByRole('dialog', { name: 'Find and Add Media' });
  await addDialog.waitFor({ state: 'visible' });
  assert.equal(await addDialog.getAttribute('aria-modal'), 'true', 'dialog must be aria-modal');

  setStage('open_direct_entry');
  const modeTabs = addDialog.getByRole('tablist', { name: 'Find and Add mode' });
  await modeTabs.waitFor({ state: 'visible' });
  const manualTab = modeTabs.getByRole('tab', { name: MANUAL_TAB_RE });
  await manualTab.waitFor({ state: 'visible' });
  await manualTab.click();
  await addDialog.getByRole('combobox', { name: MEDIA_TYPE_SELECT_RE }).waitFor({ state: 'visible' });
  assert.equal(
    await manualTab.getAttribute('aria-selected'),
    'true',
    'manual mode tab must be aria-selected'
  );

  return { findAddBtn, addDialog };
}

async function runWithBrowserSession(runner, options = {}) {
  const { base, token, assets, browserKind } = readConfigFromEnvOrStdin(options);
  const timeoutMs =
    Number.isInteger(options.timeoutMs) && options.timeoutMs > 0 ? options.timeoutMs : RUN_TIMEOUT_MS;
  const errors = [];
  const debugState = {
    lastHttpStatus: 0,
    lastHttpPath: 'none',
    lastHttpMethod: 'NONE',
    httpFailures: [],
    externalRoutes: Object.create(null),
    currentPhase: 'launch_browser',
  };
  let stage = 'launch_browser';
  const setStage = nextStage => {
    stage = sanitizePhase(nextStage);
    debugState.currentPhase = stage;
  };

  const browser =
    browserKind === 'webkit'
      ? await webkit.launch({ headless: true })
      : await chromium.launch({
          executablePath: process.env.CHROME_BIN,
          headless: true,
          args: HEADLESS_CHROME_ARGS,
        });
  const timeoutGuard = setTimeout(() => {
    errors.push('overall_timeout');
    browser.close().catch(() => {});
  }, timeoutMs);
  timeoutGuard.unref();

  let context = null;
  let page = null;
  try {
    context = await browser.newContext({
      serviceWorkers: 'block',
      viewport: { width: 1280, height: 800 },
    });
    page = await context.newPage();
    page.setDefaultTimeout(10000);
    page.on('pageerror', err => errors.push(`pageerror:${err && err.name ? err.name : 'Error'}`));
    // A blocked style throws nothing. The page is only drawn wrong.
    page.on('console', msg => {
      if (msg.type() === 'error' && msg.text().includes('Content Security Policy')) errors.push('content_policy');
    });

    setStage('install_isolation');
    await installRoutesAndAuth(page, base, token, assets, errors, debugState);

    await runner({
      page,
      context,
      base,
      token,
      assets,
      errors,
      setStage,
      waitLibraryResponse: makeWaitLibraryResponse(page, base),
    });
  } catch (err) {
    const controlCounts = await collectControlCounts(page);
    const source = String(err?.stack || '').match(/verify_[a-z_]+\.cjs:\d+:\d+/)?.[0];
    console.error(formatFailureLine({ stage, err, debugState, errors, controlCounts }),
      source ? 'at=' + source : '');
    process.exitCode = 1;
  } finally {
    clearTimeout(timeoutGuard);
    if (context) await context.close().catch(() => {});
    await browser.close().catch(() => {});
  }
}

async function runVerification() {
  await runWithBrowserSession(async ({ page, context, base, token, assets, errors, setStage, waitLibraryResponse }) => {
    const { findAddBtn, addDialog } = await openFindAndAddManualTab({ page, base, setStage });

    setStage('direct_music_create');
    const artistTitle = `Verify Music ${Date.now()}`;
    const editionTitle = 'Verify Edition 01';
    const trackTitle = 'Verify Track 01';
    await addDialog.getByRole('combobox', { name: MEDIA_TYPE_SELECT_RE }).selectOption('music');
    await addDialog.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(artistTitle);
    await addDialog.locator('.field', { hasText: 'Year (optional)' }).getByRole('spinbutton').fill('2024');
    await addDialog.getByRole('button', { name: CREATE_ITEM_BTN_RE }).click();

    setStage('detail_drawer_open');
    const drawer = page.locator('aside.drawer-panel[role="dialog"]');
    await drawer.waitFor({ state: 'visible' });
    await drawer.getByRole('heading', { name: artistTitle }).waitFor({ state: 'visible' });

    setStage('add_edition_node');
    const addEntrySummary = drawer.locator('summary').filter({ hasText: ADD_CHILD_SUMMARY_RE });
    await addEntrySummary.waitFor({ state: 'visible' });
    await addEntrySummary.click();
    const entryTypeSelect = drawer.getByRole('combobox', { name: ENTRY_TYPE_SELECT_RE });
    await entryTypeSelect.waitFor({ state: 'visible' });
    await entryTypeSelect.selectOption('edition');
    await drawer.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(editionTitle);
    const editionCreatePost = waitLibraryResponse('api_library_nodes', 'POST');
    const editionProvReload = waitLibraryResponse('api_library_provenance', 'GET');
    await drawer.getByRole('button', { name: ADD_CHILD_BTN_RE }).click();
    const editionCreateResp = await editionCreatePost;
    assert.ok(
      editionCreateResp.status() >= 200 && editionCreateResp.status() < 300,
      'POST edition node failed'
    );
    const editionProvResp = await editionProvReload;
    assert.equal(editionProvResp.status(), 200, 'drawer provenance reload after edition create failed');

    const editionRow = drawer.locator('.item-entry[role="listitem"]', { hasText: editionTitle });
    await editionRow.waitFor({ state: 'visible' });

    setStage('add_track_node');
    if (!(await entryTypeSelect.isVisible())) {
      await addEntrySummary.waitFor({ state: 'visible' });
      await addEntrySummary.click();
      await entryTypeSelect.waitFor({ state: 'visible' });
    }
    await entryTypeSelect.selectOption('track');
    const parentSelect = drawer.getByRole('combobox', { name: PARENT_SELECT_RE });
    await parentSelect.waitFor({ state: 'visible' });
    const matchingParentOpt = parentSelect.locator('option', { hasText: editionTitle });
    assert.equal(await matchingParentOpt.count(), 1, 'saved edition must appear in parent select');
    const parentValue = await matchingParentOpt.getAttribute('value');
    assert.ok(parentValue && parentValue.trim().length > 0, 'saved edition parent value must be non-empty');
    await parentSelect.selectOption(parentValue);

    await drawer.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(trackTitle);
    const trackNumInput = drawer.locator('.field', { hasText: 'Track #' }).getByRole('spinbutton');
    await trackNumInput.waitFor({ state: 'visible' });
    await trackNumInput.fill('1');
    const discNumInput = drawer.locator('.field', { hasText: 'Disc #' }).getByRole('spinbutton');
    await discNumInput.waitFor({ state: 'visible' });
    await discNumInput.fill('1');

    const trackCreatePost = waitLibraryResponse('api_library_nodes', 'POST');
    const trackProvReload = waitLibraryResponse('api_library_provenance', 'GET');
    await drawer.getByRole('button', { name: ADD_CHILD_BTN_RE }).click();
    const trackCreateResp = await trackCreatePost;
    assert.ok(
      trackCreateResp.status() >= 200 && trackCreateResp.status() < 300,
      'POST track node failed'
    );
    const trackProvResp = await trackProvReload;
    assert.equal(trackProvResp.status(), 200, 'drawer provenance reload after track create failed');

    const trackRow = drawer.locator('.item-entry[role="listitem"]', { hasText: trackTitle });
    await trackRow.waitFor({ state: 'visible' });

    setStage('toggle_monitor');
    await trackRow.getByRole('button', { name: 'Unmonitor' }).click();
    const checkUnmonitored = async row => {
      await row.getByRole('button', { name: 'Monitor', exact: true }).waitFor({ state: 'visible' });
      const status = row.locator('.item-entry-status');
      await status.locator('.badge').getByText('Unmonitored', { exact: true }).waitFor({ state: 'visible' });
      assert.equal(await status.getByText('Unmonitored', { exact: true }).count(), 1);
    };
    await checkUnmonitored(trackRow);

    setStage('verify_api');
    const authHeaders = { Authorization: `Bearer ${token}` };
    const listResp = await context.request.get(`${base}/api/v1/library`, { headers: authHeaders });
    assert.equal(listResp.status(), 200, 'GET /api/v1/library failed');
    const listJson = await listResp.json();
    const items = Array.isArray(listJson) ? listJson : listJson.items || [];
    const createdItem = items.find(it => it && it.title === artistTitle && it.kind === 'music');
    assert.ok(createdItem && createdItem.id, 'created music item missing from API');
    assert.equal(createdItem.year, 2024);
    assert.equal(createdItem.monitored, true);

    const provUrl = `${base}/api/v1/library/${encodeURIComponent(createdItem.id)}/provenance`;
    const provResp = await context.request.get(provUrl, { headers: authHeaders });
    assert.equal(provResp.status(), 200, 'GET /api/v1/library/{id}/provenance failed');
    const provJson = await provResp.json();
    assert.equal(provJson.item && provJson.item.title, artistTitle);
    assert.equal(provJson.item && provJson.item.kind, 'music');
    const apiEdition = (provJson.nodes || []).find(
      n => n && n.title === editionTitle && n.node_kind === 'edition'
    );
    assert.ok(apiEdition && apiEdition.id, 'created edition node missing from provenance API');
    const apiTrack = (provJson.nodes || []).find(
      n => n && n.title === trackTitle && n.node_kind === 'track'
    );
    assert.ok(apiTrack, 'created track node missing from provenance API');
    assert.equal(apiTrack.parent_node_id, apiEdition.id);
    assert.equal(apiTrack.index_number, 1);
    assert.equal(apiTrack.secondary_index, 1);
    assert.equal(apiTrack.monitored, false);

    setStage('verify_reload');
    await page.reload();
    await findAddBtn.waitFor({ state: 'visible' });
    await page.locator('.title-frame', { hasText: artistTitle }).click();
    await drawer.waitFor({ state: 'visible' });
    await drawer.getByRole('heading', { name: artistTitle }).waitFor({ state: 'visible' });
    await drawer.locator('.item-entry[role="listitem"]', { hasText: editionTitle }).waitFor({ state: 'visible' });
    const reloadedRow = drawer.locator('.item-entry[role="listitem"]', { hasText: trackTitle });
    await reloadedRow.waitFor({ state: 'visible' });
    await checkUnmonitored(reloadedRow);

    setStage('toggle_remonitor');
    await reloadedRow.getByRole('button', { name: 'Monitor', exact: true }).click();
    await reloadedRow.getByRole('button', { name: 'Unmonitor' }).waitFor({ state: 'visible' });
    await reloadedRow.locator('.item-entry-status .badge').getByText('Missing', { exact: true }).waitFor({ state: 'visible' });
    await reloadedRow.locator('.item-entry-status .field-hint', { hasText: /^Monitored$/ }).waitFor({ state: 'visible' });
    const remonProvResp = await context.request.get(provUrl, { headers: authHeaders });
    assert.equal(remonProvResp.status(), 200, 'GET /api/v1/library/{id}/provenance after remonitor failed');
    const remonProvJson = await remonProvResp.json();
    const remonTrack = (remonProvJson.nodes || []).find(
      n => n && n.title === trackTitle && n.node_kind === 'track'
    );
    assert.ok(remonTrack, 'track node missing from provenance API after remonitor');
    assert.equal(remonTrack.monitored, true);

    if (process.env.MONARR_DISPOSABLE_CATALOG === '1') {
      const { addDialog: second } = await openFindAndAddManualTab({ page, base, setStage });
      setStage('bulk_delete_review');
      const other = 'Second ' + Date.now();
      await second.getByRole('combobox', { name: MEDIA_TYPE_SELECT_RE }).selectOption('music');
      await second.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(other);
      await second.getByRole('button', { name: CREATE_ITEM_BTN_RE }).click();
      await drawer.getByRole('heading', { name: other }).waitFor();
      setStage('drawer_header_delete');
      const headerDelete = drawer.getByRole('button', { name: 'Delete', exact: true });
      await headerDelete.waitFor({ state: 'visible' });
      assert.equal(await headerDelete.count(), 1, 'drawer must expose a single Delete button in the header');
      await page.setViewportSize({ width: 390, height: 844 });
      await headerDelete.waitFor({ state: 'visible' });
      const mobileBox = await headerDelete.boundingBox();
      assert.ok(mobileBox && mobileBox.width >= 44 && mobileBox.height >= 44, `header Delete target too small: ${JSON.stringify(mobileBox)}`);
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), 'mobile drawer overflow');
      await page.setViewportSize({ width: 1280, height: 800 });
      await drawer.getByRole('button', { name: 'Close', exact: true }).click();
      await drawer.waitFor({ state: 'hidden' });

      const { addDialog: third } = await openFindAndAddManualTab({ page, base, setStage });
      const singleTitle = 'SingleDel ' + Date.now();
      await third.getByRole('combobox', { name: MEDIA_TYPE_SELECT_RE }).selectOption('music');
      await third.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(singleTitle);
      await third.getByRole('button', { name: CREATE_ITEM_BTN_RE }).click();
      await drawer.getByRole('heading', { name: singleTitle }).waitFor();
      setStage('drawer_header_delete');
      await drawer.getByRole('button', { name: 'Delete', exact: true }).click();
      const singleDialog = page.getByRole('dialog', { name: 'Remove from library' });
      await singleDialog.getByText(singleTitle, { exact: true }).waitFor();
      const singleAck = singleDialog.getByRole('checkbox', { name: /files will stay on disk/ });
      await singleDialog.getByText('No linked files on disk.', { exact: true }).waitFor();
      assert.equal(await singleAck.count(), 0);
      assert.equal(await singleDialog.getByRole('radio').count(), 0);
      const [singleResp] = await Promise.all([
        page.waitForResponse(base + '/api/v1/library/bulk-delete'),
        singleDialog.locator('.remove-submit').click(),
      ]);
      assert.equal((await singleResp.json()).deleted_count, 1);
      await page.getByText('Removed from library.', { exact: true }).waitFor();
      await singleDialog.waitFor({ state: 'hidden' });
      await drawer.waitFor({ state: 'hidden' });
      await page.locator('.poster-card,.title-frame', { hasText: singleTitle }).waitFor({ state: 'detached' });
      await page.reload();
      await page.locator('.poster-card,.title-frame', { hasText: singleTitle }).waitFor({ state: 'detached' });
      await page.locator('.title-frame', { hasText: other }).waitFor({ state: 'visible' });
      console.log('PASS drawer_header_delete desktop_mobile_single_delete');
      setStage('bulk_select');
      await page.getByRole('button', { name: 'Mass Edit' }).click();
      for (const title of [artistTitle, other]) {
        await page.locator('.poster-card', { hasText: title }).getByRole('checkbox').click();
      }
      const select = page.getByRole('button', { name: 'Review removal' });
      const dialog = page.getByRole('dialog', { name: 'Remove from library' });
      const again = dialog.getByRole('button', { name: 'Check again' });
      const ack = dialog.getByRole('checkbox', { name: /selected titles will be removed/ });
      const confirm = dialog.locator('.remove-submit');
      const apply = base + '/api/v1/library/bulk-delete';
      const preview = apply + '/preview';
      const load = async button => {
        const [response] = await Promise.all([page.waitForResponse(preview), button.click()]);
        return response.json();
      };
      // Without a complete review there is nothing to acknowledge or submit.
      const blocked = async message => {
        await dialog.getByRole('alert').filter({ hasText: message }).waitFor();
        assert.equal(await dialog.getByRole('checkbox').count(), 0);
        assert.equal(await dialog.getByRole('radio').count(), 0);
        assert.ok(await confirm.isDisabled());
      };
      const unverified = 'Removal is unavailable until the checks pass.';
      setStage('bulk_incomplete');
      await page.route(preview, route => route.fulfill({ json: {} }), { times: 1 });
      await load(select);
      await blocked(unverified);
      const complete = await load(again);
      await ack.waitFor();
      await dialog.getByRole('button', { name: 'Cancel' }).click();
      await dialog.waitFor({ state: 'hidden' });
      // The review must list every selected title: neither one short, nor
      // the right number with one title repeated in place of another.
      const [firstItem] = complete.items;
      for (const items of [[firstItem], [firstItem, firstItem]]) {
        await page.route(preview, route => route.fulfill({
          json: { ...complete, items },
        }), { times: 1 });
        assert.equal((await load(items.length === 1 ? select : again)).items.length, items.length);
        await blocked(unverified);
      }

      for (const partial of [true, false]) {
        setStage(partial ? 'bulk_partial' : 'bulk_apply');
        const review = await load(again);
        assert.equal(review.items.length, 2);
        assert.equal(review.disposition, 'known_safe');
        await ack.waitFor();
        assert.equal(await dialog.getByRole('radio').count(), 0);
        assert.equal(await ack.isChecked(), false);
        assert.ok(await confirm.isDisabled());
        await ack.check();
        if (partial) {
          await page.route(apply, route => route.fulfill({
            json: { requested: 2, failed_count: 1, deleted_count: 1 },
          }), { times: 1 });
        }
        const [result] = await Promise.all([page.waitForResponse(apply), confirm.click()]);
        const submitted = result.request().postDataJSON();
        assert.equal(submitted.review_digest, review.review_digest);
        assert.deepEqual(submitted.ids, review.items.map(item => item.catalog_item_id));
        assert.equal(submitted.delete_files, false);
        assert.equal(submitted.add_import_exclusion, false);
        const removed = page.getByText('Removed from library.', { exact: true });
        if (partial) {
          // The old review is spent. Trying again needs a new one.
          await blocked('Removed 1 of 2.');
          assert.equal(await removed.count(), 0);
        } else {
          assert.equal((await result.json()).deleted_count, 2);
          await removed.waitFor();
          await dialog.waitFor({ state: 'hidden' });
          for (const title of [artistTitle, other]) {
            await page.locator('.poster-card,.title-frame', { hasText: title }).waitFor({ state: 'detached' });
          }
        }
      }
      console.log('PASS catalog_bulk_delete incomplete_review missing_title repeated_title partial_report reviewed_apply');
    }

    assert.deepEqual(errors, []);
    setStage('done');
    console.log(
      `PASS verify_catalog_ui phase=done assets_override=${Boolean(assets)} ` +
      `nodes=${(provJson.nodes || []).length}`
    );
  });
}

module.exports = {
  RUN_TIMEOUT_MS,
  MANUAL_TAB_RE,
  MEDIA_TYPE_SELECT_RE,
  CREATE_ITEM_BTN_RE,
  ADD_CHILD_SUMMARY_RE,
  ENTRY_TYPE_SELECT_RE,
  PARENT_SELECT_RE,
  ADD_CHILD_BTN_RE,
  HEADLESS_CHROME_ARGS,
  parseLoopbackBase,
  loadOverrideAssets,
  readConfigFromEnvOrStdin,
  classifyPath,
  isTvPilotMode,
  sanitizeHttpMethod,
  classifyExternalOrigin,
  sanitizeResourceType,
  sanitizePhase,
  recordExternalRoute,
  formatExternalRoutes,
  evaluateRouteRequest,
  classifyFailureKind,
  STATE_MUTATION_METHODS,
  ORIGIN_KINDS,
  REFERER_KINDS,
  getHeaderCaseInsensitive,
  classifyRequestOrigin,
  classifyRequestReferer,
  evaluateMutationRequestHeaders,
  formatControlCounts,
  collectControlCounts,
  formatFailureLine,
  installRoutesAndAuth,
  makeWaitLibraryResponse,
  openFindAndAddManualTab,
  runWithBrowserSession,
  runSelfTest,
  runVerification,
};

if (require.main === module) {
  if (process.argv.includes('--self-test')) {
    runSelfTest();
    if (isTvPilotMode()) {
      require('./verify_tv_ui.cjs').runTvSelfTest();
    }
  } else if (isTvPilotMode()) {
    require('./verify_tv_ui.cjs').runTvPilot();
  } else {
    runVerification();
  }
}
