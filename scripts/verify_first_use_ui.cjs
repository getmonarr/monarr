// Optional, read-only survey of the disposable profile. No control values are logged.
// Requires the full UI with Subtitles, playwright-core and a local CHROME_BIN.
// python3 scripts/verify_catalog_ui.py --first-use --binary /path/to/monarr
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

// Read canonical destinations, not aliases accepted by from_location.
const state = fs.readFileSync(path.join(__dirname, '../crates/monarr-ui/src/state.rs'), 'utf8');
const router = state.split('pub fn to_path(&self)')[1].split('pub fn from_location(')[0];
const routes = [...new Set([...router.matchAll(/=>\s*"(\/[a-z0-9/-]+)"/g)].map(m => m[1]))];
assert.ok(routes.length >= 35, 'Check route discovery against Route::to_path');
const profiles = ['Quality profiles', 'Subtitles', 'File naming', 'Release rules', 'Custom formats', 'Import lists'];
const desktop = { width: 1366, height: 900 };
const phone = { width: 390, height: 844 };
const shots = process.env.MONARR_SHOT_DIR;
const slug = name => name.toLowerCase().replace(/^\/|\/$/g, '').replace(/[ /]+/g, '-');

// Include navigation and controls farther down the page. A closed disclosure
// counts once. An off-screen tab in a scrolling strip still counts as a choice.
function measure() {
  const selector = 'button,a[href],summary,select,input,textarea,[role=button],[role=tab],[contenteditable=true]';
  const boxes = Array.from(document.querySelectorAll(selector))
    .filter(el => el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }))
    .map(el => el.getBoundingClientRect()).filter(r => r.width > 0 && r.height > 0);
  return {
    controls: boxes.length,
    outside: boxes.filter(r => r.left < -2 || r.right > innerWidth + 2).length,
    height: Math.max(innerHeight, document.body.scrollHeight,
      document.querySelector('main, .auth-gate')?.scrollHeight || 0),
    overflow: Math.max(0, document.documentElement.scrollWidth - innerWidth),
  };
}

function discoverTextIsClear() {
  const heading = document.querySelector('main .request-search .workspace-heading');
  if (!heading) return false;
  // Earlier builds have one admin action. Check whichever actions are displayed.
  const buttons = Array.from(heading.querySelectorAll('button'))
    .filter(button => button.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }))
    .map(button => button.getBoundingClientRect()).filter(r => r.width && r.height);
  if (!buttons.length) return false;
  return ['.workspace-title', '.workspace-description'].every(selector => {
    const text = heading.querySelector(selector);
    if (!text) return false;
    // Text can paint outside a zero-width grid cell. Measure its wrapped lines.
    const range = document.createRange();
    range.selectNodeContents(text);
    const lines = [...range.getClientRects()].filter(r => r.width && r.height);
    return lines.length > 0 && lines.every(line => buttons.every(button =>
      line.right <= button.left || line.left >= button.right ||
      line.bottom <= button.top || line.top >= button.bottom));
  });
}

runWithBrowserSession(async ({ page, base, errors }) => {
  const rows = [];
  // Only print the static route or preference label. The shared failure
  // reporter hides unrecognized phases and URLs to protect credentials.
  const opening = name => console.log('Opening ' + name);
  let failed = 0;
  page.on('response', r => {
    if (r.status() >= 400 && new URL(r.url()).origin === base) failed++;
  });
  const capture = async name => {
    for (const viewport of [desktop, phone]) {
      await page.setViewportSize(viewport);
      // Use the same sampling window at both widths, including on earlier builds.
      await page.waitForTimeout(160);
      // Some Live TV pages must check several lists before offering setup.
      // Measure the settled screen even if the server responds slowly.
      if (name.startsWith('/ops/livetv')) {
        await page.locator('main .lt-spinner:visible').first().waitFor({ state: 'hidden' });
      }
      const row = { page: name, width: viewport.width, ...await page.evaluate(measure) };
      assert.ok(row.controls, 'No controls rendered');
      rows.push(row);
      console.log(JSON.stringify(row));
      if (shots) {
        const file = slug(name) + '-' + viewport.width + '.png';
        await page.screenshot({ path: path.join(shots, file), animations: 'disabled' });
        assert.deepEqual({ page: name, width: viewport.width, ...await page.evaluate(measure) }, row,
          'Page changed during capture. Check the loading state for ' + name);
      }
      if (name === '/requests') {
        assert.ok(await page.evaluate(discoverTextIsClear),
          `Discover heading and introduction must be clear of admin buttons at ${viewport.width}px`);
      }
    }
    await page.setViewportSize(desktop);
  };

  opening('Sign in');
  await page.setViewportSize(desktop);
  await page.emulateMedia({ reducedMotion: 'reduce' });
  // Omit the fixture's bearer token just for the first session check.
  await page.route(base + '/api/v1/auth/me', route => {
    const headers = route.request().headers();
    delete headers.authorization;
    return route.fallback({ headers });
  }, { times: 1 });
  await page.goto(base + '/overview');
  await page.locator('.auth-gate input').first().waitFor();
  await capture('Sign in');

  for (const route of routes) {
    opening(route);
    await page.goto(base + route, { waitUntil: 'domcontentloaded' });
    await page.locator('main').first().waitFor();
    await page.waitForTimeout(500);
    assert.equal(new URL(page.url()).pathname, route);
    // The empty state adds two actions after the client list arrives. On a
    // busy machine the first render can still show the loading placeholder.
    if (route === '/pipeline/transfers') {
      await page.locator('main').getByText('Your queue is empty', { exact: true }).waitFor();
    }
    await capture(route);
    if (route !== '/settings/profiles') continue;
    for (const title of profiles) {
      opening(title);
      const tab = page.locator('main :is(button,[role=tab],a):visible')
        .filter({ hasText: new RegExp('^' + title + '$', 'i') }).first();
      if (await tab.count()) await tab.click();
      else await page.locator('main select:visible')
        .filter({ has: page.locator('option').filter({ hasText: title }) }).first()
        .selectOption({ label: title });
      await page.waitForTimeout(300);
      await capture(title);
    }
  }
  if (shots) fs.writeFileSync(path.join(shots, 'first-use.json'), JSON.stringify(rows, null, 2) + '\n');
  // Counts are observations, not thresholds. A warning or an accessible action
  // can be more important than minimizing the number of visible buttons.
  assert.equal(failed, 0, 'Unexpected HTTP errors');
  assert.deepEqual(errors, []);
  console.log('PASS first use · ' + routes.length + ' routes, sign-in and ' + profiles.length + ' preferences at both widths');
}, { timeoutMs: 450000, includeMapAndSwarm: true });
