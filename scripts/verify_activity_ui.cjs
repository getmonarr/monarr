// python3 scripts/verify_catalog_ui.py --activity --binary /path/to/monarr [--assets /path/to/dist]
'use strict';
const assert = require('node:assert/strict');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

runWithBrowserSession(async ({ page, base, errors }) => {
  const rates = [900000, 450000];
  const jobTag = 'monarr-06c6a970-f7bf-42c4-843e-5b7589197fa0';
  const rows = () => ['Night Ferry', 'Glass Harbor'].map((name, i) => ({
    name, backend: 'qbittorrent', instance_id: 'demo', progress: i ? 0.12 : 0.62,
    info_hash: (i ? 'b' : 'a').repeat(40), client_state: 'downloading',
    state: 'downloading', download_rate_bps: rates[i], total_bytes: 2e9,
    num_seeds: i ? 2 : 10, num_complete: 36, num_leechs: i ? 4 : 1, num_incomplete: 8,
    availability: i ? 1.5 : 1.9, category: i ? 'series' : 'movies',
    tags: i ? [] : [jobTag, 'btn-rpc'],
  })).concat({
    name: 'Winter Crossing', backend: 'qbittorrent', instance_id: 'demo', info_hash: 'c'.repeat(40),
    state: 'seeding', client_state: 'stalledUP', progress: 1, tracker_domain: 'tracker.example',
    category: 'cross-seed', tags: ['Cross-Seed', 'keep', 'archive', '✓ Monarr Verified'], is_private: true,
    total_bytes: 966000000, uploaded_bytes: 530000000, ratio: 0.55, seeding_time_secs: 32100000,
  });
  // Refresh sits with the other controls, behind one button.
  const refresh = async () => {
    await page.getByRole('button', { name: /^Controls/ }).click();
    await page.getByTitle('Refresh current view', { exact: true }).click();
  };
  const batch = base + '/api/v1/transfers/batch';
  // Use a local event stream. Never issue a real ticket or contact a client.
  const socket = base.replace(/^http:/, 'ws:') + '/ws/events?ticket=fixture';
  let stream;
  await page.routeWebSocket(socket, ws => { stream = ws; });
  let pending;
  let delayDelete = true;
  let allowPause = false;
  let pausedOnce = false;
  let dryRunBonusVeto = false;
  let missingMountOnDelete = false;
  let requireAttemptOnce = false;
  let attemptResolved = false;
  let pauseAction = base + '/api/v1/transfers/' + 'b'.repeat(40) + '/control';
  // Never forward mutations, including malformed or unexpected batch requests.
  await page.route(base + '/**', async route => {
    const request = route.request();
    if (request.method() === 'GET') return route.fallback();
    if (request.url() === base + '/api/v1/auth/ws-ticket' && request.method() === 'POST' &&
        request.postDataJSON().scope === 'events') {
      return route.fulfill({ json: { ticket: 'fixture' } });
    }
    if (allowPause && request.url() === pauseAction && request.method() === 'POST' &&
        request.postDataJSON().action === 'pause') {
      pausedOnce = true;
      dryRunBonusVeto = false;
      audit = { entries: [{ info_hash: 'b'.repeat(40), name: 'Glass.Harbor.S01.720p.WEB',
        classification: 'active_downloading',
        reason: 'transfer is Paused at 0.0%; never pruned while incomplete',
        hnr_protected: false }] };
      return route.fulfill({ json: { ok: true } });
    }
    if (request.url() === batch && request.method() === 'POST') {
      const body = request.postDataJSON();
      const policy = body.action?.delete_policy;
      if (dryRunBonusVeto && body.dry_run === true && body.action?.action === 'remove' &&
          body.hashes?.length === 1 && body.hashes[0] === 'b'.repeat(40) &&
          ['torrent_only', 'safe_hardlink'].includes(policy)) {
        return route.fulfill({ status: 403, json: {
          error: 'Pause this incomplete transfer before removing it so Monarr can verify partial files safely.',
          code: 'pause_required',
        } });
      }
      if (body.dry_run === true && body.action?.action === 'remove' &&
          body.hashes?.length === 1 && [rows()[0].info_hash, 'c'.repeat(40)].includes(body.hashes[0]) &&
          ['torrent_only', 'safe_hardlink'].includes(policy)) {
        if (policy === 'safe_hardlink' && delayDelete) {
          delayDelete = false;
          pending = route;
          return;
        }
        return route.fulfill({ json: {
          review_digest: 'review-' + policy, policy_digest: 'example-policy',
          ok: true, dry_run: true, delete_policy: policy,
          target_results: [{ permissions: { detach: 'known_safe' } }],
          unshared_files_to_delete: policy === 'safe_hardlink' ? 3 : 0,
          files_to_remove: policy === 'safe_hardlink' ? ['one.mkv', 'two.mkv', 'three.mkv'] : [],
        } });
      }
      if (pausedOnce && body.dry_run === true && body.action?.action === 'remove' &&
          body.hashes?.length === 1 && body.hashes[0] === 'b'.repeat(40) &&
          ['torrent_only', 'safe_hardlink'].includes(policy)) {
        if (requireAttemptOnce && !body.attempt) {
          return route.fulfill({ status: 403, json: {
            error: 'removal requires a current attempt reference',
          } });
        }
        if (body.attempt?.generation === 2) {
          attemptResolved = true;
        }
        if (missingMountOnDelete && policy === 'safe_hardlink') {
          return route.fulfill({ json: {
            review_digest: 'review-mm', policy_digest: 'example-policy',
            ok: true, dry_run: true, delete_policy: policy,
            hashes: ['b'.repeat(40)], holds: [],
            target_results: [{ info_hash: 'b'.repeat(40), permissions: { detach: 'known_safe' } }],
            decisions: [{ facts: { mount: { exists: false } } }],
            unshared_files_to_delete: 0, files_to_remove: [],
          } });
        }
        if (policy === 'safe_hardlink') {
          return route.fulfill({ json: {
            review_digest: 'review-partial', policy_digest: 'example-policy',
            ok: true, dry_run: true, delete_policy: policy,
            hashes: ['b'.repeat(40)], holds: [],
            target_results: [{ info_hash: 'b'.repeat(40), permissions: { detach: 'known_safe' } }],
            unshared_files_to_delete: 0, files_to_remove: [],
          } });
        }
        return route.fulfill({ json: {
          review_digest: 'review-empty', policy_digest: 'example-policy',
          ok: true, dry_run: true, delete_policy: policy, verified_empty_queue: true,
          hashes: ['b'.repeat(40)], holds: [],
          target_results: [{ info_hash: 'b'.repeat(40), permissions: { detach: 'known_safe' } }],
          unshared_files_to_delete: 0, files_to_remove: [],
        } });
      }
    }
    errors.push('unexpected_mutation');
    return route.abort();
  });
  const mock = (path, data) => page.route(base + '/api/v1/' + path, route =>
    route.request().method() === 'GET' ? route.fulfill({ json: data() }) : route.fallback());
  await mock('modules', () => ({
    modules: [{ id: 'bt-external', compiled: true, enabled: true, state: 'running' }],
  }));
  await mock('transfers', () => ({ transfers: rows() }));
  let badges = [];
  await mock('transfers/badges?scope=owned', () => ({ badges }));
  await mock('transfers?summary=true', () => ({
    total: rows().length, active: 2, download_rate_bps: 1350000, upload_rate_bps: 0,
  }));
  await mock('qbit/fleet/ip-audit', () => ({ distinct_ips: [], max_allowed: 3 }));
  let clients = [{ instance_id: 'demo', reachable: true }];
  await mock('qbit/instances', () => ({ instances: clients }));
  await mock('transfers/routing', () => ({
    default_backend: 'qbittorrent', registered_backends: ['qbittorrent'],
    clients: [{ backend: 'qbittorrent', reachable: true }],
  }));
  let audit = { entries: [] };
  await mock('guardian/audit', () => audit);
  await mock(`transfers/${'b'.repeat(40)}/attempts`, () => ({
    attempts: [{
      job_id: 'job-gen2', generation: 2, instance_id: 'demo',
      driver: 'qbittorrent', info_hash: 'b'.repeat(40),
    }],
  }));

  // The inspector must load its deferred code even when Activity has never
  // been visited. A working tracker can report peers with no live connection.
  // Let the user open a transfer before the remaining Home reports arrive.
  let finishIncidents;
  const incidentsReady = new Promise(resolve => { finishIncidents = resolve; });
  await page.route(base + '/api/v1/assistant/incidents', async route => {
    if (route.request().method() !== 'GET') return route.fallback();
    await incidentsReady;
    return route.fulfill({ json: { incidents: [] } });
  });
  await mock('tv-alerts', () => ({ alerts: [] }));
  await mock('qbit/instances/demo/speed-limits', () => ({ enabled: false }));
  const stalled = { ...rows()[1], name: 'Glass.Harbor.S01.720p.WEB', is_private: true,
    client_state: 'stalledDL', download_rate_bps: 0, num_seeds: 0, num_leechs: 0 };
  const stalledPath = 'transfers/' + stalled.info_hash;
  const report1 = 'transfers?summary=true&attention=true&frames=true';
  await mock(report1, () => ({
    total: 3, active: 1, blocked: 1, download_rate_bps: 900000, upload_rate_bps: 0,
    attention: [{ ...stalled, state: 'Stalled', title: 'Glass Harbor', part: 'Season 1',
      item_id: 'glass', item_kind: 'tv', search_node_id: 'glass-s1', search_node_kind: 'season',
      is_private: true, tracker_domain: 'tracker.example' }],
  }));
  const poster = '/api/v1/artwork/glass?exp=9999999999&sig=example';
  await page.route(base + poster, route => route.fulfill({
    contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 3"/>',
  }));
  // One title with a poster, one transfer without, in the order they arrived.
  await mock('transfers/wall', () => ({
    titles: [{ id: 'glass', title: 'Glass Harbor', kind: 'tv', poster_url: poster }],
    sheet: null,
    transfers: [
      { info_hash: 'c'.repeat(40), name: 'Winter.Crossing.720p.WEB', state: 'seeding', total_bytes: 966000000, added_at: 100 },
      { info_hash: stalled.info_hash, title: 0, part: 'Season 1', state: 'downloading', stalled: true, progress: 0.62,
        total_bytes: 2e9, added_at: 300 },
      { info_hash: 'a'.repeat(40), title: 0, part: 'Season 2', state: 'downloading', progress: 0.12, eta_secs: 120,
        total_bytes: 2e9, added_at: 200 },
    ],
  }));
  await mock(stalledPath, () => ({ info: stalled, peers: [], trackers: [
    { url: 'https://tracker.example/announce', status: 'working', num_peers: 1, num_seeds: 1, num_leeches: -1 },
  ], provenance: { bindings: [{
    binding: { catalog_item_id: 'glass', blocklisted: false },
    title: 'Glass Harbor', kind: 'tv',
    search_node_id: 'glass-s1', search_node_kind: 'season', search_node_index: 1,
  }] } }));
  await mock(stalledPath + '/diagnose', () => ({ cause: 'zero_peers' }));
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(base + '/overview');
  const alert = page.locator('.transfer-alert');
  const cspErrors = [];
  page.on('console', msg => {
    if (/Content Security Policy/i.test(msg.text())) cspErrors.push(msg.text());
  });
  await alert.getByRole('button', {name: 'Request peers'}).waitFor();
  assert.equal(await alert.getByRole('button', { name: 'Remove', exact: true }).count(), 0);
  await alert.getByText('More actions', { exact: true }).click();
  for (const label of ['Request peers', 'Find release', 'Remove', 'View trackers']) {
    const b = alert.getByRole('button', { name: label, exact: true });
    await b.waitFor();
    assert.ok((await b.boundingBox()).height >= 44, `${label} must be >=44px on mobile`);
  }
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await alert.getByRole('button', { name: 'Find release', exact: true }).click();
  const isearchDialog = page.locator('.isearch');
  await isearchDialog.getByText(/Interactive Search/).waitFor();
  await isearchDialog.getByText(/Glass Harbor Season 1/).waitFor();
  await page.keyboard.press('Escape');
  await isearchDialog.waitFor({ state: 'detached' });

  // Active 0% private torrent needing pause offers Pause and continue with no dead checkbox
  // or raw HTTP 403 / protocol text, preserves selected policy across pause, and unlocks both
  // safe_hardlink and torrent_only (verified_empty_queue with real active_downloading audit).
  allowPause = true;
  dryRunBonusVeto = true;
  audit = { entries: [{ info_hash: stalled.info_hash, name: stalled.name,
    classification: 'active_downloading', hnr_protected: false }] };
  await alert.getByRole('button', { name: 'Remove', exact: true }).click();
  const rmDialog = page.locator('.confirm-layer');
  await rmDialog.getByRole('heading', { name: 'Remove transfer', exact: true }).waitFor();
  await rmDialog.getByText('Glass.Harbor.S01.720p.WEB', { exact: true }).waitFor();
  const pauseBtn = rmDialog.getByRole('button', { name: 'Pause and continue', exact: true });
  await pauseBtn.waitFor();
  const rmText = await rmDialog.innerText();
  assert.ok(!/HTTP 403|protocol\/policy violation/i.test(rmText), `unexpected raw error: ${rmText}`);
  assert.equal(await rmDialog.getByRole('checkbox').count(), 0, 'no dead checkbox in NeedsPause');
  assert.ok((await pauseBtn.boundingBox()).height >= 44, 'Pause and continue must be >=44px on mobile');
  await rmDialog.locator('[value=safe_hardlink]').check();
  await pauseBtn.waitFor();
  await pauseBtn.click();
  await rmDialog.getByText(/No unshared files to move/).waitFor();
  assert.ok(await rmDialog.locator('[value=safe_hardlink]').isChecked(), 'policy preserved across pause');
  await rmDialog.getByRole('checkbox').check();
  assert.ok(await rmDialog.getByRole('button', { name: 'Remove transfer', exact: true }).isEnabled());
  await rmDialog.locator('[value=torrent_only]').check();
  await rmDialog.getByText(/This paused transfer has no data/).waitFor();
  const rmKeepAck = rmDialog.getByRole('checkbox');
  assert.ok(!await rmKeepAck.isChecked() && await rmKeepAck.isEnabled());
  await rmKeepAck.check();
  assert.ok(await rmDialog.getByRole('button', { name: 'Remove and keep files', exact: true }).isEnabled());
  await rmDialog.getByRole('button', { name: 'Cancel' }).click();
  await rmDialog.waitFor({ state: 'detached' });

  // Missing save_path flags honestly on safe_hardlink and lets user switch to torrent_only;
  // generation>1 automatically fetches /attempts and binds it on retry.
  missingMountOnDelete = true;
  requireAttemptOnce = true;
  attemptResolved = false;
  pausedOnce = true;
  audit = { entries: [{ info_hash: stalled.info_hash, name: stalled.name,
    classification: 'active_downloading', hnr_protected: false }] };
  await alert.getByRole('button', { name: 'Remove', exact: true }).click();
  await rmDialog.getByText(/This paused transfer has no data/).waitFor();
  assert.ok(attemptResolved, 'generation>1 attempt must auto-resolve and bind on retry');
  await rmDialog.locator('[value=safe_hardlink]').check();
  await rmDialog.getByText(/save folder is not mounted/i).waitFor();
  assert.equal(await rmDialog.getByRole('checkbox').count(), 0, 'no dead checkbox on missing mount');
  await rmDialog.locator('[value=torrent_only]').check();
  await rmDialog.getByText(/This paused transfer has no data/).waitFor();
  await rmDialog.getByRole('checkbox').check();
  assert.ok(await rmDialog.getByRole('button', { name: 'Remove and keep files', exact: true }).isEnabled());
  await rmDialog.getByRole('button', { name: 'Cancel' }).click();
  await rmDialog.waitFor({ state: 'detached' });
  missingMountOnDelete = false;
  requireAttemptOnce = false;
  allowPause = false;
  dryRunBonusVeto = false;
  pausedOnce = false;
  audit = { entries: [] };
  console.log('PASS Home card direct actions, Interactive Search scoping, Pause-and-continue, attempt resolution, and missing mount UX');

  const opener = alert.getByRole('button', { name: 'View trackers' });
  if (!await opener.isVisible()) await alert.getByText('More actions', { exact: true }).click();
  const homeUrl = page.url();
  await opener.click();
  const report = page.getByRole('dialog', { name: 'Transfer Inspector' });
  await report.getByRole('tab', { name: 'Trackers', selected: true }).waitFor();
  const refreshed = page.waitForResponse(base + '/api/v1/assistant/incidents');
  finishIncidents();
  await (await refreshed).finished();
  await report.getByText('0 peers connected').waitFor();
  await report.getByText('Working', { exact: true }).waitFor();
  await report.getByText(/Tracker list locked/).waitFor();
  const notice = report.locator('.inspect-notice');
  assert.equal(await notice.getByRole('button', { name: 'Remove', exact: true }).count(), 0);
  await notice.getByText('More actions', { exact: true }).click();
  for (const label of ['Find another release', 'Blocklist', 'Remove', 'Open in Library']) {
    await notice.getByRole('button', { name: label, exact: true }).waitFor();
  }
  const stats = report.locator('.tracker-stats > div');
  assert.equal(await stats.filter({ hasText: 'Peers reported' }).locator('strong').innerText(), '1');
  assert.equal(await stats.filter({ hasText: 'Leechers' }).locator('strong').innerText(), '—');
  assert.equal(await report.locator('.tracker-reports').getByRole('button', { name: /Add tracker|Edit|Remove/ }).count(), 0);
  assert.ok(await report.locator('.drawer-body').evaluate(el => el.scrollWidth <= el.clientWidth + 1));
  assert.equal(page.url(), homeUrl);
  await page.keyboard.press('Escape');
  await report.waitFor({ state: 'detached' });
  assert.ok(await opener.evaluate(el => el === document.activeElement));
  assert.deepEqual(cspErrors, []);
  assert.deepEqual(errors, []);
  console.log('PASS cold Home tracker inspection, inline notice actions, private lock and focus restoration after refresh');

  // Home reuses the header's client snapshots. Only a lost interface belongs
  // there, ahead of the transfers it may have stopped.
  const demo = clients;
  const client = (id, health, configured_interface) => ({
    instance_id: id, display_name: 'Client ' + id, reachable: true, freshness: { state: 'fresh' },
    vpn: { health, configured_interface, connection_status: 'disconnected', warnings: [] },
  });
  const showClients = async list => {
    clients = list;
    const read = page.waitForResponse(base + '/api/v1/qbit/instances');
    stream.send(JSON.stringify({ type: 'client_health_changed', instance_id: 'demo', state: 'fresh' }));
    await (await read).finished();
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  };
  await showClients(['bound_connected', 'bound_firewalled', 'unbound', 'unknown']
    .map((health, i) => client(String(i), health, 'wg' + i)));
  assert.equal(await alert.count(), 1);
  await showClients([client('a', 'bound_connected', 'wg0'), client('b', 'bound_disconnected', 'wg1'),
    client('c', 'interface_missing', 'tun0')]);
  await alert.nth(2).filter({ hasText: 'Glass Harbor' }).waitFor();
  for (const [i, name, state, face] of [[0, 'Client b', 'Disconnected', 'wg1'],
    [1, 'Client c', 'Interface missing', 'tun0']]) {
    for (const hasText of [name, state, face]) await alert.nth(i).filter({ hasText }).waitFor();
    assert.equal(await alert.nth(i).getByRole('button').count(), 1);
  }
  const checkVpn = alert.getByRole('button', { name: 'Check VPN for Client c' });
  assert.ok((await checkVpn.boundingBox()).height >= 44);
  await checkVpn.click();
  const consoleDialog = page.getByRole('dialog', { name: 'qBittorrent console' });
  await consoleDialog.getByText('tun0', { exact: true }).first().waitFor();
  await consoleDialog.getByText('This snapshot cannot verify routing or a VPN kill switch.').waitFor();
  // Reaching qBittorrent says nothing about its VPN, so the heading keeps them apart.
  const consoleHeading = consoleDialog.locator('.qbit-heading');
  const opened = page.viewportSize();
  for (const size of [opened, { width: 1280, height: 800 }]) {
    await page.setViewportSize(size);
    for (const [health, says] of [['interface_missing', 'VPN interface missing'], ['bound_disconnected', 'VPN disconnected'],
      ['bound_connected', 'VPN connected'], ['unbound', null]]) {
      await showClients([client('c', health, 'tun0')]);
      await consoleHeading.filter({ hasText: says ?? 'Responding' }).waitFor();
      const words = await consoleHeading.innerText();
      assert.match(words, /Responding · Synced/);
      assert.equal(/VPN/.test(words), says !== null, words);
      assert.ok(!/\bConnected\b/.test(words), words);
      if (says) assert.ok(words.indexOf(says) < words.indexOf('Responding'), words);
      assert.ok(await consoleHeading.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
    }
  }
  await page.setViewportSize(opened);
  assert.deepEqual(errors, []);
  clients = demo;
  console.log('PASS lost VPN interfaces lead Home and open the matching client');

  // Home shows what is wrong and what is coming as posters, in words as well.
  const framed = { title: 'Glass Harbor', part: 'Season 1', poster_url: poster, progress: 0.62 };
  await mock(report1, () => ({
    total: 3, active: 1, blocked: 1, download_rate_bps: 900000, upload_rate_bps: 0, arriving_total: 1,
    attention: [{ ...stalled, ...framed, state: 'Stalled', item_id: 'glass', item_kind: 'tv',
      search_node_id: 'glass-s1', search_node_kind: 'season', is_private: true, tracker_domain: 'tracker.example' }],
    arriving: [{ ...rows()[0], ...framed, title: 'Night Ferry', part: null, eta_secs: 120 }],
  }));
  await page.goto(base + '/overview');
  await page.getByRole('heading', { name: 'One thing needs you. Next ready: Night Ferry in 2m.' }).waitFor();
  await alert.filter({ hasText: 'Glass Harbor Season 1' }).filter({ hasText: 'Stalled at 62%' }).waitFor();
  await alert.getByText('More actions', { exact: true }).click();
  await alert.getByRole('button', { name: 'View trackers' }).waitFor();
  const arrival = page.getByRole('button', { name: /^Night Ferry 62%\s2m\sleft$/ });
  const opensAndReturns = async button => {
    await button.click();
    await report.waitFor();
    await page.keyboard.press('Escape');
    await report.waitFor({ state: 'detached' });
    assert.ok(await button.evaluate(el => el === document.activeElement));
  };
  await opensAndReturns(arrival);
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  assert.deepEqual(errors, []);
  console.log('PASS Home headline, faulty and arriving posters keep their actions');

  // Every transfer is one frame, newest first, and says its state in words.
  const wall = page.getByRole('group', { name: 'Every transfer, newest first' });
  const frames = wall.locator('.shot');
  await frames.nth(2).waitFor();
  assert.deepEqual(await frames.evaluateAll(all => all.map(el => el.getAttribute('aria-label')
    .replace(/\. [\d.]+ [MG]iB$/, ', with its size'))), [
    'Glass Harbor Season 1. Stopped at 62%, with its size', 'Glass Harbor Season 2. 12% here, 2m left, with its size',
    'Winter Crossing · 720p. Here, with its size',
  ]);
  assert.equal(await wall.locator('.shot[tabindex="0"]').count(), 1);
  await frames.first().focus();
  await page.keyboard.press('ArrowRight');
  await page.keyboard.press('ArrowRight');
  assert.ok(await frames.nth(2).evaluate(el => el === document.activeElement && el.tabIndex === 0));
  assert.equal(await wall.locator('.shot[tabindex="0"]').count(), 1);
  await page.keyboard.press('Home');
  await opensAndReturns(frames.first());
  console.log('PASS wall of every transfer, one Tab stop, arrow keys and focus restoration');

  // Header actions need visible names on touch screens too.
  assert.deepEqual(await page.locator('.topbar-right .tool-word:visible').allInnerTexts(),
    ['Find', 'Hide info', 'Controls']);
  await page.keyboard.press('?');
  const shortcutList = page.getByRole('dialog', { name: 'Keyboard shortcuts', exact: true });
  await shortcutList.waitFor();
  await page.keyboard.press('?');
  await shortcutList.waitFor({ state: 'detached' });

  // A phone keeps four places in reach and the rest one tap away.
  const tabs = page.getByRole('navigation', { name: 'Main tabs' });
  assert.deepEqual(await tabs.locator('a,button').allInnerTexts(), ['Home', 'Library', 'Calendar', 'Activity', 'More']);
  assert.ok(await tabs.locator('a,button').evaluateAll(all => all.every(el => {
    const box = el.getBoundingClientRect();
    return box.height >= 44 && box.width >= 44 && box.bottom <= innerHeight;
  })));
  await tabs.getByRole('button', { name: 'More' }).click();
  const more = page.getByRole('dialog', { name: 'More' });
  assert.deepEqual(await more.getByRole('link').allInnerTexts(), ['Discover', 'Swarm Globe', 'Manage']);
  await page.keyboard.press('Escape');
  await more.waitFor({ state: 'detached' });
  await tabs.getByRole('link', { name: 'Library' }).click();
  await page.waitForURL(base + '/library**');
  // Away from Home, the header carries the count back to it.
  await page.getByRole('button', { name: '1 alert · Review on Home', exact: true }).click();
  await page.waitForURL(base + '/overview');
  assert.deepEqual(errors, []);
  console.log('PASS phone tabs, More sheet and the way back to what needs you');

  await page.setViewportSize({ width: 1280, height: 800 });
  // Activity opens on what is arriving and what is seeding, not on a table.
  const finding = {
    info_hash: 'c'.repeat(40), name: 'Winter Crossing', classification: 'eligible_for_prune',
    recommended_action: 'review', shared_hardlinks: 0, missing_files: 0,
    disk_bytes: 966000000, only_here_bytes: 966000000,
  };
  const found = change => ({ entries: [{ ...finding, ...change }], hydration_degraded: false });
  audit = found({});
  await page.goto(base + '/pipeline/transfers');
  const views = page.getByRole('group', { name: 'Arrange transfers' });
  const arriving = page.getByRole('region', { name: 'Arriving' });
  await arriving.getByRole('button', { name: /Glass Harbor Season 2/ }).waitFor();
  assert.equal(await arriving.getByRole('button').count(), 2);
  const seeding = page.getByRole('group', { name: 'Seeding, newest first' });
  await seeding.getByRole('button', { name: /^Winter Crossing/ }).waitFor();
  assert.equal(await seeding.getByRole('button').count(), 1);
  assert.equal(await views.getByRole('button', { name: 'By stage' }).getAttribute('aria-pressed'), 'true');
  assert.equal(await page.getByRole('region', { name: 'Transfer queue' }).isVisible(), false);
  console.log('PASS Activity by stage');

  // Choosing by space previews first. Nothing is removed from here.
  await views.getByRole('button', { name: 'By space' }).click();
  await page.getByRole('heading', { name: /^1 transfer has 921(\.\d+)? MiB in unshared files\./ }).waitFor();
  const unshared = page.getByRole('region', { name: 'Unshared files' });
  const loose = unshared.getByRole('button', { name: /^Winter Crossing/ });
  await loose.focus();
  await page.keyboard.press('Enter');
  assert.equal(await loose.getAttribute('aria-pressed'), 'true');
  const tray = page.getByRole('region', { name: 'Chosen transfers' });
  await tray.getByText(/^1 chosen, 921(\.\d+)? MiB/).waitFor();
  await tray.getByText(/Moving them to \.RecycleBin keeps that space in use/).waitFor();
  await tray.getByRole('button', { name: 'See what removing does' }).click();
  const preview = page.locator('.confirm-layer');
  await preview.getByRole('checkbox').waitFor();
  assert.ok(await preview.getByRole('button', { name: /^Remove and / }).isDisabled());
  await preview.getByRole('button', { name: 'Cancel' }).click();
  await tray.getByRole('button', { name: 'Choose none' }).click();
  await tray.waitFor({ state: 'detached' });
  assert.equal(await loose.getAttribute('aria-pressed'), 'false');
  // An incomplete audit cannot establish which bytes are unshared.
  audit = { ...audit, hydration_degraded: true };
  await refresh();
  await page.getByText('Some files could not be checked. Unshared file sizes are unavailable.').waitFor();
  await unshared.waitFor({ state: 'hidden' });
  audit = found({});
  await refresh();
  // A choice ends when what removing it does has changed.
  await loose.click();
  await tray.getByText(/^1 chosen/).waitFor();
  audit = found({ classification: 'protected_tag' });
  await refresh();
  await tray.getByText('One is no longer chosen, because what removing it does has changed.').waitFor();
  assert.equal(await tray.getByRole('button', { name: 'See what removing does' }).count(), 0);
  // What a rule keeps is never offered, only explained.
  const kept = page.getByRole('region', { name: 'Kept by a rule' });
  await kept.waitFor();
  await unshared.waitFor({ state: 'hidden' });
  assert.equal(await kept.getByRole('button', { name: /^Choose/ }).count(), 0);
  await page.getByRole('heading', { name: /^No files ready to move\./ }).waitFor();
  // Without a measurement there is no answer, whatever the link count says.
  audit = found({ disk_bytes: undefined, only_here_bytes: undefined });
  await refresh();
  await page.getByRole('region', { name: 'Not checked' }).waitFor();
  await kept.waitFor({ state: 'hidden' });
  audit = found({ only_here_bytes: 0 });
  await refresh();
  await page.getByRole('region', { name: 'Mostly shared' }).waitFor();
  await tray.getByRole('button', { name: 'Choose none' }).click();
  assert.deepEqual(errors, []);
  console.log('PASS Activity by space, choosing by keyboard and a preview before removal');

  // The list is one choice away and stays chosen.
  await views.getByRole('button', { name: 'As a list' }).click();
  await page.reload();
  const queue = page.getByRole('region', { name: 'Transfer queue' });
  const first = queue.locator('tr.clickable').first();
  await first.filter({ hasText: 'Night Ferry' }).waitFor();
  console.log('PASS cold transfer route');

  await page.setViewportSize({ width: 1920, height: 960 });
  await page.evaluate(() => { document.documentElement.dataset.scale = '125'; });
  await first.locator('td[data-col=name]').getByText('Pending', { exact: true }).waitFor();
  const tags = first.locator('td[data-col=tags]');
  const source = tags.getByText('btn-rpc', { exact: true });
  await source.waitFor();
  assert.ok(await source.evaluate(el => {
    const cell = el.closest('td').getBoundingClientRect();
    const tag = el.getBoundingClientRect();
    return el.scrollWidth <= el.clientWidth + 1 && tag.left >= cell.left && tag.right <= cell.right;
  }), 'The source tag must fit in the Tags cell at 125%');
  assert.ok(!(await tags.innerText()).includes(jobTag), 'Keep the job ID out of the visible tags');
  assert.ok((await tags.getAttribute('title'))?.includes(jobTag), 'Retain the full job ID on hover');
  const idle = queue.locator('tr.clickable', { hasText: 'Winter Crossing' });
  await idle.getByText('seeding (idle)', { exact: true }).waitFor();
  assert.equal(await idle.locator('td[data-col=category]').innerText(), 'cross-seed');
  const multiple = idle.locator('td[data-col=tags]');
  await multiple.getByText('Cross-Seed', { exact: true }).waitFor();
  await multiple.getByText('+2', { exact: true }).waitFor();
  assert.equal(await multiple.getAttribute('title'), 'Cross-Seed, keep, archive');
  const idleName = idle.locator('td[data-col=name]');
  await idleName.getByText('Tag only', { exact: true }).waitFor();
  assert.equal(await idleName.locator('.monarr-verified').count(), 0);
  assert.ok(await idle.evaluate(row => {
    const cells = [...row.cells];
    const fields = row.querySelectorAll('.queue-state .trunc, td.queue-number, td.queue-progress');
    return fields.length >= 8 && [...fields].every(el => el.scrollWidth <= el.clientWidth + 1) &&
      cells.every((cell, i) => !i ||
        cell.getBoundingClientRect().left >= cells[i - 1].getBoundingClientRect().right - 1);
  }), 'State, progress and numeric columns must fit without overlap at 125%');
  await page.evaluate(() => { document.documentElement.dataset.scale = '100'; });
  console.log('PASS scaled transfer columns and client labels');

  const sidebar = page.getByRole('complementary', { name: 'Transfer filters' });
  assert.equal(await sidebar.getByText(jobTag).count(), 0);
  const tagHandle = queue.locator('th[data-col=tags]').getByRole('separator');
  for (let n = 0; n < 12; n++) await tagHandle.press('ArrowRight');
  for (const tag of ['Cross-Seed', 'keep', 'archive']) {
    await multiple.getByText(tag, { exact: true }).waitFor();
  }
  assert.ok(!(await multiple.getByText('+2', { exact: true }).isVisible()));
  await sidebar.getByRole('button', { name: /^keep / }).click();
  await page.getByText('1 of 3 shown').waitFor();
  await idle.waitFor();
  await page.getByRole('button', { name: 'Clear filters' }).click();
  await first.locator('[data-col=seeds]', { hasText: '10 (36)' }).waitFor();
  await first.locator('.queue-name').click();
  const details = page.getByRole('region', { name: 'Transfer details' });
  await details.getByText('1.90', { exact: true }).waitFor();
  await details.getByText(jobTag).waitFor();
  const target = 'transfers/' + rows()[0].info_hash;
  await mock(target, () => ({ info: rows()[0], peers: [{ client: 'Demo peer' }] }));
  await mock(target + '/diagnose', () => ({ cause: 'healthy' }));
  for (const endpoint of ['pieces', 'piece-availability', 'webseeds']) {
    await mock(target + '/' + endpoint, () => []);
  }
  await details.getByRole('button', { name: 'Peers' }).click();
  const inspector = page.getByRole('dialog', { name: 'Transfer Inspector' });
  await inspector.getByText('Demo peer').waitFor();
  await inspector.getByRole('button', { name: 'Close', exact: true }).click();
  await details.getByRole('button', { name: 'Close details' }).click();

  const head = id => queue.locator('th[data-col=' + id + ']');
  const size = async id => (await head(id).boundingBox()).width;
  const initialSize = await size('name');
  const handle = await head('name').getByRole('separator').boundingBox();
  await page.mouse.move(handle.x + 3, handle.y + 10);
  await page.mouse.down();
  await page.mouse.move(handle.x + 43, handle.y + 10, { steps: 4 });
  await page.mouse.up();
  assert.ok(Math.abs(await size('name') - initialSize - 40) < 1);
  const chooser = page.getByRole('region', { name: 'Transfer columns' });
  await head('size').click({ button: 'right' });
  await chooser.getByRole('checkbox', { name: 'Size', exact: true }).uncheck();
  await chooser.getByRole('checkbox', { name: 'Availability' }).check();
  await chooser.getByRole('button', { name: 'Move Status left' }).click();
  await chooser.getByRole('checkbox', { name: 'Compact rows' }).check();
  await chooser.getByRole('button', { name: 'Done' }).click();
  await head('seeds').getByRole('button').click();
  await head('seeds').getByRole('button').click();
  await page.reload();
  await first.filter({ hasText: 'Night Ferry' }).waitFor();
  assert.equal(await head('seeds').getAttribute('aria-sort'), 'descending');
  assert.equal(await head('size').count(), 0);
  assert.ok(Math.abs(await size('name') - initialSize - 40) < 1);
  assert.equal((await first.boundingBox()).height, 28);
  await first.locator('[data-col=availability]', { hasText: '1.90' }).waitFor();
  const ids = await queue.locator('th[data-col]').evaluateAll(cols => cols.map(c => c.dataset.col));
  assert.deepEqual(ids.slice(0, 3), ['name', 'state', 'progress']);
  assert.deepEqual(await first.locator('td[data-col]').evaluateAll(cells => cells.map(c => c.dataset.col)), ids);
  await page.getByRole('button', { name: 'Columns', exact: true }).click();
  await chooser.getByRole('checkbox', { name: 'Compact rows' }).uncheck();
  await chooser.getByRole('button', { name: 'Reset columns' }).click();
  await chooser.getByRole('button', { name: 'Done' }).click();
  assert.equal(await size('name'), initialSize);
  console.log('PASS transfer filters, details and persisted column customization');

  await page.setViewportSize({ width: 390, height: 844 });
  await first.scrollIntoViewIfNeeded();
  await first.getByText('downloading', { exact: true }).waitFor();
  await first.getByText('btn-rpc', { exact: true }).waitFor();
  assert.ok(!(await first.innerText()).includes(jobTag));
  await first.getByText(/62(?:\.0)?%/).waitFor();
  await first.getByText('↓ 878.91 KiB/s', { exact: true }).waitFor();
  for (const name of ['Inspect', 'Pause', 'Globe']) {
    await first.getByRole('button', { name, exact: true }).waitFor();
  }
  assert.ok(await queue.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
  assert.ok(await first.evaluate(row => [...row.querySelectorAll('button')].every(button =>
    button.getBoundingClientRect().height >= 44)));
  console.log('PASS phone row context and touch targets');

  // A table row can grow beyond the requested height. Even a small mismatch
  // accumulates until the keyboard target leaves the virtual window.
  for (const [width, height] of [[768, 174], [1280, 34]]) {
    await page.setViewportSize({ width, height: 800 });
    await page.waitForFunction(expected => {
      const table = document.querySelector('.pipeline-transfers .vscroll-table');
      const rows = table?.querySelectorAll('tr.clickable');
      return rows?.length && [...rows].every(row =>
        Math.abs(row.getBoundingClientRect().height - expected) < 0.5);
    }, height);
    if (width === 768) {
      await queue.getByRole('combobox', { name: 'Sort transfers' }).waitFor();
      assert.ok(await queue.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
    }
  }
  console.log('PASS tablet and desktop transfer row heights after resize');
  // Only an explicit server result may replace the pending state with a shield.
  const completed = { ...rows()[2], category: '', tags: [jobTag, 'ptp-native'] };
  for (const [flags, label] of [
    [{ monarr_verified: false, monarr_import_pending: true }, 'Import pending'],
    [{ monarr_verified: true }, 'Verified'],
    [{}, 'Unverified'],
  ]) {
    stream.send(JSON.stringify({ type: 'transfer_delta', instance_id: 'demo',
      updated: [{ ...completed, ...flags }], removed: [] }));
    await idleName.getByText(label, { exact: true }).waitFor();
    assert.equal(await idleName.locator('.monarr-verified').count(), Number(label === 'Verified'));
    assert.equal(await idle.locator('td[data-col=category]').innerText(), 'Uncategorized');
  }
  console.log('PASS completed downloads, verification changes and uncategorized rows');
  // A full refresh supersedes the last (unverified) delta. A subsequent
  // client health change should refresh the fleet without replaying that delta.
  await mock('transfers', () => ({
    transfers: [...rows().slice(0, 2), { ...completed, monarr_verified: true }],
  }));
  await refresh();
  await idleName.getByText('Verified', { exact: true }).waitFor();
  const fleetRefresh = page.waitForResponse(res => res.url() === base + '/api/v1/qbit/instances');
  stream.send(JSON.stringify({ type: 'client_health_changed', instance_id: 'demo', state: 'fresh' }));
  await fleetRefresh;
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await idleName.locator('.monarr-verified').count(), 1);
  console.log('PASS client health changes preserve newer transfer verification');

  // Hold only the badge response. The list and live rates must remain usable.
  const delayedBadges = async row => {
    await mock('transfers', () => ({ transfers: [...rows().slice(0, 2), row] }));
    let hold;
    const held = new Promise(resolve => { hold = resolve; });
    await page.route(base + '/api/v1/transfers/badges?scope=owned', route =>
      route.request().method() === 'GET' ? hold(route) : route.fallback(), { times: 1 });
    await refresh();
    try { await idleName.getByText('Verifying', { exact: true }).waitFor({ timeout: 4000 }); } catch (e) { console.error('DEBUG_IDLE_HTML:', await idleName.innerHTML()); throw e; }
    assert.equal(await idleName.locator('.monarr-verified').count(), 0);
    return held;
  };
  const liveRate = async (row, speed) => {
    stream.send(JSON.stringify({ type: 'transfer_delta', instance_id: 'demo',
      updated: [{ ...row, upload_rate_bps: speed }], removed: [] }));
    await idle.locator('td[data-col=up]').getByText(speed + ' B/s', { exact: true }).waitFor();
  };
  const eligible = { ...completed, badge_key: 'one', added_at: '2026-01-01T00:00:00Z' };
  const initial = await delayedBadges(eligible);
  await liveRate(eligible, 256);
  badges = [{ badge_key: 'one', monarr_verified: true }];
  await initial.fulfill({ json: { badges } });
  await idleName.getByText('Verified', { exact: true }).waitFor();
  assert.equal(await idle.locator('td[data-col=up]').innerText(), '256 B/s');
  await liveRate(eligible, 512);
  assert.equal(await idleName.locator('.monarr-verified').count(), 1);
  console.log('PASS transfer list and live rates load independently of badges');

  // The hash is unchanged, but the client removed and re-added this torrent.
  badges = [];
  const stale = await delayedBadges({ ...eligible, badge_key: 'two', added_at: '2026-01-02T00:00:00Z' });
  await liveRate({ ...eligible, badge_key: 'three', added_at: '2026-01-03T00:00:00Z' }, 768);
  const received = page.waitForEvent('requestfinished', req => req === stale.request());
  await stale.fulfill({ json: { badges: [{ badge_key: 'two', monarr_verified: true }] } });
  await received;
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.equal(await idleName.locator('.monarr-verified').count(), 0);
  assert.equal(await idle.locator('td[data-col=up]').innerText(), '768 B/s');
  console.log('PASS late badges cannot overwrite a replacement transfer');

  await queue.focus();
  await page.keyboard.press('j');
  const focused = queue.locator('.row-focused', { hasText: 'Night Ferry' });
  await focused.waitFor();
  rates.reverse();
  stream.send(JSON.stringify({ type: 'transfer_delta', instance_id: 'demo', updated: rows(), removed: [] }));
  await first.filter({ hasText: 'Glass Harbor' }).waitFor();
  await focused.waitFor();
  await queue.focus();
  await page.keyboard.press('Space');
  await queue.locator('.row-selected', { hasText: 'Night Ferry' }).waitFor();
  await page.getByRole('searchbox', { name: 'Search transfers' }).fill('Glass');
  await page.getByText(/1 selected · 1 hidden/).waitFor();
  const remove = page.locator('.batch-bar').getByRole('button', { name: 'Remove', exact: true });
  assert.equal(await remove.count(), 0);
  await page.locator('.batch-bar').getByRole('button', { name: 'Show all' }).click();
  // Hidden names are not enough information to choose what to remove.
  await page.getByRole('button', { name: 'Hide info', exact: true }).click();
  await remove.click();
  await page.getByText('Choose Show info, then try again to review what will change.', { exact: true }).waitFor();
  assert.equal(await page.locator('.confirm-layer').count(), 0);
  await page.getByRole('button', { name: 'Show info', exact: true }).click();
  await remove.click();
  console.log('PASS stable keyboard target and hidden-selection protection');

  const dialog = page.locator('.confirm-layer');
  const ack = dialog.getByRole('checkbox');
  const submit = dialog.getByRole('button', { name: /^Remove and / });
  const keep = dialog.locator('[value=torrent_only]');
  const del = dialog.locator('[value=safe_hardlink]');
  await ack.check();
  assert.ok(await submit.isEnabled());
  const request = page.waitForRequest(req =>
    req.url() === batch && req.postDataJSON().action.delete_policy === 'safe_hardlink');
  await del.check();
  await request;
  await dialog.locator('input[type=checkbox]:disabled').waitFor();
  assert.ok(!await ack.isChecked() && await submit.isDisabled());
  await keep.check();
  await dialog.locator('input[type=checkbox]:enabled').waitFor();
  assert.ok(!await ack.isChecked() && await submit.isDisabled());

  // A delayed rejection of the earlier move preview must not replace the newer receipt.
  await ack.check();
  const done = page.waitForEvent('requestfinished', req => req === pending.request());
  await pending.fulfill({ json: { safe_to_remove: false, blocked_transfers: 1 } });
  await done;
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.ok(await ack.isChecked() && await submit.isEnabled());
  await del.check();
  await dialog.getByText(/3 unshared files to move/).waitFor();
  await dialog.getByText(/Files in \.RecycleBin still use disk space/).waitFor();
  await dialog.getByRole('button', { name: 'Remove and move 3 files', exact: true }).waitFor();
  assert.ok(!await ack.isChecked() && await submit.isDisabled());
  await dialog.getByText('Review files to move').click();
  await dialog.getByText('three.mkv').waitFor();
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  assert.deepEqual(errors, []);
  console.log('PASS removal preview reset and stale-response rejection');

  // My Requests must work in a fresh WASM instance with no admin function table.
  let loadedAdmin = false;
  page.on('request', req => {
    if (new URL(req.url()).pathname === '/assets/monarr-admin.wasm') loadedAdmin = true;
  });
  await mock('auth/me', () => ({
    auth_required: true, authenticated: true, is_admin: false, kind: 'session',
    user_id: 'viewer', role: 'requester', username: 'viewer',
  }));
  const title = { title: 'Night Ferry', year: 2024, kind: 'movie', tmdb_id: 37 };
  await mock('requests/tracking', () => ({ items: [{ ...title, source: 'Request', has_request: true,
    stage: 'Action needed', next: 'Review the held transfer in Pipeline.' }] }));
  await mock('requests/mine', () => ({ items: [
    { ...title, status: 'approved', media_status: 'processing' },
    { id: 'pending', title: 'Glass Harbor', kind: 'movie', status: 'pending' },
  ] }));
  await page.goto(base + '/requests/list');
  await page.getByText('The server administrator needs to review this download.').waitFor();
  assert.equal(await page.getByText(/Pipeline/).count(), 0);
  assert.equal(loadedAdmin, false);
  assert.deepEqual(errors, []);
  console.log('PASS cold requester tracking and role-specific guidance');

  const cancelRequest = page.getByRole('button', { name: 'Remove request', exact: true });
  await cancelRequest.click();
  const review = page.getByRole('dialog', { name: 'Remove this request?' });
  await review.getByText('Glass Harbor').waitFor();
  await page.keyboard.press('Escape');
  await review.waitFor({ state: 'detached' });
  assert.ok(await cancelRequest.evaluate(el => el === document.activeElement));
  assert.deepEqual(errors, []);
  console.log('PASS request removal review, cancellation and focus restoration');

  const portalHeader = page.locator('.portal-header');
  const requestTitle = page.getByText('Glass Harbor', { exact: true });
  const trackingDetails = page.getByRole('button', { name: 'Details', exact: true });
  await requestTitle.waitFor();
  await trackingDetails.waitFor();
  await portalHeader.getByRole('button', { name: 'Hide info', exact: true }).click();
  await requestTitle.waitFor({ state: 'hidden' });
  await cancelRequest.waitFor({ state: 'hidden' });
  await trackingDetails.waitFor({ state: 'hidden' });
  await portalHeader.getByRole('button', { name: 'Show info', exact: true }).click();
  await requestTitle.waitFor();
  await cancelRequest.waitFor();
  await trackingDetails.waitFor();
  assert.equal(loadedAdmin, false);
  assert.deepEqual(errors, []);
  console.log('PASS requester privacy hides and restores the title and its actions');

  await mock('issues', () => ({ items: [] }));
  await page.goto(base + '/requests/issues');
  const subject = page.getByRole('textbox', { name: 'Movie or episode', exact: true });
  const problem = page.getByRole('textbox', { name: 'What went wrong?', exact: true });
  const send = page.getByRole('button', { name: 'Send report', exact: true });
  await subject.fill('Glass Harbor');
  await problem.fill('The sound cuts out.');
  await portalHeader.getByRole('button', { name: 'Hide info', exact: true }).click();
  await subject.waitFor({ state: 'hidden' });
  await problem.waitFor({ state: 'hidden' });
  await send.waitFor({ state: 'hidden' });
  await portalHeader.getByRole('button', { name: 'Show info', exact: true }).click();
  await send.waitFor();
  assert.equal(await subject.inputValue(), 'Glass Harbor');
  assert.equal(await problem.inputValue(), 'The sound cuts out.');
  assert.deepEqual(errors, []);
  console.log('PASS issue drafts survive Private mode without offering to send a hidden draft');
});
