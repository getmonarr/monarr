// Offline loopback WebKit browser verification for /pipeline/wanted backlog search UI.
// Stdin JSON: { "base": "http://127.0.0.1:<port>", "token": "<token>" } (or MONARR_TEST_URL / MONARR_TEST_TOKEN).
// Optional env: MONARR_TEST_ASSETS=/path/to/dir (with monarr_ui.js and monarr_ui_bg.wasm)
'use strict';

const assert = require('node:assert/strict');
const { webkit } = require('playwright-core');
const {
  HEADLESS_CHROME_ARGS,
  parseLoopbackBase,
  loadOverrideAssets,
  readConfigFromEnvOrStdin,
  sanitizeHttpMethod,
  evaluateRouteRequest,
  evaluateMutationRequestHeaders,
  recordExternalRoute,
  formatExternalRoutes,
  classifyFailureKind,
  runSelfTest,
} = require('./verify_catalog_ui.cjs');

const RUN_TIMEOUT_MS = 60000;
const ALLOWED_PHASES = new Set([
  'launch_browser',
  'install_isolation',
  'open_wanted',
  'verify_lazy_backlog_unloaded',
  'open_missing_preview',
  'verify_tv_preview',
  'switch_to_movies',
  'verify_movie_preview',
  'close_missing_dialog',
  'open_cutoff_tab',
  'open_cutoff_preview',
  'close_cutoff_dialog',
  'verify_no_live_dispatch',
  'done',
  'unknown',
]);

function sanitizeBacklogPhase(rawPhase) {
  if (typeof rawPhase !== 'string') return 'unknown';
  const normalized = rawPhase.trim();
  return ALLOWED_PHASES.has(normalized) ? normalized : 'unknown';
}

function classifyBacklogPath(pathname) {
  if (pathname === '/assets/monarr-backlog.js') return 'asset_backlog_js';
  if (pathname.startsWith('/assets/')) return 'asset';
  if (pathname === '/api/v1/wanted/missing/search') return 'api_wanted_missing_search';
  if (pathname === '/api/v1/wanted/cutoff/search') return 'api_wanted_cutoff_search';
  if (pathname === '/api/v1/wanted/missing') return 'api_wanted_missing';
  if (pathname === '/api/v1/wanted/cutoff') return 'api_wanted_cutoff';
  if (pathname.startsWith('/api/v1/library')) return 'api_library';
  if (pathname.startsWith('/api/v1/auth/')) return 'api_auth';
  if (pathname.startsWith('/api/')) return 'api_other';
  if (pathname.startsWith('/pipeline/wanted')) return '/pipeline/wanted';
  return 'other';
}

function isPreviewOnlySearchPayload(rawPostData) {
  if (typeof rawPostData !== 'string' || !rawPostData.trim()) return false;
  let parsed;
  try {
    parsed = JSON.parse(rawPostData);
  } catch (_) {
    return false;
  }
  return Boolean(
    parsed &&
      typeof parsed === 'object' &&
      !Array.isArray(parsed) &&
      parsed.preview_only === true &&
      !Object.prototype.hasOwnProperty.call(parsed, 'expected_selection_revision')
  );
}

function extractBacklogSourceLine(err) {
  if (!err || typeof err.stack !== 'string' || !err.stack) return 'unknown';
  const lines = err.stack.slice(0, 8192).split('\n', 32);
  for (const line of lines) {
    if (!/^\s*at\s+/.test(line)) continue;
    const match = line.match(/(?:^|[\/\\(\s])verify_backlog_ui\.cjs:(\d{1,6}):\d{1,6}(?:\)|$|\s)/);
    if (match) {
      const lineNum = Number.parseInt(match[1], 10);
      if (Number.isSafeInteger(lineNum) && lineNum > 0) {
        return String(lineNum);
      }
    }
  }
  return 'unknown';
}

function formatBacklogFailureLine({ stage, err, debugState, errors }) {
  const safeStage = sanitizeBacklogPhase(stage);
  const errName = err && err.name ? String(err.name).replace(/[^A-Za-z0-9_]/g, '_') : 'Error';
  const errKind = classifyFailureKind(err);
  const sourceLine = extractBacklogSourceLine(err);
  const safeMethod = sanitizeHttpMethod(debugState.lastHttpMethod);
  const httpErrs = debugState.httpFailures.length > 0 ? debugState.httpFailures.join(',') : 'none';
  const extRoutes = formatExternalRoutes(debugState.externalRoutes);
  return (
    `FAIL verify_backlog_ui phase=${safeStage} err=${errName} kind=${errKind} line=${sourceLine} ` +
    `method=${safeMethod} http=${debugState.lastHttpStatus}@${debugState.lastHttpPath} ` +
    `http_errs=${httpErrs} ext_routes=${extRoutes} ` +
    `errors=${errors.join(',') || 'none'}`
  );
}

async function installBacklogRoutesAndAuth(
  page,
  base,
  token,
  assets,
  errors,
  debugState,
  observed
) {
  await page.route('**/*', async route => {
    const req = route.request();
    const decision = evaluateRouteRequest(
      req.url(),
      base,
      typeof req.resourceType === 'function' ? req.resourceType() : '',
      debugState.currentPhase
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

    observed.requestedPaths.push(decision.pathname);

    if (
      (decision.pathname === '/api/v1/wanted/missing/search' ||
        decision.pathname === '/api/v1/wanted/cutoff/search') &&
      sanitizeHttpMethod(req.method()) === 'POST'
    ) {
      const postData = typeof req.postData === 'function' ? req.postData() : '';
      let parsedBody = null;
      try {
        parsedBody = postData ? JSON.parse(postData) : null;
      } catch (_) {
        parsedBody = null;
      }
      observed.wantedSearchRequests.push({
        pathname: decision.pathname,
        body: parsedBody,
      });
      if (!isPreviewOnlySearchPayload(postData)) {
        errors.push('forbidden_live_dispatch');
        return route.abort();
      }
    }

    if (decision.pathname.startsWith('/api/v1/library/')) {
      errors.push('unexpected_library_fetch');
    }

    if (assets && Object.prototype.hasOwnProperty.call(assets, decision.pathname)) {
      const hit = assets[decision.pathname];
      return route.fulfill({
        status: 200,
        contentType: hit.contentType,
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
      const p = classifyBacklogPath(u.pathname);
      const method = sanitizeHttpMethod(resp.request().method());
      debugState.lastHttpStatus = status;
      debugState.lastHttpPath = p;
      debugState.lastHttpMethod = method;
      if (status >= 400 && debugState.httpFailures.length < 5) {
        debugState.httpFailures.push(`${method}:${status}@${p}`);
      }
    } catch (_) {}
  });

  await page.addInitScript(
    ({ baseOrigin, tok }) => {
      if (location.origin === baseOrigin) {
        sessionStorage.setItem('monarr_token', tok);
      }
    },
    { baseOrigin: base, tok: token }
  );
}

async function runBacklogWithBrowserSession(runner) {
  const { base, token, assets } = readConfigFromEnvOrStdin({ browser: 'webkit' });
  const errors = [];
  const debugState = {
    lastHttpStatus: 0,
    lastHttpPath: 'none',
    lastHttpMethod: 'NONE',
    httpFailures: [],
    externalRoutes: Object.create(null),
    currentPhase: 'launch_browser',
  };
  const observed = {
    requestedPaths: [],
    wantedSearchRequests: [],
  };
  let stage = 'launch_browser';
  const setStage = nextStage => {
    stage = sanitizeBacklogPhase(nextStage);
    debugState.currentPhase = stage;
  };

  const browser = await webkit.launch({ headless: true });
  const timeoutGuard = setTimeout(() => {
    errors.push('overall_timeout');
    browser.close().catch(() => {});
  }, RUN_TIMEOUT_MS);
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

    setStage('install_isolation');
    await installBacklogRoutesAndAuth(page, base, token, assets, errors, debugState, observed);

    const waitWantedResponse = (pathname, method = 'POST') =>
      page.waitForResponse(resp => {
        try {
          const u = new URL(resp.url());
          return (
            u.origin === base &&
            u.pathname === pathname &&
            sanitizeHttpMethod(resp.request().method()) === method
          );
        } catch (_) {
          return false;
        }
      });

    await runner({
      page,
      base,
      assets,
      errors,
      observed,
      setStage,
      waitWantedResponse,
    });
  } catch (err) {
    console.error(formatBacklogFailureLine({ stage, err, debugState, errors }));
    process.exitCode = 1;
  } finally {
    clearTimeout(timeoutGuard);
    if (context) await context.close().catch(() => {});
    await browser.close().catch(() => {});
  }
}

async function waitForCompletedPreviewStatus(dialog, expectedPattern = /Preview ready \(\d+ items?\)/) {
  const statusBanner = dialog.getByRole('status');
  await statusBanner.filter({ hasText: expectedPattern }).waitFor({ state: 'visible' });
  const text = (await statusBanner.textContent()) || '';
  assert.match(text, expectedPattern);
  return text;
}

async function runBacklogVerification() {
  await runBacklogWithBrowserSession(
    async ({ page, base, assets, errors, observed, setStage, waitWantedResponse }) => {
      setStage('open_wanted');
      await page.goto(`${base}/pipeline/wanted`);
      const missingPreviewBtn = page.locator('button[data-backlog="missing"]', {
        hasText: 'Preview search',
      });
      await missingPreviewBtn.waitFor({ state: 'visible' });
      assert.equal(await missingPreviewBtn.isEnabled(), true, 'Preview search button must be enabled');

      setStage('verify_lazy_backlog_unloaded');
      assert.equal(
        observed.requestedPaths.includes('/assets/monarr-backlog.js'),
        false,
        'monarr-backlog.js must be lazy-loaded only on click'
      );

      setStage('open_missing_preview');
      const backlogJsResp = waitWantedResponse('/assets/monarr-backlog.js', 'GET');
      const tvListingResp = waitWantedResponse('/api/v1/wanted/missing', 'GET');
      const tvPreviewResp = waitWantedResponse('/api/v1/wanted/missing/search', 'POST');
      await missingPreviewBtn.click();

      assert.equal((await backlogJsResp).status(), 200, 'lazy monarr-backlog.js load failed');
      assert.equal((await tvListingResp).status(), 200, 'GET /api/v1/wanted/missing?kind=tv failed');
      assert.equal((await tvPreviewResp).status(), 200, 'POST /api/v1/wanted/missing/search (tv) failed');

      const dialog = page.locator('dialog[open].modal-card');
      await dialog.waitFor({ state: 'visible' });
      await dialog.getByRole('heading', { name: 'Missing backlog search' }).waitFor({ state: 'visible' });

      setStage('verify_tv_preview');
      const kindGroup = dialog.getByRole('group', { name: 'Media kind' });
      const tvKindBtn = kindGroup.getByRole('button', { name: 'TV', exact: true });
      const movieKindBtn = kindGroup.getByRole('button', { name: 'Movies', exact: true });
      assert.equal(await tvKindBtn.getAttribute('aria-pressed'), 'true');
      assert.equal(await movieKindBtn.getAttribute('aria-pressed'), 'false');

      const tvStatusText = await waitForCompletedPreviewStatus(dialog, /Preview ready/);
      assert.match(tvStatusText, /Preview ready \(2 items\)/);

      const countsText = await dialog.locator('.flex.wrap.g-8').textContent();
      assert.ok((countsText || '').includes('Batch: 2'), 'missing Batch: 2 badge');
      assert.ok((countsText || '').includes('Ready: 2'), 'missing Ready: 2 badge');

      const tvRows = dialog.locator('.ops-scroll-list .ops-job-row');
      await tvRows.first().waitFor({ state: 'visible' });
      assert.equal(await tvRows.count(), 2, 'expected 2 TV preview rows');
      const tvListText = (await dialog.locator('.ops-scroll-list').textContent()) || '';
      assert.ok(tvListText.includes('Night Ferry'), 'expected Night Ferry in TV preview');
      assert.ok(tvListText.includes('S01E03'), 'expected S01E03 in TV preview');
      assert.ok(tvListText.includes('Harbor Lights'), 'expected Harbor Lights in TV preview');
      assert.ok(tvListText.includes('S01E01'), 'expected S01E01 in TV preview');
      assert.equal(tvListText.includes('TV episode #'), false, 'unexpected fallback label for TV');

      const confirmBtn = dialog.locator('.banner.warn button.btn.warning');
      await confirmBtn.waitFor({ state: 'visible' });
      assert.equal(await confirmBtn.isEnabled(), true, 'confirmation button must be enabled');
      assert.match(
        (await confirmBtn.textContent()) || '',
        /enabled automation can search and add up to 2 downloads/i
      );
      assert.equal(
        await dialog.getByRole('button', { name: 'Next page' }).isDisabled(),
        true,
        'Next page must be disabled when has_more is false'
      );
      assert.equal(
        await dialog.getByRole('button', { name: 'First page' }).isDisabled(),
        true,
        'First page must be disabled on first page'
      );

      setStage('switch_to_movies');
      const movieListingResp = waitWantedResponse('/api/v1/wanted/missing', 'GET');
      const moviePreviewResp = waitWantedResponse('/api/v1/wanted/missing/search', 'POST');
      await movieKindBtn.click();
      assert.equal((await movieListingResp).status(), 200, 'GET /api/v1/wanted/missing?kind=movie failed');
      assert.equal((await moviePreviewResp).status(), 200, 'POST /api/v1/wanted/missing/search (movie) failed');

      setStage('verify_movie_preview');
      assert.equal(await movieKindBtn.getAttribute('aria-pressed'), 'true');
      assert.equal(await tvKindBtn.getAttribute('aria-pressed'), 'false');
      await waitForCompletedPreviewStatus(dialog, /Preview ready \(1 item\)/);
      const movieRows = dialog.locator('.ops-scroll-list .ops-job-row');
      await movieRows.first().waitFor({ state: 'visible' });
      assert.equal(await movieRows.count(), 1, 'expected 1 movie preview row');
      const movieListText = (await dialog.locator('.ops-scroll-list').textContent()) || '';
      assert.ok(movieListText.includes('Cedar Cove (2020)'), 'expected Cedar Cove (2020) in movie preview');
      assert.equal(movieListText.includes('Movie #'), false, 'unexpected fallback label for movie');
      await confirmBtn.waitFor({ state: 'visible' });
      assert.match(
        (await confirmBtn.textContent()) || '',
        /enabled automation can search and add up to 1 download\b/i
      );

      setStage('close_missing_dialog');
      await dialog.getByRole('button', { name: 'Close backlog search dialog' }).click();
      await dialog.waitFor({ state: 'detached' });
      assert.equal(await page.locator('dialog[open]').count(), 0, 'dialog must close cleanly');

      setStage('open_cutoff_tab');
      await page.locator('.segmented').getByRole('button', { name: 'Cutoff Unmet' }).click();
      const cutoffPreviewBtn = page.locator('button[data-backlog="cutoff"]', {
        hasText: 'Preview search',
      });
      await cutoffPreviewBtn.waitFor({ state: 'visible' });

      setStage('open_cutoff_preview');
      const cutoffPreviewResp = waitWantedResponse('/api/v1/wanted/cutoff/search', 'POST');
      await cutoffPreviewBtn.click();
      assert.equal((await cutoffPreviewResp).status(), 200, 'POST /api/v1/wanted/cutoff/search failed');
      await dialog.waitFor({ state: 'visible' });
      await dialog.getByRole('heading', { name: 'Cutoff backlog search' }).waitFor({ state: 'visible' });
      await waitForCompletedPreviewStatus(dialog, /Preview ready \(\d+ items?\)/);
      if ((await dialog.locator('.ops-scroll-list .ops-job-row').count()) === 0) {
        assert.equal(
          await confirmBtn.isVisible(),
          false,
          'confirmation button must stay hidden when preview has 0 items'
        );
      }

      setStage('close_cutoff_dialog');
      await dialog.getByRole('button', { name: 'Close backlog search dialog' }).click();
      await dialog.waitFor({ state: 'detached' });
      assert.equal(await page.locator('dialog[open]').count(), 0, 'cutoff dialog must close cleanly');

      setStage('verify_no_live_dispatch');
      assert.ok(observed.wantedSearchRequests.length >= 3, 'expected at least 3 preview search requests');
      for (const req of observed.wantedSearchRequests) {
        assert.equal(req.body && req.body.preview_only, true, 'all search requests must be preview_only:true');
        assert.equal(
          Object.prototype.hasOwnProperty.call(req.body || {}, 'expected_selection_revision'),
          false,
          'preview requests must not send expected_selection_revision'
        );
      }
      assert.deepEqual(errors, []);

      setStage('done');
      console.log(
        `PASS verify_backlog_ui phase=done preview_requests=${observed.wantedSearchRequests.length} ` +
          `assets_override=${Boolean(assets)}`
      );
    }
  );
}

function runBacklogSelfTest() {
  assert.ok(HEADLESS_CHROME_ARGS.includes('--use-mock-keychain'));
  assert.ok(HEADLESS_CHROME_ARGS.includes('--password-store=basic'));
  assert.equal(parseLoopbackBase('http://127.0.0.1:8080/'), 'http://127.0.0.1:8080');
  assert.equal(loadOverrideAssets(''), null);

  assert.equal(classifyBacklogPath('/assets/monarr-backlog.js'), 'asset_backlog_js');
  assert.equal(classifyBacklogPath('/api/v1/wanted/missing/search'), 'api_wanted_missing_search');
  assert.equal(classifyBacklogPath('/api/v1/wanted/cutoff/search'), 'api_wanted_cutoff_search');
  assert.equal(classifyBacklogPath('/api/v1/wanted/missing'), 'api_wanted_missing');
  assert.equal(classifyBacklogPath('/api/v1/wanted/cutoff'), 'api_wanted_cutoff');
  assert.equal(classifyBacklogPath('/pipeline/wanted'), '/pipeline/wanted');

  assert.equal(isPreviewOnlySearchPayload(JSON.stringify({ kind: 'tv', limit: 5, preview_only: true })), true);
  assert.equal(isPreviewOnlySearchPayload(JSON.stringify({ kind: 'tv', limit: 5, preview_only: false })), false);
  assert.equal(isPreviewOnlySearchPayload(JSON.stringify({ kind: 'tv', limit: 5 })), false);
  assert.equal(
    isPreviewOnlySearchPayload(
      JSON.stringify({
        kind: 'tv',
        limit: 5,
        preview_only: true,
        expected_selection_revision: '0'.repeat(64),
      })
    ),
    false
  );

  const failLine = formatBacklogFailureLine({
    stage: 'verify_tv_preview',
    err: new Error('secret-token http://127.0.0.1:9000 /tmp/secret'),
    debugState: {
      lastHttpStatus: 409,
      lastHttpPath: 'api_wanted_missing_search',
      lastHttpMethod: 'POST',
      httpFailures: ['POST:409@api_wanted_missing_search'],
      externalRoutes: {},
    },
    errors: ['forbidden_live_dispatch'],
  });
  assert.ok(failLine.includes('FAIL verify_backlog_ui phase=verify_tv_preview'));
  assert.match(failLine, /\bline=\d+\b/);
  assert.ok(!failLine.includes('secret-token'));
  assert.ok(!failLine.includes('http://'));
  assert.ok(!failLine.includes('/tmp/secret'));

  const assertionErr = new assert.AssertionError({
    message: 'secret-assertion http://127.0.0.1:9000 verify_backlog_ui.cjs:999:1',
  });
  assertionErr.stack = [
    'AssertionError [ERR_ASSERTION]: secret-assertion http://127.0.0.1:9000 verify_backlog_ui.cjs:999:1',
    '    at node:internal/assert/assertion_error:12:34',
    '    at /Users/alice/secret-dir/scripts/verify_backlog_ui.cjs:321:15',
    '    at processTicksAndRejections (node:internal/process/task_queues:95:5)',
  ].join('\n');
  assert.equal(extractBacklogSourceLine(assertionErr), '321');
  const assertionFailLine = formatBacklogFailureLine({
    stage: 'verify_tv_preview',
    err: assertionErr,
    debugState: {
      lastHttpStatus: 200,
      lastHttpPath: 'api_wanted_missing_search',
      lastHttpMethod: 'POST',
      httpFailures: [],
      externalRoutes: {},
    },
    errors: [],
  });
  assert.ok(
    assertionFailLine.includes(
      'FAIL verify_backlog_ui phase=verify_tv_preview err=AssertionError kind=assertion line=321'
    )
  );
  assert.ok(!assertionFailLine.includes('secret-assertion'));
  assert.ok(!assertionFailLine.includes('secret-dir'));
  assert.ok(!assertionFailLine.includes('999'));
  assert.ok(!assertionFailLine.includes(':15'));

  assert.equal(extractBacklogSourceLine({ stack: 'Error: secret\n    at other_file.cjs:10:2' }), 'unknown');
  assert.equal(extractBacklogSourceLine(null), 'unknown');
  const unknownFailLine = formatBacklogFailureLine({
    stage: 'verify_tv_preview',
    err: { name: 'Error', stack: 'Error: secret\n    at other_file.cjs:10:2' },
    debugState: {
      lastHttpStatus: 200,
      lastHttpPath: 'api_wanted_missing_search',
      lastHttpMethod: 'POST',
      httpFailures: [],
      externalRoutes: {},
    },
    errors: [],
  });
  assert.ok(unknownFailLine.includes('line=unknown'));
  assert.ok(!unknownFailLine.includes('secret'));
  assert.ok(!unknownFailLine.includes('other_file'));

  console.log('PASS verify_backlog_ui_self_test');
}

module.exports = {
  RUN_TIMEOUT_MS,
  ALLOWED_PHASES,
  sanitizeBacklogPhase,
  classifyBacklogPath,
  isPreviewOnlySearchPayload,
  extractBacklogSourceLine,
  formatBacklogFailureLine,
  waitForCompletedPreviewStatus,
  runBacklogWithBrowserSession,
  runBacklogSelfTest,
  runBacklogVerification,
};

if (require.main === module) {
  if (process.argv.includes('--self-test')) {
    runSelfTest();
    runBacklogSelfTest();
  } else {
    runBacklogVerification();
  }
}
