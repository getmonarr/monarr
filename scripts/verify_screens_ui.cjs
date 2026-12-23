// python3 scripts/verify_catalog_ui.py --screens --binary /path/to/monarr [--assets /path/to/dist]
'use strict';
const assert = require('node:assert/strict');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

runWithBrowserSession(async ({ page, base, errors }) => {
  const socket = base.replace(/^http:/, 'ws:') + '/ws/events?ticket=fixture';
  await page.routeWebSocket(socket, () => {});
  // Only the seeding rule may be saved, and only here.
  const saved = [];
  let rule = {
    id: 'rule-1', tracker_domain: 'tracker.example', display_name: 'Example', tracker_tag: null,
    min_seed_hours: 72, min_ratio: 1, max_ratio: null, max_seed_days: null, max_inactive_days: null,
    enforce_hnr: true, protect_bonus_points: true, delete_policy: 'safe_hardlink', priority: 10,
    enabled: true, updated_at: '2026-12-04T00:00:00Z',
  };
  await page.route(base + '/**', async route => {
    const request = route.request();
    if (request.method() === 'GET') return route.fallback();
    if (request.url() === base + '/api/v1/auth/ws-ticket' && request.method() === 'POST') {
      return route.fulfill({ json: { ticket: 'fixture' } });
    }
    if (request.url() === base + '/api/v1/guardian/rules/tracker' && request.method() === 'POST') {
      const body = request.postDataJSON();
      saved.push(body);
      rule = { ...rule, ...body, updated_at: '2026-12-23T00:00:00Z' };
      return route.fulfill({ json: rule });
    }
    errors.push('unexpected_mutation');
    return route.abort();
  });
  const mock = (at, data) => page.route(base + '/api/v1/' + at, route =>
    route.request().method() === 'GET' ? route.fulfill({ json: data() }) : route.fallback());
  await mock('modules', () => ({ modules: ['guardian', 'media-tv', 'media-movies', 'bt-external']
    .map(id => ({ id, compiled: true, enabled: true, state: 'running' })) }));

  await mock('tv-alerts', () => ({ alerts: [] }));

  // One poster and a sheet of small ones, served by the test itself.
  const picture = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 3"/>';
  for (const at of ['/assets/test-poster.svg', '/assets/test-sheet.svg']) {
    await page.route(base + at, route => route.fulfill({ contentType: 'image/svg+xml', body: picture }));
  }
  const show = (id, title, files, episodes, status, created) => ({
    id, title, kind: 'tv', year: 2024, status, monitored: true, created_at: created,
    metadata_json: { episode_count: episodes, episode_file_count: files, poster_url: '/assets/test-poster.svg' },
  });
  const items = [
    show('a', 'Glass Harbor', 10, 10, 'available', '2026-01-01T00:00:00Z'),
    show('b', 'Night Ferry', 8, 10, 'partial', '2026-12-01T00:00:00Z'),
    show('c', 'Winter Crossing', 0, 6, 'wanted', '2026-06-01T00:00:00Z'),
    show('d', 'Tide Pools', 4, 4, 'available', '2026-05-01T00:00:00Z'),
  ];
  await mock('library', () => ({ items, total: items.length, tv_tags: [], movie_tags: [] }));
  await mock('transfers/wall', () => ({
    titles: items.map(({ id, title, kind }) => ({ id, title, kind, poster_url: '/assets/test-poster.svg' })),
    sheet: { url: '/assets/test-sheet.svg', columns: 4 },
    transfers: [{ info_hash: 'd'.repeat(40), title: 3, state: 'downloading', stalled: true, progress: 0.4,
      total_bytes: 1e9, added_at: 1 }],
  }));

  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/library/all');
  const frames = page.locator('.title-frame');
  await frames.nth(3).waitFor();
  assert.deepEqual((await frames.allInnerTexts()).map(t => t.replace(/\s+/g, ' ').trim()), [
    'Glass Harbor 2024 · All here', 'Night Ferry 2024 · 8 of 10 episodes',
    'Tide Pools 2024 · A transfer stopped', 'Winter Crossing 2024 · Looking for it',
  ]);
  await page.getByRole('heading', { name: '4 titles. 2 complete, 1 filling in, 1 not here.' }).waitFor();
  console.log('PASS Library wall says what is here in words and in its headline');

  // Far away the posters shrink to tiles, and the focused one still names itself.
  const slider = page.getByRole('slider', { name: /^Distance/ });
  const width = () => frames.first().evaluate(el => el.getBoundingClientRect().width);
  const before = await width();
  await slider.focus();
  await page.keyboard.press('Home');
  await page.waitForFunction(was => document.querySelector('.title-frame').getBoundingClientRect().width < was, before);
  await page.locator('.title-frame .tile').first().waitFor();
  assert.ok(await width() < 64);
  await frames.nth(1).focus();
  await frames.nth(1).getByText('Night Ferry').waitFor({ state: 'visible' });
  assert.equal(await frames.first().getByText('Glass Harbor').isVisible(), false);
  await page.reload();
  await frames.first().waitFor();
  assert.ok(await width() < 64, 'The chosen distance must survive a reload');
  await slider.focus();
  await page.keyboard.press('End');
  await page.waitForFunction(() => document.querySelector('.title-frame').getBoundingClientRect().width > 200);
  console.log('PASS Library distance by keyboard, names on focus and a remembered choice');

  const here = page.getByRole('combobox', { name: 'How much is here' });
  await here.selectOption({ label: 'Filling in' });
  await page.getByText('1 of 4 titles').waitFor();
  assert.equal(await frames.count(), 1);
  await page.getByRole('button', { name: 'Clear filters' }).click();
  await frames.nth(3).waitFor();
  await page.getByRole('combobox', { name: /sort/i }).selectOption({ label: 'Newest first' });
  await page.waitForFunction(() => document.querySelector('.title-frame strong').textContent === 'Night Ferry');
  // Choosing several needs checkboxes, then the wall comes back.
  await page.getByRole('button', { name: 'Mass Edit' }).click();
  assert.equal(await page.locator('.poster-card').count(), 4);
  await page.getByRole('button', { name: 'Done editing' }).click();
  await frames.nth(3).waitFor();
  assert.deepEqual(errors, []);
  console.log('PASS Library availability filter, newest first and mass edit');

  await page.setViewportSize({ width: 390, height: 844 });
  const filters = page.getByRole('button', { name: 'Filters', exact: true });
  assert.equal(await filters.getAttribute('aria-expanded'), 'false');
  assert.equal(await here.isVisible(), false);
  assert.ok(await frames.first().evaluate(el => el.getBoundingClientRect().top < innerHeight));
  await filters.click();
  await here.waitFor({ state: 'visible' });
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  console.log('PASS Library phone filters behind one button');

  // The rule is set by moving a line. Nothing is saved until it is asked for.
  const entry = (n, hours, ratio) => ({
    info_hash: String(n).repeat(40), name: 'Example.' + n, tracker_domain: 'tracker.example',
    seed_time_hours: hours, ratio, classification: 'protected_hn_r', recommended_action: 'keep_hnr',
    reason: 'example', shared_hardlinks: 1, missing_files: 0, tags: [],
  });
  const entries = [entry(1, 10, 0.1), entry(2, 60, 0.1), entry(3, 60, 2), entry(4, 100, 0), entry(5, 900, 0)];
  await mock('guardian/audit', () => ({
    generated_at: '2026-12-23T00:00:00Z', hydration_degraded: false, total_transfers: entries.length, entries,
  }));
  await mock('guardian/rules', () => ({ tracker_rules: [rule], share_limit_rules: [], automation_rules: [] }));
  await mock('guardian/history', () => ({ entries: [] }));
  await mock('guardian/orphans?limit=500', () => ({ items: [], total: 0 }));
  await mock('guardian/btn-account', () => ({ account: null }));
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/ops/guardian');
  const chart = page.getByRole('region', { name: 'How long to keep sharing' });
  const hours = chart.getByRole('spinbutton', { name: 'Least hours to share' });
  const told = chart.getByRole('status');
  const save = chart.getByRole('button', { name: 'Save rule' });
  await told.getByText('2 still owe time.').waitFor();
  assert.equal(await hours.inputValue(), '72');
  assert.equal(await save.isVisible(), false);
  const line = chart.getByRole('slider', { name: 'Least time to share' });
  await line.focus();
  await page.keyboard.press('ArrowRight');
  assert.equal(await hours.inputValue(), '84');
  assert.equal(await line.getAttribute('aria-valuetext'), '3 days 12 hours');
  await chart.getByRole('button', { name: 'Put it back' }).click();
  assert.equal(await hours.inputValue(), '72');
  assert.deepEqual(saved, []);
  const across = selector => chart.locator(selector).evaluateAll(all =>
    all.map(el => Math.round(el.getBoundingClientRect().left)));
  const posters = await across('.rule-dots i');
  assert.equal(posters.length, entries.length);
  assert.equal(new Set(posters).size, 4, 'posters stand where their time puts them: ' + posters);
  const names = await across('.rule-ticks span');
  assert.ok(names.length > 1 && names.every((x, n) => !n || x > names[n - 1]), 'time labels in order: ' + names);
  console.log('PASS seeding rule preview by keyboard, with nothing saved');

  // Asking for more is saved at once. Asking for less has to be confirmed.
  await hours.fill('120');
  await hours.press('Enter');
  await told.getByText('1 more than today would be held.').waitFor();
  await save.click();
  await told.getByText('3 still owe time.').waitFor();
  assert.equal(saved.length, 1);
  assert.equal(saved[0].min_seed_hours, 120);
  assert.equal(saved[0].delete_policy, 'safe_hardlink');
  assert.equal(await save.isVisible(), false);
  await hours.fill('24');
  await hours.press('Enter');
  await told.getByText('2 fewer than today would be held.').waitFor();
  await save.click();
  const confirm = page.locator('.confirm-layer');
  await confirm.getByText('Share for less time?').waitFor();
  assert.equal(saved.length, 1);
  const submit = confirm.getByRole('button', { name: 'Save rule' });
  assert.ok(await submit.isDisabled());
  await confirm.getByRole('button', { name: 'Cancel' }).click();
  assert.equal(saved.length, 1);
  assert.equal(await hours.inputValue(), '24');
  await save.click();
  await confirm.getByRole('checkbox').check();
  await submit.click();
  await told.getByText('1 still owes time.').waitFor();
  assert.equal(saved.length, 2);
  assert.equal(saved[1].min_seed_hours, 24);
  await page.setViewportSize({ width: 390, height: 844 });
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  assert.deepEqual(errors, []);
  console.log('PASS seeding rule saves more protection at once and confirms less');

  // Each release is its poster with the part and the time under its name.
  const now = new Date();
  const day = offset => {
    const d = new Date(now.getFullYear(), now.getMonth(), 15 + offset, 12);
    return d.toISOString();
  };
  await page.route(base + '/api/v1/calendar?*', route => route.fulfill({ json: { items: [
    { id: 'x1', catalog_item_id: 'a', title: 'Glass Harbor', kind: 'tv', season: 2, episode: 4, has_file: true,
      monitored: true, in_library: true, date: day(0), poster_url: '/assets/test-poster.svg' },
  ] } }));
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/library/schedule');
  const pill = page.locator('.cal-pill', { hasText: 'Glass Harbor' });
  await pill.waitFor();
  assert.equal(await pill.locator('.still:not(.ghost) img').count(), 1);
  await page.getByRole('heading', { name: /\. 1 here\.$/ }).waitFor();
  await page.getByRole('button', { name: 'Agenda', exact: true }).click();
  await page.locator('.cal-pill').waitFor({ state: 'detached' });
  assert.deepEqual(errors, []);
  console.log('PASS Calendar posters, headline and views');
});
