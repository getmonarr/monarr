// Offline loopback WebKit browser verification for P12 native comic/manga reader.
// Stdin JSON: { "base": "http://127.0.0.1:<port>", "cookieName": "monarr_session", "cookieValue": "<session>" }
// Optional env: MONARR_TEST_ASSETS=/path/to/dir (with monarr_ui.js and monarr_ui_bg.wasm)
'use strict';

const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { webkit } = require('playwright-core');
const {
  HEADLESS_CHROME_ARGS,
  classifyFailureKind,
  classifyPath,
  evaluateMutationRequestHeaders,
  evaluateRouteRequest,
  formatExternalRoutes,
  loadOverrideAssets,
  parseLoopbackBase,
  recordExternalRoute,
  sanitizeHttpMethod,
} = require('./verify_catalog_ui.cjs');

const RUN_TIMEOUT_MS = 90000;
const DEFAULT_COMIC_TITLE = 'Reader Verify Comic';
const DEFAULT_MANGA_TITLE = 'Reader Verify Manga';
const DEFAULT_EXPECTED_PAGES = 3;

const ALLOWED_READER_PHASES = new Set([
  'launch_browser',
  'install_isolation',
  'open_library',
  'open_comic_reader',
  'comic_decode_page1',
  'comic_next_page2',
  'comic_escape_cleanup',
  'comic_reopen_progress',
  'open_manga_reader',
  'manga_decode_lang1',
  'manga_next_page2',
  'manga_switch_lang2',
  'manga_escape_cleanup',
  'manga_reopen_progress',
  'done',
  'unknown',
]);

function sanitizeReaderPhase(rawPhase) {
  if (typeof rawPhase !== 'string') return 'unknown';
  const normalized = rawPhase.trim();
  return ALLOWED_READER_PHASES.has(normalized) ? normalized : 'unknown';
}

function classifyReaderPath(pathname) {
  if (/^\/media\/reader\/items\/[^/]+\/manifest\/?$/.test(pathname)) return 'media_reader_manifest';
  if (/^\/media\/reader\/items\/[^/]+\/pages\/\d+\/?$/.test(pathname)) return 'media_reader_page';
  if (/^\/media\/reader\/items\/[^/]+\/progress\/?$/.test(pathname)) return 'media_reader_progress';
  return classifyPath(pathname);
}

function formatReaderFailureLine({ stage, err, debugState, errors }) {
  const safeStage = sanitizeReaderPhase(stage);
  const errName = err && err.name ? String(err.name).replace(/[^A-Za-z0-9_]/g, '_') : 'Error';
  const errKind = classifyFailureKind(err);
  const safeMethod = sanitizeHttpMethod(debugState && debugState.lastHttpMethod);
  const lastStatus = debugState && Number.isInteger(debugState.lastHttpStatus) ? debugState.lastHttpStatus : 0;
  const lastPath = debugState && typeof debugState.lastHttpPath === 'string' ? debugState.lastHttpPath : 'none';
  const httpErrs =
    debugState && Array.isArray(debugState.httpFailures) && debugState.httpFailures.length > 0
      ? debugState.httpFailures.join(',')
      : 'none';
  const extRoutes = formatExternalRoutes(debugState && debugState.externalRoutes);
  const errList = Array.isArray(errors) && errors.length > 0 ? errors.join(',') : 'none';
  return (
    `FAIL verify_reader_ui phase=${safeStage} err=${errName} kind=${errKind} ` +
    `method=${safeMethod} http=${lastStatus}@${lastPath} ` +
    `http_errs=${httpErrs} ext_routes=${extRoutes} errors=${errList}`
  );
}

function hasUrlCredentialsOrSecretQuery(rawUrl, secretValues = []) {
  if (typeof rawUrl !== 'string' || !rawUrl.trim()) return true;
  let u;
  try {
    u = new URL(rawUrl);
  } catch (_) {
    return true;
  }
  if (u.username !== '' || u.password !== '') return true;
  for (const [k] of u.searchParams.entries()) {
    const lk = k.toLowerCase();
    if (lk === 'token' || lk === 'apikey' || lk === 'api_key' || lk === 'password' || lk === 'session') {
      return true;
    }
  }
  for (const sec of secretValues) {
    if (typeof sec === 'string' && sec.length > 0 && rawUrl.includes(sec)) {
      return true;
    }
  }
  return false;
}

function assertSafeBlobImageSrc(rawSrc, base) {
  assert.equal(typeof rawSrc, 'string', 'reader page img src must be a string');
  assert.ok(rawSrc.startsWith(`blob:${base}/`), 'reader page img src must be a same-origin blob URL');
  assert.ok(!hasUrlCredentialsOrSecretQuery(rawSrc), 'reader page img src must not contain credentials');
}

function readReaderConfigFromStdin(rawInput = null, env = process.env) {
  const rawStdin = rawInput !== null ? String(rawInput).trim() : readFileSync(0, 'utf8').trim();
  assert.ok(rawStdin.length > 0, 'stdin JSON config required');
  const parsed = JSON.parse(rawStdin);
  assert.ok(parsed && typeof parsed === 'object' && !Array.isArray(parsed), 'stdin config must be an object');
  const base = parseLoopbackBase(parsed.base);
  const cookieName = typeof parsed.cookieName === 'string' ? parsed.cookieName.trim() : 'monarr_session';
  assert.equal(cookieName, 'monarr_session', 'cookieName must be monarr_session');
  const cookieValue = typeof parsed.cookieValue === 'string' ? parsed.cookieValue.trim() : '';
  assert.ok(cookieValue.length > 0, 'cookieValue required');
  const comicTitle =
    typeof parsed.comicTitle === 'string' && parsed.comicTitle.trim().length > 0
      ? parsed.comicTitle.trim()
      : DEFAULT_COMIC_TITLE;
  const mangaTitle =
    typeof parsed.mangaTitle === 'string' && parsed.mangaTitle.trim().length > 0
      ? parsed.mangaTitle.trim()
      : DEFAULT_MANGA_TITLE;
  const expectedPages =
    Number.isInteger(parsed.expectedPages) && parsed.expectedPages >= 2
      ? parsed.expectedPages
      : DEFAULT_EXPECTED_PAGES;
  const assets = loadOverrideAssets((env && env.MONARR_TEST_ASSETS) || '');
  return { base, cookieName, cookieValue, comicTitle, mangaTitle, expectedPages, assets };
}

async function installReaderRoutesAndCookies(context, page, base, cookieName, cookieValue, assets, errors, debugState) {
  const baseUrl = new URL(base);
  const cookieDomain = baseUrl.hostname === '[::1]' ? '::1' : baseUrl.hostname;
  await context.addCookies([
    {
      name: cookieName,
      value: cookieValue,
      domain: cookieDomain,
      path: '/',
      httpOnly: true,
      sameSite: 'Lax',
    },
  ]);

  await page.route('**/*', async route => {
    const req = route.request();
    const reqUrl = req.url();
    if (hasUrlCredentialsOrSecretQuery(reqUrl, [cookieValue])) {
      errors.push('credential_url');
      return route.abort();
    }
    const decision = evaluateRouteRequest(
      reqUrl,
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
    const mutCheck = evaluateMutationRequestHeaders(req.method(), reqUrl, base, reqHeaders);
    if (mutCheck.errors.length > 0) {
      errors.push(...mutCheck.errors);
    }
    if (assets && Object.prototype.hasOwnProperty.call(assets, decision.pathname)) {
      const hit = assets[decision.pathname];
      return route.fulfill({
        status: 200,
        contentType: hit.contentType,
        // The parts loaded later are refused without the tag they expect.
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
      const p = classifyReaderPath(u.pathname);
      const method = sanitizeHttpMethod(resp.request().method());
      debugState.lastHttpStatus = status;
      debugState.lastHttpPath = p;
      debugState.lastHttpMethod = method;
      if (p === 'asset' && /reader/i.test(u.pathname) && status === 200) {
        debugState.sawLazyReaderJs = true;
      }
      if (status >= 400 && debugState.httpFailures.length < 5) {
        debugState.httpFailures.push(`${method}:${status}@${p}`);
      }
    } catch (_) {}
  });
}

function makeWaitReaderResponse(page, base, pathLabel, method) {
  const expectedMethod = sanitizeHttpMethod(method);
  const promise = page.waitForResponse(resp => {
    try {
      const u = new URL(resp.url());
      return (
        u.origin === base &&
        classifyReaderPath(u.pathname) === pathLabel &&
        sanitizeHttpMethod(resp.request().method()) === expectedMethod
      );
    } catch (_) {
      return false;
    }
  });
  promise.catch(() => {});
  return promise;
}

async function waitForDecodedPage(page, readerDialog, base, expectedPage, totalPages) {
  const expectedCounter = `Page ${expectedPage} of ${totalPages}`;
  await page.waitForFunction(
    ({ counterText, pageNum, total }) => {
      const dlg = document.querySelector('dialog[aria-label="Comic and manga reader"]');
      if (!dlg || !dlg.open) return false;
      const img = dlg.querySelector('img');
      const progress = dlg.querySelector('progress');
      const counter = dlg.querySelector('.modal-foot span');
      return Boolean(
        img &&
          !img.hidden &&
          img.complete &&
          img.naturalWidth > 0 &&
          img.naturalHeight > 0 &&
          img.alt === `Page ${pageNum} of ${total}` &&
          counter &&
          counter.textContent === counterText &&
          progress &&
          progress.max === total &&
          progress.value === pageNum
      );
    },
    { counterText: expectedCounter, pageNum: expectedPage, total: totalPages },
    { timeout: 15000 }
  );
  const imgSrc = await readerDialog.locator('img').getAttribute('src');
  assertSafeBlobImageSrc(imgSrc, base);
  return imgSrc;
}

async function closeReaderWithEscape(page, readerDialog) {
  const closeBtn = readerDialog.getByRole('button', { name: 'Close reader' });
  await closeBtn.focus();
  await page.keyboard.press('Escape');
  await readerDialog.waitFor({ state: 'detached' });
  assert.equal(
    await page.locator('dialog[aria-label="Comic and manga reader"]').count(),
    0,
    'reader dialog must be removed after Escape'
  );
}

async function runReaderVerification() {
  const cfg = readReaderConfigFromStdin();
  const { base, cookieName, cookieValue, comicTitle, mangaTitle, expectedPages, assets } = cfg;
  const errors = [];
  const debugState = {
    lastHttpStatus: 0,
    lastHttpPath: 'none',
    lastHttpMethod: 'NONE',
    httpFailures: [],
    externalRoutes: Object.create(null),
    currentPhase: 'launch_browser',
    sawLazyReaderJs: false,
  };
  let stage = 'launch_browser';
  const setStage = nextStage => {
    stage = sanitizeReaderPhase(nextStage);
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
    page.setDefaultTimeout(15000);
    page.on('pageerror', err => errors.push(`pageerror:${err && err.name ? err.name : 'Error'}`));

    setStage('install_isolation');
    await installReaderRoutesAndCookies(
      context,
      page,
      base,
      cookieName,
      cookieValue,
      assets,
      errors,
      debugState
    );

    setStage('open_library');
    await page.goto(`${base}/library/all`);
    // Reading straight from the shelf needs the cards that carry buttons.
    await page.getByRole('button', { name: 'Details', exact: true }).click();
    const comicCard = page.locator('.poster-card', { hasText: comicTitle });
    await comicCard.waitFor({ state: 'visible' });
    const comicReadBtn = comicCard.locator('button[data-read]', { hasText: 'Read' });
    await comicReadBtn.waitFor({ state: 'visible' });

    const mangaCard = page.locator('.poster-card', { hasText: mangaTitle });
    await mangaCard.waitFor({ state: 'visible' });
    const mangaReadBtn = mangaCard.locator('button[data-read]', { hasText: 'Read' });
    await mangaReadBtn.waitFor({ state: 'visible' });

    // 1. Comic CBZ: open via Read button, verify lazy reader.js, decode page 1, Next -> page 2, Escape cleanup, reopen at page 2.
    setStage('open_comic_reader');
    const comicProgress1Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await comicReadBtn.click();
    const readerDialog = page.locator('dialog[aria-label="Comic and manga reader"]');
    await readerDialog.waitFor({ state: 'visible' });

    setStage('comic_decode_page1');
    const comicPage1Src = await waitForDecodedPage(page, readerDialog, base, 1, expectedPages);
    const comicProgress1Resp = await comicProgress1Promise;
    assert.equal(comicProgress1Resp.status(), 200, 'comic page 1 progress save failed');
    assert.equal(debugState.sawLazyReaderJs, true, 'lazy reader.js asset must load on Read click');

    setStage('comic_next_page2');
    const comicProgress2Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await readerDialog.getByRole('button', { name: 'Next page' }).click();
    const comicPage2Src = await waitForDecodedPage(page, readerDialog, base, 2, expectedPages);
    assert.notEqual(comicPage2Src, comicPage1Src, 'comic page 2 must decode a new blob image');
    const comicProgress2Resp = await comicProgress2Promise;
    assert.equal(comicProgress2Resp.status(), 200, 'comic page 2 progress save failed');

    setStage('comic_escape_cleanup');
    await closeReaderWithEscape(page, readerDialog);

    setStage('comic_reopen_progress');
    const comicReopenProgressPromise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await comicReadBtn.click();
    await readerDialog.waitFor({ state: 'visible' });
    await waitForDecodedPage(page, readerDialog, base, 2, expectedPages);
    const comicReopenResp = await comicReopenProgressPromise;
    assert.equal(comicReopenResp.status(), 200, 'comic reopen progress save failed');
    await readerDialog.getByText('Saved on page 2').waitFor();
    const restartSave = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await readerDialog.getByRole('button', { name: 'Start over at page 1' }).click();
    await waitForDecodedPage(page, readerDialog, base, 1, expectedPages);
    assert.equal((await restartSave).status(), 200, 'explicit restart must save page 1');
    await closeReaderWithEscape(page, readerDialog);

    // 2. Two-language Manga CBZ: open via Read button, decode lang 1 page 1, Next -> page 2, switch to lang 2, Escape cleanup, reopen both.
    setStage('open_manga_reader');
    const mangaLang1P1Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await mangaReadBtn.click();
    await readerDialog.waitFor({ state: 'visible' });

    const picker = readerDialog.getByRole('combobox', { name: 'Select book' });
    await picker.waitFor({ state: 'visible' });
    const optionCount = await picker.locator('option').count();
    assert.equal(optionCount, 2, 'two-language manga must expose 2 CBZ options in Select book');
    const lang1Val = await picker.locator('option').nth(0).getAttribute('value');
    const lang2Val = await picker.locator('option').nth(1).getAttribute('value');
    assert.ok(lang1Val && lang2Val && lang1Val !== lang2Val, 'manga options must have distinct media_file_ids');

    setStage('manga_decode_lang1');
    await waitForDecodedPage(page, readerDialog, base, 1, expectedPages);
    assert.equal((await mangaLang1P1Promise).status(), 200, 'manga lang1 page 1 progress save failed');

    // The language file picker used to push Close outside the dialog.
    const originalSize = page.viewportSize();
    for (const width of [320,390]) {
      await page.setViewportSize({width,height:844});
      const accessible = await readerDialog.evaluate(dialog => {
        const bounds = dialog.getBoundingClientRect();
        // Start over stays mounted but hidden on page one.
        const controls = [
          dialog.querySelector('.modal-head select[aria-label="Select book"]'),
          dialog.querySelector('.modal-head button[aria-label="Close reader"]'),
        ];
        return controls.every(control => {
          if (!control || control.hidden || control.disabled) return false;
          const rect = control.getBoundingClientRect();
          const hit = document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2);
          return rect.width > 0 && rect.left >= bounds.left && rect.right <= bounds.right &&
            rect.right <= innerWidth && hit && control.contains(hit);
        });
      });
      assert.ok(accessible, `book picker or Close is obstructed at ${width}px`);
    }
    await page.setViewportSize(originalSize);

    setStage('manga_next_page2');
    const mangaLang1P2Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await readerDialog.getByRole('button', { name: 'Next page' }).click();
    await waitForDecodedPage(page, readerDialog, base, 2, expectedPages);
    assert.equal((await mangaLang1P2Promise).status(), 200, 'manga lang1 page 2 progress save failed');

    setStage('manga_switch_lang2');
    const mangaLang2P1Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await picker.selectOption(lang2Val);
    await waitForDecodedPage(page, readerDialog, base, 1, expectedPages);
    assert.equal((await mangaLang2P1Promise).status(), 200, 'manga lang2 page 1 progress save failed');

    setStage('manga_escape_cleanup');
    await closeReaderWithEscape(page, readerDialog);

    setStage('manga_reopen_progress');
    const mangaReopenLang1Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await mangaReadBtn.click();
    await readerDialog.waitFor({ state: 'visible' });
    await picker.waitFor({ state: 'visible' });
    await waitForDecodedPage(page, readerDialog, base, 2, expectedPages);
    assert.equal((await mangaReopenLang1Promise).status(), 200, 'manga lang1 reopen progress save failed');

    const mangaReopenLang2Promise = makeWaitReaderResponse(page, base, 'media_reader_progress', 'POST');
    await picker.selectOption(lang2Val);
    await waitForDecodedPage(page, readerDialog, base, 1, expectedPages);
    assert.equal((await mangaReopenLang2Promise).status(), 200, 'manga lang2 reopen progress save failed');
    await closeReaderWithEscape(page, readerDialog);

    assert.deepEqual(errors, []);
    setStage('done');
    console.log(
      `PASS verify_reader_ui phase=done assets_override=${Boolean(assets)} ` +
      `comic_pages=${expectedPages} manga_files=${optionCount}`
    );
  } catch (err) {
    console.error(formatReaderFailureLine({ stage, err, debugState, errors }));
    process.exitCode = 1;
  } finally {
    clearTimeout(timeoutGuard);
    if (context) await context.close().catch(() => {});
    await browser.close().catch(() => {});
  }
}

function runReaderSelfTest() {
  assert.ok(HEADLESS_CHROME_ARGS.includes('--use-mock-keychain'));
  assert.ok(HEADLESS_CHROME_ARGS.includes('--password-store=basic'));
  assert.equal(parseLoopbackBase('http://127.0.0.1:8080'), 'http://127.0.0.1:8080');
  assert.throws(() => parseLoopbackBase('http://localhost:8080'));
  assert.throws(() => parseLoopbackBase('https://127.0.0.1:8080'));

  assert.equal(classifyReaderPath('/media/reader/items/mf-1/manifest'), 'media_reader_manifest');
  assert.equal(classifyReaderPath('/media/reader/items/mf-1/pages/2'), 'media_reader_page');
  assert.equal(classifyReaderPath('/media/reader/items/mf-1/progress'), 'media_reader_progress');
  assert.equal(sanitizeReaderPhase('comic_next_page2'), 'comic_next_page2');
  assert.equal(sanitizeReaderPhase('http://127.0.0.1:8080/secret'), 'unknown');

  assert.equal(hasUrlCredentialsOrSecretQuery('http://127.0.0.1:8080/library/all', ['sess-1']), false);
  assert.equal(hasUrlCredentialsOrSecretQuery('http://user:pass@127.0.0.1:8080/library/all'), true);
  assert.equal(hasUrlCredentialsOrSecretQuery('http://127.0.0.1:8080/api?token=abc'), true);
  assert.equal(hasUrlCredentialsOrSecretQuery('http://127.0.0.1:8080/api?s=sess-1', ['sess-1']), true);

  assertSafeBlobImageSrc('blob:http://127.0.0.1:8080/11111111-2222-3333-4444-555555555555', 'http://127.0.0.1:8080');
  assert.throws(() => assertSafeBlobImageSrc('https://evil.example.com/page.png', 'http://127.0.0.1:8080'));
  assert.throws(() => assertSafeBlobImageSrc('http://user:pass@127.0.0.1:8080/page.png', 'http://127.0.0.1:8080'));

  const parsedCfg = readReaderConfigFromStdin(
    JSON.stringify({
      base: 'http://127.0.0.1:18080/',
      cookieName: 'monarr_session',
      cookieValue: 'ephemeral-session-value',
    }),
    {}
  );
  assert.equal(parsedCfg.base, 'http://127.0.0.1:18080');
  assert.equal(parsedCfg.cookieName, 'monarr_session');
  assert.equal(parsedCfg.cookieValue, 'ephemeral-session-value');
  assert.equal(parsedCfg.comicTitle, DEFAULT_COMIC_TITLE);
  assert.equal(parsedCfg.mangaTitle, DEFAULT_MANGA_TITLE);
  assert.equal(parsedCfg.expectedPages, DEFAULT_EXPECTED_PAGES);

  assert.throws(() => readReaderConfigFromStdin(JSON.stringify({ base: 'http://127.0.0.1:18080', cookieValue: '' }), {}));
  assert.throws(() => readReaderConfigFromStdin(JSON.stringify({ base: 'https://127.0.0.1:18080', cookieValue: 'abc' }), {}));

  const failLine = formatReaderFailureLine({
    stage: 'comic_next_page2',
    err: new Error('secret-cookie-value http://127.0.0.1:8080 <div>dom</div>'),
    debugState: {
      lastHttpStatus: 401,
      lastHttpPath: 'media_reader_progress',
      lastHttpMethod: 'POST',
      httpFailures: ['POST:401@media_reader_progress'],
      externalRoutes: Object.create(null),
    },
    errors: ['external_route'],
  });
  assert.ok(failLine.includes('FAIL verify_reader_ui phase=comic_next_page2'));
  assert.ok(failLine.includes('http=401@media_reader_progress'));
  assert.ok(!failLine.includes('secret-cookie-value'));
  assert.ok(!failLine.includes('http://'));
  assert.ok(!failLine.includes('<div>'));

  console.log('PASS verify_reader_ui_self_test');
}

module.exports = {
  ALLOWED_READER_PHASES,
  assertSafeBlobImageSrc,
  classifyReaderPath,
  formatReaderFailureLine,
  hasUrlCredentialsOrSecretQuery,
  readReaderConfigFromStdin,
  runReaderSelfTest,
  runReaderVerification,
  sanitizeReaderPhase,
};

if (require.main === module) {
  if (process.argv.includes('--self-test')) {
    runReaderSelfTest();
  } else {
    runReaderVerification();
  }
}
