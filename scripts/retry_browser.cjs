// Ephemeral native loopback fixture, with historical NZBGet support.
'use strict';
const { chromium } = require('playwright-core');
const { readFileSync } = require('node:fs');
const assert = require('node:assert/strict');
const { base, hash, token, remoteId, generation, native = false } = JSON.parse(readFileSync(0, 'utf8'));
assert.match(base, /^http:\/\/127\.0\.0\.1:\d+$/);
assert.match(hash, /^[0-9a-f]{40}$/);
if (!native) assert.match(remoteId, /^[1-9][0-9]*$/);
assert.ok(generation);
let stage = 'start';
const requests = [], errors = [];
(async () => {
  const browser = await chromium.launch({
    executablePath: process.env.CHROME_BIN, headless: true,
    args: ['--use-mock-keychain', '--password-store=basic', '--mute-audio',
      '--disable-background-networking', '--disable-sync', '--no-first-run']
  });
  try {
    const page = await browser.newPage({serviceWorkers: 'block'});
    page.setDefaultTimeout(10000);
    page.on('pageerror', () => errors.push('JS'));
    const endpoint = '/api/v1/transfers/' + hash + '/usenet/' + (native ? 'usenet' : 'fixture');
    await page.route('**/*', async route => {
      const request = route.request(), url = new URL(request.url());
      if (url.origin !== base) {
        errors.push('external');
        return route.abort();
      }
      if (url.pathname === endpoint) {
        requests.push(request.method());
        if (request.method() === 'POST') {
          const body = request.postDataJSON();
          const valid = native
            ? body.remote_id === undefined && body.operation.action === 'schedule' &&
              body.operation.priority === 37 && body.operation.resume_at === null
            : body.remote_id === remoteId && body.operation.action === 'retry_processing';
          if (!valid || body.generation !== generation || !['stale', 'confirm'].includes(stage)) {
            errors.push('unexpected edit');
            return route.abort();
          }
          if (native && stage === 'stale') {
            return route.continue({
              postData: JSON.stringify({ ...body, generation: '2000-01-01T00:00:00Z' })
            });
          }
        }
      }
      return route.continue();
    });
    await page.routeWebSocket('**/*', ws => {
      if (new URL(ws.url()).origin !== base.replace('http:', 'ws:')) {
        errors.push('external websocket');
        return ws.close();
      }
      ws.connectToServer();
    });
    await page.addInitScript(({base, token}) => {
      if (location.origin === base) sessionStorage.setItem('monarr_token', token);
    }, {base, token});
    const button = name => page.getByRole('button', {name, exact: true});
    stage = 'inspect';
    await page.goto(base + '/pipeline/transfers');
    await button('Inspect').click();
    if (native) {
      stage = 'offer';
      await button('Load controls').click();
      const panel = page.getByRole('status').filter({hasText: 'Usenet group controls'});
      const priority = page.getByPlaceholder('Priority', {exact: true});
      await panel.getByRole('button', {name: 'Resume', exact: true}).click();
      await button('Cancel').click();
      const original = await priority.inputValue();
      assert.deepEqual(requests, ['GET']);
      stage = 'stale';
      await priority.fill('37');
      const stale = page.waitForResponse(resp =>
        new URL(resp.url()).pathname === endpoint && resp.request().method() === 'POST');
      await button('Set priority').click();
      const staleStatus = (await stale).status();
      assert.equal(staleStatus, 404, 'unknown native generation must be refused');
      await page.getByText('Group update unconfirmed. Reload controls to verify.').waitFor();
      stage = 'recheck';
      await button('Reload').click();
      assert.equal(await priority.inputValue(), original);
      stage = 'confirm';
      await priority.fill('37');
      await button('Set priority').click();
      await panel.getByText(/State paused .* Priority 37/).waitFor();
      assert.deepEqual(requests, ['GET', 'POST', 'GET', 'POST']);
      assert.deepEqual(errors, []);
      console.log('PASS native browser inspect, cancel, stale rejection, recheck, one accepted edit');
      return;
    }
    stage = 'offer';
    await button('Check retry availability').click();
    await button('Retry processing').waitFor();
    assert.deepEqual(requests, ['GET']);
    stage = 'cancel';
    await button('Cancel').click();
    await button('Check retry availability').click();
    await button('Retry processing').waitFor();
    assert.deepEqual(requests, ['GET', 'GET']);
    stage = 'confirm';
    await button('Retry processing').click();
    await page.getByText('The downloader confirmed that processing restarted.', {exact:true}).waitFor();
    assert.deepEqual(requests, ['GET', 'GET', 'GET', 'POST']);
    assert.equal(await button('Retry processing').count(), 0);
    assert.deepEqual(errors, []);
    console.log('PASS packaged browser inspect, cancel, recheck, single retry and readback');
  } finally {
    await browser.close();
  }
})().catch(e => {
  console.error('FAIL browser', stage, e.name, requests, errors);
  process.exitCode = 1;
});
