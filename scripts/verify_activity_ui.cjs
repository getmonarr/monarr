// python3 scripts/verify_catalog_ui.py --activity --binary /path/to/monarr [--assets /path/to/dist]
'use strict';
const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { readFileSync } = require('node:fs');
const path = require('node:path');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

runWithBrowserSession(async ({ page, base, errors }) => {
  // A cold Pipeline link also needs the matching split module and its loader.
  const assets = process.env.MONARR_TEST_ASSETS;
  if (assets) {
    await page.route(base + '/assets/monarr-ui.css*', route => route.fulfill({
      path: path.join(assets, 'monarr_ui.css'), contentType: 'text/css',
    }));
    const body = readFileSync(path.join(assets, 'monarr_admin.wasm'));
    const version = createHash('sha256').update(body).digest('hex').slice(0, 16);
    await page.route(base + '/assets/monarr-admin.wasm*', route => route.fulfill({
      body, contentType: 'application/wasm', headers: { ETag: '"' + version + '"' },
    }));
    await page.route(base + '/assets/monarr-boot.js*', route => route.fulfill({
      path: path.join(assets, 'monarr_boot.js'), contentType: 'application/javascript',
    }));
  }
  const rates = [900000, 450000];
  const rows = () => ['Night Ferry', 'Glass Harbor'].map((name, i) => ({
    name, backend: 'qbittorrent', instance_id: 'demo', progress: i ? 0.12 : 0.62,
    info_hash: (i ? 'b' : 'a').repeat(40), client_state: 'downloading',
    state: 'downloading', download_rate_bps: rates[i], total_bytes: 2e9,
    num_seeds: i ? 2 : 10, num_complete: 36, num_leechs: i ? 4 : 1, num_incomplete: 8,
    availability: i ? 1.5 : 1.9, category: i ? 'series' : 'movies',
  })).concat({
    name: 'Winter Crossing', backend: 'qbittorrent', instance_id: 'demo', info_hash: 'c'.repeat(40),
    state: 'seeding', client_state: 'stalledUP', progress: 1, tracker_domain: 'tracker.example',
    category: 'cross-seed', tags: ['Cross-Seed', 'keep', 'archive'], is_private: true,
    total_bytes: 966000000, uploaded_bytes: 530000000, ratio: 0.55, seeding_time_secs: 32100000,
  });
  const batch = base + '/api/v1/transfers/batch';
  // Use a local event stream. Never issue a real ticket or contact a client.
  const socket = base.replace(/^http:/, 'ws:') + '/ws/events?ticket=fixture';
  let stream;
  await page.routeWebSocket(socket, ws => { stream = ws; });
  let pending;
  let delayDelete = true;
  // Never forward mutations, including malformed or unexpected batch requests.
  await page.route(base + '/**', async route => {
    const request = route.request();
    if (request.method() === 'GET') return route.fallback();
    if (request.url() === base + '/api/v1/auth/ws-ticket' && request.method() === 'POST' &&
        request.postDataJSON().scope === 'events') {
      return route.fulfill({ json: { ticket: 'fixture' } });
    }
    if (request.url() === batch && request.method() === 'POST') {
      const body = request.postDataJSON();
      const policy = body.action?.delete_policy;
      if (body.dry_run === true && body.action?.action === 'remove' &&
          body.hashes?.length === 1 && body.hashes[0] === rows()[0].info_hash &&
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
  await mock('transfers?summary=true', () => ({
    total: rows().length, active: 2, download_rate_bps: 1350000, upload_rate_bps: 0,
  }));
  await mock('qbit/fleet/ip-audit', () => ({ distinct_ips: [], max_allowed: 3 }));
  await mock('qbit/instances', () => ({ instances: [{ instance_id: 'demo', reachable: true }] }));
  await mock('transfers/routing', () => ({
    default_backend: 'qbittorrent', registered_backends: ['qbittorrent'],
    clients: [{ backend: 'qbittorrent', reachable: true }],
  }));
  await mock('guardian/audit', () => ({ entries: [] }));

  await page.goto(base + '/pipeline/transfers');
  const queue = page.getByRole('region', { name: 'Transfer queue' });
  const first = queue.locator('tr.clickable').first();
  await first.filter({ hasText: 'Night Ferry' }).waitFor();
  console.log('PASS cold transfer route');

  await page.setViewportSize({ width: 1920, height: 960 });
  await page.evaluate(() => { document.documentElement.dataset.scale = '125'; });
  const idle = queue.locator('tr.clickable', { hasText: 'Winter Crossing' });
  await idle.getByText('seeding (idle)', { exact: true }).waitFor();
  assert.equal(await idle.getByText(/^cross-seed$/i).count(), 0);
  for (const tag of ['keep', 'archive']) await idle.getByText(tag, { exact: true }).waitFor();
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
  await sidebar.getByRole('button', { name: /^keep / }).click();
  await page.getByText('1 of 3 shown').waitFor();
  await idle.waitFor();
  await page.getByRole('button', { name: 'Clear filters' }).click();
  await first.locator('[data-col=seeds]', { hasText: '10 (36)' }).waitFor();
  await first.locator('.queue-name').click();
  const details = page.getByRole('region', { name: 'Transfer details' });
  await details.getByText('1.90', { exact: true }).waitFor();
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

  // A delayed rejection of the earlier delete preview must not replace the newer receipt.
  await ack.check();
  const done = page.waitForEvent('requestfinished', req => req === pending.request());
  await pending.fulfill({ json: { safe_to_remove: false, blocked_transfers: 1 } });
  await done;
  await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  assert.ok(await ack.isChecked() && await submit.isEnabled());
  await del.check();
  await dialog.getByText(/3 unshared files to delete/).waitFor();
  assert.ok(!await ack.isChecked() && await submit.isDisabled());
  await dialog.getByText('Review files to delete').click();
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
});
