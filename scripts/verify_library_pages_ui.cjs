// python3 scripts/verify_catalog_ui.py --library-pages --binary /absolute/path/to/monarr
'use strict';
const assert = require('node:assert/strict');
const { runWithBrowserSession } = require('./verify_catalog_ui.cjs');

const count = Number(process.env.MONARR_CATALOG_SIZE);
assert.equal(process.env.MONARR_DISPOSABLE_CATALOG, '1');
assert.ok([1000, 10000].includes(count));

runWithBrowserSession(async ({page, base, token, errors, setStage}) => {
  setStage('open_library');
  const calls = [];
  page.on('request', req => {
    const url = new URL(req.url());
    if (url.origin === base && url.pathname.startsWith('/api/v1/library')) {
      calls.push({method: req.method(), path: url.pathname, query: url.searchParams});
    }
  });
  const pages = () => calls.filter(c => c.query.has('positions'));
  const frames = page.locator('.library-catalog .title-frame');
  const waitForTitles = async n => page.waitForFunction(n =>
    document.querySelectorAll('.library-catalog .title-frame').length === n, n);
  const search = page.getByRole('searchbox', { name: 'Filter by title, network, or profile' });
  const button = name => page.getByRole('button', {name, exact:true});
  const filter = 'Amber 00012';
  const start = performance.now();
  await page.goto(base + '/library/all', {waitUntil:'domcontentloaded'});
  await waitForTitles(60);
  const cold = Math.round(performance.now()-start);
  const nodes = await page.locator('.library-catalog *').count();
  assert.equal(pages().length, 1);
  assert.equal(pages()[0].query.get('positions').split(',').length, 60);
  assert.equal(calls.filter(c => c.path.endsWith('/quality')).length, 0);
  assert.equal(await page.locator('#catalog-range').textContent(), '1–60 of ' + count);
  const filterStart = performance.now();
  await search.fill(filter);
  await waitForTitles(1);
  const filtered = Math.round(performance.now()-filterStart);
  assert.equal(await frames.locator('strong').textContent(), filter);
  console.log('PASS Library', {count,coldMs:cold,filterMs:filtered,rendered:60,nodes});
  await button('Clear filters').click();
  await waitForTitles(60);
  await button('Jump to Z').click();
  await page.getByText('Zephyr ' + String(count / 2).padStart(5, '0'), {exact:true}).waitFor({state:'attached'});
  await button('All titles, return to start').click();
  await page.getByText('Amber 00000', {exact:true}).waitFor({state:'attached'});
  setStage('bulk_select');
  await button('Mass Edit').click();
  const select = title => page.getByRole('checkbox', {name:'Select ' + title, exact:true});
  await select('Amber 00000').click();
  await button('Next page').first().click();
  await select('Amber 00060').click();
  await page.getByText('2 of ' + count + ' selected').waitFor();
  await button('Previous page').first().click();
  await select('Amber 00000').waitFor();
  assert.equal(await select('Amber 00000').isChecked(), true);
  await button('Select all ' + count + ' matches').click();
  await search.fill('Amber 00000');
  await page.getByText('1 of 1 selected · ' + (count - 1) + ' hidden (excluded)').waitFor();
  await button('Monitor').click();
  await button('Apply to 1 title').waitFor();
  // Another reader changes the catalog after the review. The browser must stop
  // before submitting any part of the stale selection.
  const write = await page.request.patch(base + '/api/v1/library/fixture-00002', {
    headers: {Authorization:'Bearer ' + token,Origin:base}, data: {monitored:true},
  });
  assert.equal(write.status(), 200);
  const conflict = page.waitForResponse(r => new URL(r.url()).searchParams.has('check_revision'));
  await button('Apply to 1 title').click();
  assert.equal((await conflict).status(), 409);
  await page.getByText('Library changed. Nothing was applied. Review your selection again.').first().waitFor();
  assert.equal(calls.filter(c => c.method !== 'GET').length, 0);
  assert.ok(pages().every(c => c.query.get('positions').split(',').length <= 60));
  await button('Done editing').click();
  await button('Clear filters').click();
  await waitForTitles(60);
  await page.setViewportSize({width:390,height:844});
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  assert.ok(await frames.first().evaluate(e => e.getBoundingClientRect().top < innerHeight));
  assert.deepEqual(errors, []);
  console.log('PASS Library initial jump, page selection, stale review, zero writes and narrow viewport');
}, { timeoutMs: 90000 });