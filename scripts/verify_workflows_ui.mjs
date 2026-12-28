import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

// Minimal pure-Node DOM mock (zero external packages) supporting workflows.js.
class MockElement {
  constructor(tagName) {
    this.tagName = tagName.toUpperCase();
    this.className = '';
    this.attributes = new Map();
    this.dataset = {};
    this.style = {};
    this.children = [];
    this.parentNode = null;
    this.listeners = new Map();
    this.value = '';
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
    this.open = false;
    this.type = '';
    this.name = '';
    this.id = '';
    this.placeholder = '';
    this.textContent = '';
    this.classList = {
      contains: cls => this.className.split(/\s+/).includes(cls),
      toggle: (cls, force) => {
        const set = new Set(this.className.split(/\s+/).filter(Boolean));
        if (force === undefined ? !set.has(cls) : force) set.add(cls);
        else set.delete(cls);
        this.className = Array.from(set).join(' ');
      },
    };
  }
  get firstElementChild() { return this.children[0] ?? null; }
  get isConnected() {
    let cur = this;
    while (cur) {
      if (cur === globalThis.document.body) return true;
      cur = cur.parentNode;
    }
    return false;
  }
  get options() {
    return this.children.filter(c => c.tagName === 'OPTION');
  }
  setAttribute(k, v) {
    const val = String(v);
    this.attributes.set(k, val);
    if (k === 'id') this.id = val;
    if (k === 'name') this.name = val;
    if (k.startsWith('data-')) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[camel] = val;
    }
  }
  getAttribute(k) {
    return this.attributes.has(k) ? this.attributes.get(k) : null;
  }
  closest(selector) {
    const parts = selector.split(',').map(s => s.trim()).filter(Boolean);
    let cur = this;
    while (cur) {
      for (const part of parts) {
        const m = part.match(/^([a-z0-9_-]+)?(?:\[data-([a-z0-9_-]+)\])?$/i);
        if (!m) continue;
        const tagOk = !m[1] || cur.tagName === m[1].toUpperCase();
        const attrKey = m[2] ? m[2].replace(/-([a-z])/g, (_, ch) => ch.toUpperCase()) : null;
        const attrOk = !attrKey || (attrKey in cur.dataset);
        if (tagOk && attrOk) return cur;
      }
      cur = cur.parentNode;
    }
    return null;
  }
  append(...nodes) {
    for (const n of nodes) {
      if (n instanceof MockElement) {
        n.parentNode = this;
        this.children.push(n);
        if (this.tagName === 'SELECT' && n.tagName === 'OPTION' && this.value === '') {
          this.value = n.value;
        }
      }
    }
  }
  appendChild(n) {
    this.append(n);
    return n;
  }
  replaceChildren(...nodes) {
    for (const c of this.children) c.parentNode = null;
    this.children = [];
    if (this.tagName === 'SELECT') this.value = '';
    this.append(...nodes);
  }
  remove() {
    if (this.parentNode) {
      this.parentNode.children = this.parentNode.children.filter(c => c !== this);
      this.parentNode = null;
    }
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  dispatch(type, event = {}) {
    const ev = {target: this, preventDefault() {}, stopPropagation() {}, ...event};
    for (const fn of (this.listeners.get(type) || [])) {
      fn(ev);
    }
  }
  click() {
    this.dispatch('click');
  }
  focus() {
    globalThis.document.activeElement = this;
  }
  showModal() {
    this.open = true;
  }
  close() {
    this.open = false;
  }
  findAll(pred, acc = []) {
    if (pred(this)) acc.push(this);
    for (const c of this.children) c.findAll(pred, acc);
    return acc;
  }
  findOne(pred) {
    const all = this.findAll(pred);
    if (!all.length) throw new Error('Element not found for predicate');
    return all[0];
  }
}

globalThis.HTMLElement = MockElement;
globalThis.location = {pathname: '/pipeline'};
globalThis.window = {
  listeners: new Map(),
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  },
  location: globalThis.location,
};
globalThis.addEventListener = window.addEventListener.bind(window);
globalThis.document = {
  body: new MockElement('body'),
  activeElement: null,
  listeners: new Map(),
  createElement(tag) {
    return new MockElement(tag);
  },
  getElementById(id) {
    const found = this.body.findAll(e => e.id === id);
    return found[0] || null;
  },
  querySelector(sel) {
    if (sel.startsWith('.')) {
      const cls = sel.slice(1);
      const found = this.body.findAll(e => e.className.split(/\s+/).includes(cls));
      return found[0] || null;
    }
    if (sel.startsWith('#')) return this.getElementById(sel.slice(1));
    return null;
  },
  querySelectorAll(sel) {
    if (sel.startsWith('.')) {
      const cls = sel.slice(1);
      return this.body.findAll(e => e.className.split(/\s+/).includes(cls));
    }
    return [];
  },
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  },
};

const calls = [];
let mockHandlers = {};

globalThis.fetch = async (url, options = {}) => {
  const method = String(options.method || 'GET').toUpperCase();
  const parsedBody = options.body ? JSON.parse(options.body) : null;
  calls.push({method, url: String(url), body: parsedBody, options});
  const key = method + ' ' + String(url);
  const handler = mockHandlers[key] || mockHandlers[String(url)];
  if (!handler) {
    return {
      ok: true,
      status: 200,
      async json() { return {}; },
    };
  }
  const result = typeof handler === 'function' ? handler(parsedBody, options) : handler;
  return {
    ok: true,
    status: 200,
    async json() { return result; },
  };
};

async function flush() {
  for (let i = 0; i < 8; i++) {
    await new Promise(resolve => setImmediate(resolve));
  }
}

const here = path.dirname(fileURLToPath(import.meta.url));
const workflowsPath = path.resolve(here, '../crates/monarr-web/src/ui/workflows.js');
const workflowsSrc = fs.readFileSync(workflowsPath, 'utf8');
assert.equal(/innerHTML|outerHTML|insertAdjacentHTML/.test(workflowsSrc), false, 'workflows.js must never use innerHTML');

const {openWorkflow, computeRequestEditPatch, decomposeSpeedBps} = await import(
  'data:text/javascript;base64,' + Buffer.from(workflowsSrc, 'utf8').toString('base64')
);

// 0a. Direct unit checks of decomposeSpeedBps.
assert.deepEqual(decomposeSpeedBps(262144, true), {value: '256', unit: 'kib'});
assert.deepEqual(decomposeSpeedBps(12345, true), {value: '12345', unit: 'bps'});
assert.deepEqual(decomposeSpeedBps(1048576, false), {value: '1', unit: 'mib'});
assert.deepEqual(decomposeSpeedBps(0, true), {value: '', unit: 'unlimited'});

// 0. Direct unit check of computeRequestEditPatch.
{
  const base = {
    id: 'req-4k',
    quality_profile: 'HD-1080p',
    root_path: '/media/movies',
    seasons: [],
    note: '',
    is_4k: true,
    expected_revision: '2026-12-13T10:00:00Z',
  };
  assert.equal(computeRequestEditPatch(base, {...base}), null);
  const specials = {...base, seasons: [0, 1]};
  assert.equal(computeRequestEditPatch(specials, {...specials, seasons: '1,0'}), null);
  assert.deepEqual(computeRequestEditPatch(specials, {...specials, seasons: '0, 1, 2'}).seasons, [0, 1, 2]);
  for (const seasons of ['1,,2', ',', '-1', '1.1', '2147483648']) {
    assert.throws(() => computeRequestEditPatch(base, {...base, seasons}), /season/);
  }
  const profileOnly = computeRequestEditPatch(base, {...base, quality_profile: 'Ultra-HD'});
  assert.deepEqual(profileOnly, {
    quality_profile: 'Ultra-HD',
    expected_revision: '2026-12-13T10:00:00Z',
  });
  assert.equal('is_4k' in profileOnly, false);
  const toggle4k = computeRequestEditPatch(base, {...base, is_4k: false});
  assert.deepEqual(toggle4k, {is_4k: false, expected_revision: '2026-12-13T10:00:00Z'});
}

// Request drafts and TV specials stay attached to the original request.
calls.length = 0;
mockHandlers = {
  'GET /api/v1/requests': {
    items: [
      {id: 'req-4k', title: 'Dune', kind: 'movie', year: 2021, note: 'One\r\nTwo', status: 'pending', is_4k: true, quality_profile: 'HD-1080p', updated_at: '2026-12-13T10:00:00Z'},
      {id: 'req-sd', title: 'Arrival', status: 'pending', is_4k: false, quality_profile: 'Any', updated_at: '2026-12-13T11:00:00Z'},
      {id: 'req-failed', title: 'Moon', status: 'failed', updated_at: '2026-12-13T12:00:00Z'},
    ],
  },
  'GET /api/v1/requests/count': {pending: 2},
  'GET /api/v1/profiles/quality': [{id: 1, name: 'HD-1080p'}, {id: 2, name: 'Ultra-HD'}],
  'GET /api/v1/config': {storage: {media_roots: ['/media/movies', '/media/anime']}},
  'PATCH /api/v1/requests/req-4k': {ok: true},
  'GET /api/v1/requests/rules': {rules: []},
  'POST /api/v1/requests/rules': {id: 10},
  'GET /api/v1/issues': {items: [{id: '7', issue_type: 'audio', status: 'open'}]},
  'GET /api/v1/issues/7': {id: '7', issue_type: 'audio', status: 'open', comments: [{id: 'cmt-9', author_name: 'alice', body: 'Audio drift'}]},
  'PATCH /api/v1/issues/comments/cmt-9': {ok: true},
};

await openWorkflow({workflow: 'requests', tab: 'requests'});
await flush();
let dialog = document.body.findOne(e => e.tagName === 'DIALOG');
const reqSel = dialog.findOne(e => e.name === 'request_select');
const profInp = dialog.findOne(e => e.name === 'quality_profile');
const is4kInp = dialog.findOne(e => e.name === 'is_4k');
const saveReqBtn = dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save Changes');

assert.equal(reqSel.value, 'req-4k');
assert.match(reqSel.options[1].textContent, /^Dune · 2021 · movie/);
const editNote = dialog.findOne(e => e.name === 'note');
assert.equal(editNote.tagName, 'TEXTAREA');
assert.equal(editNote.value, 'One\nTwo');
assert.equal(dialog.findOne(e => e.name === 'seasons').parentNode.hidden, true);
assert.equal(profInp.value, 'HD-1080p');
assert.equal(is4kInp.checked, true);
const retryReqBtn = dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Retry Selected');
assert.equal(retryReqBtn.disabled, true, 'pending requests cannot be retried');
reqSel.value = 'req-failed';
reqSel.dispatch('change');
assert.equal(saveReqBtn.disabled, true, 'only pending requests can be edited');
assert.equal(retryReqBtn.disabled, false);
assert.equal(dialog.findAll(e => e.tagName === 'BUTTON' && e.textContent === 'Retry').length, 1);
reqSel.value = 'req-4k';
reqSel.dispatch('change');
assert.equal(saveReqBtn.disabled, false);

// A's draft must not spill into B.
profInp.value = 'Dirty-Draft';
reqSel.value = 'req-sd';
reqSel.dispatch('change');
assert.equal(profInp.value, 'Any');
assert.equal(is4kInp.checked, false);

// Returning restores A's draft. Reverting the edit leaves the original baseline.
profInp.value = 'Separate edit';
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-select-request') === 'req-4k').click();
assert.equal(profInp.value, 'Dirty-Draft');
profInp.value = 'HD-1080p';
assert.equal(is4kInp.checked, true);

// Untouched Save is a no-op (0 PATCH calls).
saveReqBtn.click();
await flush();
assert.equal(calls.filter(c => c.method === 'PATCH').length, 0);

// Edit ONLY quality_profile -> PATCH emits quality_profile + expected_revision and strictly omits is_4k.
profInp.value = 'Ultra-HD';
let finishSave;
mockHandlers['PATCH /api/v1/requests/req-4k'] = () => new Promise(resolve => {finishSave = resolve;});
saveReqBtn.click();
reqSel.value = 'req-sd';
reqSel.dispatch('change');
assert.equal(reqSel.value, 'req-4k');
dialog.findOne(e => e.getAttribute('data-tab') === 'rules').click();
assert.equal(dialog.findOne(e => e.getAttribute('data-tab') === 'requests').getAttribute('aria-selected'), 'true');
assert.equal(dialog.findOne(e => e.name === 'request_select'), reqSel);
finishSave({ok: true});
await flush();
const patchCall = calls.find(c => c.method === 'PATCH' && c.url === '/api/v1/requests/req-4k');
assert.ok(patchCall, 'expected PATCH /api/v1/requests/req-4k');
assert.equal(patchCall.body.quality_profile, 'Ultra-HD');
assert.equal(patchCall.body.expected_revision, '2026-12-13T10:00:00Z');
assert.equal('is_4k' in patchCall.body, false, 'is_4k must be omitted when unchanged');
assert.equal('is4k' in patchCall.body, false, 'is4k must be omitted when unchanged');
assert.equal('note' in patchCall.body, false, 'editing quality preserves multiline notes');
assert.equal(patchCall.options.referrerPolicy, 'origin');
assert.equal(patchCall.options.credentials, 'same-origin');

assert.ok(dialog.findOne(e => e.textContent === 'Saved changes to Dune.'));
const afterSave = dialog.findOne(e => e.name === 'request_select');
afterSave.value = 'req-sd';
afterSave.dispatch('change');
assert.equal(dialog.findOne(e => e.name === 'quality_profile').value, 'Separate edit');

// Manual tab navigation must not activate a new pane or erase the draft on arrow keys.
const tabNav = dialog.findOne(e => e.getAttribute('role') === 'tablist');
const tabButtons = tabNav.children;
assert.equal(tabButtons.filter(b => b.tabIndex === 0).length, 1);
tabNav.dispatch('keydown', {target: tabButtons[1], key: 'ArrowRight'});
assert.equal(document.activeElement, tabButtons[2]);
assert.equal(tabButtons[1].getAttribute('aria-selected'), 'true');
assert.equal(dialog.findOne(e => e.name === 'quality_profile').value, 'Separate edit');

// 2. Request Routing Rules structured form (no raw JSON).
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-tab') === 'rules').click();
await flush();
dialog.findOne(e => e.name === 'rule_users').value = 'alice';
dialog.findOne(e => e.name === 'rule_language').value = 'en';
dialog.findOne(e => e.name === 'rule_genre').value = 'Animation';
dialog.findOne(e => e.name === 'rule_profile_id').value = '2';
dialog.findOne(e => e.name === 'rule_root_folder').value = '/media/anime';
dialog.findOne(e => e.name === 'rule_tags').value = '1, 3';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Create Rule').click();
await flush();
const rulePost = calls.find(c => c.method === 'POST' && c.url === '/api/v1/requests/rules');
assert.deepEqual(rulePost.body, {
  users: 'alice',
  language: 'en',
  genre: 'Animation',
  profileId: 2,
  rootFolder: '/media/anime',
  tags: [1, 3],
});

// 3. Issues inline comment edit (zero manual Comment ID typing).
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-tab') === 'issues').click();
await flush();
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-inspect-issue') === '7').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent === 'alice · #cmt-9'));
assert.equal(dialog.findOne(e => e.name === 'comment_message_cmt-9').value, 'Audio drift');
dialog.findOne(e => e.name === 'comment_message_cmt-9').value = 'Fixed audio sync';
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-save-comment') === 'cmt-9').click();
await flush();
const cmtPatch = calls.find(c => c.method === 'PATCH' && c.url === '/api/v1/issues/comments/cmt-9');
assert.deepEqual(cmtPatch.body, {message: 'Fixed audio sync'});

// 4. Usenet Quotas (GiB -> bytes) & Schedule (Mon/Tue 01:30 speed_limit).
calls.length = 0;
mockHandlers = {
  'GET /api/v1/usenet/status': {pause_state: 'running', providers: [{name: 'eweka-primary', priority: 0, window: 'monthly', limit_bytes: 0, used_bytes: 0}]},
  'GET /api/v1/usenet/quotas': {providers: []},
  'GET /api/v1/config': {usenet: {servers: [{name: 'eweka-primary'}]}},
  'PUT /api/v1/usenet/quotas': {ok: true},
  'GET /api/v1/usenet/schedule': {base_speed_limit_bps: null, rules: []},
  'PUT /api/v1/usenet/schedule': {ok: true},
};
await openWorkflow({workflow: 'usenet', tab: 'quotas'});
await flush();
dialog = document.body.findOne(e => e.tagName === 'DIALOG');
dialog.findOne(e => e.name === 'quota_provider').value = 'eweka-primary';
dialog.findOne(e => e.name === 'quota_window').value = 'daily';
dialog.findOne(e => e.name === 'quota_limit').value = '250';
dialog.findOne(e => e.name === 'quota_unit').value = 'gib';
assert.equal(dialog.findOne(e => e.name === 'pause_duration').closest('details').open, false);
dialog.findOne(e => e.name === 'quota_limit').dispatch('input');
dialog.findOne(e => e.dataset.tab === 'schedule').click();
await flush();
dialog.findOne(e => e.dataset.tab === 'quotas').click();
await flush();
assert.equal(dialog.findOne(e => e.name === 'quota_limit').value, '250', 'switching tabs must keep unfinished edits');
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save quotas').click();
await flush();
const quotasPut = calls.find(c => c.method === 'PUT' && c.url === '/api/v1/usenet/quotas');
assert.deepEqual(quotasPut.body, {
  expected: {providers: []},
  providers: [{provider_name: 'eweka-primary', window: 'daily', limit_bytes: 250 * 1024 * 1024 * 1024}],
});

dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-tab') === 'schedule').click();
await flush();
dialog.findOne(e => e.name === 'sched_rule_id').value = 'night-cap';
dialog.findOne(e => e.name === 'sched_day_mon').checked = true;
dialog.findOne(e => e.name === 'sched_day_tue').checked = true;
dialog.findOne(e => e.name === 'sched_time').value = '01:30';
dialog.findOne(e => e.name === 'sched_action').value = 'speed_limit';
dialog.findOne(e => e.name === 'sched_action_speed').value = '15';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save schedule').click();
await flush();
const schedPut = calls.find(c => c.method === 'PUT' && c.url === '/api/v1/usenet/schedule');
assert.deepEqual(schedPut.body, {
  expected: {rules: [], base_speed_limit_bps: null},
  rules: [{
    id: 'night-cap',
    days: ['mon', 'tue'],
    hour_utc: 1,
    minute_utc: 30,
    action: {kind: 'speed_limit', bytes_per_second: 15 * 1024 * 1024},
    enabled: true,
  }],
});
assert.equal('base_speed_limit_bps' in schedPut.body, false, 'untouched base_speed_limit_bps must be omitted');

// 4b. Provider quota < 16 MiB rejected client-side.
calls.length = 0;
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-tab') === 'quotas').click();
await flush();
dialog.findOne(e => e.name === 'quota_provider').value = 'eweka-primary';
dialog.findOne(e => e.name === 'quota_limit').value = '8';
dialog.findOne(e => e.name === 'quota_unit').value = 'mib';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Add quota to list').click();
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save quotas').click();
await flush();
const tinyQuotaPut = calls.find(c => c.method === 'PUT' && c.url === '/api/v1/usenet/quotas');
assert.equal(tinyQuotaPut, undefined, 'invalid quota edits must not save a stale or empty list');
assert.equal(dialog.findOne(e => e.name === 'quota_limit').value, '8');

// 4c. Wave 1.9c Schedule Speed Byte Preservation + Stale editingIdx after splice.
const seedScheduleRules = () => ([
  {id: 'rule-a', days: ['mon'], hour_utc: 0, minute_utc: 0, action: {kind: 'pause'}, enabled: true},
  {id: 'rule-b', days: ['tue'], hour_utc: 2, minute_utc: 15, action: {kind: 'speed_limit', bytes_per_second: 262144}, enabled: true},
  {id: 'rule-c', days: ['wed'], hour_utc: 6, minute_utc: 0, action: {kind: 'resume'}, enabled: true},
]);

calls.length = 0;
mockHandlers = {
  'GET /api/v1/usenet/status': {pause_state: 'running', providers: []},
  'GET /api/v1/usenet/schedule': () => ({base_speed_limit_bps: 262144, rules: seedScheduleRules()}),
  'PUT /api/v1/usenet/schedule': {ok: true},
};
await openWorkflow({workflow: 'usenet', tab: 'schedule'});
await flush();
dialog = document.body.findOne(e => e.tagName === 'DIALOG');

// Verify 262144 B/s base speed loaded cleanly as 256 KiB/s without rounding.
assert.equal(dialog.findOne(e => e.name === 'sched_base_speed').value, '256');
assert.equal(dialog.findOne(e => e.name === 'sched_base_unit').value, 'kib');

// (a) Edit B (262144 B/s), change ONLY time, save -> base_speed_limit_bps OMITTED & B keeps exact 262144 B/s!
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-edit-rule') === 'rule-b').click();
assert.equal(dialog.findOne(e => e.name === 'sched_action_speed').value, '256');
assert.equal(dialog.findOne(e => e.name === 'sched_action_unit').value, 'kib');
dialog.findOne(e => e.name === 'sched_time').value = '03:45';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save schedule').click();
await flush();
const preservedPut = calls.filter(c => c.method === 'PUT' && c.url === '/api/v1/usenet/schedule').at(-1);
assert.equal('base_speed_limit_bps' in preservedPut.body, false, 'untouched 262144 B/s base speed must be omitted');
assert.equal(preservedPut.body.rules[1].id, 'rule-b');
assert.equal(preservedPut.body.rules[1].hour_utc, 3);
assert.equal(preservedPut.body.rules[1].minute_utc, 45);
assert.equal(preservedPut.body.rules[1].action.bytes_per_second, 262144);
assert.equal('_uid' in preservedPut.body.rules[1], false, '_uid must be stripped before PUT');

// (b) Explicitly change base speed to 512 KiB/s -> sends 524288; then switch to unlimited -> sends null.
dialog.findOne(e => e.name === 'sched_base_speed').value = '512';
dialog.findOne(e => e.name === 'sched_base_unit').value = 'kib';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save schedule').click();
await flush();
const updatedBasePut = calls.filter(c => c.method === 'PUT' && c.url === '/api/v1/usenet/schedule').at(-1);
assert.equal(updatedBasePut.body.base_speed_limit_bps, 524288);

dialog.findOne(e => e.name === 'sched_base_unit').value = 'unlimited';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save schedule').click();
await flush();
const unlimitedBasePut = calls.filter(c => c.method === 'PUT' && c.url === '/api/v1/usenet/schedule').at(-1);
assert.equal(unlimitedBasePut.body.base_speed_limit_bps, null);

// (c) Stale editingIdx after splice: [A, B, C] -> Edit B -> Remove A -> Add / Update Rule -> B replaced at [0], C untouched at [1]!
await openWorkflow({workflow: 'usenet', tab: 'schedule'});
await flush();
dialog = document.body.findOne(e => e.tagName === 'DIALOG');
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-edit-rule') === 'rule-b').click();
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-remove-rule') === 'rule-a').click();
dialog.findOne(e => e.name === 'sched_time').value = '04:45';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Update rule in list').click();
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save schedule').click();
await flush();
const spliceOtherPut = calls.filter(c => c.method === 'PUT' && c.url === '/api/v1/usenet/schedule').at(-1);
assert.equal(spliceOtherPut.body.rules.length, 2);
assert.equal(spliceOtherPut.body.rules[0].id, 'rule-b');
assert.equal(spliceOtherPut.body.rules[0].hour_utc, 4);
assert.equal(spliceOtherPut.body.rules[0].minute_utc, 45);
assert.equal(spliceOtherPut.body.rules[0].action.bytes_per_second, 262144);
assert.equal(spliceOtherPut.body.rules[1].id, 'rule-c');
assert.equal(spliceOtherPut.body.rules[1].hour_utc, 6);

// (d) Edit B -> Remove B itself -> Add / Update Rule appends without overwriting C!
await openWorkflow({workflow: 'usenet', tab: 'schedule'});
await flush();
dialog = document.body.findOne(e => e.tagName === 'DIALOG');
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-edit-rule') === 'rule-b').click();
dialog.findOne(e => e.tagName === 'BUTTON' && e.getAttribute('data-remove-rule') === 'rule-b').click();
dialog.findOne(e => e.name === 'sched_rule_id').value = 'rule-b-new';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Add rule to list').click();
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save schedule').click();
await flush();
const spliceSelfPut = calls.filter(c => c.method === 'PUT' && c.url === '/api/v1/usenet/schedule').at(-1);
assert.deepEqual(
  spliceSelfPut.body.rules.map(r => r.id),
  ['rule-a', 'rule-c', 'rule-b-new'],
  'removing the edited rule must invalidate editingUid and append without clobbering rule-c',
);

// 5. Library picker + multi-file bulk metadata edit (zero path/size keys).
calls.length = 0;
mockHandlers = {
  'GET /api/v1/library?limit=200': {items: [{id: 'tv-1', title: 'Severance', kind: 'tv'}]},
  'GET /api/v1/profiles/quality-definitions': [{title: 'WEBDL-2160p'}],
  'GET /api/v1/library/tv-1/files': {files: [{id: 101, quality: {quality: {name: 'WEBDL-1080p'}}, releaseGroup: 'OLD'}, {id: 102, quality: 'WEBDL-1080p', releaseGroup: 'OLD'}]},
  'PATCH /api/v1/library/files': {updated: 2, files_moved: 0},
};
await openWorkflow({workflow: 'media', tab: 'files', itemId: 'tv-1'});
await flush();
dialog = document.body.findOne(e => e.tagName === 'DIALOG');
const selAll = dialog.findOne(e => e.name === 'select_all_files');
assert.ok(dialog.findOne(e => e.textContent.includes('#101 · WEBDL-1080p · OLD')));
assert.equal(dialog.findAll(e => e.tagName === 'BUTTON' && e.textContent === 'Verify Audio').length, 0);
selAll.checked = true;
selAll.dispatch('change');
dialog.findOne(e => e.name === 'file_release_group').value = 'FLUX';
const getFiles = 'GET /api/v1/library/tv-1/files';
const beforeReload = mockHandlers[getFiles];
mockHandlers[getFiles] = () => { throw new Error('Connection interrupted'); };
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save file details').click();
await flush();
const bulkPatch = calls.find(c => c.method === 'PATCH' && c.url === '/api/v1/library/files');
assert.deepEqual(bulkPatch.body, {
  catalog_item_id: 'tv-1',
  updates: [
    {id: 101, releaseGroup: 'FLUX'},
    {id: 102, releaseGroup: 'FLUX'},
  ],
});

assert.ok(dialog.findOne(e => e.textContent.startsWith('Saved details for 2 files. Could not refresh')));
assert.equal(dialog.findAll(e => e.name === 'select_all_files').length, 0);
mockHandlers[getFiles] = beforeReload;
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Reload files').click();
await flush();
assert.ok(dialog.findOne(e => e.name === 'select_all_files'));
assert.equal(calls.filter(c => c.method === 'PATCH').length, 1, 'reloading must not resubmit edits');

// 6. Offline Books Import (stage_shadow: true) + Variant Evaluator ({ mode: 'match', target, candidate }).
calls.length = 0;
mockHandlers = {
  'POST /api/v1/transition/import/books': body => body.stage_shadow
    ? {files_moved: 0, staged: true}
    : {files_moved: 0, staged: false, preview_digest: 'reviewed', preview: {entry_count: 1, status: 'ok'}},
  'POST /api/v1/books/variants/evaluate': {matched: true, reasons: []},
};
await openWorkflow({workflow: 'offline-import'});
await flush();
dialog = document.body.findOne(e => e.tagName === 'DIALOG');
dialog.findOne(e => e.name === 'offline_app').value = 'chaptarr';
dialog.findOne(e => e.name === 'offline_snapshot_path').value = '/backups/chaptarr.db';
const saveBackup = dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Save to review catalog');
assert.equal(saveBackup.parentNode.hidden, true);
saveBackup.click();
await flush();
assert.equal(calls.length, 0, 'no staging before reviewing this backup');
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Preview backup').click();
await flush();
assert.equal(saveBackup.parentNode.hidden, false);
assert.equal(calls[0].body.stage_shadow, false);
saveBackup.click();
await flush();
const booksPost = calls.find(c => c.method === 'POST' && c.url === '/api/v1/transition/import/books' && c.body.stage_shadow);
assert.deepEqual(booksPost.body, {
  app: 'chaptarr',
  snapshot_path: '/backups/chaptarr.db',
  source_instance: 'chaptarr',
  reviewed_preview_digest: 'reviewed',
  stage_shadow: true,
  stage: true,
});

dialog.findOne(e => e.name === 'var_work_id').value = 'work-dune';
dialog.findOne(e => e.name === 'var_t_narrator').value = 'Scott Brick';
dialog.findOne(e => e.name === 'var_c_narrator').value = 'Scott Brick';
dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === 'Compare editions').click();
await flush();
const varPost = calls.find(c => c.method === 'POST' && c.url === '/api/v1/books/variants/evaluate');
assert.equal(varPost.body.mode, 'match');
assert.equal(varPost.body.target.work_id, 'work-dune');
assert.equal(varPost.body.target.medium, 'audiobook');
assert.equal(varPost.body.target.narrator, 'Scott Brick');
assert.equal(varPost.body.target.abridgement, 'unabridged');
assert.equal(varPost.body.candidate.work_id, 'work-dune');
assert.equal(varPost.body.candidate.narrator, 'Scott Brick');
assert.equal(varPost.body.candidate.is_sample, false);

// 6b. Late arrivals stay in their original pane and controls submit typed targets.
const button = name => dialog.findOne(e => e.tagName === 'BUTTON' && e.textContent === name);
const field = name => dialog.findOne(e => e.name === name);
const raw = () => dialog.findOne(e => e.tagName === 'TEXTAREA');
const open = async (workflow, tab) => {
  await openWorkflow({workflow, tab});
  dialog = document.body.findOne(e => e.tagName === 'DIALOG');
  await flush();
};
calls.length = 0;
let finishLoad;
mockHandlers = {
  'GET /api/v1/watchlist': () => new Promise(resolve => { finishLoad = resolve; }),
  'GET /api/v1/requests/blocklist': [{tmdbId: 81, mediaType: 'tv', reason: 'Existing reason'}],
  'GET /api/v1/requests/rules': [{id: 12, language: 'pt', profileId: 9, sonarrServiceId: 3, updatedAt: 'rev'}],
};
await open('requests', 'watchlist');
button('Blocklist').click();
await flush();
finishLoad([]);
await flush();
assert.equal(dialog.findAll(e => e.name === 'watchlist_tmdb').length, 0);
assert.ok(dialog.findOne(e => e.getAttribute('role') === 'status').textContent.includes('blocklisted'));
field('blocklist_kind').value = 'tv';
field('blocklist_tmdb').value = '81';
field('blocklist_reason').value = 'Existing reason';
button('Block title').click();
await flush();
assert.deepEqual(calls.find(c => c.method === 'POST').body, {tmdb_id: 81, mediaType: 'tv', reason: 'Existing reason'});
field('blocklist_reason').value = 'Keep draft';
button('Unblock').click();
await flush();
assert.equal(calls.some(c => c.method === 'DELETE'), false, 'first click only arms Unblock');
button('Confirm Unblock').click();
await flush();
assert.equal(calls.find(c => c.method === 'DELETE').url, '/api/v1/requests/blocklist/81?mediaType=tv');
assert.equal(field('blocklist_reason').value, 'Keep draft');
assert.equal(dialog.findAll(e => e.textContent === 'Unblock').length, 0);
mockHandlers['GET /api/v1/watchlist'] = [];
button('Watchlist').click();
await flush();
field('watchlist_kind').value = 'tv';
assert.equal(field('watchlist_auto_request').checked, false, 'saving a title does not also request it by default');
field('watchlist_tmdb').value = '81';
button('Add to Watchlist').click();
await flush();
assert.deepEqual(calls.find(c => c.method === 'POST' && c.url.endsWith('watchlist')).body,
  {tmdb_id: 81, mediaType: 'tv', auto_request: false});

// Discover returns studio films first, and TVMaze may have no corresponding TMDB ID.
{
  const query = field('watchlist_query');
  const kind = field('watchlist_kind');
  const choiceLabels = () => dialog.findAll(e => e.classList.contains('wf-choice')).map(e => e.textContent);
  const search = async (text, response) => {
    mockHandlers['GET /api/v1/discover/search?q=' + encodeURIComponent(text) + '&kind=' + kind.value] = response;
    query.value = text;
    query.dispatch('input');
    button('Search titles').click();
    await flush();
  };
  await search('Film', {tmdb_configured: false, candidates: []});
  assert.ok(dialog.findAll(e => e.textContent.includes('Secrets Vault')).length);
  await search('Studio', {candidates: [
    ...Array.from({length: 6}, (_, i) => ({title: 'Other ' + i, tmdb_id: 10 + i, studio_match: true})),
    {title: 'Studio', year: 2020, tmdb_id: 43},
    {title: 'The Studio', tmdb_id: 44, studio_match: true},
  ]});
  assert.deepEqual(choiceLabels(), ['Studio (2020)', 'The Studio']);
  button('Studio (2020)').click();
  assert.equal(field('watchlist_tmdb').value, '43');
  let finishMovie;
  await search('Movie', () => new Promise(resolve => { finishMovie = resolve; }));
  kind.value = 'tv';
  kind.dispatch('change');
  finishMovie({candidates: [{tmdb_id: 3, title: 'Late movie'}]});
  await flush();
  assert.deepEqual(choiceLabels(), []);
  const maze = {kind: 'tv', title: 'Maze', tmdb_id: null, tvdb_id: 31, tvmaze_id: 88};
  await search('Maze', {candidates: [maze]});
  assert.deepEqual(choiceLabels(), []);
  assert.ok(dialog.findAll(e => e.textContent.includes('no TMDB IDs')).length);
  await search('Series', {candidates: [maze, {kind: 'tv', title: 'Series', tmdb_id: 43, tvdb_id: 81}]});
  button('Series').click();
  button('Add to Watchlist').click();
  await flush();
  assert.deepEqual(calls.filter(c => c.method === 'POST' && c.url.endsWith('watchlist')).at(-1).body,
    {tmdb_id: 43, mediaType: 'tv', title: 'Series', auto_request: false});
}

button('Rules').click();
await flush();
button('Edit').click();
assert.deepEqual(JSON.parse(raw().value), {language: 'pt', profileId: 9, sonarrServiceId: 3});
button('Submit Raw Rule JSON').click();
await flush();
assert.deepEqual(calls.find(c => c.method === 'PUT').body,
  {language: 'pt', profileId: 9, sonarrServiceId: 3, expectedRevision: 'rev'});

// 6c. Reject invalid operations, cross-domain edits, stale drafts and unselected files.
calls.length = 0;
mockHandlers = {
  'GET /api/v1/filters?domain=tv': [{id: 1, label: 'TV', filters: []}],
  'GET /api/v1/filters?domain=movie': [{id: 1, label: 'Movie', filters: []}],
  'GET /api/v1/usenet/quotas': {providers: []},
  'GET /api/v1/usenet/schedule': {rules: []},
};
await open('media', 'filters');
button('Edit').click();
field('filter_domain').value = 'movie';
field('filter_domain').dispatch('change');
await flush();
assert.equal(field('filter_label').value, '');
assert.equal(JSON.parse(raw().value).label, '');
button('Save filter').click();
await flush();
button('Edit').click();
assert.equal(field('filter_label').value, 'Movie');
button('Use monitored items only').click();
field('cond_field').value = 'year';
button('Update filter').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent.includes('pending condition')));
await open('media', 'files');
raw().value = JSON.stringify({domain: 'tv', updates: [{id: 1, releaseGroup: 'BAD'}]});
button('Submit Raw Bulk File Edit JSON').click();
await flush();

await open('usenet', 'quotas');
for (const value of ['-4', '0.5', '2592001']) {
  field('pause_duration').value = value;
  button('Pause').click();
  await flush();
}
for (const value of ['-10', '0.5', '', '999999999999']) {
  field('speed_limit_bps').value = value;
  button('Set Speed Limit').click();
  await flush();
}
field('quota_provider').value = '__custom__';
field('quota_custom_provider').value = 'local';
field('quota_limit').value = '500';
button('Add quota to list').click();
assert.equal(JSON.parse(raw().value).providers[0].provider_name, 'local');
raw().value = '';
button('Save Raw Quotas JSON').click();
await flush();
button('Schedule').click();
await flush();
button('Weekdays').click();
button('Add rule to list').click();
assert.equal(JSON.parse(raw().value).rules[0].days.length, 5);
raw().value = '{"rules":[]}';
button('Every day').click();
button('Add rule to list').click();
button('Save Raw Schedule JSON').click();
await flush();
assert.equal(calls.filter(c => c.method !== 'GET').length, 0, 'invalid inputs must not mutate state');

// Usenet previews show the result directly and never show results for old inputs.
let finishPreview;
mockHandlers['POST /api/v1/usenet/rss/preview'] = () => new Promise(resolve => { finishPreview = resolve; });
await open('usenet', 'rss');
assert.deepEqual(field('rss_action').options.map(o => o.value), ['accept', 'reject', 'require']);
assert.deepEqual(field('rss_match_kind').options.map(o => o.value), ['substring', 'regex']);
button('Preview RSS rule').click();
await flush();
field('rss_pattern').value = '1080p';
field('rss_pattern').dispatch('input');
const sampleRSS = {items: [{title: 'Sample', decision: 'hold'}]};
finishPreview(sampleRSS);
await flush();
assert.equal(dialog.findAll(e => e.tagName === 'PRE').length, 0);
mockHandlers['POST /api/v1/usenet/rss/preview'] = sampleRSS;
button('Preview RSS rule').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent === 'Would hold · Sample'));
assert.equal(dialog.findOne(e => e.tagName === 'PRE').closest('details').open, false);
raw().dispatch('input');
assert.equal(dialog.findAll(e => e.tagName === 'PRE').length, 0);
mockHandlers['GET /api/v1/config'] = {storage: {download_roots: ['/downloads']}};
mockHandlers['POST /api/v1/usenet/sorting/preview'] = {safe: true, resolved_path: '/downloads/Sample.mkv'};
button('Sorting preview').click();
await flush();
assert.equal(field('sort_root').value, '/downloads');
button('Preview file path').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent === '/downloads/Sample.mkv'));
field('sort_kind').value = 'series';
field('sort_kind').dispatch('change');
assert.equal(dialog.findAll(e => e.textContent === '/downloads/Sample.mkv').length, 0);
assert.ok(field('sort_template').value.includes('{season:02}'));
calls.length = 0;

// Editing an existing filter keeps its type, typed values and target.
mockHandlers['GET /api/v1/filters?domain=tv'] = [{id: 5, type: 'series', label: 'TV', filters: []}];
await open('media', 'filters');
button('Edit').click();
button('Use monitored items only').click();
button('Update filter').click();
await flush();
assert.deepEqual(calls.find(c => c.url === '/api/v1/filters/5?domain=tv').body,
  {id: 5, type: 'series', label: 'TV', filters: [{key: 'monitored', type: 'equal', value: true}]});

// Parser limits use UTF-8 bytes. Never show a result for a discarded name.
await open('media', 'parse');
const releaseInput = field('parse_title');
releaseInput.value = 'é'.repeat(513);
button('Check name').click();
await flush();
assert.ok(!calls.some(c => c.url.endsWith('/library/parse')));
const parsed = {title: 'Sample', parsed: {season: 2, episodes: [1]}, quality: '720p', languages: ['english'], custom_formats: []};
mockHandlers['POST /api/v1/library/parse'] = () => new Promise(resolve => { finishLoad = resolve; });
releaseInput.value = 'Old';
button('Check name').click();
releaseInput.value = 'Sample.S02E01';
releaseInput.dispatch('input');
finishLoad(parsed);
await flush();
assert.equal(dialog.findAll(e => e.tagName === 'PRE').length, 0);
mockHandlers['POST /api/v1/library/parse'] = parsed;
releaseInput.dispatch('keydown', {key: 'Enter'});
await flush();
assert.ok(dialog.findOne(e => e.textContent === 'Sample · Season 2 · Episode 1'));
assert.equal(dialog.findOne(e => e.tagName === 'PRE').closest('details').open, false);

// 6d. Never probe providers implicitly or report a partial failure as success.
mockHandlers['POST /api/v1/indexers/test-all'] = {results: [{name: 'One', ok: true}, {name: 'Two', ok: false, error: 'Timeout'}]};
await open('indexers');
await open('indexers');
assert.equal(calls.filter(c => c.url.endsWith('test-all')).length, 0);
button('Check enabled sources').click();
button('Check enabled sources').click();
await flush();
assert.equal(calls.filter(c => c.url.endsWith('test-all')).length, 1);
assert.ok(dialog.findOne(e => e.classList.contains('danger') && e.textContent.includes('1 of 2 checks failed')));
assert.equal(dialog.findAll(e => e.classList.contains('badge'))[0].textContent, 'Failed');

// Reach albums beyond the first screen. Only monitoring writes to the server.
calls.length = 0;
mockHandlers['GET /api/v1/music/artists'] = {artists: [{id: 9, artistName: 'Artist'}]};
mockHandlers['GET /api/v1/music/albums'] = {albums: Array.from({length: 61}, (_, i) =>
  ({id: i + 1, artistId: 9, title: 'Album ' + i, monitored: false}))};
mockHandlers['POST /api/v1/music/albums/monitor'] = {updated: 1, monitored: true};
mockHandlers['GET /api/v1/music/retag-preview'] = {items: [{path: '/music/sample.flac',
  changes: [{field: 'albumArtist', newValue: 'Artist'}]}]};
mockHandlers['GET /api/v1/music/history?page=1&page_size=50'] = {totalRecords: 51, records: [{
  date: '2026-03-01T12:00:00Z', eventType: 'downloadFailed', sourceTitle: 'Track',
}]};
mockHandlers['GET /api/v1/music/history?page=2&page_size=50'] = {totalRecords: 51, records: []};
await open('music');
assert.equal(dialog.findAll(e => ['RSS Sync', 'Refresh Metadata'].includes(e.textContent)).length, 0);
button('Show more').click();
dialog.findOne(e => e.getAttribute('aria-label') === 'Monitor Artist · Album 60').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent === 'Artist · Album 60 · Monitored'));
button('Preview tags').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent === 'album artist · Artist'));
button('History').click();
await flush();
assert.ok(dialog.findOne(e => e.textContent.endsWith('download failed · Track')));
button('Older events').click();
await flush();
assert.ok(button('Newer events'));
assert.deepEqual(calls.filter(c => c.method === 'POST').map(c => c.body), [{album_ids: ['61'], monitored: true}]);

// Never submit the same import twice.
mockHandlers['POST /api/v1/transition/import/books'] = body => body.stage_shadow
  ? {files_moved: 0, staged: true}
  : {files_moved: 0, staged: false, preview_digest: 'ok', preview: {entry_count: 2, status: 'ok'}};
await open('offline-import');
field('offline_snapshot_path').value = '/fixture.db';
button('Preview backup').click();
assert.equal(field('offline_snapshot_path').disabled, true);
await flush();
field('offline_snapshot_path').value = '/different.db';
field('offline_snapshot_path').dispatch('input');
button('Save to review catalog').click();
await flush();
assert.equal(calls.filter(c => c.url.endsWith('import/books')).length, 1);
button('Preview backup').click();
await flush();
button('Save to review catalog').click();
button('Save to review catalog').click();
await flush();
assert.equal(calls.filter(c => c.url.endsWith('import/books') && c.body.stage_shadow).length, 1);
assert.ok(dialog.findOne(e => e.getAttribute('role') === 'status').textContent.includes('staged'));

// 7. Real execution test of monarr_boot.js heredoc: zero eager imports/fetches and click-only lazy loading from the admin tools menu.
const buildScriptPath = path.resolve(here, '../scripts/build_ui_wasm.sh');
const buildScript = fs.readFileSync(buildScriptPath, 'utf8');
const bootParts = [...buildScript.matchAll(/cat >>? "\$DIST_DIR\/monarr_boot\.js" << 'EOF'\n([\s\S]*?)\nEOF/g)];
assert.equal(bootParts.length, 2, 'both monarr_boot.js heredocs must exist');
assert.match(buildScript, /cat "\$ROOT_DIR\/crates\/monarr-web\/src\/ui\/shell\.js" >> "\$DIST_DIR\/monarr_boot\.js"/);
const bootSrc = [bootParts[0][1], fs.readFileSync(path.join(path.dirname(workflowsPath), 'shell.js'), 'utf8'), bootParts[1][1]].join('\n');
assert.equal(/innerHTML|outerHTML|insertAdjacentHTML/.test(bootSrc), false, 'monarr_boot.js must never use innerHTML');
assert.ok(bootSrc.includes('button[data-workflow]'), 'monarr_boot.js must delegate button[data-workflow]');
assert.ok(bootSrc.includes('/assets/monarr-workflows.js?v=__WORKFLOWS_V__'), 'monarr_boot.js must load versioned workflows.js on click');

// Startup IIFE must contain zero references to on-demand modules.
const iifeIdx = bootSrc.indexOf('(async () => {');
assert.ok(iifeIdx > 0, 'monarr_boot.js must contain startup IIFE');
const startupIifeSrc = bootSrc.slice(iifeIdx);
for (const modPrefix of [
  '/assets/monarr-player.js',
  '/assets/monarr-reader.js',
  '/assets/monarr-backlog.js',
  '/assets/monarr-workflows.js',
]) {
  assert.equal(startupIifeSrc.includes(modPrefix), false, 'startup IIFE must not reference ' + modPrefix);
}

async function runBootHarness(sourceText) {
  document.body.replaceChildren();
  document.listeners.clear();
  window.listeners.clear();
  calls.length = 0;

  const splash = document.createElement('div');
  splash.id = 'monarr-boot-splash';
  splash.className = 'auth-gate';
  const appEl = document.createElement('div');
  appEl.id = 'app';
  const gate = document.createElement('div');
  gate.className = 'auth-gate';
  appEl.append(gate);
  document.body.append(splash, appEl);

  const observers = [];
  class MockMutationObserver {
    constructor(cb) {
      this.cb = cb;
      observers.push(this);
    }
    observe() {}
    disconnect() {}
    trigger() {
      this.cb([], this);
    }
  }

  const importedUrls = [];
  const spyInit = async () => {};
  const spyImport = async url => {
    importedUrls.push(String(url));
    if (String(url).startsWith('/assets/monarr-workflows.js')) {
      return {openWorkflow};
    }
    return {};
  };

  const rewritten = sourceText
    .replace(/^import\s+init\s+from\s+'\/assets\/monarr-ui\.js\?v=__WASM_JS_V__';\s*/m, '')
    .replace(/\bimport\s*\(/g, '__spyImport(');

  const storage = {getItem() { return null; }};
  const docEl = {dataset: {}};
  const docProxy = {
    ...document,
    documentElement: docEl,
    body: document.body,
    createElement: document.createElement.bind(document),
    getElementById: document.getElementById.bind(document),
    querySelector: document.querySelector.bind(document),
    querySelectorAll: document.querySelectorAll.bind(document),
    addEventListener: document.addEventListener.bind(document),
  };
  const runner = new Function(
    'init',
    '__spyImport',
    'document',
    'window',
    'location',
    'localStorage',
    'MutationObserver',
    'ResizeObserver',
    'requestAnimationFrame',
    rewritten,
  );
  runner(spyInit, spyImport, docProxy, window, globalThis.location, storage, MockMutationObserver,
    class { observe() {} disconnect() {} }, callback => setTimeout(callback, 0));
  await flush();
  return {importedUrls, observers, appEl, gate};
}

// (7a) Clean monarr_boot.js startup: 0 eager imports, 0 fetches. The admin shell owns tool visibility.
mockHandlers = {
  'GET /api/v1/usenet/status': {pause_state: 'running', providers: []},
  'GET /api/v1/usenet/quotas': {providers: []},
  'GET /api/v1/config': {usenet: {servers: []}},
};
const cleanBoot = await runBootHarness(bootSrc);
assert.equal(cleanBoot.importedUrls.length, 0, 'clean startup must perform 0 dynamic imports');
assert.equal(calls.length, 0, 'clean startup must perform 0 fetches');
assert.equal(document.getElementById('monarr-boot-splash'), null, 'boot splash must be removed');

assert.equal(document.getElementById('monarr-workflows-bar'), null, 'boot must not inject admin controls onto the sign-in screen');
// The Rust shell mounts the controls, including role and module gates. Exercise the
// delegated event with the same data attributes as its real buttons.
const menuSource = fs.readFileSync(path.resolve(here, '../crates/monarr-ui/src/shell/tools.rs'), 'utf8');
const registrations = [...menuSource.matchAll(/id:\s*"([^"]+)",\s*label:\s*"([^"]+)"/g)].map(m => [m[1], m[2]]);
assert.deepEqual(registrations, [
  ['requests', 'Watchlist and requests'],
  ['usenet', 'Usenet limits and schedules'],
  ['media', 'Library file tools'],
  ['music', 'Albums and tags'],
  ['offline-import', 'Book and comic backups'],
  ['indexers', 'Check search sources'],
]);
assert.match(menuSource, /data-workflow=tool.id/);
cleanBoot.gate.remove();
const shellEl = document.createElement('div');
shellEl.className = 'app-shell';
cleanBoot.appEl.append(shellEl);
const usenetPill = document.createElement('button');
usenetPill.dataset.workflow = 'usenet';
shellEl.append(usenetPill);
assert.equal(cleanBoot.importedUrls.length, 0, 'still 0 eager imports before user click');
assert.equal(calls.length, 0, 'still 0 fetches before user click');

// (7b) Clicking button[data-workflow="usenet"] dynamically imports workflows.js and opens Usenet dialog!
for (const fn of (document.listeners.get('click') || [])) {
  await fn({
    target: usenetPill,
    composedPath: () => [usenetPill, shellEl, cleanBoot.appEl, document.body, document, window],
    stopPropagation() {}, preventDefault() {},
  });
}
await flush();
assert.deepEqual(cleanBoot.importedUrls, ['/assets/monarr-workflows.js?v=__WORKFLOWS_V__']);
const usenetDialog = document.body.findOne(e => e.tagName === 'DIALOG');
assert.ok(usenetDialog.findOne(e => e.id === 'monarr-workflow-title').textContent.includes('Usenet'));

// (7c) Mutated boot with eager startup import is caught by the runtime spy harness.
const mutatedBootSrc = bootSrc.replace(
  /^[ \t]*await primary;/m,
  "$& await import('/assets/monarr-workflows.js?v=__WORKFLOWS_V__');",
);
assert.notEqual(mutatedBootSrc, bootSrc, 'startup injection point must exist');
const mutatedBoot = await runBootHarness(mutatedBootSrc);
assert.equal(mutatedBoot.importedUrls.length, 1, 'spy harness must detect eager startup import');
assert.equal(mutatedBoot.importedUrls[0], '/assets/monarr-workflows.js?v=__WORKFLOWS_V__');

console.log('VERIFY_WORKFLOWS_UI_OK: all 7 structured native workflow, schedule preservation & lazy-boot suites passed');
