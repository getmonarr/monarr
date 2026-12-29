// python3 scripts/verify_catalog_ui.py --automation --binary /path/to/monarr [--assets /path/to/dist]
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

const SHOTS_DIR = process.env.MONARR_AUTOMATION_SHOTS || '';

runWithBrowserSession(async ({ page, base, errors }) => {
  if (SHOTS_DIR) fs.mkdirSync(SHOTS_DIR, { recursive: true });
  const snap = async (name) => {
    if (SHOTS_DIR) await page.screenshot({ path: path.join(SHOTS_DIR, name), fullPage: false });
  };
  const cspViolations = [];
  page.on('console', (msg) => {
    const txt = msg.text();
    if (/Content Security Policy/i.test(txt)) {
      cspViolations.push(txt);
    }
  });

  const socket = base.replace(/^http:/, 'ws:') + '/ws/events?ticket=fixture';
  await page.routeWebSocket(socket, () => {});

  const nowMs = Date.now();
  const agoIso = (mins) => new Date(nowMs - mins * 60_000).toISOString();
  const inIso = (mins) => new Date(nowMs + mins * 60_000).toISOString();

  // Track mutations made during verification.
  const calls = {
    modePatches: [],
    replays: [],
    reconnects: [],
    filterCreates: [],
    filterTests: [],
    jobRetries: [],
    hygienePreviews: 0,
    hygieneExecs: 0,
    retentionEvals: 0,
    retentionPreviews: 0,
    retentionExecs: [],
    policyPreviews: 0,
    policyApplies: [],
  };

  let listenOnly = false;
  let connected = false;
  let customFilters = [];
  let jobRequests = [];

  await page.route(base + '/**', async (route) => {
    const req = route.request();
    const u = new URL(req.url());
    const p = u.pathname;
    const m = req.method();

    if (p === '/api/v1/auth/ws-ticket' && m === 'POST') {
      return route.fulfill({ json: { ticket: 'fixture' } });
    }
    if (p === '/api/v1/status' && m === 'GET') {
      const resp = await route.fetch();
      const data = await resp.json();
      data.postprocess_available = true;
      return route.fulfill({ response: resp, json: data });
    }
    if (p === '/api/v1/guardian/audit' && m === 'GET') {
      return route.fulfill({
        json: { summary: { active_rules: 0, pending_prunes: 0 }, entries: [] },
      });
    }
    if (p === '/api/v1/transfers/routing' && m === 'GET') {
      return route.fulfill({
        json: { instances: [], routes: [], vpn_issues: [] },
      });
    }
    if (p === '/api/v1/transfers' && m === 'GET') {
      return route.fulfill({
        json: {
          transfers: [],
          items: [],
          summary: { total: 0, downloading: 0, seeding: 0, attention: 0 },
        },
      });
    }
    if (p === '/api/v1/qbit/instances' && m === 'GET') {
      return route.fulfill({ json: { instances: [] } });
    }
    if (p === '/api/v1/modules' && m === 'GET') {
      return route.fulfill({
        json: {
          modules: [
            'racer',
            'retention',
            'policy-sync',
            'notifications',
            'media-subtitles',
            'transcode',
            'integrity',
            'plex',
            'guardian',
            'media-tv',
            'media-movies',
            'bt-external',
          ].map((id) => ({ id, compiled: true, enabled: true, state: 'running' })),
        },
      });
    }
    if (p === '/api/v1/tv-alerts' && m === 'GET') {
      return route.fulfill({ json: { alerts: [] } });
    }
    if (p === '/api/v1/racer/status' && m === 'GET') {
      const btnChat = Array.from({ length: 36 }, (_, i) => ({
        at: agoIso(50 - i),
        kind: i === 0 ? 'self' : 'msg',
        sender: i === 0 ? 'fixture_bot' : 'member' + (i % 4),
        text: i === 1 ? '[TOPIC] [ .:BTN:. ] [ SITE: UP | TRACKER: UP ]' : `chat line ${i}`,
        is_self: i === 0,
      }));
      const btnAnn = Array.from({ length: 31 }, (_, i) => ({
        at: agoIso(40 - i),
        kind: 'announce',
        sender: 'BTN',
        text: `Announce ${i}: Nature.S22E04.1080p.WEB-DL`,
        is_self: false,
      }));
      return route.fulfill({
        json: {
          module_enabled: true,
          listen_only: listenOnly,
          kill_switched: false,
          network_kill_switches: {},
          outbound_messages_sent: 0,
          staged_secrets_count: 0,
          definitions_count: 14,
          filter_count: customFilters.length,
          outbound_audit: [],
          networks: [
            {
              name: 'btn',
              network_id: 'net-btn',
              connected,
              tracker_preset: 'btn',
              server: 'irc.broadcasthe.net',
              port: 6697,
              nick: 'fixture_bot',
              joined_channels: connected ? ['#btn-announce'] : [],
              reconnect_count: connected ? 1 : 3,
              announces_seen: connected ? 100 : 0,
              last_announce_at: agoIso(2),
              last_error: connected ? null : 'TLS handshake timeout',
            },
          ],
          recent_announces: [],
          channel_transcripts: {
            'btn:#BTN': btnChat,
            'btn:#btn-announce': btnAnn,
          },
        },
      });
    }
    if (p === '/api/v1/racer/settings' && m === 'PATCH') {
      const body = req.postDataJSON();
      calls.modePatches.push(body);
      listenOnly = Boolean(body.listen_only);
      return route.fulfill({ json: { listen_only: listenOnly } });
    }
    if (p === '/api/v1/racer/networks' && m === 'GET') {
      return route.fulfill({
        json: {
          networks: [
            {
              id: 'net-btn',
              name: 'btn',
              enabled: true,
              server: 'irc.broadcasthe.net',
              port: 6697,
              nick: 'fixture_bot',
              use_tls: true,
              channels: ['#btn-announce'],
            },
          ],
        },
      });
    }
    if (p === '/api/v1/racer/networks/net-btn/reconnect' && m === 'POST') {
      calls.reconnects.push(req.postDataJSON());
      connected = true;
      return route.fulfill({ json: { ok: true } });
    }
    if (p === '/api/v1/racer/announces' && m === 'GET') {
      return route.fulfill({
        json: {
          count: 3,
          stats: {
            total_24h: 100,
            by_decision: { matched: 72, rejected: 28 },
          },
          announces: [
            {
              id: 'ann-1',
              tracker_key: 'btn',
              channel: '#btn-announce',
              sender: 'BTN',
              title: 'Even.the.Student.Council.Has.Its.Holes.S01E09.REPACK.1080p.ADN.WEB-DL.DDP2.0.H.264-VARYG',
              category: 'Episode',
              size_bytes: 694_681_600,
              is_freeleech: true,
              decision: 'matched',
              download_locator: 'irc://staged/ann-1',
              action_summary: [{ action_type: 'push_client', status: 'ok', latency_ms: 42 }],
              created_at: agoIso(3),
            },
            {
              id: 'ann-2',
              tracker_key: 'btn',
              channel: '#btn-announce',
              sender: 'BTN',
              title: 'NBA.2026.12.25.San.Antonio.Spurs.vs.New.York.Knicks.1080p.WEB.H264-SPORTS',
              category: 'Episode',
              size_bytes: 10_501_201_920,
              is_freeleech: false,
              decision: 'rejected',
              rejection_reason: 'Sports category excluded',
              created_at: agoIso(12),
            },
            {
              id: 'ann-3',
              tracker_key: 'btn',
              channel: '#btn-announce',
              sender: 'BTN',
              title: 'Nature.S22E04.White.Shark.Red.Triangle.NTSC.DVD5-BTN',
              category: 'Episode',
              size_bytes: 3_167_538_380,
              is_freeleech: true,
              decision: 'matched',
              created_at: agoIso(21),
            },
          ],
        },
      });
    }
    if (p.startsWith('/api/v1/racer/announces/') && p.endsWith('/replay') && m === 'POST') {
      calls.replays.push(p);
      return route.fulfill({ json: { matched: true } });
    }
    if (p === '/api/v1/racer/filters' && m === 'GET') {
      return route.fulfill({ json: { filters: customFilters, active_filters: customFilters } });
    }
    if (p === '/api/v1/racer/filters' && m === 'POST') {
      const body = req.postDataJSON();
      calls.filterCreates.push(body);
      const row = {
        id: 'flt-1',
        name: body.name,
        enabled: body.enabled ?? true,
        priority: body.priority ?? 0,
        filter_json: body,
        actions: [],
      };
      customFilters = [row];
      return route.fulfill({ json: row });
    }
    if (p === '/api/v1/racer/filters/test' && m === 'POST') {
      calls.filterTests.push(req.postDataJSON());
      return route.fulfill({
        json: { matched: true, matched_filter_name: 'BTN 1080p FL', rejections: [] },
      });
    }
    if (p === '/api/v1/postprocess/jobs' && m === 'GET') {
      jobRequests.push(u.search);
      const all = [
        {
          id: 'job-fail',
          job_kind: 'subtitle_fetch',
          module_id: 'media-subtitles',
          status: 'dead_letter',
          attempts: 5,
          max_attempts: 5,
          updated_at: agoIso(60),
          last_error: 'HTTP 423 Locked from provider',
          detail_json: { title: 'Glass Harbor', season: 1, episode: 2, missing_languages: ['en'] },
        },
        {
          id: 'job-blk',
          job_kind: 'subtitle_fetch',
          module_id: 'media-subtitles',
          status: 'blocked',
          attempts: 1,
          max_attempts: 5,
          updated_at: agoIso(90),
          last_error: 'audio exclusion requires current audio track languages',
          detail_json: { title: 'Night Ferry', season: 2, episode: 1 },
        },
        {
          id: 'job-retry',
          job_kind: 'subtitle_sync',
          module_id: 'media-subtitles',
          status: 'retry_wait',
          attempts: 2,
          max_attempts: 5,
          next_run_at: inIso(14),
          updated_at: agoIso(5),
          detail_json: { title: 'Tide Pools', season: 1, episode: 4 },
        },
        {
          id: 'job-run',
          job_kind: 'feed_mediainfo_probe',
          module_id: 'media-feeds',
          status: 'running',
          attempts: 1,
          max_attempts: 3,
          updated_at: agoIso(1),
          detail_json: { title: 'Harbor Dispatch' },
        },
        {
          id: 'job-ok',
          job_kind: 'subtitle_fetch',
          module_id: 'media-subtitles',
          status: 'succeeded',
          attempts: 1,
          max_attempts: 5,
          updated_at: agoIso(45),
          detail_json: { title: 'Winter Crossing', season: 1, episode: 1, language: 'en' },
          result_json: { downloaded_count: 0 },
        },
      ];
      const stParam = u.searchParams.get('status');
      const allowed = stParam ? new Set(stParam.split(',')) : null;
      const items = allowed ? all.filter((j) => allowed.has(j.status)) : all;
      return route.fulfill({
        json: {
          total: 204,
          counts: {
            running: 1,
            queued: 0,
            retry_wait: 1,
            dead_letter: 1,
            blocked: 1,
            succeeded: 200,
          },
          jobs: items,
        },
      });
    }
    if (p.startsWith('/api/v1/postprocess/jobs/') && p.endsWith('/retry') && m === 'POST') {
      calls.jobRetries.push(p);
      return route.fulfill({ json: { ok: true } });
    }
    if (p === '/api/v1/hygiene/evaluate' && m === 'POST') {
      calls.hygienePreviews += 1;
      return route.fulfill({
        json: calls.hygienePreviews === 1
          ? { deferred: true, reason: '1 active Plex stream (Direct Play)' }
          : { dry_run: true, evaluated: 2, flagged: 1, outcomes: [{release_title:'Stalled transfer',action_taken:'dry_run',verdict:'stalled'}] },
      });
    }
    if (p === '/api/v1/hygiene/execute' && m === 'POST') {
      calls.hygieneExecs += 1;
      return route.fulfill({ json: { evaluated: 0, flagged: 0, removed_count: 0, quarantined_count: 0 } });
    }
    if (p === '/api/v1/retention/queue' && m === 'GET') {
      return route.fulfill({
        json: {
          queue: [
            {
              id: 'ret-1',
              catalog_item_id: 'title-1',
              title: 'Old Anthology S01',
              status: 'queued',
              eligible_at: agoIso(10),
              verdict_json: { reasons: ['Unwatched > 90d'] },
            },
          ],
        },
      });
    }
    if (p === '/api/v1/retention/rules' && m === 'GET') {
      return route.fulfill({
        json: {
          rules: [
            {
              id: 'rule-1',
              name: 'Unwatched TV 90d',
              media_kind: 'tv',
              min_unwatched_days: 90,
              grace_days: 7,
              enabled: true,
              dry_run: true,
            },
          ],
        },
      });
    }
    if (p === '/api/v1/retention/evaluate' && m === 'POST') {
      calls.retentionEvals += 1;
      return route.fulfill({
        json: { dry_run: true, threshold_days: 90, total_evaluated: 12, eligible_count: 1, blocked_by_safety_count: 2, candidates: [] },
      });
    }
    if (p === '/api/v1/retention/queue/execute' && m === 'POST') {
      const body = req.postDataJSON() || {};
      if (body.dry_run) {
        calls.retentionPreviews += 1;
        return route.fulfill({
          json: {
            dry_run: true,
            evaluated: 1,
            review_digest: 'rev-digest-abc',
            policy_digest: 'pol-digest-xyz',
            would_prune: 1, entries: [{ id: 'ret-1', catalog_item_id: 'title-1', outcome: 'would_prune' }],
          },
        });
      }
      calls.retentionExecs.push(body);
      return route.fulfill({ json: { dry_run: false, evaluated: 1, pruned: 1 } });
    }
    if (p === '/api/v1/policy/bundles' && m === 'GET') {
      return route.fulfill({
        json: {
          bundles: [
            {
              spec: { id: 'trash-hd', name: 'TRaSH HD Bluray', source: 'TRaSH', target_kind: 'movie', revision: '2026.12', custom_format_count: 18 },
              synced_revision: '2026.11',
              drift_detected: true,
            },
          ],
        },
      });
    }
    if (p === '/api/v1/policy/sync' && m === 'POST') {
      const body = req.postDataJSON() || {};
      if (body.dry_run) {
        calls.policyPreviews += 1;
        return route.fulfill({
          json: {
            bundle_id: body.bundle_id,
            profile_name: 'HD Bluray',
            dry_run: true,
            custom_format_count: 18,
            drift_summary: '2 scoring updates ready',
            review_id: 'pol-rev-1',
            local_preview_revision: 'lp-rev-1',
            content_digest: 'sha-pol-1',
          },
        });
      }
      calls.policyApplies.push(body);
      return route.fulfill({ json: { applied: true } });
    }
    if (p === '/api/v1/notifications' && m === 'GET') {
      return route.fulfill({ json: { channels: [] } });
    }
    if (m === 'GET') return route.fallback();
    return route.fulfill({ json: { ok: true } });
  });

  const checkHealth = async (label, expectMobileTargets = false) => {
    const info = await page.evaluate((mobile) => {
      const doc = document.documentElement;
      const bodyText = document.body.innerText || '';
      const badText = /\bNaN\b|\bundefined\b|\[object Object\]/.test(bodyText);
      const smallTargets = [];
      if (mobile) {
        for (const el of document.querySelectorAll('.automation-page button, .automation-page input[type="search"]')) {
          const rect = el.getBoundingClientRect();
          if (rect.width > 0 && rect.height > 0 && rect.height < 43.5) {
            smallTargets.push({ text: (el.innerText || el.getAttribute('aria-label') || '').slice(0, 30), h: Math.round(rect.height) });
          }
        }
      }
      return {
        overflow: doc.scrollWidth - doc.clientWidth,
        scrollWidth: doc.scrollWidth,
        clientWidth: doc.clientWidth,
        badText,
        smallTargets,
      };
    }, expectMobileTargets);
    assert.ok(info.overflow <= 0, `${label}: horizontal overflow ${info.overflow}px (${info.scrollWidth} > ${info.clientWidth})`);
    assert.equal(info.badText, false, `${label}: found NaN/undefined/[object Object] in body text`);
    assert.deepEqual(info.smallTargets, [], `${label}: mobile controls < 44px: ${JSON.stringify(info.smallTargets)}`);
  };

  // --- Scenario A: Disconnected btn fault parity (Desktop Light & Dark + Mobile) ---
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/ops/automation');
  await page.getByRole('heading', { name: /1 IRC network disconnected\./ }).waitFor();
  await page.getByText('Monarr checks releases against monitored titles').waitFor();
  assert.equal(await page.locator('.auto-disclosure').first().getAttribute('open'), null, 'Transcripts must start collapsed');

  // Verify Networks card is above the fold on desktop
  const netTop = await page.locator('.auto-net-row.fault').first().evaluate((el) => el.getBoundingClientRect().top);
  assert.ok(netTop < 600, `Expected disconnected network card above fold, got top=${netTop}`);

  // Screenshot Desktop Light (disconnected fault state mirroring user screenshot)
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await page.waitForTimeout(150);
  await checkHealth('desktop-light-irc');
  await snap('automation-desktop-light.png');

  // Screenshot Desktop Dark
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  await page.waitForTimeout(150);
  await checkHealth('desktop-dark-irc');
  await snap('automation-desktop-dark.png');

  // Private mode keeps the layout and removes names from the accessible tree.
  await page.evaluate(() => { document.documentElement.dataset.incognito = 'true'; });
  const masked = page.locator('.auto-row-title.sensitive-text').first();
  assert.equal(await masked.evaluate(el => getComputedStyle(el).visibility), 'hidden');
  await page.evaluate(() => { delete document.documentElement.dataset.incognito; document.documentElement.dataset.theme = 'light'; });

  // Test Transcripts opens with #btn-announce selected BEFORE #BTN
  const txDetails = page.locator('.auto-disclosure').first();
  await txDetails.locator('summary').click();
  await txDetails.locator('.chip.active', { hasText: '#btn-announce' }).waitFor();

  // Expand announce row & replay
  await page.locator('.auto-row-title').first().click();
  await page.locator('.auto-row-detail').waitFor();
  await page.locator('.auto-announce-row').first().getByRole('button', { name: 'Replay' }).click();
  await page.getByText('Announce replayed — filter matched').waitFor();
  assert.equal(calls.replays.length, 1);

  // Switch Auto-download -> Listen only (immediate) then Listen only -> Auto-download (2-phase confirm)
  await page.getByRole('button', { name: 'Listen only' }).click();
  await page.waitForTimeout(200);
  assert.equal(calls.modePatches.length, 1);
  assert.equal(calls.modePatches[0].listen_only, true);

  await page.getByRole('button', { name: 'Auto-download' }).click();
  const confirm = page.locator('.confirm-layer');
  await confirm.getByText('Enable IRC Auto-download?').waitFor();
  assert.equal(calls.modePatches.length, 1, 'Auto-download must not apply before confirm');
  await confirm.getByRole('checkbox').check();
  await confirm.getByRole('button', { name: 'Enable Auto-download' }).click();
  await confirm.waitFor({ state: 'detached' });
  assert.equal(calls.modePatches.length, 2);
  assert.equal(calls.modePatches[1].listen_only, false);

  // Create custom filter + dry-run test
  await page.getByRole('button', { name: '+ New filter' }).click();
  await page.getByLabel('Filter name').fill('BTN 1080p FL');
  await page.getByLabel('Tracker').fill('btn');
  await page.getByRole('button', { name: 'Save filter' }).click();
  await page.getByText('BTN 1080p FL').waitFor();
  assert.equal(calls.filterCreates.length, 1);

  await page.getByRole('button', { name: 'Test line' }).click();
  await page.getByLabel('Test announce line').fill('Show.S01E01.1080p.WEB-DL');
  await page.getByRole('button', { name: 'Check filters' }).click();
  await page.getByText('Matched: BTN 1080p FL').waitFor();
  assert.equal(calls.filterTests.length, 1);

  // Mobile 390x844 Light check & screenshot
  await page.setViewportSize({ width: 390, height: 844 });
  await page.waitForTimeout(150);
  await checkHealth('mobile-light-irc', true);
  await snap('automation-mobile-light.png');

  // --- Scenario B: Worker Queue, Maintenance (Plex deferral callout), Retention & Policy ---
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.getByRole('tab', { name: /Worker Queue/ }).click();
  await page.getByText('No matches found').waitFor();
  await page.getByText('Finished on attempt 1').waitFor();
  await page.getByText('Auto-rechecks ≥24h').waitFor();
  await page.getByRole('button', { name: 'Re-run' }).waitFor();
  // Bulk retry must exclude "blocked" (only dead_letter + retry_wait = 2).
  await page.getByRole('button', { name: 'Retry waiting/failed (2)' }).waitFor();
  await checkHealth('desktop-light-worker');
  await snap('automation-worker-desktop.png');
  assert.ok(jobRequests.length >= 1, 'Expected postprocess jobs fetch');

  // A deferred check, a completed preview and an execution have different consequences.
  await page.getByRole('tab', { name: /^Maintenance/ }).click();
  const reviewCleanup = page.getByRole('button', { name: 'Review cleanup', exact: true });
  const previewCleanup = page.getByRole('button', { name: 'Preview cleanup' });
  assert.equal(await reviewCleanup.count(), 0);
  await previewCleanup.click();
  await page.getByText('Maintenance Paused During Active Plex Playback').waitFor();
  await page.getByRole('button', { name: 'Open Plex' }).waitFor();
  assert.equal(await reviewCleanup.count(), 0, 'Deferred checks must keep cleanup locked');
  await previewCleanup.click();
  await page.getByRole('cell', {name:'Stalled transfer', exact:true}).waitFor();
  await reviewCleanup.waitFor();
  assert.equal(calls.hygieneExecs, 0);
  await checkHealth('desktop-light-maintenance');

  // Retention & Policies: Preview due removals -> review digests -> live confirm; Policy bundle preview -> apply
  await page.getByRole('tab', { name: /Retention & Policies/ }).click();
  const execRet = page.getByRole('button', { name: 'Review removal' });
  assert.equal(await execRet.count(), 0, 'Only reviewed removals can proceed');
  await page.getByRole('button', { name: 'Preview due removals' }).click();
  await page.getByText('Review proposed changes').waitFor();
  assert.equal(await execRet.isDisabled(), false, 'Execute due removals must unlock after preview');
  await execRet.click();
  await confirm.getByText('Move reviewed titles to the recycle bin?').waitFor();
  await confirm.getByRole('checkbox').check();
  await confirm.getByRole('button', { name: 'Move to recycle bin' }).click();
  await confirm.waitFor({ state: 'detached' });
  assert.equal(calls.retentionExecs.length, 1);
  assert.equal(calls.retentionExecs[0].review_digest, 'rev-digest-abc');
  assert.equal(calls.retentionExecs[0].policy_digest, 'pol-digest-xyz');

  const presets = page.locator('details').filter({hasText:/Browse presets|updated preset/}).first();
  if (await presets.getAttribute('open') === null) await presets.locator('summary').click();
  await page.getByRole('button', { name: 'Preview preset' }).click();
  await page.getByRole('button', { name: 'Review changes' }).click();
  await confirm.getByText('Apply quality preset — HD Bluray').waitFor();
  await confirm.getByRole('checkbox').check();
  await confirm.getByRole('button', { name: 'Apply preset' }).click();
  await confirm.waitFor({ state: 'detached' });
  assert.equal(calls.policyApplies.length, 1);
  assert.equal(calls.policyApplies[0].review_id, 'pol-rev-1');
  assert.equal(calls.policyApplies[0].local_preview_revision, 'lp-rev-1');
  await checkHealth('desktop-light-retention');

  assert.deepEqual(cspViolations, [], `CSP violations detected: ${JSON.stringify(cspViolations)}`);
  assert.deepEqual(errors, [], `Console/page errors detected: ${JSON.stringify(errors)}`);
  console.log('PASS automation_ui_hfe_csp_responsive_workflows');
});
