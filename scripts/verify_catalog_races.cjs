// Driven only by verify_catalog_ui.py --races, with a new disposable database for each mode.
'use strict';
const assert = require('node:assert/strict');
const path = require('node:path');
const {
  runWithBrowserSession, openFindAndAddManualTab, installRoutesAndAuth,
} = require('./verify_catalog_ui.cjs');

const button = (scope, name) => scope.getByRole('button', { name, exact: true });
const settle = page => page.evaluate(() => new Promise(done =>
  requestAnimationFrame(() => requestAnimationFrame(() => done()))));
async function shot(page, name) {
  if (process.env.MONARR_CATALOG_SHOTS) {
    await page.screenshot({ path: path.join(process.env.MONARR_CATALOG_SHOTS, name + '.png') });
  }
}

async function manual({page, base, setStage}) {
  const { findAddBtn, addDialog } = await openFindAndAddManualTab({page, base, setStage});
  const kind = addDialog.getByRole('combobox', {name: 'Media type'});
  const title = addDialog.getByPlaceholder('Enter title...');
  assert.equal(await kind.inputValue(), 'music');
  assert.deepEqual(await kind.locator('option').evaluateAll(elements => elements.map(e => e.value)),
    ['music', 'book', 'audiobook', 'comic', 'manga']);
  const url = base + '/api/v1/library';
  const year = addDialog.getByRole('spinbutton');
  const submitted = [];
  page.on('request', req => {
    if (req.url() === url && req.method() === 'POST') submitted.push(req.postDataJSON().kind);
  });
  await title.fill('  ');
  await title.press('Enter');
  await addDialog.getByText('Title is required.').waitFor();
  await title.fill('Invalid date');
  for (const invalid of ['999', '10000', '2026.5']) {
    await year.fill(invalid);
    await title.press('Enter');
    await addDialog.getByText(/Year must be a 4-digit year/).waitFor();
  }
  assert.deepEqual(submitted, []);
  await year.fill('2026');
  for (const fail of [false, true]) {
    const hold = Promise.withResolvers(), accepted = Promise.withResolvers();
    await page.route(url, async route => {
      if (route.request().method() !== 'POST') return route.fallback();
      const response = fail ? null : await route.fetch();
      accepted.resolve(response?.status());
      await hold.promise;
      await route.fulfill(response ? {response} : {status:503, json:{error:'fixture unavailable'}});
    });
    await kind.selectOption('music');
    await title.fill('Earlier submission');
    await button(addDialog, 'Add to library').click();
    assert.equal(await accepted.promise, fail ? undefined : 201);
    await button(addDialog, 'Close').click();
    await findAddBtn.click();
    await addDialog.getByRole('tab', {name:'Add manually'}).click();
    await kind.selectOption('book');
    await title.fill('Next unsaved work');
    const completed = page.waitForResponse(r => r.url() === url && r.request().method() === 'POST');
    hold.resolve();
    await (await completed).finished();
    await settle(page);
    assert.equal(await addDialog.isVisible(), true);
    assert.equal(await title.inputValue(), 'Next unsaved work');
    assert.equal(await kind.inputValue(), 'book');
    assert.equal(await page.locator('aside.drawer-panel').isVisible(), false);
    await shot(page, fail ? 'draft-after-failure' : 'draft-after-success');
    await page.unroute(url);
  }
  assert.deepEqual(submitted, ['music', 'music']);
  await page.setViewportSize({width:390,height:844});
  await settle(page);
  await shot(page, 'draft-mobile');
  console.log('PASS LB03 LB04 invalid values blocked, preserved newer draft, five active types');

  // Delay a genuine shell refresh until a Book draft is open. Simulate
  // losing the books dependency while music and comics stay available.
  await page.setViewportSize({width:1280,height:800});
  await page.route(base + '/api/v1/events/recent', route =>
    route.fulfill({status:503,json:{error:'refresh required'}}), {times:1});
  await page.reload();
  const gate = Promise.withResolvers();
  await button(page, 'Retry').waitFor();
  await page.route(base + '/api/v1/modules', async route => {
    const response = await route.fetch();
    const json = await response.json();
    for (const mod of json.modules) {
      if (/^(media[-_]books|book[-_]catalog)$/.test(mod.id || mod.name)) {
        mod.dependency_satisfied = false;
      }
    }
    await gate.promise;
    await route.fulfill({response,json});
  }, {times:1});
  await button(page, 'Retry').click();
  await findAddBtn.click();
  await addDialog.getByRole('tab', {name:'Add manually'}).click();
  await kind.selectOption('book');
  await title.fill('Still a book');
  gate.resolve();
  await addDialog.getByText(/Media type unavailable/).waitFor();
  assert.equal(await kind.inputValue(), '');
  assert.equal(await title.inputValue(), 'Still a book');
  await title.press('Enter');
  await addDialog.getByText(/Selected media type is not available/).waitFor();
  assert.deepEqual(submitted, ['music', 'music']);
  await shot(page, 'dependency-change');
  console.log('PASS LB04 changed dependency blocked submit without discarding or reclassifying draft');
}

async function search(session) {
  const {page, context, base, assets, token, errors} = session;
  const holds = new Map();
  const pendingAdds = [], bucketWrites = [];
  const start = async tab => {
    await tab.route(base + '/api/v1/search/unified?**', async route => {
      const params = new URL(route.request().url()).searchParams;
      const label = params.get('q');
      if (holds.has(label) && params.get('sources') === 'all') {
        await holds.get(label).promise;
        if (label === 'Filtered') return route.fulfill({status:503,json:{error:'stale response'}});
      }
      const results = [1,2].map(i => ({
        source:'movie', external_id:'tmdb:' + (label === 'Dropped' ? 5010002+i : 5010000+i), year:2026,
        title:label + ' ' + i, poster_url: i === 2 ? '/fixture-art.svg' : '',
      }));
      await route.fulfill({json:{results}});
    });
    await tab.route(base + '/fixture-art.svg', route => route.fulfill({
      contentType:'image/svg+xml',
      body:'<svg xmlns="http://www.w3.org/2000/svg" width="44" height="66"><rect width="44" height="66" fill="#274a76"/></svg>',
    }));
    await tab.goto(base + '/library/all');
    const open = tab.locator('.toolbar').getByRole('button', {name:'Find & Add'});
    await open.click();
    const dialog = tab.getByRole('dialog', {name:'Find and Add Media'});
    const query = dialog.locator('input[type=search]');
    const run = async label => {
      const sent = tab.waitForRequest(r => r.url().startsWith(base+'/api/v1/search/unified?'));
      await query.fill(label);
      await query.press('Enter');
      await sent;
    };
    return {open, dialog, query, run};
  };
  const {open, dialog, query, run} = await start(page);
  const release = async label => {
    const response = page.waitForResponse(r => new URL(r.url()).searchParams.get('q') === label);
    holds.get(label).resolve();
    await (await response).finished();
    await settle(page);
  };
  holds.set('Slow', Promise.withResolvers());
  await run('Slow');
  await run('New');
  await dialog.getByText('New 1 (2026)').waitFor();
  await release('Slow');
  assert.equal(await dialog.getByText('New 1 (2026)').isVisible(), true);
  await query.fill('Edited');
  assert.equal(await dialog.locator('strong').count(), 0);
  holds.set('Closed', Promise.withResolvers());
  await run('Closed');
  await button(dialog,'Close').click();
  await open.click();
  await release('Closed');
  assert.equal(await query.inputValue(), '');
  assert.equal(await dialog.locator('strong').count(), 0);
  holds.set('Filtered',Promise.withResolvers());
  await run('Filtered');
  await button(dialog,'Movies').click();
  await dialog.getByText('Filtered 1 (2026)').waitFor();
  await release('Filtered');
  assert.equal(await dialog.getByText('Filtered 1 (2026)').isVisible(), true);
  assert.equal(await dialog.locator('.banner.danger').count(),0);
  console.log('PASS LB02 reverse responses, edit, close, reopen and stale filter failure');
  await run('Add Race');
  await dialog.getByText('Add Race 2 (2026)').waitFor();
  for (const width of [320,390,768,1024,1280]) {
    await page.setViewportSize({width,height:820});
    await settle(page);
    const sizes = await dialog.locator('.subbox.row').evaluateAll(rows => rows.map(row => {
      const text = row.querySelector('strong').getBoundingClientRect();
      const btn = row.querySelector('button').getBoundingClientRect();
      const thumb = row.querySelector('.thumb-sm-ph,.thumb-sm').getBoundingClientRect();
      return {w:thumb.width, overlap:text.right > btn.left && text.bottom > btn.top && text.top < btn.bottom,
        clipped:btn.right > innerWidth || row.scrollWidth > row.clientWidth+1};
    }));
    assert.equal(sizes.length,2);
    assert.ok(sizes.every(s => s.w === 44 && !s.overlap && !s.clipped));
    await shot(page, 'find-add-' + width);
  }
  console.log('PASS LB06 compact placeholders and artwork at 320 390 768 1024 1280');
  const second = await context.newPage();
  second.on('pageerror', () => errors.push('secondary page error'));
  await installRoutesAndAuth(second,base,token,assets,errors,{
    httpFailures:[], currentPhase:'open_library', externalRoutes:{},
  });
  const other = await start(second);
  await other.run('Add Race');
  const gate = Promise.withResolvers();
  const add = async (tab, dialog, index) => {
    const path = base+'/api/v1/search/add';
    const req = tab.waitForRequest(path);
    await button(dialog.locator('.subbox.row').nth(index),'Add').click();
    pendingAdds.push((await req).response());
  };
  const observed = [];
  for (const tab of [page,second]) {
    await tab.route(base+'/api/v1/search/add', async route => {
      observed.push(route.request().postDataJSON().external_id);
      await gate.promise;
      await route.fallback();
    });
  }
  await add(page,dialog,0);
  await add(page,dialog,1);
  const busy = button(dialog,'Adding...');
  assert.equal(await busy.count(),2);
  assert.ok(await busy.nth(0).isDisabled() && await busy.nth(1).isDisabled());
  await add(second,other.dialog,0);
  gate.resolve();
  const [a,b,c] = await Promise.all(pendingAdds.map(async pending => {
    const resp = await pending;
    assert.equal(resp.status(),201);
    return resp.json();
  }));
  assert.deepEqual(observed,['tmdb:5010001','tmdb:5010002','tmdb:5010001']);
  assert.ok(a.id && b.id && a.id !== b.id && a.id === c.id);
  assert.notEqual(Boolean(a.already_in_library),Boolean(c.already_in_library));
  await second.close();
  console.log('PASS LB01 concurrent A B A across two tabs, two unique IDs');
  await run('Dropped');
  const droppedButton = button(dialog.locator('.subbox.row').first(), 'Add');
  await dialog.getByText('Dropped 1 (2026)').waitFor();
  const path = base+'/api/v1/search/add';
  const lost = Promise.withResolvers();
  await page.route(path, async route => {
    const response = await route.fetch();
    const created = await response.json();
    lost.resolve(created.id);
    await route.abort('failed');
  }, {times:1});
  await droppedButton.click();
  const firstId = await lost.promise;
  assert.ok(firstId);
  await droppedButton.waitFor();
  const retry = page.waitForResponse(path);
  await droppedButton.click();
  const replay = await (await retry).json();
  assert.equal(replay.id, firstId);
  assert.equal(replay.already_in_library, true);
  console.log('PASS LB01 lost response and UI retry reused committed movie');
  await button(dialog,'+ New Bucket').click();
  const bucket = dialog.getByPlaceholder(/Bucket name/);
  const hold = Promise.withResolvers();
  await page.route(base+'/api/v1/buckets',async route => {
    if (route.request().method()==='POST') {
      bucketWrites.push(route.request().postDataJSON().name);
      await hold.promise;
    }
    await route.fallback();
  });
  await bucket.fill('Burn Cycle');
  await bucket.press('Enter');
  await bucket.press('Enter');
  assert.equal(await button(dialog,'Create').isDisabled(),true);
  hold.resolve();
  await bucket.waitFor({state:'hidden'});
  assert.deepEqual(bucketWrites,['Burn Cycle']);
  console.log('PASS LB05 repeated Enter one accepted bucket write');
  await button(dialog,'+ New Bucket').click();
  await bucket.fill('Burn Cycle');
  const conflict = page.waitForResponse(r =>
    r.url() === base+'/api/v1/buckets' && r.request().method() === 'POST');
  await button(dialog, 'Create').click();
  assert.equal((await conflict).status(), 400);
  await bucket.fill('Corrected Bucket');
  await button(dialog, 'Create').click();
  await bucket.waitFor({state:'hidden'});
  assert.deepEqual(bucketWrites,['Burn Cycle','Burn Cycle','Corrected Bucket']);
  console.log('PASS LB05 duplicate name rejected and corrected name saved');
  await button(dialog,'Close').click();
  await page.reload();
  await page.locator('.poster-title').filter({hasText:'Add Race 1'}).first().waitFor();
  await shot(page,'catalog-reloaded');
}

assert.equal(process.env.MONARR_DISPOSABLE_CATALOG, '1');
runWithBrowserSession(async session => {
  const scenario = process.env.MONARR_CATALOG_RACE;
  assert.ok(['manual','search'].includes(scenario));
  try {
    await (scenario === 'manual' ? manual : search)(session);
    assert.deepEqual(session.errors, []);
  } catch (error) {
    await shot(session.page, 'failure-' + scenario);
    const frame = error.stack?.split('\n').find(line => line.includes('verify_catalog_races.cjs:'));
    console.error('FAIL',scenario,error.name,frame?.match(/cjs:(\d+)/)?.[1]);
    throw error;
  }
});
