// python3 scripts/verify_catalog_ui.py --screens --binary /path/to/monarr [--assets /path/to/dist]
'use strict';
const assert = require('node:assert/strict');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

runWithBrowserSession(async ({ page, base, errors }) => {
  const socket = base.replace(/^http:/, 'ws:') + '/ws/events?ticket=fixture';
  await page.routeWebSocket(socket, () => {});
  // Fixture handlers must intercept every write. No media or service is changed.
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
  await page.route(url => url.origin === base && url.pathname === '/api/v1/library', route => {
    if (route.request().method() !== 'GET') return route.fallback();
    const params = new URL(route.request().url()).searchParams;
    const positions = params.get('positions');
    const rows = positions ? positions.split(',').map(index => items[Number(index)]) : items;
    return route.fulfill({ json: {
      items: rows, total: items.length, tv_tags: [], movie_tags: [],
      cursor: 'fixture-cursor', revision: 'fixture-revision', quality: { items: [] },
    } });
  });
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
    'Glass Harbor 2024 · Complete', 'Night Ferry 2024 · 8 of 10 episodes',
    'Tide Pools 2024 · A transfer stopped', 'Winter Crossing 2024 · Waiting for download',
  ]);
  await page.getByRole('heading', { name: '4 titles. 2 complete, 1 partial, 1 without files.' }).waitFor();
  console.log('PASS Library wall says what is here in words and in its headline');

  // Far away the posters shrink to tiles, and the focused one still names itself.
  const slider = page.getByRole('slider', { name: /^Poster size/ });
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

  const here = page.getByRole('combobox', { name: 'File availability' });
  await here.selectOption({ label: 'Partial' });
  await page.getByText('1 of 4 titles').waitFor();
  assert.equal(await frames.count(), 1);
  await page.getByRole('button', { name: 'Clear filters' }).click();
  await frames.nth(3).waitFor();
  await page.getByRole('combobox', { name: /sort/i }).selectOption({ label: 'Newest first' });
  await page.waitForFunction(() => document.querySelector('.title-frame strong')?.textContent === 'Night Ferry');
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

  // A no-files scan still has a useful next step for an interrupted operation.
  const video = '/fixture-drive/Shows/VeryLongSeriesName/Season01/Unfinished-duplicate-S01E03.mkv';
  const recoveryRequests = [];
  const unreadable = { unreadable: true, check: 'receipt' };
  const pendingVideo = { id: 'old', keep_id: 'kept', check: 'playback', original: video,
    keep_path: '/fixture-drive/Shows/S01E03.mkv', legacy: false };
  const recovery = { repaired: 1, retained: 0, remaining_subtitles: 1,
    detached_transfers: 1, remaining_download_files: 0, uncertain: 1 };
  await page.route(base + '/api/v1/library/cleanup', route => {
    const request = route.request();
    if (request.method() === 'GET') {
      return route.fulfill({ json: { files: [], target_resolution: 720, torrents: [], job: {},
        interrupted: recoveryRequests.length ? [unreadable] : [unreadable, pendingVideo],
        last_check: recoveryRequests.length ? recovery : { uncertain: 2 } } });
    }
    if (request.method() !== 'POST' || request.postDataJSON().action !== 'reconcile') {
      return route.fallback();
    }
    recoveryRequests.push(request.postDataJSON());
    return route.fulfill({ json: { ...recovery, job: {} } });
  });
  await page.goto(base + '/library/duplicates');
  await page.getByText(/Playback may still be active/).waitFor();
  const damagedRecord = page.getByText(/Duplicate removal is paused/);
  assert.ok(await damagedRecord.isVisible());
  const affectedPath = page.getByText(video, { exact: false });
  assert.equal(await affectedPath.isVisible(), false);
  const paths = page.getByText('Show affected paths', { exact: true });
  await paths.click();
  await affectedPath.waitFor();
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await page.evaluate(() => localStorage.setItem('monarr_incognito', 'true'));
  await page.reload();
  await page.getByText(/Playback may still be active/).waitFor();
  assert.equal(await affectedPath.count(), 0);
  assert.equal(await paths.count(), 0);
  const checkAgain = page.getByRole('button', { name: 'Check files again', exact: true });
  await checkAgain.click();
  await page.getByText(/Previously stopped transfers/).waitFor();
  await page.getByText(/left in the original folders/).waitFor();
  assert.equal(await checkAgain.count(), 0);
  // Once all verifiable records are resolved, the remaining hold stays
  // prominent and the interface offers no action that cannot succeed.
  assert.ok(await page.locator('.banner.warn[role="status"]').filter({ has: damagedRecord }).isVisible());
  assert.equal(await page.getByText(/File check needed/).count(), 0);
  assert.deepEqual(recoveryRequests, [{ action: 'reconcile' }]);
  await page.evaluate(() => localStorage.removeItem('monarr_incognito'));
  assert.deepEqual(errors, []);
  console.log('PASS Interrupted cleanup, mobile paths, privacy mode and one non-deleting check');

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
  await page.getByText('Checks how long you need to keep sharing a download').waitFor();
  await page.locator('.guard-posture').getByText('Hit-and-run protection active').waitFor();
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
  await page.getByText('Fill in the rule from a tracker preset', { exact: true }).click();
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

  // Premieres triage rebuild: source sorting, muting, language filtering, persistence, and HFE layout.
  await mock('modules', () => ({ modules: ['horizon', 'guardian', 'media-tv', 'media-movies', 'bt-external']
    .map(id => ({ id, compiled: true, enabled: true, state: 'running' })) }));
  const premMonth = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}`;
  const premDate = d => `${premMonth}-${String(Math.min(28, d)).padStart(2, '0')}T12:00:00Z`;
  const mkPrem = (id, title, kind, net, lang, heat, rating, dayNum, extra = {}) => ({
    title_id: id,
    kind,
    title,
    network: net,
    language: lang,
    genre: extra.genre || 'Drama',
    overview: extra.overview || 'Sample synopsis for premiere triage verification.',
    poster_url: extra.poster_url === null ? null : '/assets/test-poster.svg',
    heat_score: heat,
    rating,
    is_streaming: extra.is_streaming ?? true,
    is_new_series: kind === 'tv' && !extra.returning,
    in_library: extra.in_library || false,
    catalog_item_id: extra.catalog_item_id || null,
    premiere_kind: kind === 'movie' ? 'digital_release' : (extra.returning ? 'returning_season' : 'new_series'),
    season: extra.returning ? 2 : 1,
    episode: 1,
    release_time_utc: premDate(dayNum),
    has_exact_time: false,
    milestone: kind === 'movie' ? 'digital_release' : 'episode_air',
    primary_source: 'tvmaze',
    source_count: 2,
    milestones: [],
  });
  await page.route(base + '/api/v1/horizon/premieres?*', route => route.fulfill({ json: {
    month: premMonth,
    month_label: 'Premieres Month',
    prev_month: premMonth,
    next_month: premMonth,
    new_tv: [
      mkPrem('p1', 'Trinity', 'tv', 'Netflix', 'en', 87, 5.7, 1, { genre: 'Thriller, Sci-Fi' }),
      mkPrem('p2', 'Il Capo Perfetto', 'tv', 'Netflix', 'it', 87, 5.9, 2),
      mkPrem('p3', 'O Saathi Re', 'tv', 'Netflix', 'hi', 57, 6.2, 4),
      mkPrem('p4', 'My Favorite Murder', 'tv', 'HBO', 'en', 86, 5.5, 3, { genre: 'Documentary' }),
      mkPrem('p5', 'Quiz from God', 'tv', 'Prime Video', 'ja', 79, 7.0, 4),
      mkPrem('p6', 'Harbor Watch', 'tv', 'Prime Video', 'en', 72, 7.8, 5),
      mkPrem('p7', 'Buy my boss', 'tv', 'iQIYI', 'zh', 92, 10.0, 2),
      mkPrem('p8', 'Forged in Fury', 'tv', 'iQIYI', 'zh', 48, 6.4, 3),
      mkPrem('p9', "Hello, I'm a Police Officer", 'tv', 'Mango TV', 'zh', 53, 6.1, 2),
      mkPrem('p10', 'Gao Bai Qian Gui Ze', 'tv', 'Tencent QQ', 'zh', 3, 5.0, 2),
      mkPrem('p11', 'Live in this Moment', 'tv', 'CCTV-8', 'zh', 58, 6.7, 3),
      mkPrem('p12', 'Our first love', 'tv', 'Viki', 'ko', 66, 8.2, 5, { poster_url: null }),
    ],
    returning_tv: [
      mkPrem('p13', 'Glass Harbor', 'tv', 'Netflix', 'en', 80, 8.4, 6, { returning: true, in_library: true, catalog_item_id: 'a' }),
    ],
    movies: [
      mkPrem('p14', 'Winter Movie', 'movie', '', '', 61, 7.1, 7, { is_streaming: false, poster_url: null }),
    ],
    available_networks: ['CCTV-8', 'HBO', 'iQIYI', 'Mango TV', 'Netflix', 'Prime Video', 'Tencent QQ', 'Viki'],
    available_genres: ['Drama', 'Documentary', 'Thriller'],
    available_languages: ['en', 'hi', 'it', 'ja', 'ko', 'zh'],
  } }));
  await page.evaluate(() => {
    for (const k of ['monarr_cal_sort', 'monarr_cal_lang', 'monarr_cal_muted_sources', 'monarr_cal_prem_cat', 'monarr_cal_source', 'monarr_cal_filter']) {
      localStorage.removeItem(k);
      sessionStorage.removeItem(k);
    }
    sessionStorage.setItem('monarr_cal_mode', 'premieres');
  });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/library/schedule');
  await page.locator('.cal-premiere-card').first().waitFor();
  assert.equal(await page.locator('.cal-premiere-card').count(), 14);
  await page.getByRole('heading', { name: /14 premieres across 9 sources\.$/ }).waitFor();
  assert.equal(await page.getByRole('heading', { name: /out but not here/ }).count(), 0);
  assert.equal(await page.locator('.cal-views > .work-disclosure').isVisible(), false);
  assert.equal(await page.locator('.cal-views-actions').isVisible(), true);
  assert.equal(await page.locator('.cal-premiere-card .cal-pill-tag', { hasText: 'NEW' }).count(), 0);

  const shotDir = process.env.MONARR_SHOT_DIR || '';
  const saveShot = async name => {
    if (!shotDir) return;
    await page.waitForTimeout(220);
    await page.screenshot({ path: require('node:path').join(shotDir, name), fullPage: false });
  };
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await saveShot('premieres-desktop-light.png');

  // Sort: Source (A–Z) puts CCTV-8 first and Unspecified last within New TV.
  const sortSel = page.getByLabel('Sort premieres');
  await sortSel.selectOption('source_asc');
  const sortedSrcs = await page.locator('.cal-premieres-section').first().locator('.prem-src-chip').allTextContents();
  assert.equal(sortedSrcs[0], 'CCTV-8');
  assert.equal(sortedSrcs[sortedSrcs.length - 1], 'Viki');

  // Sort: Group by Source creates source sections and shows category tags.
  await sortSel.selectOption('source_group');
  const groupHeads = await page.locator('.prem-source-group .prem-source-head h3').allTextContents();
  assert.deepEqual(groupHeads, ['CCTV-8', 'HBO', 'iQIYI', 'Mango TV', 'Netflix', 'Prime Video', 'Tencent QQ', 'Viki', 'Unspecified']);
  assert.ok(await page.locator('.prem-cat-tag').count() >= 14);
  await saveShot('premieres-grouped-light.png');

  // Sort: Language (English first) orders English → named A–Z within each category.
  await sortSel.selectOption('lang_asc');
  const sortedLangs = await page.locator('.cal-premieres-section').first().locator('.prem-lang-tag').allTextContents();
  assert.deepEqual(sortedLangs, [
    'English', 'English', 'English',
    'Chinese', 'Chinese', 'Chinese', 'Chinese', 'Chinese',
    'Hindi', 'Italian', 'Japanese', 'Korean',
  ]);

  // Sort: Group by Language groups English first → A–Z → Untagged last and keeps per-card Hide source visible.
  await sortSel.selectOption('lang_group');
  const langGroupHeads = await page.locator('.prem-lang-group .prem-source-head h3').allTextContents();
  assert.deepEqual(langGroupHeads, ['English', 'Chinese', 'Hindi', 'Italian', 'Japanese', 'Korean', 'Untagged']);
  const langCardMuteCount = await page.locator('.prem-lang-group .prem-card-mute').count();
  assert.ok(langCardMuteCount > 0, 'expected per-card Hide source buttons in language groups');
  assert.equal(await page.locator('.prem-lang-group .prem-card-mute').first().isVisible(), true);
  await saveShot('premieres-lang-grouped-light.png');

  // One-click [Only] / [All languages] toggle on English language group header.
  const langSel = page.getByLabel('Filter by language');
  await page.locator('.prem-lang-group').first().getByRole('button', { name: 'Only' }).click();
  assert.equal(await langSel.inputValue(), 'en');
  assert.equal(await page.locator('.cal-premiere-card').count(), 4);
  await page.locator('.prem-lang-group').first().getByRole('button', { name: 'All languages' }).click();
  assert.equal(await langSel.inputValue(), 'all');
  assert.equal(await page.locator('.cal-premiere-card').count(), 14);

  // Return to Group by Source for existing persistence & muting checks.
  await sortSel.selectOption('source_group');

  // Language filtering: English + untagged vs English only.
  await langSel.selectOption('en_or_unknown');
  assert.equal(await page.locator('.cal-premiere-card').count(), 5);
  await langSel.selectOption('en');
  assert.equal(await page.locator('.cal-premiere-card').count(), 4);
  await langSel.selectOption('all');
  assert.equal(await page.locator('.cal-premiere-card').count(), 14);

  // Sources dialog: wide layout, single scrollbar, zero text truncation, 2-tab Visible/Muted switcher.
  await page.locator('.prem-src-trigger').click();
  const pop = page.getByRole('dialog', { name: 'Sources filter' });
  await pop.waitFor();
  const popAudit = await pop.evaluate(el => {
    const r = el.getBoundingClientRect();
    const names = [...el.querySelectorAll('.prem-src-name')].map(n => ({
      text: n.textContent || '',
      clipped: n.scrollWidth > n.clientWidth + 1,
    }));
    const langs = [...el.querySelectorAll('.prem-src-langs')].map(n => ({
      text: n.textContent || '',
      clipped: n.scrollWidth > n.clientWidth + 1,
    }));
    return {
      width: r.width,
      outerScroll: el.scrollHeight > el.clientHeight + 2,
      names,
      langs,
    };
  });
  assert.ok(popAudit.width >= 500, `expected wide Sources dialog >= 500px, got ${popAudit.width}`);
  assert.equal(popAudit.outerScroll, false, 'Sources dialog should not have outer scrollbar');
  assert.deepEqual(popAudit.names.filter(x => x.clipped), [], `clipped source names: ${JSON.stringify(popAudit.names)}`);
  assert.deepEqual(popAudit.langs.filter(x => x.clipped), [], `clipped source languages: ${JSON.stringify(popAudit.langs)}`);
  const netflixLangs = await pop.locator('.prem-src-row', { hasText: 'Netflix' }).locator('.prem-src-langs').textContent();
  assert.equal(netflixLangs, 'English, Hindi, Italian');
  await pop.getByRole('button', { name: 'Visible (9)' }).waitFor();
  await pop.getByRole('button', { name: 'Muted (0)' }).waitFor();
  await saveShot('premieres-sources-pop-light.png');

  await pop.getByRole('button', { name: 'Mute 5 non-English sources' }).click();
  await pop.getByRole('button', { name: 'Visible (4)' }).waitFor();
  await pop.getByRole('button', { name: 'Muted (5)' }).click();
  for (const mutedSrc of ['CCTV-8', 'iQIYI', 'Mango TV', 'Tencent QQ', 'Viki']) {
    await pop.locator('.prem-src-row', { hasText: mutedSrc }).waitFor();
  }
  const mutedAudit = await pop.evaluate(el => ({
    outerScroll: el.scrollHeight > el.clientHeight + 2,
    clippedNames: [...el.querySelectorAll('.prem-src-name')].filter(n => n.scrollWidth > n.clientWidth + 1).map(n => n.textContent),
    langCount: el.querySelectorAll('.prem-src-langs').length,
  }));
  assert.equal(mutedAudit.outerScroll, false, 'Muted tab should not cause outer scrollbar');
  assert.deepEqual(mutedAudit.clippedNames, []);
  assert.equal(mutedAudit.langCount, 5);
  await saveShot('premieres-sources-pop-muted-light.png');
  await pop.getByRole('button', { name: 'Visible (4)' }).click();
  await pop.getByRole('button', { name: 'Close' }).click();
  assert.equal(await page.locator('.cal-premiere-card').count(), 8);
  await page.locator('.prem-src-trigger', { hasText: '5 muted' }).waitFor();

  // Hide source directly from card header/footer on HBO.
  await page.getByRole('button', { name: 'Hide source HBO' }).first().click();
  assert.equal(await page.locator('.cal-premiere-card').count(), 7);

  // Reload persistence check for sort, language, and muted sources.
  await langSel.selectOption('en_or_unknown');
  await page.reload();
  await page.locator('.cal-premiere-card').first().waitFor();
  assert.equal(await sortSel.inputValue(), 'source_group');
  assert.equal(await langSel.inputValue(), 'en_or_unknown');
  await page.locator('.prem-src-trigger', { hasText: '6 muted' }).waitFor();
  assert.equal(await page.locator('.cal-premiere-card').count(), 4);

  // Unhide HBO chip restores it; focus ribbon narrows & clears.
  await langSel.selectOption('all');
  await page.getByRole('button', { name: 'Hidden: HBO ×' }).click();
  assert.equal(await page.locator('.cal-premiere-card').count(), 8);
  await page.locator('.prem-src-ribbon .chip', { hasText: 'Netflix' }).click();
  assert.equal(await page.locator('.cal-premiere-card').count(), 4);
  await page.locator('.prem-src-ribbon .chip', { hasText: 'All sources' }).click();
  assert.equal(await page.locator('.cal-premiere-card').count(), 8);

  // Actionable empty state recovery.
  const premSearchBox = page.getByLabel('Search premieres');
  await premSearchBox.fill('zzzz-nonexistent');
  await page.getByText('No premieres match your filters').waitFor();
  await page.locator('.empty-state').getByRole('button', { name: 'Reset filters' }).click();
  assert.equal(await page.locator('.cal-premiere-card').count(), 8);

  // Check Dark/Light desktop + 390px/375px mobile containment, touch targets, broken images, NaN text.
  for (const theme of ['dark', 'light']) {
    await page.evaluate(t => { document.documentElement.dataset.theme = t; }, theme);
    await page.setViewportSize({ width: 1440, height: 900 });
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `premieres desktop overflow in ${theme}`);
    if (theme === 'dark') {
      await saveShot('premieres-desktop-dark.png');
      await page.locator('.prem-src-trigger').click();
      await pop.waitFor();
      await saveShot('premieres-sources-pop-dark.png');
      await pop.getByRole('button', { name: 'Close' }).click();
    }
    const domAudit = await page.evaluate(() => {
      const imgs = [...document.querySelectorAll('.cal-premieres-wrap img')];
      const broken = imgs.filter(img => img.complete && img.naturalWidth === 0).length;
      const bodyText = document.querySelector('.cal-premieres-wrap')?.innerText || '';
      const badText = /\b(NaN|undefined|\[object Object\])\b/.test(bodyText);
      return { broken, badText };
    });
    assert.equal(domAudit.broken, 0, `broken premiere posters in ${theme}`);
    assert.equal(domAudit.badText, false, `bad placeholder text in ${theme}`);

    for (const width of [390, 375]) {
      await page.setViewportSize({ width, height: 844 });
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `premieres mobile ${width}px overflow in ${theme}`);
      if (width === 390 && theme === 'light') {
        await saveShot('premieres-mobile-light.png');
        await page.locator('.prem-src-trigger').click();
        await pop.waitFor();
        const mobPopAudit = await pop.evaluate(el => ({
          outerScroll: el.scrollHeight > el.clientHeight + 2,
          overflow: document.documentElement.scrollWidth > innerWidth,
          clippedNames: [...el.querySelectorAll('.prem-src-name')].filter(n => n.scrollWidth > n.clientWidth + 1).map(n => n.textContent),
          minBtnH: Math.min(...[...el.querySelectorAll('.btn, .seg-btn')].map(b => b.getBoundingClientRect().height)),
        }));
        assert.equal(mobPopAudit.overflow, false, 'mobile Sources dialog page overflow');
        assert.equal(mobPopAudit.outerScroll, false, 'mobile Sources dialog outer scrollbar');
        assert.deepEqual(mobPopAudit.clippedNames, []);
        assert.ok(mobPopAudit.minBtnH >= 44, `mobile Sources dialog button height < 44px: ${mobPopAudit.minBtnH}`);
        await saveShot('premieres-sources-pop-mobile-light.png');
        await pop.getByRole('button', { name: 'Close' }).click();
      }
      const selectBox = await page.getByLabel('Sort premieres').boundingBox();
      assert.ok(selectBox && selectBox.height >= 44, `mobile sort target ${width}px ${theme}: ${JSON.stringify(selectBox)}`);
      const trigBox = await page.locator('.prem-src-trigger').boundingBox();
      assert.ok(trigBox && trigBox.height >= 44, `mobile sources trigger ${width}px ${theme}: ${JSON.stringify(trigBox)}`);
      const srcChipBox = await page.locator('.prem-src-chip').first().boundingBox();
      assert.ok(srcChipBox && srcChipBox.height >= 44, `mobile source chip ${width}px ${theme}: ${JSON.stringify(srcChipBox)}`);
    }
  }

  // Month view preserves in_library muted/foreign shows while hiding muted Radar discovery items.
  await page.route(base + '/api/v1/calendar?*', route => route.fulfill({ json: { items: [
    { id: 'lib1', catalog_item_id: 'a', title: 'Library Foreign Show', kind: 'tv', network: 'iQIYI',
      language: 'zh', has_file: true, monitored: true, in_library: true, source: 'library', date: day(0),
      poster_url: '/assets/test-poster.svg' },
    { id: 'rad1', title_id: 'h1', title: 'Hidden Radar Show', kind: 'tv', network: 'iQIYI',
      language: 'zh', has_file: false, monitored: false, in_library: false, source: 'horizon', date: day(0) },
    { id: 'rad2', title_id: 'h2', title: 'Visible Radar EN', kind: 'tv', network: 'HBO',
      language: 'en', has_file: false, monitored: false, in_library: false, source: 'horizon', date: day(0) },
  ] } }));
  await page.setViewportSize({ width: 1440, height: 900 });
  await langSel.selectOption('en');
  await page.getByRole('button', { name: 'Month', exact: true }).click();
  await page.locator('.cal-pill', { hasText: 'Library Foreign Show' }).waitFor();
  await page.locator('.cal-pill', { hasText: 'Visible Radar EN' }).waitFor();
  assert.equal(await page.locator('.cal-pill', { hasText: 'Hidden Radar Show' }).count(), 0);
  await page.evaluate(() => {
    document.documentElement.dataset.theme = 'dark';
    for (const k of ['monarr_cal_sort', 'monarr_cal_lang', 'monarr_cal_muted_sources', 'monarr_cal_prem_cat', 'monarr_cal_source', 'monarr_cal_filter', 'monarr_cal_mode']) {
      localStorage.removeItem(k);
      sessionStorage.removeItem(k);
    }
  });
  assert.deepEqual(errors, []);
  console.log('PASS Premieres source sorting, muting, language filter, persistence, Month safety and mobile HFE');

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
  await page.getByRole('button', { name: 'Save Plex connection', exact: true }).click();
  await pausedCallout.waitFor();
  assert.equal(configPatches.length, 2);
  assert.equal(configPatches[1].plex.defer_maintenance_during_streams, true);
  await page.getByRole('button', { name: 'Close settings', exact: true }).click();
  await deferChk.waitFor({ state: 'hidden' });

  await page.setViewportSize({ width: 390, height: 844 });
  await pausedCallout.waitFor();
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  const toggleBox = await pausedCallout.getByRole('button', { name: 'Allow During Playback' }).boundingBox();
  assert.ok(toggleBox && toggleBox.height >= 44, 'mobile touch target height: ' + JSON.stringify(toggleBox));
  assert.deepEqual(errors, []);
  console.log('PASS Plex active-playback deferral info callout, toggle, settings sync and mobile layout');
});
