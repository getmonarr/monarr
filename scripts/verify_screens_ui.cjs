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

  // Seeding protection explains its purpose, shows live posture, edits inline, and confirms weaker rules.
  const entry = (n, hours, ratio) => ({
    info_hash: String(n).repeat(40), name: 'Example.' + n, tracker_domain: 'tracker.example',
    seed_time_hours: hours, ratio, classification: 'protected_hn_r', recommended_action: 'keep_hnr',
    reason: 'example', shared_hardlinks: 1, missing_files: 0, tags: [],
  });
  const entries = [entry(1, 10, 0.1), entry(2, 60, 0.1), entry(3, 60, 2), entry(4, 100, 0), entry(5, 900, 0)];
  await mock('guardian/audit', () => ({
    generated_at: '2026-12-23T00:00:00Z', hydration_degraded: false, hnr_enforced: true,
    dry_run_default: true, auto_prune_enabled: false, total_transfers: entries.length,
    protected_hnr_count: 5, entries,
  }));
  await mock('guardian/rules', () => ({
    tracker_rules: [rule],
    share_limit_rules: [],
    automation_rules: [{
      id: 'auto-1', name: 'tag_nohardlinks', rule_kind: 'no_hardlinks', enabled: true, priority: 10,
      matcher: { categories: ['tv-sonarr'], exclude_categories: [], exclude_tags: [] },
      action: { add_tag: 'noHL', remove_tag_when_unmatched: true, set_category: null },
      updated_at: '2026-12-04T00:00:00Z',
    }],
  }));
  await mock('guardian/history', () => ({ entries: [] }));
  await mock('guardian/orphans?limit=500', () => ({ items: [], total: 0 }));
  await mock('guardian/btn-account', () => ({ account: null }));
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/ops/guardian');

  // Purpose copy, live posture strip, and unified tracker rule card.
  await page.getByText('Protects private-tracker seeding obligations, bonus-point permaseeds, and shared library hardlinks').waitFor();
  await page.locator('.guard-posture').getByText('HnR protection active').waitFor();
  await page.locator('.guard-posture').getByText('Manual approval only').waitFor();
  await page.locator('.guard-posture').getByText('Preview by default').waitFor();
  const card = page.locator('.guard-rule-card', { hasText: 'tracker.example' });
  await card.getByText(/3 days \(72h\) or ratio ≥ 1\.00/).waitFor();
  await card.getByText('Keep seeding (Permaseed)').waitFor();
  await card.getByText('2 under minimum · 3 met minimum (kept by Permaseed)').waitFor();

  // Inline edit opens live impact preview + 6-bucket distribution with zero CSP errors.
  await card.getByRole('button', { name: 'Edit' }).click();
  const editor = card.getByRole('region', { name: 'Edit tracker protection rule' });
  const hours = editor.getByRole('spinbutton', { name: 'Minimum seed hours' });
  const told = editor.getByRole('status');
  const save = editor.getByRole('button', { name: 'Save Changes' });
  await told.getByText('2 still under minimum.').waitFor();
  assert.equal(await hours.inputValue(), '72');
  assert.equal(await save.isVisible(), true);
  assert.equal(await save.isDisabled(), true);
  assert.equal(await editor.locator('.guard-bucket').count(), 6);
  const barHeights = await editor.locator('.guard-bucket-bar').evaluateAll(all =>
    all.map(el => Math.round(el.getBoundingClientRect().height)));
  assert.ok(barHeights.some(h => h > 0), 'expected non-zero seed-age bars: ' + barHeights);

  // Keyboard stepping on slider and Reset leave saved rules untouched.
  const line = editor.getByRole('slider', { name: 'Minimum seed time' });
  await line.focus();
  await page.keyboard.press('ArrowRight');
  assert.equal(await hours.inputValue(), '84');
  assert.equal(await line.getAttribute('aria-valuetext'), '3 days 12 hours');
  await editor.getByRole('button', { name: 'Reset' }).click();
  assert.equal(await hours.inputValue(), '72');
  assert.deepEqual(saved, []);

  // Tightening saves immediately and updates summary card.
  await hours.fill('120');
  await told.getByText('1 more transfer would be held.').waitFor();
  await save.click();
  await editor.waitFor({ state: 'detached' });
  await card.getByText(/5 days \(120h\) or ratio ≥ 1\.00/).waitFor();
  assert.equal(saved.length, 1);
  assert.equal(saved[0].min_seed_hours, 120);
  assert.equal(saved[0].delete_policy, 'safe_hardlink');

  // Weakening requires 2-phase confirmation with acknowledgement checkbox.
  await card.getByRole('button', { name: 'Edit' }).click();
  await hours.fill('24');
  await told.getByText('2 fewer transfers would be held.').waitFor();
  await editor.getByRole('button', { name: 'Save Changes' }).click();
  const confirm = page.locator('.confirm-layer');
  await confirm.getByText('Weaken seeding protection?').waitFor();
  assert.equal(await confirm.getByText(/DeletePolicy|safe_hardlink|Removal policy/i).count(), 0);
  assert.equal(saved.length, 1);
  const submit = confirm.getByRole('button', { name: 'Save rule' });
  assert.ok(await submit.isDisabled());
  await confirm.getByRole('button', { name: 'Cancel' }).click();
  assert.equal(saved.length, 1);
  assert.equal(await hours.inputValue(), '24');
  await editor.getByRole('button', { name: 'Save Changes' }).click();
  await confirm.getByRole('checkbox').check();
  await submit.click();
  await told.getByText('1 still under minimum.').waitFor();
  assert.equal(saved.length, 2);
  assert.equal(saved[1].min_seed_hours, 24);
  assert.equal(saved[1].delete_policy, 'safe_hardlink');
  await editor.getByRole('button', { name: 'Cancel' }).click();

  // View transfers jumps directly to Transfer audit pre-filtered to this tracker.
  await card.getByRole('button', { name: 'View transfers' }).click();
  const searchBox = page.getByRole('searchbox', { name: 'Filter transfers' });
  await searchBox.waitFor();
  assert.equal(await searchBox.inputValue(), 'tracker.example');

  // Return to Seeding rules and verify separated cards + create presets.
  await page.getByRole('tab', { name: /Seeding rules/ }).click();
  await page.getByText('Share Limit Rules', { exact: true }).waitFor();
  await page.getByText('Tag Automation Rules', { exact: true }).waitFor();
  await page.getByRole('button', { name: 'Preview Tag Automation' }).waitFor();
  await page.getByRole('button', { name: 'Add Tracker Rule' }).click();
  await page.getByRole('group', { name: 'Tracker presets' }).getByRole('button', { name: 'BTN (landof.tv)' }).waitFor();
  await page.getByRole('button', { name: 'Close Form' }).click();

  // Light & Dark themes + Desktop & Mobile containment, stacked tables, and touch targets.
  for (const theme of ['dark', 'light']) {
    await page.evaluate(t => { document.documentElement.dataset.theme = t; }, theme);
    await page.setViewportSize({ width: 1440, height: 900 });
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `desktop overflow in ${theme}`);
    await page.setViewportSize({ width: 390, height: 844 });
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `mobile overflow in ${theme}`);
    const editBox = await card.getByRole('button', { name: 'Edit' }).boundingBox();
    assert.ok(editBox && editBox.height >= 44, `mobile Edit touch target in ${theme}: ${JSON.stringify(editBox)}`);
    const tagDel = await page.locator('.guard-simple-table tbody tr').first().getByRole('button', { name: 'Delete' }).boundingBox();
    assert.ok(tagDel && tagDel.x + tagDel.width <= 390, `mobile tag row Delete clipped in ${theme}: ${JSON.stringify(tagDel)}`);
  }
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  assert.deepEqual(errors, []);
  console.log('PASS Seeding protection posture, unified rule editor, presets, jump, themes and mobile');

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

  // Plex active playback explains automatic deferral and toggles it without losing safety copy.
  let deferMaintenance = true;
  const configPatches = [];
  await mock('modules', () => ({ modules: ['plex', 'guardian', 'media-tv', 'media-movies', 'bt-external']
    .map(id => ({ id, compiled: true, enabled: true, state: 'running' })) }));
  await mock('plex/status', () => ({
    configured: true,
    enabled: true,
    url: 'http://127.0.0.1:32400',
    artwork_mode: 'fallback',
    defer_maintenance_during_streams: deferMaintenance,
    health: { state: 'connected', version: '1.43.5.11029', friendly_name: 'MediaBox', latency_ms: 4 },
    sections: [],
    last_sync: null,
  }));
  await mock('plex/sessions', () => ({
    count: 1,
    transcode_count: 0,
    defer_maintenance: deferMaintenance ? 'deferred: 1 active Plex stream(s) (0 transcoding)' : null,
    defer_maintenance_during_streams: deferMaintenance,
    completed_direct_play: false,
    sessions: [{
      title: 'Spider-Man: No Way Home',
      user: 'S.Cody',
      player: 'LivingRoomHub',
      platform: 'Tizen',
      state: 'playing',
      decision: 'direct_play',
      is_transcode: false,
      progress_pct: 58,
      bitrate_kbps: 4578,
    }],
  }));
  await mock('plex/drift', () => ({
    counts: { total_matched: 10, missing_in_plex: 0, unmatched_in_plex: 0, plex_only: 0, stale_in_plex: 0 },
    missing_in_plex: [],
    unmatched_in_plex: [],
    plex_only: [],
    stale_in_plex: [],
  }));
  await page.route(base + '/api/v1/config', async route => {
    const request = route.request();
    if (request.method() === 'PATCH') {
      const body = request.postDataJSON();
      configPatches.push(body);
      if (body && body.plex && typeof body.plex.defer_maintenance_during_streams === 'boolean') {
        deferMaintenance = body.plex.defer_maintenance_during_streams;
      }
      return route.fulfill({ json: { plex: { defer_maintenance_during_streams: deferMaintenance } } });
    }
    return route.fallback();
  });

  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/ops/plex');
  const pausedCallout = page.locator('.ops-callout.info', { hasText: 'Routine Maintenance Paused During Playback' });
  await pausedCallout.waitFor();
  assert.equal(await page.locator('.ops-callout.warn', { hasText: 'Maintenance' }).count(), 0);
  await pausedCallout.getByText('No action needed').waitFor();
  await pausedCallout.getByText('1 active stream, 0 transcoding').waitFor();
  await pausedCallout.getByRole('button', { name: 'Allow During Playback' }).click();

  const allowedCallout = page.locator('.ops-callout.info', { hasText: 'Routine Maintenance Allowed During Playback' });
  await allowedCallout.waitFor();
  assert.equal(configPatches.length, 1);
  assert.deepEqual(configPatches[0], { plex: { defer_maintenance_during_streams: false } });

  await page.getByRole('button', { name: 'Connection Settings' }).click();
  const deferChk = page.getByRole('checkbox', { name: 'Pause routine maintenance during active Plex playback' });
  await deferChk.waitFor();
  assert.equal(await deferChk.isChecked(), false);
  await deferChk.check();
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await pausedCallout.waitFor();
  assert.equal(configPatches.length, 2);
  assert.equal(configPatches[1].plex.defer_maintenance_during_streams, true);
  await page.getByRole('button', { name: 'Collapse' }).click();

  await page.setViewportSize({ width: 390, height: 844 });
  await pausedCallout.waitFor();
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  const toggleBox = await pausedCallout.getByRole('button', { name: 'Allow During Playback' }).boundingBox();
  assert.ok(toggleBox && toggleBox.height >= 44, 'mobile touch target height: ' + JSON.stringify(toggleBox));
  assert.deepEqual(errors, []);
  console.log('PASS Plex active-playback deferral info callout, toggle, settings sync and mobile layout');
});
