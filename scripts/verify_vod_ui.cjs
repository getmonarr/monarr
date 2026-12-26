// Offline loopback Playwright verification for the rebuilt Live TV VOD & Series Explorer.
// Env: MONARR_TEST_URL=http://127.0.0.1:<port> MONARR_TEST_TOKEN=<token> CHROME_BIN=/path/to/chromium
// Optional env: MONARR_TEST_ASSETS=/path/to/dist VOD_SCREENSHOT_DIR=/path/to/dir
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const zlib = require('node:zlib');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

// Minimal pure-Node PNG encoder for deterministic 2:3 poster artwork fixtures.
const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    t[i] = c >>> 0;
  }
  return t;
})();
function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}
function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length, 0);
  const tag = Buffer.from(type, 'ascii');
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(Buffer.concat([tag, data])), 0);
  return Buffer.concat([len, tag, data, crc]);
}
function makePosterPng(rgbTop, rgbBot, rgbAccent) {
  const w = 120;
  const h = 180;
  const raw = Buffer.alloc(h * (1 + w * 3));
  for (let y = 0; y < h; y++) {
    const t = y / (h - 1);
    const row = y * (1 + w * 3);
    raw[row] = 0;
    for (let x = 0; x < w; x++) {
      const i = row + 1 + x * 3;
      const stripe = (y > h * 0.62 && y < h * 0.69 && x > w * 0.14 && x < w * 0.72) ||
        (x > w * 0.14 && x < w * 0.34 && y > h * 0.16 && y < h * 0.24);
      const wave = Math.sin((x * 0.06) + (y * 0.035)) * 14;
      const src = stripe ? rgbAccent : [
        rgbTop[0] + (rgbBot[0] - rgbTop[0]) * t + wave,
        rgbTop[1] + (rgbBot[1] - rgbTop[1]) * t + wave * 0.6,
        rgbTop[2] + (rgbBot[2] - rgbTop[2]) * t - wave * 0.4,
      ];
      raw[i] = Math.max(0, Math.min(255, Math.round(src[0])));
      raw[i + 1] = Math.max(0, Math.min(255, Math.round(src[1])));
      raw[i + 2] = Math.max(0, Math.min(255, Math.round(src[2])));
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 2; // RGB
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0)),
  ]);
}

const PALETTES = [
  [[22, 54, 88], [10, 22, 38], [94, 198, 240]],
  [[68, 34, 42], [20, 14, 24], [240, 152, 92]],
  [[28, 66, 56], [12, 26, 26], [156, 218, 178]],
  [[56, 42, 84], [18, 14, 34], [204, 174, 248]],
  [[82, 58, 28], [26, 20, 14], [244, 212, 128]],
  [[36, 46, 60], [12, 16, 22], [176, 204, 228]],
];

const POSTERS = PALETTES.map(([a, b, c]) => makePosterPng(a, b, c));
const SHOT_DIR = process.env.VOD_SCREENSHOT_DIR || '';
async function maybeShot(page, name) {
  if (!SHOT_DIR) return;
  fs.mkdirSync(SHOT_DIR, { recursive: true });
  await page.screenshot({ path: path.join(SHOT_DIR, name), fullPage: false });
}

runWithBrowserSession(async ({ page, base, errors }) => {
  const cspErrors = [];
  const consoleErrors = [];
  page.on('console', msg => {
    const txt = msg.text();
    if (msg.type() === 'error') {
      if (txt.includes('Content Security Policy')) cspErrors.push(txt);
      // Ignore synthetic corrupted-image decode noise from the broken-poster fallback fixture.
      else if (!txt.includes('vod_broken')) consoleErrors.push(txt);
    }
  });

  const socket = base.replace(/^http:/, 'ws:') + '/ws/events?ticket=fixture';
  await page.routeWebSocket(socket, () => {});

  const categories = {
    movie: [
      { category_name: 'Documentary', item_count: 42100 },
      { category_name: 'Drama', item_count: 38900 },
      { category_name: 'Action', item_count: 29400 },
      { category_name: 'Comedy', item_count: 26800 },
      { category_name: 'Horror', item_count: 18400 },
      { category_name: 'Sci-Fi', item_count: 12100 },
      { category_name: 'Animation', item_count: 9200 },
      { category_name: 'Thriller', item_count: 8700 },
      { category_name: 'Classic Westerns', item_count: 1240 },
      { category_name: 'Unlabeled Movies', item_count: 890 },
    ],
    series: [
      { category_name: 'Prestige Drama', item_count: 18200 },
      { category_name: 'Sci-Fi & Fantasy', item_count: 11400 },
      { category_name: 'Docuseries', item_count: 9800 },
      { category_name: 'Comedy', item_count: 8720 },
    ],
  };

  const movies = [
    {
      id: 'mv-1', vod_kind: 'movie', title: 'Northern Signal (2026)', year: 2026,
      category_name: 'Sci-Fi', container_ext: 'mkv', tmdb_id: 901122, rating: 8.6,
      genre: 'Sci-Fi, Mystery', plot: 'An arctic relay team decodes a recurring signal buried beneath glacial ice.',
      poster_url: '/livetv/logo/fixture/vod_0', in_library: true, download_status: 'completed',
    },
    {
      id: 'mv-2', vod_kind: 'movie', title: 'Glass Harbor (2025)', year: 2025,
      category_name: 'Drama', container_ext: 'mkv', tmdb_id: 804511, rating: 7.9,
      genre: 'Drama', plot: 'Two harbor pilots face the final winter crossing of a decommissioned ferry line.',
      poster_url: '/livetv/logo/fixture/vod_1', in_library: false, download_status: 'downloading',
      download_id: 'vdl-active', download_bytes: 420000000, download_total_bytes: 1000000000,
    },
    {
      id: 'mv-3', vod_kind: 'movie', title: 'Midnight Dispatch (2025)', year: 2025,
      category_name: 'Thriller', container_ext: 'mp4', tmdb_id: 778201, rating: 7.4,
      genre: 'Thriller', plot: 'A night-shift air traffic controller uncovers an unscheduled cargo route.',
      poster_url: '/livetv/logo/fixture/vod_2', in_library: false, download_status: 'failed',
      download_id: 'vdl-fail', download_error: 'upstream returned HTTP 503',
    },
    {
      id: 'mv-4', vod_kind: 'movie', title: 'Paper Lanterns (2024)', year: 2024,
      category_name: 'Documentary', container_ext: 'mkv', tmdb_id: 660102, rating: 8.1,
      genre: 'Documentary', plot: 'Inside the last family-run coastal observatory restoring century-old charts.',
      poster_url: '/livetv/logo/fixture/vod_broken', in_library: false,
    },
    {
      id: 'mv-5', vod_kind: 'movie', title: 'Salt & Cedar (2024)', year: 2024,
      category_name: 'Documentary', container_ext: 'mkv', rating: 7.5,
      poster_url: '/livetv/logo/fixture/vod_3', in_library: false,
    },
    {
      id: 'mv-6', vod_kind: 'movie', title: 'Meridian Line (2023)', year: 2023,
      category_name: 'Action', container_ext: 'mkv', rating: 7.2,
      poster_url: '/livetv/logo/fixture/vod_4', in_library: false,
    },
    {
      id: 'mv-7', vod_kind: 'movie', title: 'Quiet Orbit (2022)', year: 2022,
      category_name: 'Sci-Fi', container_ext: 'mp4', rating: 8.0,
      poster_url: '/livetv/logo/fixture/vod_5', in_library: false,
    },
    {
      id: 'mv-8', vod_kind: 'movie', title: 'Red Lantern Cafe (2021)', year: 2021,
      category_name: 'Comedy', container_ext: 'mkv', rating: 6.9,
      poster_url: '/livetv/logo/fixture/vod_0', in_library: false,
    },
    {
      id: 'mv-9', vod_kind: 'movie', title: 'Cedar Ridge (2019)', year: 2019,
      category_name: 'Horror', container_ext: 'ts', rating: 6.5,
      poster_url: '/livetv/logo/fixture/vod_1', in_library: false,
    },
    {
      id: 'mv-10', vod_kind: 'movie', title: 'Blueprints of Rain (2018)', year: 2018,
      category_name: 'Drama', container_ext: 'mkv', rating: 7.8,
      poster_url: '/livetv/logo/fixture/vod_2', in_library: false,
    },
    {
      id: 'mv-11', vod_kind: 'movie', title: 'Iron Timber (2015)', year: 2015,
      category_name: 'Action', container_ext: 'mkv', rating: 7.1,
      poster_url: '/livetv/logo/fixture/vod_3', in_library: false,
    },
    {
      id: 'mv-12', vod_kind: 'movie', title: 'Harbor Archive (1988)', year: 1988,
      category_name: 'Classic Westerns', container_ext: 'mp4', rating: 8.3,
      poster_url: null, in_library: false,
    },
  ];

  const series = [
    {
      id: 'sr-1', vod_kind: 'series', title: 'Night Ferry (2025)', year: 2025,
      category_name: 'Prestige Drama', tmdb_id: 551001, rating: 8.8,
      genre: 'Drama, Thriller', plot: 'Cross-channel detectives untangle a decade of missing freight manifests.',
      poster_url: '/livetv/logo/fixture/vod_0', in_library: false,
    },
    {
      id: 'sr-2', vod_kind: 'series', title: 'Signal Zero (2024)', year: 2024,
      category_name: 'Sci-Fi & Fantasy', rating: 8.2,
      poster_url: '/livetv/logo/fixture/vod_3', in_library: true, download_status: 'completed',
    },
  ];

  let downloads = [
    {
      id: 'vdl-active', mapping_id: 'mv-2', vod_kind: 'movie', external_id: '2',
      title: 'Glass Harbor', status: 'downloading', bytes_downloaded: 420000000,
      total_bytes: 1000000000, output_path: null, error_msg: null,
    },
    {
      id: 'vdl-fail', mapping_id: 'mv-3', vod_kind: 'movie', external_id: '3',
      title: 'Midnight Dispatch', status: 'failed', bytes_downloaded: 12000000,
      total_bytes: 900000000, output_path: null, error_msg: 'upstream returned HTTP 503',
    },
    {
      id: 'vdl-done', mapping_id: 'mv-1', vod_kind: 'movie', external_id: '1',
      title: 'Northern Signal', status: 'completed', bytes_downloaded: 2100000000,
      total_bytes: 2100000000, output_path: '/movies/Northern Signal (2026)/Northern Signal.mkv', error_msg: null,
    },
  ];
  const queuedPosts = [];
  let mappingsCalls = 0;

  await page.route(base + '/livetv/logo/fixture/**', route => {
    const u = new URL(route.request().url());
    if (u.pathname.endsWith('/vod_broken')) {
      return route.fulfill({ status: 200, contentType: 'image/png', body: Buffer.from('broken') });
    }
    const idx = parseInt(u.pathname.split('vod_')[1] || '0', 10) % POSTERS.length;
    return route.fulfill({ status: 200, contentType: 'image/png', body: POSTERS[idx] });
  });

  await page.route(base + '/**', async route => {
    const req = route.request();
    const u = new URL(req.url());
    const p = u.pathname;
    if (p === '/api/v1/auth/ws-ticket' && req.method() === 'POST') {
      return route.fulfill({ json: { ticket: 'fixture' } });
    }
    if (p === '/api/v1/modules' && req.method() === 'GET') {
      return route.fulfill({
        json: {
          modules: ['live-tv', 'media-tv', 'media-movies', 'guardian'].map(id => ({
            id, compiled: true, enabled: true, state: 'running',
          })),
        },
      });
    }
    if (p === '/api/v1/livetv/telemetry') {
      return route.fulfill({ json: { active_channels: 0, active_clients: 0 } });
    }
    if (p === '/api/v1/livetv/vod/categories') {
      const k = u.searchParams.get('vod_kind') || 'movie';
      return route.fulfill({ json: { items: categories[k] || [] } });
    }
    if (p === '/api/v1/livetv/vod/downloads' && req.method() === 'GET') {
      return route.fulfill({ json: { items: downloads } });
    }
    if (p === '/api/v1/livetv/vod/downloads' && req.method() === 'POST') {
      const body = req.postDataJSON();
      queuedPosts.push(body);
      const id = `vdl-new-${queuedPosts.length}`;
      const row = {
        id, mapping_id: body.vod_id, vod_kind: body.episode_id ? 'episode' : 'movie',
        external_id: body.episode_id || body.vod_id,
        title: body.title || 'Queued title',
        season_num: body.season_num ?? null, episode_num: body.episode_num ?? null,
        status: 'queued', bytes_downloaded: 0, total_bytes: null, output_path: null, error_msg: null,
      };
      downloads = [row, ...downloads.filter(d => d.id !== id)];
      return route.fulfill({ json: row });
    }
    if (p.startsWith('/api/v1/livetv/vod/downloads/') && p.endsWith('/cancel') && req.method() === 'POST') {
      const id = decodeURIComponent(p.split('/')[6]);
      downloads = downloads.map(d => (d.id === id ? { ...d, status: 'cancelled' } : d));
      return route.fulfill({ json: { cancelled: true, id } });
    }
    if (p === '/api/v1/livetv/vod/mappings') {
      mappingsCalls += 1;
      const k = u.searchParams.get('vod_kind') || 'movie';
      const cat = u.searchParams.get('category_name') || '';
      const q = (u.searchParams.get('search') || '').trim().toLowerCase();
      const sort = u.searchParams.get('sort') || 'year_desc';
      const sw = (u.searchParams.get('starts_with') || '').toLowerCase();
      const fmt = (u.searchParams.get('container_ext') || '').toLowerCase();
      const lib = u.searchParams.get('library_status') || '';
      const ymin = Number(u.searchParams.get('year_min') || 0);
      const ymax = Number(u.searchParams.get('year_max') || 0);
      const lim = Number(u.searchParams.get('limit') || 48);
      const off = Number(u.searchParams.get('offset') || 0);
      let src = (k === 'series' ? series : movies).slice();
      const filtered = Boolean(cat || q || sw || fmt || lib || ymin || ymax);
      if (cat) src = src.filter(x => x.category_name === cat);
      if (q) src = src.filter(x => x.title.toLowerCase().includes(q));
      if (sw === '#') src = src.filter(x => !/^[a-z]/i.test(x.title));
      else if (sw) src = src.filter(x => x.title.toLowerCase().startsWith(sw));
      if (fmt) src = src.filter(x => (x.container_ext || '').toLowerCase() === fmt);
      if (lib === 'in_library') src = src.filter(x => x.in_library);
      if (lib === 'not_in_library') src = src.filter(x => !x.in_library);
      if (ymin) src = src.filter(x => (x.year || 0) >= ymin);
      if (ymax) src = src.filter(x => (x.year || 9999) <= ymax);
      if (sort === 'title_asc') src.sort((a, b) => a.title.localeCompare(b.title));
      else if (sort === 'title_desc') src.sort((a, b) => b.title.localeCompare(a.title));
      else if (sort === 'year_desc') src.sort((a, b) => (b.year || 0) - (a.year || 0));
      const total = filtered ? src.length : (k === 'series' ? 48120 : 279009);
      return route.fulfill({ json: { items: src.slice(off, off + lim), total, limit: lim, offset: off } });
    }
    if (p === '/api/v1/livetv/vod/sr-1/episodes') {
      return route.fulfill({
        json: {
          vod: series[0],
          info: { plot: series[0].plot, genre: series[0].genre },
          episodes: {
            '1': [
              { id: 'ep-101', season: 1, episode_num: 1, title: 'Low Tide' },
              { id: 'ep-102', season: 1, episode_num: 2, title: 'Manifest Four' },
            ],
            '2': [
              { id: 'ep-201', season: 2, episode_num: 1, title: 'Breakwater' },
            ],
          },
          downloads: [
            {
              id: 'vdl-ep1', mapping_id: 'sr-1', vod_kind: 'episode', external_id: 'ep-101',
              title: 'Low Tide', season_num: 1, episode_num: 1, status: 'completed',
              bytes_downloaded: 500000000, total_bytes: 500000000,
            },
          ],
        },
      });
    }
    return route.fallback();
  });

  async function checkDomHealth(label, isMobile = false) {
    const res = await page.evaluate(mobile => {
      const overflow = document.documentElement.scrollWidth - document.documentElement.clientWidth;
      const bodyText = document.body.innerText || '';
      const badText = /\b(NaN|undefined|\[object Object\])\b/.test(bodyText);
      const brokenImgs = Array.from(document.querySelectorAll('img')).filter(img => {
        const s = getComputedStyle(img);
        return s.display !== 'none' && s.visibility !== 'hidden' && img.complete && img.naturalWidth === 0;
      }).length;
      const smallTargets = mobile
        ? Array.from(document.querySelectorAll('.vod-page button, .vod-page select, .vod-page input:not([type="checkbox"]), .vod-drawer button'))
            .filter(el => {
              const r = el.getBoundingClientRect();
              const s = getComputedStyle(el);
              return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && r.height < 43.5;
            })
            .map(el => `${el.tagName}:${(el.textContent || el.getAttribute('aria-label') || '').trim().slice(0, 24)}@${Math.round(el.getBoundingClientRect().height)}px`)
        : [];
      return { overflow, badText, brokenImgs, smallTargets };
    }, isMobile);
    assert.ok(res.overflow <= 0, `${label}: horizontal overflow ${res.overflow}px`);
    assert.equal(res.badText, false, `${label}: NaN/undefined/[object Object] visible`);
    assert.equal(res.brokenImgs, 0, `${label}: broken visible images=${res.brokenImgs}`);
    assert.deepEqual(res.smallTargets, [], `${label}: mobile touch targets <44px: ${res.smallTargets.join(', ')}`);
  }

  // 1. Desktop Dark (1440x900)
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(base + '/ops/livetv/vod');
  await page.getByRole('heading', { name: '279,009 movies' }).waitFor();
  await page.locator('.vod-card').nth(11).waitFor();
  // Deduplicated title: "(2026)" stripped when matching year.
  await page.getByText('Northern Signal', { exact: true }).waitFor();
  // Wait for posters including broken fallback handler to settle.
  await page.waitForTimeout(350);
  await checkDomHealth('desktop-dark');
  await maybeShot(page, 'vod-desktop-dark.png');
  console.log('PASS Desktop dark poster grid, formatted total, deduplicated titles, broken-poster fallback');

  // 2. Desktop Light (1440x900)
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await page.waitForTimeout(100);
  await checkDomHealth('desktop-light');
  await maybeShot(page, 'vod-desktop-light.png');
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  console.log('PASS Desktop light theme containment');

  // 3. Table view + A-Z jump + Searchable category picker + Active filter chips + Clear all
  await page.getByRole('button', { name: 'Table', exact: true }).click();
  await page.locator('.vod-table tbody tr').nth(5).waitFor();
  await checkDomHealth('desktop-table');
  await page.getByRole('button', { name: 'Posters', exact: true }).click();
  await page.locator('.vod-card').first().waitFor();

  await page.getByRole('combobox', { name: 'Sort catalog' }).selectOption('title_asc');
  await page.locator('.vod-az').waitFor();
  await page.locator('.vod-az button', { hasText: /^M$/ }).click();
  await page.getByRole('heading', { name: '2 results' }).waitFor();
  await page.getByRole('button', { name: 'Clear all' }).click();
  await page.getByRole('heading', { name: '279,009 movies' }).waitFor();

  await page.getByRole('button', { name: /^Categories/ }).click();
  await page.getByPlaceholder('Filter categories…').fill('Doc');
  await page.locator('.vod-cat-list button', { hasText: 'Documentary' }).click();
  await page.getByRole('heading', { name: '2 results' }).waitFor();
  await page.getByRole('button', { name: 'Clear all' }).click();
  await page.getByRole('heading', { name: '279,009 movies' }).waitFor();

  // Keyboard `/` focuses search and debounces input.
  const callsBefore = mappingsCalls;
  await page.keyboard.press('/');
  assert.equal(await page.evaluate(() => document.activeElement?.id), 'vod-search-input');
  await page.keyboard.type('Meridian');
  await page.waitForTimeout(400);
  await page.getByRole('heading', { name: '1 results' }).waitFor();
  assert.ok(mappingsCalls - callsBefore <= 3, `expected debounced search, got ${mappingsCalls - callsBefore} calls`);
  await page.getByRole('button', { name: 'Clear all' }).click();
  await page.getByRole('heading', { name: '279,009 movies' }).waitFor();
  console.log('PASS Table toggle, A-Z jump, searchable Category picker, `/` shortcut, debounced search');

  // 4. Movie Detail Drawer (Watch Now, Save to Server Library, Download to Browser) + Escape
  await page.locator('.vod-card-open', { hasText: 'Meridian Line' }).click();
  await page.getByRole('dialog', { name: 'Title details' }).waitFor();
  await page.getByRole('button', { name: 'Watch Now' }).waitFor();
  await page.getByRole('button', { name: 'Download to Browser (.mkv)' }).waitFor();
  await maybeShot(page, 'vod-detail-drawer.png');
  await page.getByRole('button', { name: 'Save to Server Library' }).click();
  await page.waitForTimeout(150);
  assert.ok(queuedPosts.some(p => p.vod_id === 'mv-6'), 'expected server library queue POST for mv-6');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog', { name: 'Title details' }).waitFor({ state: 'detached' });
  console.log('PASS Movie Detail Drawer actions and Escape dismissal');

  // 5. Series Detail Drawer -> Season 1 auto-expanded -> Save Season to Library skips completed ep
  await page.getByRole('button', { name: 'Series', exact: true }).click();
  await page.getByRole('heading', { name: '48,120 series' }).waitFor();
  await page.locator('.vod-card-open', { hasText: 'Night Ferry' }).click();
  await page.getByRole('dialog', { name: 'Title details' }).waitFor();
  await page.getByText('Manifest Four').waitFor();
  await page.getByRole('button', { name: 'Save Season to Library (1)' }).click();
  await page.waitForTimeout(200);
  assert.ok(queuedPosts.some(p => p.episode_id === 'ep-102'), 'expected batch queue to add missing ep-102');
  assert.ok(!queuedPosts.some(p => p.episode_id === 'ep-101'), 'expected batch queue to skip completed ep-101');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog', { name: 'Title details' }).waitFor({ state: 'detached' });
  console.log('PASS Series Detail Drawer lazy episodes and Save Season batch skip');

  // 6. Queue Drawer -> Failed tab -> Retry
  await page.locator('.vod-q-btn').click();
  await page.getByRole('dialog', { name: 'Server VOD Queue' }).waitFor();
  await page.getByText('upstream returned HTTP 503').waitFor();
  await page.getByRole('button', { name: 'Retry', exact: true }).click();
  await page.waitForTimeout(150);
  assert.ok(queuedPosts.some(p => p.vod_id === 'mv-3'), 'expected Retry to re-queue mv-3');
  await page.keyboard.press('Escape');
  await page.getByRole('dialog', { name: 'Server VOD Queue' }).waitFor({ state: 'detached' });
  console.log('PASS Queue Drawer failed error visibility and Retry');

  // 7. Mobile Light (390x844) + >=44px tap targets + Incognito check
  await page.getByRole('button', { name: 'Movies', exact: true }).click();
  await page.getByRole('heading', { name: '279,009 movies' }).waitFor();
  await page.setViewportSize({ width: 390, height: 844 });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await page.waitForTimeout(200);
  await checkDomHealth('mobile-light', true);
  await maybeShot(page, 'vod-mobile-light.png');

  await page.evaluate(() => { document.documentElement.dataset.incognito = 'true'; });
  await page.waitForTimeout(100);
  const blurFilter = await page.evaluate(() => {
    const img = document.querySelector('.vod-art img');
    return img ? getComputedStyle(img).filter : '';
  });
  assert.ok(blurFilter.includes('blur('), `expected Incognito poster blur, got "${blurFilter}"`);
  console.log('PASS Mobile light (0px overflow, >=44px targets) and Incognito poster blur');

  assert.deepEqual(cspErrors, [], `CSP errors: ${cspErrors.join('; ')}`);
  assert.deepEqual(consoleErrors, [], `console errors: ${consoleErrors.join('; ')}`);
  assert.deepEqual(errors, [], `session errors: ${errors.join('; ')}`);
  console.log('PASS Zero console/CSP/page errors');
});
