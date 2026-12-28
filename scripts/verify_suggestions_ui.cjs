// Offline loopback WebKit browser verification for P16 personal suggestions UI.
// Stdin JSON: { "base": "http://127.0.0.1:<port>", "alice": { "username": "...", "password": "..." }, "bob": { "username": "...", "password": "..." } }
// Optional env: MONARR_TEST_ASSETS=/path/to/dir (with monarr_ui.js and monarr_ui_bg.wasm)
'use strict';

const { webkit } = require('playwright-core');
const { readFileSync } = require('node:fs');
const assert = require('node:assert/strict');
const {
  STATE_MUTATION_METHODS,
  classifyFailureKind,
  evaluateMutationRequestHeaders,
  evaluateRouteRequest,
  formatExternalRoutes,
  loadOverrideAssets,
  parseLoopbackBase,
  recordExternalRoute,
  sanitizeHttpMethod,
} = require('./verify_catalog_ui.cjs');

const RUN_TIMEOUT_MS = 120000;
const ALLOWED_PHASES = new Set([
  'launch_browser',
  'install_isolation',
  'alice_signin',
  'alice_signin_render',
  'alice_signin_request',
  'alice_opt_in',
  'alice_opt_in_render',
  'alice_opt_in_request',
  'alice_watched',
  'alice_watched_render',
  'alice_watched_request',
  'alice_candidates',
  'alice_candidates_render',
  'alice_dismiss',
  'alice_dismiss_render',
  'alice_dismiss_request',
  'alice_opt_out',
  'alice_opt_out_render',
  'alice_opt_out_request',
  'alice_signout',
  'alice_signout_render',
  'alice_signout_request',
  'bob_signin',
  'bob_signin_render',
  'bob_signin_request',
  'bob_isolation',
  'bob_isolation_render',
  'done',
  'unknown',
]);

const ALLOWED_UI_STATUSES = new Set([
  'none',
  'requests_disabled',
  'empty',
  'card_missing',
  'table_missing',
  'row_hidden',
  'watched_absent',
  'suggestions_disabled',
  'dismiss_absent',
  'auth_gate_stuck',
  'unknown',
]);

function sanitizeSuggestionsPhase(rawPhase) {
  if (typeof rawPhase !== 'string') return 'unknown';
  const normalized = rawPhase.trim();
  return ALLOWED_PHASES.has(normalized) ? normalized : 'unknown';
}

function sanitizeUiStatus(rawStatus) {
  if (typeof rawStatus !== 'string') return 'unknown';
  const normalized = rawStatus.trim();
  return ALLOWED_UI_STATUSES.has(normalized) ? normalized : 'unknown';
}

function classifySuggestionsPath(pathname) {
  if (pathname === '/api/v1/auth/login') return 'api_auth_login';
  if (pathname === '/api/v1/auth/logout') return 'api_auth_logout';
  if (pathname === '/api/v1/auth/me') return 'api_auth_me';
  if (pathname === '/api/v1/requests/suggestions') return 'api_suggestions';
  if (pathname.startsWith('/seerr/api/v1/request')) return 'api_seerr_request';
  if (pathname.startsWith('/api/')) return 'api_other';
  if (pathname.startsWith('/assets/')) return 'asset';
  if (pathname.startsWith('/requests')) return 'requests_page';
  return 'other';
}

function isAllowedMutation(method, pathname) {
  const safeMethod = sanitizeHttpMethod(method);
  if (!STATE_MUTATION_METHODS.has(safeMethod)) {
    return true;
  }
  if (safeMethod === 'POST' && (pathname === '/api/v1/auth/login' || pathname === '/api/v1/auth/logout')) {
    return true;
  }
  if (safeMethod === 'PUT' && pathname === '/api/v1/requests/suggestions') {
    return true;
  }
  return false;
}

function validateUserCreds(creds, label) {
  assert.ok(creds && typeof creds === 'object' && !Array.isArray(creds), `${label} credentials required`);
  assert.equal(typeof creds.username, 'string', `${label} username must be a string`);
  assert.equal(typeof creds.password, 'string', `${label} password must be a string`);
  const username = creds.username.trim();
  const password = creds.password;
  assert.ok(username.length > 0, `${label} username required`);
  assert.ok(password.length > 0, `${label} password required`);
  return { username, password };
}

function readStdinConfig() {
  assert.ok(!process.stdin.isTTY, 'stdin JSON payload required');
  const rawStdin = readFileSync(0, 'utf8').trim();
  assert.ok(rawStdin.length > 0, 'stdin JSON payload required');
  const parsed = JSON.parse(rawStdin);
  const base = parseLoopbackBase(parsed.base);
  const alice = validateUserCreds(parsed.alice, 'alice');
  const bob = validateUserCreds(parsed.bob, 'bob');
  const assets = loadOverrideAssets(process.env.MONARR_TEST_ASSETS || '');
  return { base, alice, bob, assets };
}

function formatSuggestionsFailureLine({ stage, err, debugState, errors }) {
  const safeStage = sanitizeSuggestionsPhase(stage);
  const safeUiStatus = sanitizeUiStatus(debugState.uiStatus || 'none');
  const errName = err && err.name ? String(err.name).replace(/[^A-Za-z0-9_]/g, '_') : 'Error';
  const errKind = classifyFailureKind(err);
  const safeMethod = sanitizeHttpMethod(debugState.lastHttpMethod);
  const httpErrs = debugState.httpFailures.length > 0 ? debugState.httpFailures.join(',') : 'none';
  const extRoutes = formatExternalRoutes(debugState.externalRoutes);
  return (
    `FAIL verify_suggestions_ui phase=${safeStage} ui_status=${safeUiStatus} err=${errName} kind=${errKind} ` +
    `method=${safeMethod} http=${debugState.lastHttpStatus}@${debugState.lastHttpPath} ` +
    `http_errs=${httpErrs} ext_routes=${extRoutes} errors=${errors.join(',') || 'none'}`
  );
}

async function classifyStageFailure(page, stage) {
  try {
    const safeStage = sanitizeSuggestionsPhase(stage);
    if (safeStage === 'alice_signin_render' || safeStage === 'bob_signin_render') {
      if ((await page.locator('.portal-header').count()) === 0) {
        return 'auth_gate_stuck';
      }
      return 'unknown';
    }
    if (safeStage === 'alice_watched_render' || safeStage === 'bob_isolation_render') {
      const requestsCard = page
        .locator('.card')
        .filter({ has: page.locator('.card-title', { hasText: 'Media Requests' }) });
      if ((await requestsCard.count()) === 0) {
        return 'card_missing';
      }
      if ((await requestsCard.getByText('Requests module is disabled', { exact: true }).count()) > 0) {
        return 'requests_disabled';
      }
      if ((await requestsCard.getByText('No requests yet', { exact: true }).count()) > 0) {
        return 'empty';
      }
      const requestsTable = requestsCard.locator('.table-wrap table');
      if ((await requestsTable.count()) === 0) {
        return 'table_missing';
      }
      const expectedTitle =
        safeStage === 'alice_watched_render' ? 'Alice Watched Film' : 'Bob Private Film';
      const targetRow = requestsTable.locator('tbody tr', { hasText: expectedTitle });
      if ((await targetRow.count()) === 0) {
        return 'row_hidden';
      }
      if (safeStage === 'alice_watched_render') {
        const watchedBtn = targetRow.getByRole('button', {
          name: 'Mark Alice Watched Film as watched for suggestions',
          exact: true,
        });
        if ((await watchedBtn.count()) === 0) {
          return 'watched_absent';
        }
      }
      return 'unknown';
    }
    if (
      safeStage === 'alice_opt_in_render' ||
      safeStage === 'alice_opt_out_render' ||
      safeStage === 'alice_candidates_render' ||
      safeStage === 'alice_dismiss_render'
    ) {
      const sugCard = page
        .locator('.card')
        .filter({ has: page.locator('.card-title', { hasText: 'Personal Suggestions' }) });
      if ((await sugCard.count()) === 0) {
        return 'card_missing';
      }
      if (
        safeStage !== 'alice_opt_out_render' &&
        (await sugCard.getByText('Off', { exact: true }).count()) > 0
      ) {
        return 'suggestions_disabled';
      }
      if (safeStage === 'alice_candidates_render' || safeStage === 'alice_dismiss_render') {
        if ((await sugCard.getByText('No suggestions yet.', { exact: false }).count()) > 0) {
          return 'empty';
        }
        const movieCandRow = sugCard.locator('.subbox.row', { hasText: 'Horizon Sci-Fi Candidate' });
        if ((await movieCandRow.count()) === 0) {
          return 'row_hidden';
        }
        if (safeStage === 'alice_dismiss_render') {
          const dismissBtn = movieCandRow.getByRole('button', {
            name: 'Dismiss Horizon Sci-Fi Candidate',
            exact: true,
          });
          if ((await dismissBtn.count()) === 0) {
            return 'dismiss_absent';
          }
        }
      }
      return 'unknown';
    }
    return 'unknown';
  } catch (_) {
    return 'unknown';
  }
}

async function installSuggestionsIsolation(page, base, assets, errors, debugState) {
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
    const method = req.method();
    if (!isAllowedMutation(method, decision.pathname)) {
      errors.push(`unexpected_write:${sanitizeHttpMethod(method)}@${classifySuggestionsPath(decision.pathname)}`);
      return route.abort();
    }
    if (method === 'PUT' && decision.pathname === '/api/v1/requests/suggestions') {
      debugState.suggestionWrites++;
    }
    const reqHeaders = typeof req.headers === 'function' ? req.headers() : {};
    const mutCheck = evaluateMutationRequestHeaders(method, req.url(), base, reqHeaders);
    if (mutCheck.errors.length > 0) {
      errors.push(...mutCheck.errors);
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
      const p = classifySuggestionsPath(u.pathname);
      const method = sanitizeHttpMethod(resp.request().method());
      debugState.lastHttpStatus = status;
      debugState.lastHttpPath = p;
      debugState.lastHttpMethod = method;
      if (status >= 400 && debugState.httpFailures.length < 5) {
        debugState.httpFailures.push(`${method}:${status}@${p}`);
      }
    } catch (_) {}
  });
}

function waitForApiResponse(page, base, pathname, method) {
  return page.waitForResponse(resp => {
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
}

async function signInViaAuthGate(page, base, creds, setStage, phasePrefix) {
  setStage(`${phasePrefix}_render`);
  const pwdTab = page.getByRole('button', { name: 'Password', exact: true });
  await pwdTab.waitFor({ state: 'visible' });
  await pwdTab.click();

  const userInput = page.getByPlaceholder('Username or email');
  const passInput = page.getByPlaceholder('Password');
  await userInput.waitFor({ state: 'visible' });
  await userInput.fill(creds.username);
  await passInput.fill(creds.password);

  const loginRespPromise = waitForApiResponse(page, base, '/api/v1/auth/login', 'POST');
  const sugGetPromise = waitForApiResponse(page, base, '/api/v1/requests/suggestions', 'GET');
  await page.getByRole('button', { name: 'Sign In', exact: true }).click();

  setStage(`${phasePrefix}_request`);
  const loginResp = await loginRespPromise;
  assert.equal(loginResp.status(), 200, 'auth login failed');
  const sugGetResp = await sugGetPromise;
  assert.equal(sugGetResp.status(), 200, 'initial suggestions GET failed');

  setStage(`${phasePrefix}_render`);
  await page.locator('.portal-header').getByText('MONARR REQUESTS').waitFor({ state: 'visible' });
}

async function runSuggestionsVerification() {
  const { base, alice, bob, assets } = readStdinConfig();
  const errors = [];
  const debugState = {
    lastHttpStatus: 0,
    lastHttpPath: 'none',
    lastHttpMethod: 'NONE',
    httpFailures: [],
    externalRoutes: Object.create(null),
    currentPhase: 'launch_browser',
    uiStatus: 'none',
    suggestionWrites: 0,
  };
  let stage = 'launch_browser';
  const setStage = nextStage => {
    stage = sanitizeSuggestionsPhase(nextStage);
    debugState.currentPhase = stage;
    debugState.uiStatus = 'none';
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
    await installSuggestionsIsolation(page, base, assets, errors, debugState);

    setStage('alice_signin_render');
    await page.goto(`${base}/requests`);
    await signInViaAuthGate(page, base, alice, setStage, 'alice_signin');

    const sugCard = page
      .locator('.card')
      .filter({ has: page.locator('.card-title', { hasText: 'Personal Suggestions' }) });
    await sugCard.waitFor({ state: 'visible' });
    await sugCard.getByText('Off', { exact: true }).waitFor({ state: 'visible' });

    setStage('alice_opt_in_render');
    const enableBtn = sugCard.getByRole('button', { name: 'Enable local suggestions', exact: true });
    await enableBtn.waitFor({ state: 'visible' });
    assert.equal((await enableBtn.textContent()).trim(), 'Enable Suggestions');
    const optInPut = waitForApiResponse(page, base, '/api/v1/requests/suggestions', 'PUT');
    await enableBtn.click();
    setStage('alice_opt_in_request');
    assert.equal((await optInPut).status(), 200, 'opt-in PUT failed');
    setStage('alice_opt_in_render');
    await sugCard.getByText('Opt-in · Local', { exact: true }).waitFor({ state: 'visible' });
    const turnOff = sugCard.locator('details > summary').filter({ hasText: /^Turn off suggestions$/ });
    const disableBtn = sugCard.getByRole('button', {
      name: 'Disable local suggestions and clear data',
      exact: true,
    });
    const reviewOptOut = async () => {
      await turnOff.waitFor({ state: 'visible' });
      assert.equal(await turnOff.evaluate(el => el.parentElement.open), false);
      assert.ok(await disableBtn.isHidden(), 'Clearing data must require opening the review');
      const before = debugState.suggestionWrites;
      await turnOff.click();
      await disableBtn.waitFor({ state: 'visible' });
      assert.equal((await disableBtn.textContent()).trim(), 'Disable & Clear Data');
      assert.equal(debugState.suggestionWrites, before, 'Opening the review must not change consent');
    };
    await reviewOptOut();
    await turnOff.click();
    await disableBtn.waitFor({ state: 'hidden' });

    setStage('alice_watched_render');
    const requestsTabBtn = page
      .locator('.portal-header')
      .getByRole('button', { name: 'My Requests', exact: true });
    await requestsTabBtn.click();
    const requestsCard = page
      .locator('.card')
      .filter({ has: page.locator('.card-title', { hasText: 'Media Requests' }) });
    await requestsCard.waitFor({ state: 'visible' });
    const requestsTable = requestsCard.locator('.table-wrap table');
    await requestsTable.waitFor({ state: 'visible' });
    const aliceRow = requestsTable.locator('tbody tr', { hasText: 'Alice Watched Film' });
    await aliceRow.waitFor({ state: 'visible' });
    assert.equal(
      await requestsTable.locator('tbody tr', { hasText: 'Bob Private Film' }).count(),
      0,
      'Bob request must not appear in Alice requests table'
    );
    const watchedBtn = aliceRow.getByRole('button', {
      name: 'Mark Alice Watched Film as watched for suggestions',
      exact: true,
    });
    await watchedBtn.waitFor({ state: 'visible' });
    assert.equal((await watchedBtn.textContent()).trim(), 'Watched');
    const watchedPut = waitForApiResponse(page, base, '/api/v1/requests/suggestions', 'PUT');
    await watchedBtn.click();
    setStage('alice_watched_request');
    assert.equal((await watchedPut).status(), 200, 'watched PUT failed');

    setStage('alice_candidates_render');
    const discoverTabBtn = page
      .locator('.portal-header')
      .getByRole('button', { name: 'Discover', exact: true });
    await discoverTabBtn.click();
    const movieCandRow = sugCard.locator('.subbox.row', { hasText: 'Horizon Sci-Fi Candidate' });
    const tvCandRow = sugCard.locator('.subbox.row', { hasText: 'Horizon Thriller Series' });
    await movieCandRow.waitFor({ state: 'visible' });
    await tvCandRow.waitFor({ state: 'visible' });
    await movieCandRow.getByText('Matches your watched genres').waitFor({ state: 'visible' });
    assert.equal(
      await sugCard.locator('.subbox.row', { hasText: 'Unrelated Comedy' }).count(),
      0,
      'unrelated genre candidate must not appear'
    );
    assert.equal(
      await page.getByText('Bob Private Film').count(),
      0,
      'peer title must not appear in Alice UI'
    );

    setStage('alice_dismiss_render');
    const dismissBtn = movieCandRow.getByRole('button', {
      name: 'Dismiss Horizon Sci-Fi Candidate',
      exact: true,
    });
    await dismissBtn.waitFor({ state: 'visible' });
    assert.equal((await dismissBtn.textContent()).trim(), 'Dismiss');
    const dismissPut = waitForApiResponse(page, base, '/api/v1/requests/suggestions', 'PUT');
    await dismissBtn.click();
    setStage('alice_dismiss_request');
    assert.equal((await dismissPut).status(), 200, 'dismiss PUT failed');
    setStage('alice_dismiss_render');
    await movieCandRow.waitFor({ state: 'hidden' });
    assert.equal(await movieCandRow.count(), 0, 'dismissed candidate must disappear');
    await tvCandRow.waitFor({ state: 'visible' });

    setStage('alice_opt_out_render');
    await reviewOptOut();
    const optOutPut = waitForApiResponse(page, base, '/api/v1/requests/suggestions', 'PUT');
    await disableBtn.click();
    setStage('alice_opt_out_request');
    assert.equal((await optOutPut).status(), 200, 'opt-out PUT failed');
    assert.equal(debugState.suggestionWrites, 4, 'Only opt-in, watched, dismiss and opt-out may write');
    setStage('alice_opt_out_render');
    await sugCard.getByText('Off', { exact: true }).waitFor({ state: 'visible' });
    await sugCard
      .getByRole('button', { name: 'Enable local suggestions', exact: true })
      .waitFor({ state: 'visible' });
    assert.equal(await tvCandRow.count(), 0, 'suggestions must clear after opt-out');
    assert.ok(await enableBtn.evaluate(button => {
      const { left, top, width, height } = button.getBoundingClientRect();
      return button.contains(document.elementFromPoint(left + width / 2, top + height / 2));
    }), 'Concurrent notifications must leave the consent button reachable');
    const clearedNotice = page.locator('.toast-stack .toast', {
      hasText: 'Suggestions off. Watched and dismissed choices cleared. Your requests are unchanged.',
    });
    // A toast can have a layout box while clipped by its scrollable container.
    assert.ok(await clearedNotice.evaluate(toast => {
      const stack = toast.closest('.toast-stack').getBoundingClientRect();
      const rect = toast.getBoundingClientRect();
      return rect.top >= Math.max(0, stack.top) && rect.bottom <= Math.min(innerHeight, stack.bottom);
    }), 'The opt-out confirmation must be fully visible without waiting for older notices to expire');

    setStage('alice_signout_render');
    const signOutBtn = page
      .locator('.portal-header')
      .getByRole('button', { name: 'Sign Out', exact: true });
    await signOutBtn.waitFor({ state: 'visible' });
    const logoutPost = waitForApiResponse(page, base, '/api/v1/auth/logout', 'POST');
    await signOutBtn.click();
    setStage('alice_signout_request');
    assert.equal((await logoutPost).status(), 200, 'logout POST failed');

    await signInViaAuthGate(page, base, bob, setStage, 'bob_signin');

    setStage('bob_isolation_render');
    await sugCard.waitFor({ state: 'visible' });
    assert.equal(await page.locator('.toast-stack .toast').count(), 0,
      'A new session must not inherit prior notifications');
    await sugCard.getByText('Off', { exact: true }).waitFor({ state: 'visible' });
    await sugCard
      .getByRole('button', { name: 'Enable local suggestions', exact: true })
      .waitFor({ state: 'visible' });
    // Horizon candidates are public Trending titles. Only their personalized
    // recommendation and the request-only sentinel titles are private.
    await page.locator('.poster-grid .poster-card', { hasText: 'Horizon Sci-Fi Candidate' })
      .first().waitFor({ state: 'visible' });
    for (const publicTitle of ['Horizon Sci-Fi Candidate', 'Horizon Thriller Series']) {
      assert.equal(await sugCard.getByText(publicTitle).count(), 0,
        'Bob must not see Alice recommendations in Personal Suggestions');
    }
    for (const forbidden of [
      'Alice Watched Film',
      'Alice Forged Available Film',
      'Matches your watched genres',
    ]) {
      assert.equal(
        await page.getByText(forbidden).count(),
        0,
        'Bob UI must not show Alice title or suggestion'
      );
    }

    await requestsTabBtn.click();
    await requestsCard.waitFor({ state: 'visible' });
    await requestsTable.waitFor({ state: 'visible' });
    await requestsTable.locator('tbody tr', { hasText: 'Bob Private Film' }).waitFor({ state: 'visible' });
    assert.equal(
      await requestsTable.locator('tbody tr', { hasText: 'Alice Watched Film' }).count(),
      0,
      'Bob requests table must not show Alice request'
    );

    assert.deepEqual(errors, []);
    setStage('done');
    console.log(`PASS suggestions_ui_browser phase=done assets_override=${Boolean(assets)}`);
  } catch (err) {
    if (page) {
      debugState.uiStatus = sanitizeUiStatus(await classifyStageFailure(page, stage));
    }
    console.error(formatSuggestionsFailureLine({ stage, err, debugState, errors }));
    process.exitCode = 1;
  } finally {
    clearTimeout(timeoutGuard);
    if (context) await context.close().catch(() => {});
    await browser.close().catch(() => {});
  }
}

async function runSuggestionsSelfTest() {
  assert.throws(() => parseLoopbackBase('http://localhost:8080'));
  assert.throws(() => parseLoopbackBase('http://192.0.2.10:8080'));
  assert.equal(parseLoopbackBase('http://127.0.0.1:8080/'), 'http://127.0.0.1:8080');

  assert.equal(isAllowedMutation('GET', '/api/v1/requests/suggestions'), true);
  assert.equal(isAllowedMutation('POST', '/api/v1/auth/login'), true);
  assert.equal(isAllowedMutation('POST', '/api/v1/auth/logout'), true);
  assert.equal(isAllowedMutation('PUT', '/api/v1/requests/suggestions'), true);
  assert.equal(isAllowedMutation('POST', '/api/v1/request'), false);
  assert.equal(isAllowedMutation('DELETE', '/api/v1/request/req-1'), false);
  assert.equal(isAllowedMutation('PATCH', '/api/v1/config'), false);

  const ext = evaluateRouteRequest(
    'https://evil.example.com/pixel.png?user=alice_p16_u1',
    'http://127.0.0.1:8080',
    'image',
    'alice_candidates'
  );
  assert.equal(ext.action, 'abort');
  assert.equal(ext.error, 'external_route');

  const failLine = formatSuggestionsFailureLine({
    stage: 'alice_watched',
    err: new Error('secret_pw alice_p16_u1 http://127.0.0.1:8080'),
    debugState: {
      lastHttpStatus: 403,
      lastHttpPath: 'api_suggestions',
      lastHttpMethod: 'PUT',
      httpFailures: ['PUT:403@api_suggestions'],
      externalRoutes: Object.create(null),
    },
    errors: ['unexpected_write:POST@api_seerr_request'],
  });
  assert.ok(failLine.includes('phase=alice_watched'));
  assert.ok(failLine.includes('http=403@api_suggestions'));
  assert.ok(!failLine.includes('secret_pw'));
  assert.ok(!failLine.includes('alice_p16_u1'));
  assert.ok(!failLine.includes('http://'));

  assert.equal(sanitizeSuggestionsPhase('alice_opt_in_render'), 'alice_opt_in_render');
  assert.equal(sanitizeSuggestionsPhase('alice_opt_in_request'), 'alice_opt_in_request');
  assert.equal(sanitizeSuggestionsPhase('secret_phase_name'), 'unknown');

  const timeoutErr = new Error('Timeout 10000ms exceeded');
  timeoutErr.name = 'TimeoutError';
  const reqTimeoutLine = formatSuggestionsFailureLine({
    stage: 'alice_opt_in_request',
    err: timeoutErr,
    debugState: {
      lastHttpStatus: 200,
      lastHttpPath: 'api_suggestions',
      lastHttpMethod: 'GET',
      httpFailures: [],
      externalRoutes: Object.create(null),
    },
    errors: [],
  });
  assert.ok(reqTimeoutLine.includes('phase=alice_opt_in_request'));
  assert.ok(reqTimeoutLine.includes('kind=timeout'));

  const renderTimeoutLine = formatSuggestionsFailureLine({
    stage: 'alice_opt_in_render',
    err: timeoutErr,
    debugState: {
      lastHttpStatus: 200,
      lastHttpPath: 'api_suggestions',
      lastHttpMethod: 'GET',
      httpFailures: [],
      externalRoutes: Object.create(null),
    },
    errors: [],
  });
  assert.ok(renderTimeoutLine.includes('phase=alice_opt_in_render'));
  assert.ok(renderTimeoutLine.includes('kind=timeout'));
  assert.ok(renderTimeoutLine.includes('ui_status=none'));

  assert.equal(sanitizeUiStatus('requests_disabled'), 'requests_disabled');
  assert.equal(sanitizeUiStatus('empty'), 'empty');
  assert.equal(sanitizeUiStatus('row_hidden'), 'row_hidden');
  assert.equal(sanitizeUiStatus('watched_absent'), 'watched_absent');
  assert.equal(sanitizeUiStatus('forged_secret_status'), 'unknown');

  const statusLine = formatSuggestionsFailureLine({
    stage: 'alice_watched_render',
    err: timeoutErr,
    debugState: {
      lastHttpStatus: 200,
      lastHttpPath: 'api_suggestions',
      lastHttpMethod: 'GET',
      httpFailures: [],
      externalRoutes: Object.create(null),
      uiStatus: 'requests_disabled',
    },
    errors: [],
  });
  assert.ok(statusLine.includes('phase=alice_watched_render'));
  assert.ok(statusLine.includes('ui_status=requests_disabled'));

  const forgedStatusLine = formatSuggestionsFailureLine({
    stage: 'alice_watched_render',
    err: timeoutErr,
    debugState: {
      lastHttpStatus: 200,
      lastHttpPath: 'api_suggestions',
      lastHttpMethod: 'GET',
      httpFailures: [],
      externalRoutes: Object.create(null),
      uiStatus: 'raw_token_secret',
    },
    errors: [],
  });
  assert.ok(forgedStatusLine.includes('ui_status=unknown'));
  assert.ok(!forgedStatusLine.includes('raw_token_secret'));

  const makeMockPage = counts => {
    const mkLoc = key => ({
      count: async () => counts[key] || 0,
      filter: () => mkLoc(key),
      locator: sub => mkLoc(`${key}>${sub}`),
      getByText: txt => mkLoc(`${key}>text:${txt}`),
      getByRole: (_role, opts = {}) => mkLoc(`${key}>role:${opts.name || ''}`),
    });
    return {
      locator: sel => mkLoc(sel),
    };
  };

  const results = await Promise.all([
    classifyStageFailure(makeMockPage({ '.card': 0 }), 'alice_watched_render'),
    classifyStageFailure(
      makeMockPage({ '.card': 1, '.card>text:Requests module is disabled': 1 }),
      'alice_watched_render'
    ),
    classifyStageFailure(
      makeMockPage({ '.card': 1, '.card>text:No requests yet': 1 }),
      'alice_watched_render'
    ),
    classifyStageFailure(
      makeMockPage({ '.card': 1, '.card>.table-wrap table': 0 }),
      'alice_watched_render'
    ),
    classifyStageFailure(
      makeMockPage({ '.card': 1, '.card>.table-wrap table': 1, '.card>.table-wrap table>tbody tr': 0 }),
      'alice_watched_render'
    ),
    classifyStageFailure(
      makeMockPage({
        '.card': 1,
        '.card>.table-wrap table': 1,
        '.card>.table-wrap table>tbody tr': 1,
        '.card>.table-wrap table>tbody tr>role:Mark Alice Watched Film as watched for suggestions': 0,
      }),
      'alice_watched_render'
    ),
  ]);
  assert.deepEqual(results, [
    'card_missing',
    'requests_disabled',
    'empty',
    'table_missing',
    'row_hidden',
    'watched_absent',
  ]);
  console.log('PASS verify_suggestions_ui_self_test');
}

module.exports = {
  ALLOWED_PHASES,
  ALLOWED_UI_STATUSES,
  classifyStageFailure,
  classifySuggestionsPath,
  formatSuggestionsFailureLine,
  isAllowedMutation,
  runSuggestionsSelfTest,
  runSuggestionsVerification,
  sanitizeSuggestionsPhase,
  sanitizeUiStatus,
};

if (require.main === module) {
  if (process.argv.includes('--self-test')) {
    runSuggestionsSelfTest();
  } else {
    runSuggestionsVerification();
  }
}
