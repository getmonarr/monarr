function token() {
  try {
    for (const key of ['monarr_token', 'monarr_bearer']) {
      const value = localStorage.getItem(key) || sessionStorage.getItem(key);
      if (value) return value;
    }
  } catch (_) {
    // Storage may be disabled; cookie sessions still work.
  }
}

function safeErrorMessage(status, payload) {
  const detail = payload && typeof payload.error === 'string' && payload.error.trim()
    ? payload.error.trim().slice(0, 180)
    : (payload && typeof payload.message === 'string' && payload.message.trim()
      ? payload.message.trim().slice(0, 180)
      : '');
  if (status === 401 || status === 403) {
    return 'Sign-in or elevated permission is required for this workflow.';
  }
  if (status === 409) {
    return detail || 'Conflict: the target state changed. Refresh and retry.';
  }
  if (status === 503) {
    return detail || 'This native module is currently unavailable or disabled.';
  }
  if (detail) return detail;
  return 'Workflow request failed (' + status + ').';
}

async function api(path, options = {}) {
  const headers = new Headers(options.headers);
  const bearer = token();
  if (bearer) headers.set('Authorization', 'Bearer ' + bearer);
  const method = String(options.method || 'GET').toUpperCase();
  const isMutation = method !== 'GET' && method !== 'HEAD';
  let body = options.body;
  if (body !== undefined && body !== null && typeof body !== 'string') {
    headers.set('Content-Type', 'application/json');
    body = JSON.stringify(body);
  }
  const response = await fetch(path, {
    ...options,
    method,
    body,
    ...(isMutation ? {referrerPolicy: 'origin'} : {}),
    headers,
    mode: 'same-origin',
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'error',
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    const err = new Error(safeErrorMessage(response.status, data));
    err.status = response.status;
    err.payload = data;
    throw err;
  }
  return data;
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
}

function btn(className, label, onClick, attrs = {}) {
  const b = el('button', className, label);
  b.type = 'button';
  for (const [k, v] of Object.entries(attrs)) {
    if (v !== undefined && v !== null) b.setAttribute(k, String(v));
  }
  b.addEventListener('click', event => {
    if (b.disabled) return;
    const pending = onClick(event);
    if (pending?.finally) {
      b.disabled = true;
      pending.finally(() => { b.disabled = false; });
    }
  });
  return b;
}

function inputField(labelText, opts = {}) {
  const wrap = el('label', 'field');
  wrap.append(el('span', 'field-label', labelText));
  const tag = opts.textarea ? 'textarea' : (opts.select ? 'select' : 'input');
  const inp = el(tag, opts.cls || 'input-sm');
  if (!opts.textarea && !opts.select) {
    inp.type = opts.type || 'text';
  }
  if (opts.name) inp.name = opts.name;
  if (opts.placeholder) inp.placeholder = opts.placeholder;
  if (opts.rows && opts.textarea) inp.rows = opts.rows;
  if (opts.min !== undefined) inp.min = String(opts.min);
  if (opts.step !== undefined) inp.step = String(opts.step);
  if (opts.list) inp.setAttribute('list', opts.list);
  if (opts.select && Array.isArray(opts.options)) {
    setSelectOptions(inp, opts.options);
  }
  if (opts.value !== undefined) inp.value = String(opts.value);
  wrap.append(inp);
  return {wrap, inp};
}

function setSelectOptions(selectEl, options) {
  selectEl.replaceChildren();
  for (const [val, text] of options) {
    const o = el('option', '', text);
    o.value = String(val);
    selectEl.append(o);
  }
}

function makeDatalist(id, values) {
  const dl = el('datalist', '');
  dl.id = id;
  for (const v of values) {
    if (typeof v === 'string' && v.trim()) {
      const o = el('option', '');
      o.value = v.trim();
      dl.append(o);
    }
  }
  return dl;
}

function armBtn(className, label, armedLabel, onConfirm, attrs = {}) {
  let armed = false;
  let timer = 0;
  const reset = () => {
    armed = false;
    clearTimeout(timer);
    timer = 0;
    b.textContent = label;
    b.setAttribute('aria-pressed', 'false');
  };
  const b = btn(className, label, () => {
    if (!armed) {
      armed = true;
      b.textContent = armedLabel;
      b.setAttribute('aria-pressed', 'true');
      timer = setTimeout(reset, 4000);
      return;
    }
    reset();
    return onConfirm();
  }, {'aria-pressed': 'false', ...attrs});
  return b;
}

function inlineConfirm(host, message) {
  return new Promise(resolve => {
    if (!host?.isConnected) return resolve(false);
    host.querySelector?.('.wf-inline-confirm')?.remove?.();
    const bar = el('div', 'banner warn wf-inline-confirm');
    bar.setAttribute('role', 'alert');
    const done = val => { bar.remove(); resolve(val); };
    const acts = el('div', 'flex g-6');
    acts.append(
      btn('btn xs warning', 'Confirm', () => done(true)),
      btn('btn xs ghost', 'Cancel', () => done(false)),
    );
    bar.append(el('span', 'fs-sm sensitive-text', message), acts);
    host.prepend(bar);
  });
}

function checkboxField(labelText, checked = false, name) {
  const wrap = el('label', 'check-row');
  const inp = el('input', '');
  inp.type = 'checkbox';
  if (name) inp.name = name;
  inp.checked = Boolean(checked);
  wrap.append(inp, el('span', 'fs-sm', labelText));
  return {wrap, inp};
}

function expertJsonDetails(initialObj, buttonLabel, onSubmit) {
  const details = el('details', 'stack g-6');
  const summary = el('summary', 'field-hint', 'Expert Raw JSON (optional)');
  const editor = inputField('Raw JSON Payload', {
    textarea: true,
    rows: 5,
    cls: 'input-sm sensitive-text',
    value: JSON.stringify(initialObj, null, 2),
  });
  const submitBtn = btn('btn sm', buttonLabel, () => onSubmit(editor.inp));
  details.append(summary, editor.wrap, submitBtn);
  return {details, editor};
}

// Structured controls own the draft until the user edits JSON. A different
// selection always gets a fresh draft. Never silently submit an older revision.
function draftEditor(label, current, save, report, fields = []) {
  let snapshot;
  let pending = false;
  const {details, editor} = expertJsonDetails({}, label, () => submit(true));
  const text = editor.inp;
  function sync() {
    try {
      snapshot = JSON.stringify(current(), null, 2);
    } catch {
      snapshot = '';
    }
    text.value = snapshot;
  }
  function changed() {
    if (text.value === snapshot) sync();
  }
  async function submit(raw = false) {
    if (pending || !details.isConnected) return;
    try {
      const draft = current();
      const edited = text.value !== snapshot;
      if (edited && (!raw || JSON.stringify(draft, null, 2) !== snapshot)) {
        throw new Error('The form and JSON differ. Review the JSON or reset it from the form.');
      }
      const body = raw && edited ? JSON.parse(text.value) : draft;
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        throw new Error('Enter a JSON object.');
      }
      pending = true;
      await save(body, raw);
    } catch (err) {
      report('danger', err.message);
    } finally {
      pending = false;
    }
  }
  details.append(btn('btn sm ghost', 'Reset JSON from form', sync));
  for (const {inp} of fields) {
    inp.addEventListener('input', changed);
    inp.addEventListener('change', changed);
  }
  sync();
  return {details, sync, changed, submit: () => submit(false)};
}

function preJson(value) {
  const pre = el('pre', 'mono fs-xs');
  pre.style.whiteSpace = 'pre-wrap';
  pre.style.maxHeight = '260px';
  pre.style.overflow = 'auto';
  pre.textContent = typeof value === 'string' ? value : JSON.stringify(value, null, 2);
  return pre;
}

function formatCountdown(secs) {
  if (typeof secs !== 'number' || !Number.isFinite(secs) || secs < 0) return 'n/a';
  const s = Math.floor(secs);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = s % 60;
  if (h > 0) return h + 'h ' + m + 'm ' + r + 's';
  if (m > 0) return m + 'm ' + r + 's';
  return r + 's';
}

function enc(value) {
  return encodeURIComponent(String(value || '').trim());
}

function parseJsonInput(raw, fallback) {
  const trimmed = String(raw || '').trim();
  if (!trimmed) return fallback;
  return JSON.parse(trimmed);
}

function parseIntCsv(raw) {
  const text = String(raw || '').trim();
  if (!text) return [];
  const out = [];
  const seen = new Set();
  for (const part of text.split(',')) {
    const t = part.trim();
    if (!t) continue;
    const n = Number(t);
    if (!Number.isInteger(n) || n <= 0) {
      throw new Error('Expected comma-separated positive integers.');
    }
    if (!seen.has(n)) {
      seen.add(n);
      out.push(n);
    }
  }
  return out;
}

function normalizeSeasonsValue(raw) {
  if (Array.isArray(raw)) {
    const nums = raw.map(Number).filter(n => Number.isInteger(n) && n > 0);
    return Array.from(new Set(nums)).sort((a, b) => a - b);
  }
  if (typeof raw === 'string' && raw.trim()) {
    return parseIntCsv(raw).sort((a, b) => a - b);
  }
  return [];
}

function normalizeRequestBaseline(it) {
  const seasons = normalizeSeasonsValue(it.seasons ?? it.season_numbers);
  return {
    id: String(it.id ?? ''),
    quality_profile: String(it.quality_profile ?? it.qualityProfile ?? '').trim(),
    root_path: String(it.root_path ?? it.rootPath ?? it.root_folder ?? it.rootFolder ?? '').trim(),
    seasons,
    seasons_csv: seasons.join(', '),
    note: String(it.note ?? it.notes ?? '').trim(),
    is_4k: Boolean(it.is_4k ?? it.is4k ?? false),
    expected_revision: String(it.updated_at ?? it.updatedAt ?? it.revision ?? '').trim() || null,
  };
}

export function computeRequestEditPatch(baseline, draft) {
  if (!baseline || !baseline.id) {
    throw new Error('Select a request before saving.');
  }
  const patch = {};
  const nextProfile = String(draft.quality_profile ?? '').trim();
  if (nextProfile !== baseline.quality_profile) {
    patch.quality_profile = nextProfile;
  }
  const nextRoot = String(draft.root_path ?? '').trim();
  if (nextRoot !== baseline.root_path) {
    patch.root_path = nextRoot;
  }
  const nextSeasons = normalizeSeasonsValue(draft.seasons);
  const baseSeasons = normalizeSeasonsValue(baseline.seasons);
  const seasonsChanged = nextSeasons.length !== baseSeasons.length
    || nextSeasons.some((v, idx) => v !== baseSeasons[idx]);
  if (seasonsChanged) {
    patch.seasons = nextSeasons;
  }
  const nextNote = String(draft.note ?? '').trim();
  if (nextNote !== baseline.note) {
    patch.note = nextNote;
  }
  const next4k = Boolean(draft.is_4k);
  if (next4k !== Boolean(baseline.is_4k)) {
    patch.is_4k = next4k;
  }
  if (Object.keys(patch).length === 0) {
    return null;
  }
  if (baseline.expected_revision) {
    patch.expected_revision = baseline.expected_revision;
  }
  return patch;
}

function extractStorageRoots(cfg) {
  const roots = new Set();
  const candidates = [
    cfg?.storage?.media_roots,
    cfg?.media?.movie_extra_roots,
    cfg?.media?.tv_extra_roots,
    cfg?.media?.music_extra_roots,
  ];
  for (const list of candidates) {
    if (Array.isArray(list)) {
      for (const r of list) {
        if (typeof r === 'string' && r.trim()) roots.add(r.trim());
        else if (r && typeof r.path === 'string' && r.path.trim()) roots.add(r.path.trim());
      }
    } else if (list && typeof list === 'object') {
      for (const val of Object.values(list)) {
        if (typeof val === 'string' && val.trim()) roots.add(val.trim());
      }
    }
  }
  if (typeof cfg?.storage?.root_dir === 'string' && cfg.storage.root_dir.trim()) {
    roots.add(cfg.storage.root_dir.trim());
  }
  return Array.from(roots);
}

function extractQualityProfiles(data) {
  const arr = Array.isArray(data) ? data : (Array.isArray(data?.profiles) ? data.profiles : (Array.isArray(data?.items) ? data.items : []));
  const out = [];
  for (const p of arr) {
    if (!p || typeof p !== 'object') continue;
    const name = String(p.name ?? p.label ?? '').trim();
    const id = p.id !== undefined && p.id !== null ? String(p.id) : '';
    if (name || id) out.push({id, name: name || ('Profile #' + id)});
  }
  return out;
}

function extractUsenetServerNames(cfg) {
  const servers = cfg?.usenet?.servers ?? cfg?.clients?.usenet?.servers ?? [];
  const names = new Set();
  if (Array.isArray(servers)) {
    for (const s of servers) {
      const n = String(s?.name ?? s?.host ?? '').trim();
      if (n) names.add(n);
    }
  }
  return Array.from(names);
}

const WORKFLOW_META = {
  requests: {
    title: 'Requests & Watchlist Workflows',
    sub: 'Manage native Watchlist, Request edits/retries, Override Rules, Blocklist, and Issues without compatibility modes.',
  },
  usenet: {
    title: 'Usenet Policy & Scheduling',
    sub: 'Live pause state & countdowns, UTC provider quotas, recurring schedules, speed limits, and dry-run RSS/sorting previews.',
  },
  media: {
    title: 'TV, Movies & Music Files, Parser & Filters',
    sub: 'Inspect library files, edit non-path metadata atomically (files_moved: 0), verify audio frames, parse releases, and manage saved filters.',
  },
  music: {
    title: 'Music Catalog & Maintenance',
    sub: 'Inspect native Music artists/albums, toggle album monitoring, preview non-destructive retags, and inspect Music history.',
  },
  'offline-import': {
    title: 'Offline Books & Comics Migration + Variant Evaluator',
    sub: 'Detached read-only SQLite previews and optional zero-move shadow staging for Books & Comics libraries, plus edition variant checks.',
  },
  indexers: {
    title: 'Indexers Diagnostic Matrix',
    sub: 'Run native test-all checks across enabled indexers with redacted diagnostics.',
  },
};

// Each load owns a fresh DOM subtree. Late responses can only populate a detached
// tree and cannot reload the active tab or replace its status.
function workflowTabs(container, tabs, dataset, report, render) {
  const nav = el('div', 'segmented');
  nav.setAttribute('role', 'tablist');
  const host = el('div', 'stack g-8');
  function select(active) {
    for (const child of nav.children) {
      const on = child.dataset.tab === active;
      child.classList.toggle('active', on);
      child.setAttribute('aria-selected', String(on));
    }
    const pane = el('div', 'stack g-8');
    host.replaceChildren(pane);
    const status = (...args) => { if (pane.isConnected) report(...args); };
    const reload = () => { if (pane.isConnected) return select(active); };
    status('info', 'Loading…');
    return render(active, pane, status, reload).catch(err => status('danger', err.message));
  }
  for (const [key, label] of tabs) {
    nav.append(btn('seg-btn', label, () => { select(key); }, {'data-tab': key, role: 'tab', 'aria-selected': 'false'}));
  }
  container.append(nav, host);
  select(tabs.some(([key]) => key === dataset.tab) ? dataset.tab : tabs[0][0]);
}

function renderRequestsWorkflow(container, setStatus, dataset = {}) {
  const tabs = [
    ['watchlist', 'Watchlist'],
    ['requests', 'Requests'],
    ['rules', 'Rules'],
    ['blocklist', 'Blocklist'],
    ['issues', 'Issues'],
  ];
  workflowTabs(container, tabs, dataset, setStatus, async (active, pane, setStatus, loadTab) => {
    try {
      if (active === 'watchlist') {
        setStatus('info', 'Loading watchlist…');
        const data = await api('/api/v1/watchlist');
        const items = Array.isArray(data.items) ? data.items : (Array.isArray(data) ? data : []);
        setStatus('ok', 'Loaded ' + items.length + ' watchlist item(s).');

        const form = el('div', 'row wrap g-8');
        const tmdb = inputField('TMDB ID', {name: 'watchlist_tmdb', type: 'number', min: 1, placeholder: '603'});
        const kind = inputField('Kind', {name: 'watchlist_kind', select: true, options: [['movie', 'Movie'], ['tv', 'TV']], value: 'movie'});
        const title = inputField('Title', {name: 'watchlist_title', cls: 'input-sm sensitive-text', placeholder: 'The Matrix'});
        const autoReq = checkboxField('Auto-request if account sync is on', true, 'watchlist_auto_request');
        const addBtn = btn('btn sm primary', 'Add to Watchlist', async () => {
          const id = Number(tmdb.inp.value);
          if (!Number.isSafeInteger(id) || id <= 0) {
            setStatus('danger', 'Enter a valid positive TMDB ID.');
            return;
          }
          try {
            await api('/api/v1/watchlist', {
              method: 'POST',
              body: {
                tmdb_id: id,
                mediaType: kind.inp.value,
                title: title.inp.value.trim() || undefined,
                auto_request: autoReq.inp.checked,
              },
            });
            setStatus('ok', 'Added TMDB #' + id + ' to watchlist.');
            await loadTab();
          } catch (err) {
            setStatus('danger', err.message);
          }
        });
        form.append(tmdb.wrap, kind.wrap, title.wrap, autoReq.wrap, addBtn);
        pane.append(form);

        const list = el('div', 'ops-scroll-list');
        if (!items.length) list.append(el('div', 'field-hint', 'Watchlist is empty.'));
        for (const it of items) {
          const row = el('div', 'row spread g-8');
          const id = it.tmdb_id || it.tmdbId || '';
          const mediaType = it.mediaType || it.media_type || it.kind;
          const lbl = (it.title || 'TMDB #' + id) + ' · ' + (mediaType || 'media')
            + (it.auto_request || it.autoRequest ? ' · auto-request' : '');
          row.append(el('span', 'fs-sm sensitive-text', lbl));
          if (id) {
            row.append(armBtn('btn xs danger', 'Remove', 'Confirm Remove', async () => {
              try {
                await api('/api/v1/watchlist/' + enc(id) + '?mediaType=' + enc(mediaType), {method: 'DELETE'});
                setStatus('ok', 'Removed TMDB #' + id + ' from watchlist.');
                await loadTab();
              } catch (err) {
                setStatus('danger', err.message);
              }
            }));
          }
          list.append(row);
        }
        pane.append(list);
      } else if (active === 'requests') {
        setStatus('info', 'Loading requests…');
        const [listData, countData, profData, cfgData] = await Promise.all([
          api('/api/v1/requests'),
          api('/api/v1/requests/count').catch(() => ({})),
          api('/api/v1/profiles/quality').catch(() => []),
          api('/api/v1/config').catch(() => ({})),
        ]);
        const items = Array.isArray(listData.items)
          ? listData.items
          : (Array.isArray(listData.requests) ? listData.requests : (Array.isArray(listData) ? listData : []));
        const profiles = extractQualityProfiles(profData);
        const roots = extractStorageRoots(cfgData);
        setStatus('ok', 'Loaded ' + items.length + ' request(s).');

        if (countData && typeof countData === 'object' && Object.keys(countData).length) {
          const badges = el('div', 'flex wrap g-8');
          for (const [k, v] of Object.entries(countData)) {
            if (typeof v === 'number' || typeof v === 'string') {
              badges.append(el('span', 'badge info', k + ': ' + v));
            }
          }
          pane.append(badges);
        }

        const profileListId = 'monarr-wf-req-profiles';
        const rootListId = 'monarr-wf-req-roots';
        pane.append(
          makeDatalist(profileListId, profiles.map(p => p.name)),
          makeDatalist(rootListId, roots),
        );

        const reqMap = new Map();
        const reqOptions = [['', 'Select a request…']];
        for (const it of items) {
          const id = String(it.id ?? '');
          if (!id) continue;
          reqMap.set(id, it);
          const is4kFlag = Boolean(it.is_4k ?? it.is4k ?? false);
          const lbl = '#' + id + ' · ' + (it.title || it.media_title || 'Untitled')
            + ' [' + (it.status || 'unknown') + ']' + (is4kFlag ? ' · 4K' : '');
          reqOptions.push([id, lbl]);
        }

        const reqSelect = inputField('Selected Request', {name: 'request_select', select: true, options: reqOptions});
        reqSelect.inp.classList.toggle('sensitive-text', true);
        const revHint = el('div', 'field-hint mono', 'Select a request to edit.');
        const quality = inputField('Quality Profile', {name: 'quality_profile', list: profileListId, placeholder: 'HD-1080p'});
        const rootPath = inputField('Root Folder', {name: 'root_path', cls: 'input-sm sensitive-text', list: rootListId, placeholder: '/media/movies'});
        const seasons = inputField('Seasons (CSV)', {name: 'seasons', placeholder: '1, 2'});
        const note = inputField('Note', {name: 'note', cls: 'input-sm sensitive-text', placeholder: 'Optional note'});
        const is4k = checkboxField('4K', false, 'is_4k');

        let baseline = null;

        function selectRequestById(id) {
          const chosen = reqMap.get(String(id || ''));
          editBtn.disabled = chosen?.status !== 'pending';
          retryBtn.disabled = chosen?.status !== 'failed';
          for (const field of [quality, rootPath, seasons, note, is4k]) {
            field.inp.disabled = editBtn.disabled;
          }
          reqSelect.inp.value = chosen ? String(chosen.id) : '';
          if (!chosen) {
            baseline = null;
            quality.inp.value = '';
            rootPath.inp.value = '';
            seasons.inp.value = '';
            note.inp.value = '';
            is4k.inp.checked = false;
            revHint.textContent = 'Select a request to edit.';
            return;
          }
          baseline = normalizeRequestBaseline(chosen);
          quality.inp.value = baseline.quality_profile;
          rootPath.inp.value = baseline.root_path;
          seasons.inp.value = baseline.seasons_csv;
          note.inp.value = baseline.note;
          is4k.inp.checked = baseline.is_4k;
          revHint.textContent = (editBtn.disabled ? 'Viewing #' : 'Editing #') + baseline.id
            + (baseline.expected_revision ? ' · revision ' + baseline.expected_revision : '');
        }

        reqSelect.inp.addEventListener('change', () => selectRequestById(reqSelect.inp.value));

        const editBtn = btn('btn sm primary', 'Save Changes', async () => {
          if (!baseline || reqMap.get(baseline.id)?.status !== 'pending') {
            setStatus('danger', 'Select a request before saving.');
            return;
          }
          let patch;
          try {
            patch = computeRequestEditPatch(baseline, {
              quality_profile: quality.inp.value,
              root_path: rootPath.inp.value,
              seasons: seasons.inp.value,
              note: note.inp.value,
              is_4k: is4k.inp.checked,
            });
          } catch (err) {
            setStatus('danger', err.message);
            return;
          }
          if (!patch) {
            setStatus('info', 'No fields changed; nothing to save.');
            return;
          }
          try {
            await api('/api/v1/requests/' + enc(baseline.id), {method: 'PATCH', body: patch});
            setStatus('ok', 'Updated request #' + baseline.id + '.');
            await loadTab();
          } catch (err) {
            setStatus('danger', err.message);
          }
        });

        async function retryRequest(id) {
          const item = reqMap.get(id);
          if (item?.status !== 'failed') return;
          const {expected_revision} = normalizeRequestBaseline(item);
          try {
            await api('/api/v1/requests/' + enc(id) + '/retry', {
              method: 'POST', body: expected_revision ? {expected_revision} : {},
            });
            setStatus('ok', 'Retried request #' + id + '.');
            await loadTab();
          } catch (err) {
            setStatus('danger', err.message);
          }
        }
        const retryBtn = btn('btn sm', 'Retry Selected', () => retryRequest(baseline?.id));

        editBtn.disabled = retryBtn.disabled = true;
        const editForm = el('div', 'stack g-6');
        const fieldsRow = el('div', 'row wrap g-8');
        fieldsRow.append(quality.wrap, rootPath.wrap, seasons.wrap, note.wrap, is4k.wrap);
        const btnRow = el('div', 'row g-8');
        btnRow.append(editBtn, retryBtn);
        editForm.append(reqSelect.wrap, revHint, fieldsRow, btnRow);
        pane.append(editForm);

        const list = el('div', 'ops-scroll-list');
        if (!items.length) list.append(el('div', 'field-hint', 'No requests found.'));
        for (const it of items.slice(0, 50)) {
          const row = el('div', 'row spread g-8');
          const id = String(it.id ?? '');
          const is4kFlag = Boolean(it.is_4k ?? it.is4k ?? false);
          const txt = '#' + id + ' · ' + (it.title || it.media_title || 'Untitled')
            + ' [' + (it.status || 'unknown') + ']' + (is4kFlag ? ' · 4K' : '');
          row.append(el('span', 'fs-sm sensitive-text', txt));
          const acts = el('div', 'flex g-6');
          acts.append(btn('btn xs', it.status === 'pending' ? 'Select / Edit' : 'Select', () => selectRequestById(id), {'data-select-request': id}));
          if (id && it.status === 'failed') {
            acts.append(btn('btn xs', 'Retry', () => retryRequest(id)));
          }
          row.append(acts);
          list.append(row);
        }
        pane.append(list);

        selectRequestById(String(items[0]?.id ?? ''));
      } else if (active === 'rules') {
        setStatus('info', 'Loading request routing rules…');
        const [data, profData, cfgData] = await Promise.all([
          api('/api/v1/requests/rules'),
          api('/api/v1/profiles/quality').catch(() => []),
          api('/api/v1/config').catch(() => ({})),
        ]);
        const rules = Array.isArray(data.rules) ? data.rules : (Array.isArray(data) ? data : []);
        const profiles = extractQualityProfiles(profData);
        const roots = extractStorageRoots(cfgData);
        setStatus('ok', 'Loaded ' + rules.length + ' override rule(s).');

        const editBanner = el('div', 'banner info', 'Creating new request routing rule.');

        const profileOptions = [['', 'Default profile']];
        for (const p of profiles) {
          if (p.id) profileOptions.push([p.id, p.name + ' (#' + p.id + ')']);
        }
        const rootOptions = [['', 'Default root folder']];
        for (const r of roots) rootOptions.push([r, r]);

        const usersInp = inputField('Users (CSV)', {name: 'rule_users', cls: 'input-sm sensitive-text', placeholder: 'alice, bob'});
        const langInp = inputField('Language', {name: 'rule_language', placeholder: 'en'});
        const genreInp = inputField('Genre', {name: 'rule_genre', placeholder: 'Animation'});
        const keywordsInp = inputField('Keywords', {name: 'rule_keywords', placeholder: 'anime'});
        const profileSel = inputField('Quality Profile', {name: 'rule_profile_id', select: true, options: profileOptions});
        const rootSel = inputField('Root Folder', {name: 'rule_root_folder', cls: 'input-sm sensitive-text', select: true, options: rootOptions});
        const tagsInp = inputField('Tag IDs (CSV)', {name: 'rule_tags', placeholder: '1, 2'});

        let editingRule;
        function ruleDraft() {
          const payload = {};
          for (const key of ['radarrServiceId', 'sonarrServiceId']) {
            if (editingRule?.[key] != null) payload[key] = editingRule[key];
          }
          if (usersInp.inp.value.trim()) payload.users = usersInp.inp.value.trim();
          if (langInp.inp.value.trim()) payload.language = langInp.inp.value.trim();
          if (genreInp.inp.value.trim()) payload.genre = genreInp.inp.value.trim();
          if (keywordsInp.inp.value.trim()) payload.keywords = keywordsInp.inp.value.trim();
          if (profileSel.inp.value.trim()) {
            const pid = Number(profileSel.inp.value);
            if (Number.isInteger(pid) && pid > 0) payload.profileId = pid;
          }
          if (rootSel.inp.value.trim()) payload.rootFolder = rootSel.inp.value.trim();
          const tagIds = parseIntCsv(tagsInp.inp.value);
          if (tagIds.length) payload.tags = tagIds;

          return payload;
        }
        const saveBtn = btn('btn sm primary', 'Create Rule', () => expert.submit());

        const cancelEditBtn = btn('btn sm ghost', 'Cancel Edit', () => resetRuleForm());
        cancelEditBtn.hidden = true;

        function resetRuleForm() {
          editingRule = null;
          editBanner.textContent = 'Creating new request routing rule.';
          saveBtn.textContent = 'Create Rule';
          cancelEditBtn.hidden = true;
          usersInp.inp.value = '';
          langInp.inp.value = '';
          genreInp.inp.value = '';
          keywordsInp.inp.value = '';
          profileSel.inp.value = '';
          rootSel.inp.value = '';
          tagsInp.inp.value = '';
          expert.sync();
        }

        function loadRuleForEdit(r) {
          editingRule = r;
          editBanner.textContent = 'Editing Rule #' + r.id;
          saveBtn.textContent = 'Save Rule #' + r.id;
          cancelEditBtn.hidden = false;
          usersInp.inp.value = String(r.users ?? '');
          langInp.inp.value = String(r.language ?? '');
          genreInp.inp.value = String(r.genre ?? '');
          keywordsInp.inp.value = String(r.keywords ?? '');
          const pid = String(r.profileId ?? r.profile_id ?? '');
          if (pid && !Array.from(profileSel.inp.options).some(o => o.value === pid)) {
            const opt = el('option', '', 'Profile #' + pid);
            opt.value = pid;
            profileSel.inp.append(opt);
          }
          profileSel.inp.value = pid;
          const rf = String(r.rootFolder ?? r.root_folder ?? '');
          if (rf && !Array.from(rootSel.inp.options).some(o => o.value === rf)) {
            const opt = el('option', '', rf);
            opt.value = rf;
            rootSel.inp.append(opt);
          }
          rootSel.inp.value = rf;
          tagsInp.inp.value = Array.isArray(r.tags) ? r.tags.join(', ') : '';
          expert.sync();
        }

        const formRow = el('div', 'row wrap g-8');
        formRow.append(usersInp.wrap, langInp.wrap, genreInp.wrap, keywordsInp.wrap, profileSel.wrap, rootSel.wrap, tagsInp.wrap);
        const actions = el('div', 'row g-8');
        actions.append(saveBtn, cancelEditBtn);

        const expert = draftEditor('Submit Raw Rule JSON', ruleDraft, async payload => {
          const row = editingRule;
          if (!Object.keys(payload).length) throw new Error('Enter a rule before saving.');
          if (row) {
            const body = {...payload, expectedRevision: row.updatedAt ?? row.updated_at};
            await api('/api/v1/requests/rules/' + enc(row.id), {method: 'PUT', body});
          } else {
            await api('/api/v1/requests/rules', {method: 'POST', body: payload});
          }
          if (row === editingRule) await loadTab();
        }, setStatus, [usersInp, langInp, genreInp, keywordsInp, profileSel, rootSel, tagsInp]);

        pane.append(editBanner, formRow, actions);

        const list = el('div', 'ops-scroll-list');
        if (!rules.length) list.append(el('div', 'field-hint', 'No override rules configured.'));
        for (const r of rules) {
          const row = el('div', 'row spread g-8');
          const id = r.id ?? '';
          const summaryParts = [
            '#' + id,
            r.users ? 'users=' + r.users : '',
            r.genre ? 'genre=' + r.genre : '',
            r.language ? 'lang=' + r.language : '',
            r.rootFolder || r.root_folder || '',
          ].filter(Boolean);
          row.append(el('span', 'fs-sm sensitive-text', summaryParts.join(' · ')));
          const acts = el('div', 'flex g-6');
          acts.append(btn('btn xs', 'Edit', () => loadRuleForEdit(r), {'data-edit-rule': id}));
          if (id !== '') {
            acts.append(armBtn('btn xs danger', 'Delete', 'Confirm Delete', async () => {
              try {
                await api('/api/v1/requests/rules/' + enc(id), {method: 'DELETE'});
                setStatus('ok', 'Deleted rule #' + id + '.');
                await loadTab();
              } catch (err) {
                setStatus('danger', err.message);
              }
            }));
          }
          row.append(acts);
          list.append(row);
        }
        pane.append(list, expert.details);
      } else if (active === 'blocklist') {
        setStatus('info', 'Loading request blocklist…');
        const data = await api('/api/v1/requests/blocklist');
        const items = Array.isArray(data.items) ? data.items : (Array.isArray(data) ? data : []);
        setStatus('ok', 'Loaded ' + items.length + ' blocklisted title(s).');

        const form = el('div', 'row wrap g-8');
        const tmdb = inputField('TMDB ID', {name: 'blocklist_tmdb', type: 'number', min: 1, placeholder: '550'});
        const kind = inputField('Kind', {name: 'blocklist_kind', select: true, options: [['movie', 'Movie'], ['tv', 'TV']], value: 'movie'});
        const reason = inputField('Reason', {name: 'blocklist_reason', placeholder: 'Do not request'});
        const addBtn = btn('btn sm primary', 'Blocklist Title', async () => {
          const id = Number(tmdb.inp.value);
          if (!Number.isSafeInteger(id) || id <= 0) {
            setStatus('danger', 'Enter a positive TMDB ID.');
            return;
          }
          try {
            await api('/api/v1/requests/blocklist', {
              method: 'POST',
              body: {tmdb_id: id, mediaType: kind.inp.value, reason: reason.inp.value.trim() || undefined},
            });
            setStatus('ok', 'Added TMDB #' + id + ' to blocklist.');
            await loadTab();
          } catch (err) {
            setStatus('danger', err.message);
          }
        });
        form.append(tmdb.wrap, kind.wrap, reason.wrap, addBtn);
        pane.append(form);

        const list = el('div', 'ops-scroll-list');
        if (!items.length) list.append(el('div', 'field-hint', 'Blocklist is empty.'));
        for (const it of items) {
          const row = el('div', 'row spread g-8');
          const id = it.tmdb_id || it.tmdbId || '';
          const mediaType = it.mediaType || it.media_type || it.kind;
          row.append(el('span', 'fs-sm sensitive-text', 'TMDB #' + id + ' · ' + (mediaType || 'media') + (it.title ? ' · ' + it.title : '') + (it.reason ? ' — ' + it.reason : '')));
          if (id) {
            row.append(armBtn('btn xs danger', 'Unblock', 'Confirm Unblock', async () => {
              try {
                await api('/api/v1/requests/blocklist/' + enc(id) + '?mediaType=' + enc(mediaType), {method: 'DELETE'});
                setStatus('ok', 'Removed TMDB #' + id + ' from blocklist.');
                await loadTab();
              } catch (err) {
                setStatus('danger', err.message);
              }
            }));
          }
          list.append(row);
        }
        pane.append(list);
      } else if (active === 'issues') {
        setStatus('info', 'Loading issues…');
        const data = await api('/api/v1/issues');
        const items = Array.isArray(data.items)
          ? data.items
          : (Array.isArray(data.issues) ? data.issues : (Array.isArray(data) ? data : []));
        setStatus('ok', 'Loaded ' + items.length + ' issue(s).');

        const detailBox = el('div', 'stack g-8');

        let issueVersion = 0;
        async function openIssueDetail(issueId) {
          const version = ++issueVersion;
          detailBox.replaceChildren();
          try {
            setStatus('info', 'Loading issue #' + issueId + '…');
            const detail = await api('/api/v1/issues/' + enc(issueId));
            if (version !== issueVersion || !pane.isConnected) return;
            const header = el('div', 'banner info', 'Issue #' + issueId + ' · ' + (detail.issue_type || detail.type || 'issue') + ' [' + (detail.status || 'open') + ']');
            detailBox.append(header);

            const comments = Array.isArray(detail.comments) ? detail.comments : [];
            const commentsList = el('div', 'stack g-6');
            if (!comments.length) {
              commentsList.append(el('div', 'field-hint', 'No comments on this issue yet.'));
            }
            for (const c of comments) {
              const cid = String(c.id ?? c.comment_id ?? '');
              const card = el('div', 'stack g-6');
              const metaRow = el('div', 'row spread g-8');
              metaRow.append(el('span', 'field-hint sensitive-text', (c.author_name || c.author || c.username || 'User') + (cid ? ' · #' + cid : '')));
              const msgInp = inputField('Comment', {name: 'comment_message_' + cid, value: c.message || c.body || ''});
              msgInp.inp.classList.toggle('sensitive-text', true);
              const btnGroup = el('div', 'flex g-6');
              if (cid) {
                btnGroup.append(
                  btn('btn xs primary', 'Save Edit', async () => {
                    const msg = msgInp.inp.value.trim();
                    if (!msg) {
                      setStatus('danger', 'Comment text cannot be empty.');
                      return;
                    }
                    try {
                      await api('/api/v1/issues/comments/' + enc(cid), {method: 'PATCH', body: {message: msg}});
                      setStatus('ok', 'Updated comment #' + cid + '.');
                      if (version === issueVersion) await openIssueDetail(issueId);
                    } catch (err) {
                      setStatus('danger', err.message);
                    }
                  }, {'data-save-comment': cid}),
                  armBtn('btn xs danger', 'Delete', 'Confirm Delete', async () => {
                    try {
                      await api('/api/v1/issues/comments/' + enc(cid), {method: 'DELETE'});
                      setStatus('ok', 'Deleted comment #' + cid + '.');
                      if (version === issueVersion) await openIssueDetail(issueId);
                    } catch (err) {
                      setStatus('danger', err.message);
                    }
                  }, {'data-delete-comment': cid}),
                );
              }
              metaRow.append(btnGroup);
              card.append(metaRow, msgInp.wrap);
              commentsList.append(card);
            }

            const newComment = inputField('Add Comment', {name: 'new_issue_comment', placeholder: 'Add an update or resolution note…'});
            const addCommentBtn = btn('btn sm primary', 'Add Comment', async () => {
              const msg = newComment.inp.value.trim();
              if (!msg) {
                setStatus('danger', 'Enter a comment before posting.');
                return;
              }
              try {
                await api('/api/v1/issues/' + enc(issueId) + '/comments', {method: 'POST', body: {message: msg}});
                setStatus('ok', 'Posted comment on issue #' + issueId + '.');
                if (version === issueVersion) await openIssueDetail(issueId);
              } catch (err) {
                setStatus('danger', err.message);
              }
            });
            const addRow = el('div', 'row wrap g-8');
            addRow.append(newComment.wrap, addCommentBtn);
            detailBox.append(commentsList, addRow);
            setStatus('ok', 'Loaded issue #' + issueId + ' with ' + comments.length + ' comment(s).');
          } catch (err) {
            setStatus('danger', err.message);
          }
        }

        const list = el('div', 'ops-scroll-list');
        if (!items.length) list.append(el('div', 'field-hint', 'No issues reported.'));
        for (const it of items.slice(0, 40)) {
          const row = el('div', 'row spread g-8');
          const id = String(it.id ?? '');
          row.append(el('span', 'fs-sm', '#' + id + ' · ' + (it.issue_type || it.type || 'issue') + ' · ' + (it.status || 'open')));
          const acts = el('div', 'flex g-6');
          if (id) {
            acts.append(btn('btn xs', 'Inspect / Comments', () => openIssueDetail(id), {'data-inspect-issue': id}));
            acts.append(armBtn('btn xs danger', 'Delete Issue', 'Confirm Delete', async () => {
              try {
                await api('/api/v1/issues/' + enc(id), {method: 'DELETE'});
                setStatus('ok', 'Deleted issue #' + id + '.');
                await loadTab();
              } catch (err) {
                setStatus('danger', err.message);
              }
            }));
          }
          row.append(acts);
          list.append(row);
        }
        pane.append(list, detailBox);
      }
    } catch (err) {
      setStatus('danger', err.message);
    }
  });
}

const BYTE_UNITS = {
  bytes: 1,
  mib: 1024 * 1024,
  gib: 1024 * 1024 * 1024,
  tib: 1024 * 1024 * 1024 * 1024,
};

const MIN_PROVIDER_QUOTA_BYTES = 16 * 1024 * 1024;

const SPEED_UNITS = {
  unlimited: 0,
  bps: 1,
  kib: 1024,
  mib: 1024 * 1024,
};

export function decomposeSpeedBps(bps, allowUnlimited = false) {
  if (!Number.isFinite(bps) || bps <= 0) {
    return allowUnlimited ? {value: '', unit: 'unlimited'} : {value: '10', unit: 'mib'};
  }
  if (bps % SPEED_UNITS.mib === 0) {
    return {value: String(bps / SPEED_UNITS.mib), unit: 'mib'};
  }
  if (bps % SPEED_UNITS.kib === 0) {
    return {value: String(bps / SPEED_UNITS.kib), unit: 'kib'};
  }
  return {value: String(Math.floor(bps)), unit: 'bps'};
}

const SCHEDULE_DAYS = [
  ['mon', 'Mon'],
  ['tue', 'Tue'],
  ['wed', 'Wed'],
  ['thu', 'Thu'],
  ['fri', 'Fri'],
  ['sat', 'Sat'],
  ['sun', 'Sun'],
];

async function confirmRemovals(host, before, after, key) {
  const removed = before.filter(row => !after.some(next => next[key] === row[key]));
  return !removed.length || inlineConfirm(host, 'Remove these saved entries? ' + removed.map(row => row[key]).join(', '));
}

function renderUsenetWorkflow(container, setStatus, dataset = {}) {
  const statusWrap = el('div', 'stack g-8');
  const controlsWrap = el('div', 'row wrap g-8');
  const tabs = [
    ['quotas', 'Provider Quotas'],
    ['schedule', 'Recurring Schedule'],
    ['rss', 'RSS Preview'],
    ['sorting', 'Sorting Preview'],
  ];

  let timer;
  let statusVersion = 0;
  async function refreshStatus() {
    if (!statusWrap.isConnected) return;
    clearTimeout(timer);
    const version = ++statusVersion;
    try {
      const st = await api('/api/v1/usenet/status');
      if (version !== statusVersion || !statusWrap.isConnected) return;
      statusWrap.replaceChildren();
      // Use the server's clock at evaluation to handle browser clock skew.
      const received = Date.now();
      const evaluated = Date.parse(st.evaluated_at_utc) || received;
      const countdowns = [];
      function countdown(node, prefix, timestamp, fallbackSecs) {
        const at = Date.parse(timestamp);
        const ms = Number.isFinite(at) ? at - evaluated : Number(fallbackSecs) * 1000;
        if (!Number.isFinite(ms)) return;
        countdowns.push({node, prefix, deadline: received + Math.max(ms, 0)});
      }
      function tick() {
        if (version !== statusVersion || !statusWrap.isConnected) return;
        let next = 1000;
        for (const {node, prefix, deadline} of countdowns) {
          const left = Math.max(deadline - Date.now(), 0);
          node.textContent = prefix + formatCountdown(Math.ceil(left / 1000));
          next = Math.min(next, left);
        }
        if (countdowns.length) {
          timer = setTimeout(next === 0 ? refreshStatus : tick, next || 300);
        }
      }
      const badges = el('div', 'flex wrap g-8');
      badges.append(el('span', 'badge info', 'State: ' + (st.pause_state || (st.paused ? 'paused' : 'running'))));
      if (st.pause_source) badges.append(el('span', 'badge', 'Source: ' + st.pause_source));
      if (st.manual_pause_preserved) badges.append(el('span', 'badge warn', 'Manual pause preserved'));
      if (st.next_transition_at_utc) {
        const next = el('span', 'badge info');
        next.title = st.next_transition_at_utc;
        badges.append(next);
        countdown(next, 'Next transition: ', st.next_transition_at_utc, st.next_transition_countdown_secs);
      }
      if (st.timed_pause_until_utc && st.timed_pause_until_utc !== st.next_transition_at_utc) {
        const until = el('span', 'badge info');
        badges.append(until);
        countdown(until, 'Timed pause: ', st.timed_pause_until_utc);
      }
      statusWrap.append(badges);

      if (Array.isArray(st.providers) && st.providers.length) {
        const list = el('div', 'ops-scroll-list');
        for (const p of st.providers) {
          const row = el('div', 'row spread g-8');
          const label = (p.name || p.provider_name || 'Provider') + ' (prio ' + (p.priority ?? '-') + ', ' + (p.window || 'window') + ')';
          const usage = (p.used_bytes ?? 0) + ' / ' + (p.limit_bytes ?? 'unlimited') + ' B';
          const badge = el('span', p.exhausted ? 'badge danger' : 'badge ok', usage);
          countdown(badge, usage + ' · reset in ', p.next_reset_at_utc, p.reset_countdown_secs);
          row.append(el('span', 'fs-sm sensitive-text', label), badge);
          list.append(row);
        }
        statusWrap.append(list);
      }
      tick();
    } catch (err) {
      if (version === statusVersion) statusWrap.replaceChildren(el('div', 'banner danger', err.message));
    }
  }

  const durInput = inputField('Timed Pause (secs)', {name: 'pause_duration', type: 'number', min: 1, placeholder: 'optional'});
  const bpsInput = inputField('Speed Limit (B/s, 0=unlimited)', {name: 'speed_limit_bps', type: 'number', min: 0, placeholder: '0'});
  const clearManual = checkboxField('Clear manual pause on resume', true, 'clear_manual');

  const speedRow = el('div', 'row wrap g-8');
  controlsWrap.append(
    durInput.wrap,
    btn('btn sm warning', 'Pause', async () => {
      try {
        const d = Number(durInput.inp.value);
        const manual = durInput.inp.value === '';
        if (durInput.inp.validity?.badInput || (!manual && (!Number.isSafeInteger(d) || d <= 0 || d > 30 * 86400))) {
          throw new Error('Enter whole seconds from 1 to 2592000, or leave blank to pause manually.');
        }
        const body = manual ? {} : {duration_secs: d};
        await api('/api/v1/usenet/pause', {method: 'POST', body});
        setStatus('ok', body.duration_secs ? 'Paused Usenet for ' + body.duration_secs + 's.' : 'Paused Usenet manually.');
        await refreshStatus();
      } catch (err) {
        setStatus('danger', err.message);
      }
    }),
    clearManual.wrap,
    btn('btn sm primary', 'Resume', async () => {
      try {
        await api('/api/v1/usenet/resume', {method: 'POST', body: {clear_manual: clearManual.inp.checked}});
        setStatus('ok', 'Resumed Usenet.');
        await refreshStatus();
      } catch (err) {
        setStatus('danger', err.message);
      }
    }),
  );
  speedRow.append(
    bpsInput.wrap,
    btn('btn sm', 'Set Speed Limit', async () => {
      try {
        const bps = Number(bpsInput.inp.value);
        if (!bpsInput.inp.value.trim() || !Number.isSafeInteger(bps) || bps < 0 || bps > 10 * 1024 ** 3) {
          throw new Error('Enter a whole number from 0 to 10737418240 B/s. Use 0 for unlimited.');
        }
        await api('/api/v1/usenet/limits', {method: 'PUT', body: {bytes_per_second: bps}});
        setStatus('ok', bps ? 'Speed limit set to ' + bps + ' B/s.' : 'Cleared speed limit.');
        await refreshStatus();
      } catch (err) {
        setStatus('danger', err.message);
      }
    }),
  );

  container.append(statusWrap, controlsWrap, speedRow);
  refreshStatus();
  workflowTabs(container, tabs, dataset, setStatus, async (active, pane, setStatus, loadTab) => {
    setStatus('info', 'Usenet policy and preview controls');
    try {
      if (active === 'quotas') {
        const [qData, stData, cfgData] = await Promise.all([
          api('/api/v1/usenet/quotas'),
          api('/api/v1/usenet/status').catch(() => ({})),
          api('/api/v1/config').catch(() => ({})),
        ]);
        const initialList = Array.isArray(qData?.providers) ? qData.providers : (Array.isArray(qData) ? qData : []);
        const policies = initialList.map(p => ({
          provider_name: String(p.provider_name || p.name || '').trim(),
          window: String(p.window || 'monthly').toLowerCase(),
          limit_bytes: Number(p.limit_bytes || 0),
        })).filter(p => p.provider_name);

        const knownProviders = new Set(extractUsenetServerNames(cfgData));
        for (const p of (Array.isArray(stData?.providers) ? stData.providers : [])) {
          const n = String(p.provider_name || p.name || '').trim();
          if (n) knownProviders.add(n);
        }
        for (const p of policies) knownProviders.add(p.provider_name);

        const providerOpts = Array.from(knownProviders).map(n => [n, n]);
        providerOpts.push(['__custom__', 'Custom provider…']);
        const provSel = inputField('Provider', {name: 'quota_provider', cls: 'input-sm sensitive-text', select: true, options: providerOpts});
        const customProv = inputField('Custom Provider Name', {name: 'quota_custom_provider', cls: 'input-sm sensitive-text', placeholder: 'eweka-primary'});
        customProv.wrap.hidden = provSel.inp.value !== '__custom__';
        provSel.inp.addEventListener('change', () => {
          customProv.wrap.hidden = provSel.inp.value !== '__custom__';
        });

        const winSel = inputField('UTC Window', {
          name: 'quota_window',
          select: true,
          options: [['daily', 'Daily (UTC)'], ['weekly', 'Weekly (UTC)'], ['monthly', 'Monthly (UTC)']],
          value: 'monthly',
        });
        const limitNum = inputField('Limit', {name: 'quota_limit', type: 'number', min: 1, step: 'any', value: '500'});
        const unitSel = inputField('Unit', {
          name: 'quota_unit',
          select: true,
          options: [['gib', 'GiB'], ['tib', 'TiB'], ['mib', 'MiB'], ['bytes', 'Bytes']],
          value: 'gib',
        });

        const rowsWrap = el('div', 'ops-scroll-list');

        function renderQuotaRows() {
          expert.changed();
          rowsWrap.replaceChildren();
          if (!policies.length) {
            rowsWrap.append(el('div', 'field-hint', 'No provider quota policies configured.'));
            return;
          }
          policies.forEach((p, idx) => {
            const r = el('div', 'row spread g-8');
            r.append(el('span', 'fs-sm mono sensitive-text', p.provider_name + ' · ' + p.window + ' · ' + p.limit_bytes + ' B'));
            const acts = el('div', 'flex g-6');
            acts.append(
              btn('btn xs', 'Edit', () => {
                if (Array.from(provSel.inp.options).some(o => o.value === p.provider_name)) {
                  provSel.inp.value = p.provider_name;
                  customProv.wrap.hidden = true;
                } else {
                  provSel.inp.value = '__custom__';
                  customProv.wrap.hidden = false;
                  customProv.inp.value = p.provider_name;
                }
                winSel.inp.value = p.window;
                if (p.limit_bytes % BYTE_UNITS.tib === 0) {
                  limitNum.inp.value = String(p.limit_bytes / BYTE_UNITS.tib);
                  unitSel.inp.value = 'tib';
                } else if (p.limit_bytes % BYTE_UNITS.gib === 0) {
                  limitNum.inp.value = String(p.limit_bytes / BYTE_UNITS.gib);
                  unitSel.inp.value = 'gib';
                } else if (p.limit_bytes % BYTE_UNITS.mib === 0) {
                  limitNum.inp.value = String(p.limit_bytes / BYTE_UNITS.mib);
                  unitSel.inp.value = 'mib';
                } else {
                  limitNum.inp.value = String(p.limit_bytes);
                  unitSel.inp.value = 'bytes';
                }
              }),
              btn('btn xs danger', 'Remove', () => {
                policies.splice(idx, 1);
                renderQuotaRows();
              }),
            );
            r.append(acts);
            rowsWrap.append(r);
          });
        }

        const addOrUpdateBtn = btn('btn sm', 'Add / Update Provider', () => {
          const name = (provSel.inp.value === '__custom__' ? customProv.inp.value : provSel.inp.value).trim();
          const num = Number(limitNum.inp.value);
          const mult = BYTE_UNITS[unitSel.inp.value] || 1;
          if (!name) {
            setStatus('danger', 'Select or enter a provider name.');
            return;
          }
          if (!Number.isFinite(num) || num <= 0) {
            setStatus('danger', 'Enter a positive quota limit.');
            return;
          }
          const limitBytes = Math.round(num * mult);
          if (!Number.isSafeInteger(limitBytes) || limitBytes < MIN_PROVIDER_QUOTA_BYTES) {
            setStatus('danger', 'Provider quota limit must be at least 16 MiB (16,777,216 B) to cover NNTP BODY reservations.');
            return;
          }
          const entry = {
            provider_name: name,
            window: winSel.inp.value,
            limit_bytes: limitBytes,
          };
          const existingIdx = policies.findIndex(p => p.provider_name === name);
          if (existingIdx >= 0) policies[existingIdx] = entry;
          else policies.push(entry);
          renderQuotaRows();
          setStatus('info', 'Staged quota for ' + name + '. Click Save Quotas to persist.');
        });

        const saveQuotasBtn = btn('btn sm primary', 'Save Quotas', () => expert.submit());
        const formRow = el('div', 'row wrap g-8');
        formRow.append(provSel.wrap, customProv.wrap, winSel.wrap, limitNum.wrap, unitSel.wrap, addOrUpdateBtn, saveQuotasBtn);
        let expected = {providers: policies.slice()};
        const expert = draftEditor('Save Raw Quotas JSON', () => ({providers: policies.slice()}), async (body, raw) => {
          if (!Array.isArray(body.providers)) throw new Error('Expected a providers list.');
          if (raw && !await confirmRemovals(pane, expected.providers, body.providers, 'provider_name')) return;
          const providers = body.providers;
          await api('/api/v1/usenet/quotas', {method: 'PUT', body: {providers, expected}});
          expected = {providers};
          setStatus('ok', 'Saved UTC provider quotas.');
          if (raw) await loadTab();
          await refreshStatus();
        }, setStatus);
        pane.append(formRow, rowsWrap, expert.details);
        renderQuotaRows();
      } else if (active === 'schedule') {
        const sched = await api('/api/v1/usenet/schedule');
        let nextRuleUid = 1;
        const rules = Array.isArray(sched?.rules)
          ? sched.rules.map(r => ({...r, _uid: nextRuleUid++}))
          : [];
        const stripRuleUids = () => rules.map(({_uid, ...rest}) => rest);

        const baseDecomp = decomposeSpeedBps(Number(sched?.base_speed_limit_bps || 0), true);
        const baseSpeedNum = inputField('Base Speed Limit', {
          name: 'sched_base_speed',
          type: 'number',
          min: 0,
          step: 'any',
          value: baseDecomp.value,
          placeholder: 'Unlimited',
        });
        const baseSpeedUnit = inputField('Base Unit', {
          name: 'sched_base_unit',
          select: true,
          options: [['unlimited', 'Unlimited'], ['mib', 'MiB/s'], ['kib', 'KiB/s'], ['bps', 'B/s']],
          value: baseDecomp.unit,
        });
        const initialBaseDisplay = {
          value: baseSpeedNum.inp.value,
          unit: baseSpeedUnit.inp.value,
        };

        const ruleIdInp = inputField('Rule Label / ID', {name: 'sched_rule_id', placeholder: 'night-cap'});
        const timeInp = inputField('UTC Time', {name: 'sched_time', type: 'time', value: '01:30'});
        const actionSel = inputField('Action', {
          name: 'sched_action',
          select: true,
          options: [['pause', 'Pause'], ['resume', 'Resume'], ['speed_limit', 'Speed Limit']],
          value: 'speed_limit',
        });
        const actionSpeed = inputField('Action Speed', {
          name: 'sched_action_speed',
          type: 'number',
          min: 1,
          step: 'any',
          value: '10',
        });
        const actionSpeedUnit = inputField('Action Unit', {
          name: 'sched_action_unit',
          select: true,
          options: [['mib', 'MiB/s'], ['kib', 'KiB/s'], ['bps', 'B/s']],
          value: 'mib',
        });
        const syncActionSpeedVisibility = () => {
          const hide = actionSel.inp.value !== 'speed_limit';
          actionSpeed.wrap.hidden = hide;
          actionSpeedUnit.wrap.hidden = hide;
        };
        syncActionSpeedVisibility();
        actionSel.inp.addEventListener('change', syncActionSpeedVisibility);
        const enabledCheck = checkboxField('Enabled', true, 'sched_enabled');

        const dayChecks = new Map();
        const daysWrap = el('div', 'flex wrap g-6');
        for (const [key, lbl] of SCHEDULE_DAYS) {
          const cb = checkboxField(lbl, false, 'sched_day_' + key);
          dayChecks.set(key, cb.inp);
          daysWrap.append(cb.wrap);
        }
        daysWrap.append(
          btn('btn xs', 'Weekdays', () => {
            for (const [k, inp] of dayChecks.entries()) {
              inp.checked = ['mon', 'tue', 'wed', 'thu', 'fri'].includes(k);
            }
          }),
          btn('btn xs', 'All', () => {
            for (const inp of dayChecks.values()) inp.checked = true;
          }),
        );

        let editingUid = null;
        let editingOrigSpeedBps = null;
        let editingLoadedSpeedDisplay = null;
        const listEl = el('div', 'ops-scroll-list');

        function renderScheduleRows() {
          expert.changed();
          listEl.replaceChildren();
          if (!rules.length) {
            listEl.append(el('div', 'field-hint', 'No recurring schedule rules configured.'));
            return;
          }
          rules.forEach(r => {
            const row = el('div', 'row spread g-8');
            const hh = String(r.hour_utc ?? 0).padStart(2, '0');
            const mm = String(r.minute_utc ?? 0).padStart(2, '0');
            const actDesc = r.action?.kind === 'speed_limit'
              ? 'speed_limit (' + r.action.bytes_per_second + ' B/s)'
              : String(r.action?.kind || 'pause');
            row.append(el('span', 'fs-sm mono', r.id + ' · ' + (r.days || []).join(',') + ' @ ' + hh + ':' + mm + ' UTC · ' + actDesc + (r.enabled === false ? ' [disabled]' : '')));
            const acts = el('div', 'flex g-6');
            acts.append(
              btn('btn xs', 'Edit', () => {
                editingUid = r._uid;
                ruleIdInp.inp.value = r.id || '';
                timeInp.inp.value = hh + ':' + mm;
                for (const [k, inp] of dayChecks.entries()) {
                  inp.checked = Array.isArray(r.days) && r.days.includes(k);
                }
                actionSel.inp.value = r.action?.kind || 'pause';
                syncActionSpeedVisibility();
                if (r.action?.kind === 'speed_limit') {
                  const origBps = Number(r.action.bytes_per_second || 0);
                  const dec = decomposeSpeedBps(origBps, false);
                  actionSpeed.inp.value = dec.value;
                  actionSpeedUnit.inp.value = dec.unit;
                  editingOrigSpeedBps = origBps > 0 ? origBps : null;
                  editingLoadedSpeedDisplay = {value: dec.value, unit: dec.unit};
                } else {
                  editingOrigSpeedBps = null;
                  editingLoadedSpeedDisplay = null;
                }
                enabledCheck.inp.checked = r.enabled !== false;
              }, {'data-edit-rule': r.id}),
              btn('btn xs danger', 'Remove', () => {
                const rmIdx = rules.findIndex(x => x._uid === r._uid);
                if (rmIdx >= 0) rules.splice(rmIdx, 1);
                if (editingUid === r._uid) {
                  editingUid = null;
                  editingOrigSpeedBps = null;
                  editingLoadedSpeedDisplay = null;
                }
                renderScheduleRows();
              }, {'data-remove-rule': r.id}),
            );
            row.append(acts);
            listEl.append(row);
          });
        }

        const addRuleBtn = btn('btn sm', 'Add / Update Rule', () => {
          const id = ruleIdInp.inp.value.trim() || ('rule-' + (rules.length + 1));
          const selectedDays = Array.from(dayChecks.entries()).filter(([, inp]) => inp.checked).map(([k]) => k);
          if (!selectedDays.length) {
            setStatus('danger', 'Select at least one day of the week.');
            return;
          }
          const parts = String(timeInp.inp.value || '00:00').split(':');
          const hour_utc = Number(parts[0]);
          const minute_utc = Number(parts[1] ?? 0);
          if (!Number.isInteger(hour_utc) || hour_utc < 0 || hour_utc > 23 || !Number.isInteger(minute_utc) || minute_utc < 0 || minute_utc > 59) {
            setStatus('danger', 'Enter a valid UTC time (HH:MM).');
            return;
          }
          let action;
          if (actionSel.inp.value === 'speed_limit') {
            let bps;
            if (
              editingOrigSpeedBps > 0
              && editingLoadedSpeedDisplay
              && actionSpeed.inp.value === editingLoadedSpeedDisplay.value
              && actionSpeedUnit.inp.value === editingLoadedSpeedDisplay.unit
            ) {
              bps = editingOrigSpeedBps;
            } else {
              const rawVal = Number(actionSpeed.inp.value);
              const mult = SPEED_UNITS[actionSpeedUnit.inp.value] || 0;
              bps = Math.round(rawVal * mult);
            }
            if (!Number.isSafeInteger(bps) || bps <= 0) {
              setStatus('danger', 'Enter a positive speed limit.');
              return;
            }
            action = {kind: 'speed_limit', bytes_per_second: bps};
          } else {
            action = {kind: actionSel.inp.value};
          }
          const entry = {id, days: selectedDays, hour_utc, minute_utc, action, enabled: enabledCheck.inp.checked};
          const targetIdx = editingUid !== null ? rules.findIndex(x => x._uid === editingUid) : -1;
          if (targetIdx >= 0) {
            rules[targetIdx] = {...entry, _uid: editingUid};
            editingUid = null;
            editingOrigSpeedBps = null;
            editingLoadedSpeedDisplay = null;
          } else {
            rules.push({...entry, _uid: nextRuleUid++});
            editingUid = null;
            editingOrigSpeedBps = null;
            editingLoadedSpeedDisplay = null;
          }
          renderScheduleRows();
          setStatus('info', 'Staged rule "' + id + '". Click Save Schedule to persist.');
        });

        const saveSchedBtn = btn('btn sm primary', 'Save Schedule', () => expert.submit());
        let expected = {rules: stripRuleUids(), base_speed_limit_bps: sched?.base_speed_limit_bps ?? null};
        function scheduleDraft() {
          const unit = baseSpeedUnit.inp.value;
          const value = baseSpeedNum.inp.value;
          let speed = expected.base_speed_limit_bps;
          if (unit !== initialBaseDisplay.unit || value !== initialBaseDisplay.value) {
            speed = unit === 'unlimited' ? null : Math.round(Number(value) * SPEED_UNITS[unit]);
            if (speed !== null && (!Number.isSafeInteger(speed) || speed <= 0)) {
              throw new Error('Enter a positive base speed or select Unlimited.');
            }
          }
          return {rules: stripRuleUids(), base_speed_limit_bps: speed};
        }

        const baseRow = el('div', 'row wrap g-8');
        baseRow.append(baseSpeedNum.wrap, baseSpeedUnit.wrap);
        const ruleRow = el('div', 'row wrap g-8');
        ruleRow.append(
          ruleIdInp.wrap,
          timeInp.wrap,
          actionSel.wrap,
          actionSpeed.wrap,
          actionSpeedUnit.wrap,
          enabledCheck.wrap,
          addRuleBtn,
          saveSchedBtn,
        );
        const expert = draftEditor('Save Raw Schedule JSON', scheduleDraft, async (draft, raw) => {
          if (!Array.isArray(draft.rules)) throw new Error('Expected a schedule rules list.');
          if (raw && !await confirmRemovals(pane, expected.rules, draft.rules, 'id')) return;
          const body = {rules: draft.rules, expected};
          const value = baseSpeedNum.inp.value;
          const unit = baseSpeedUnit.inp.value;
          if ('base_speed_limit_bps' in draft && draft.base_speed_limit_bps !== expected.base_speed_limit_bps) {
            body.base_speed_limit_bps = draft.base_speed_limit_bps;
          }
          await api('/api/v1/usenet/schedule', {method: 'PUT', body});
          expected = {rules: draft.rules, base_speed_limit_bps: 'base_speed_limit_bps' in body
            ? body.base_speed_limit_bps : expected.base_speed_limit_bps};
          Object.assign(initialBaseDisplay, {value, unit});
          setStatus('ok', 'Saved recurring Usenet schedule.');
          if (raw) await loadTab();
          await refreshStatus();
        }, setStatus, [baseSpeedNum, baseSpeedUnit]);
        pane.append(baseRow, daysWrap, ruleRow, listEl, expert.details);
        renderScheduleRows();
      } else if (active === 'rss') {
        const ruleName = inputField('Rule Name', {name: 'rss_rule_name', value: 'Prefer 2160p'});
        const ruleAction = inputField('Action', {
          name: 'rss_action',
          select: true,
          options: [['accept', 'Accept'], ['reject', 'Reject'], ['priority', 'Priority']],
          value: 'accept',
        });
        const matchKind = inputField('Match Kind', {
          name: 'rss_match_kind',
          select: true,
          options: [['substring', 'Substring'], ['regex', 'Regex'], ['glob', 'Glob']],
          value: 'substring',
        });
        const pattern = inputField('Pattern', {name: 'rss_pattern', value: '2160p'});
        const minMib = inputField('Min Size (MiB)', {name: 'rss_min_mib', type: 'number', min: 0, placeholder: 'optional'});
        const maxMib = inputField('Max Size (MiB)', {name: 'rss_max_mib', type: 'number', min: 0, placeholder: 'optional'});
        const cats = inputField('Categories (CSV)', {name: 'rss_categories', placeholder: 'tv, movies'});

        const sampleTitle = inputField('Sample Item Title', {name: 'rss_item_title', cls: 'input-sm sensitive-text', value: 'Example.Show.S01E01.2160p.WEB-DL.mkv'});
        const sampleSize = inputField('Sample Size (MiB)', {name: 'rss_item_size_mib', type: 'number', min: 0, value: '2048'});
        const sampleCat = inputField('Sample Category', {name: 'rss_item_category', value: 'tv'});

        const out = el('div', 'stack g-6');
        const runBtn = btn('btn sm primary', 'Run RSS Preview', async () => {
          try {
            const rule = {
              name: ruleName.inp.value.trim() || 'Rule 1',
              action: ruleAction.inp.value,
              match_kind: matchKind.inp.value,
              pattern: pattern.inp.value.trim() || null,
              categories: cats.inp.value.split(',').map(s => s.trim()).filter(Boolean),
              enabled: true,
            };
            const minVal = Number(minMib.inp.value);
            if (minMib.inp.value.trim() && Number.isFinite(minVal) && minVal >= 0) {
              rule.min_size_bytes = Math.round(minVal * BYTE_UNITS.mib);
            }
            const maxVal = Number(maxMib.inp.value);
            if (maxMib.inp.value.trim() && Number.isFinite(maxVal) && maxVal >= 0) {
              rule.max_size_bytes = Math.round(maxVal * BYTE_UNITS.mib);
            }
            const sizeVal = Number(sampleSize.inp.value);
            const item = {
              id: 'sample-1',
              title: sampleTitle.inp.value.trim() || 'Sample.Release',
              category: sampleCat.inp.value.trim(),
              size_bytes: sampleSize.inp.value.trim() && Number.isFinite(sizeVal) && sizeVal >= 0
                ? Math.round(sizeVal * BYTE_UNITS.mib)
                : null,
            };
            const res = await api('/api/v1/usenet/rss/preview', {method: 'POST', body: {rules: [rule], items: [item]}});
            out.replaceChildren(preJson(res));
            setStatus('ok', 'Completed bounded RSS filter preview.');
          } catch (err) {
            setStatus('danger', err.message);
          }
        });

        const ruleRow = el('div', 'row wrap g-8');
        ruleRow.append(ruleName.wrap, ruleAction.wrap, matchKind.wrap, pattern.wrap, minMib.wrap, maxMib.wrap, cats.wrap);
        const itemRow = el('div', 'row wrap g-8');
        itemRow.append(sampleTitle.wrap, sampleSize.wrap, sampleCat.wrap, runBtn);
        const expert = expertJsonDetails({rules: [], items: []}, 'Run Raw RSS Preview JSON', async inp => {
          try {
            const body = parseJsonInput(inp.value, {rules: [], items: []});
            const res = await api('/api/v1/usenet/rss/preview', {method: 'POST', body});
            out.replaceChildren(preJson(res));
            setStatus('ok', 'Completed raw RSS preview.');
          } catch (err) {
            setStatus('danger', err.message);
          }
        });
        pane.append(ruleRow, itemRow, out, expert.details);
      } else if (active === 'sorting') {
        const cfgData = await api('/api/v1/config').catch(() => ({}));
        const roots = extractStorageRoots(cfgData);
        const rootDlId = 'monarr-wf-sort-roots';
        pane.append(makeDatalist(rootDlId, roots));

        const nameInp = inputField('Preset Name', {name: 'sort_name', value: 'Default Sort'});
        const kindSel = inputField('Kind', {
          name: 'sort_kind',
          select: true,
          options: [['movie', 'Movie'], ['series', 'TV Series'], ['daily_dated', 'Daily / Dated']],
          value: 'movie',
        });
        const rootInp = inputField('Approved Root', {
          name: 'sort_root',
          cls: 'input-sm sensitive-text',
          list: rootDlId,
          value: roots[0] || '/media/movies',
        });
        const tplInp = inputField('Template', {name: 'sort_template', value: '{title} ({year})/{title}.{ext}'});
        const titleInp = inputField('Title', {name: 'sort_title', cls: 'input-sm sensitive-text', value: 'The Matrix'});
        const yearInp = inputField('Year', {name: 'sort_year', type: 'number', value: '1999'});
        const seasonInp = inputField('Season', {name: 'sort_season', type: 'number', placeholder: 'optional'});
        const episodeInp = inputField('Episode', {name: 'sort_episode', type: 'number', placeholder: 'optional'});
        const airDateInp = inputField('Air Date (YYYY-MM-DD)', {name: 'sort_air_date', placeholder: 'optional'});
        const extInp = inputField('Extension', {name: 'sort_ext', value: 'mkv'});

        const out = el('div', 'stack g-6');
        const runBtn = btn('btn sm primary', 'Run Sorting Preview', async () => {
          try {
            const body = {
              name: nameInp.inp.value.trim() || 'Default Sort',
              kind: kindSel.inp.value,
              approved_root: rootInp.inp.value.trim(),
              template: tplInp.inp.value.trim(),
              title: titleInp.inp.value.trim(),
              extension: extInp.inp.value.trim() || 'mkv',
            };
            if (yearInp.inp.value.trim()) body.year = Number(yearInp.inp.value);
            if (seasonInp.inp.value.trim()) body.season = Number(seasonInp.inp.value);
            if (episodeInp.inp.value.trim()) body.episode = Number(episodeInp.inp.value);
            if (airDateInp.inp.value.trim()) body.air_date = airDateInp.inp.value.trim();
            const res = await api('/api/v1/usenet/sorting/preview', {method: 'POST', body});
            out.replaceChildren(preJson(res));
            setStatus('ok', 'Completed confined sorting preview.');
          } catch (err) {
            setStatus('danger', err.message);
          }
        });

        const row1 = el('div', 'row wrap g-8');
        row1.append(nameInp.wrap, kindSel.wrap, rootInp.wrap, tplInp.wrap);
        const row2 = el('div', 'row wrap g-8');
        row2.append(titleInp.wrap, yearInp.wrap, seasonInp.wrap, episodeInp.wrap, airDateInp.wrap, extInp.wrap, runBtn);
        const expert = expertJsonDetails(
          {name: 'Default Sort', kind: 'movie', approved_root: roots[0] || '/media/movies', template: '{title} ({year})/{title}.{ext}', title: 'The Matrix', year: 1999, extension: 'mkv'},
          'Run Raw Sorting Preview JSON',
          async inp => {
            try {
              const body = parseJsonInput(inp.value, {});
              const res = await api('/api/v1/usenet/sorting/preview', {method: 'POST', body});
              out.replaceChildren(preJson(res));
              setStatus('ok', 'Completed raw sorting preview.');
            } catch (err) {
              setStatus('danger', err.message);
            }
          },
        );
        pane.append(row1, row2, out, expert.details);
      }
    } catch (err) {
      setStatus('danger', err.message);
    }
  });
  return () => {
    statusVersion++;
    clearTimeout(timer);
  };
}

function renderMediaWorkflow(container, setStatus, dataset = {}) {
  const tabs = [
    ['files', 'Item Files & Metadata Edit'],
    ['parse', 'Release Parser'],
    ['filters', 'Saved Filters'],
  ];
  workflowTabs(container, tabs, dataset, setStatus, async (active, pane, setStatus) => {
    if (active === 'files') {
      pane.append(el('div', 'banner info', 'Atomic metadata edits update SQLite records in one transaction and never move or rename files on disk (files_moved: 0).'));

      const [libData, qDefData] = await Promise.all([
        api('/api/v1/library?limit=200').catch(() => ({items: []})),
        api('/api/v1/profiles/quality-definitions').catch(() => []),
      ]);
      const allItems = Array.isArray(libData?.items) ? libData.items : (Array.isArray(libData) ? libData : []);
      const qDefs = Array.isArray(qDefData) ? qDefData : (Array.isArray(qDefData?.items) ? qDefData.items : []);
      const qualityNames = qDefs.map(q => String(q?.title || q?.name || q?.quality?.name || '').trim()).filter(Boolean);
      const qDlId = 'monarr-wf-media-qualities';
      pane.append(makeDatalist(qDlId, qualityNames));

      const domain = inputField('Domain', {
        name: 'media_domain',
        select: true,
        options: [['', 'All Domains'], ['tv', 'TV'], ['movie', 'Movies'], ['music', 'Music']],
        value: '',
      });
      const itemSelect = inputField('Library Item', {name: 'media_item_select', select: true, options: [['', 'Select a library item…']]});
      const filesOut = el('div', 'stack g-8');
      const resultOut = el('div', 'stack g-6');

      const qualityInp = inputField('Quality (optional)', {name: 'file_quality', list: qDlId, placeholder: 'WEBDL-2160p'});
      const langInp = inputField('Languages (CSV)', {name: 'file_languages', placeholder: 'English'});
      const groupInp = inputField('Release Group', {name: 'file_release_group', cls: 'input-sm sensitive-text', placeholder: 'NTb'});
      const editionInp = inputField('Edition', {name: 'file_edition', placeholder: 'Extended'});
      const sceneInp = inputField('Scene Name', {name: 'file_scene_name', cls: 'input-sm sensitive-text', placeholder: 'optional'});

      let filesVersion = 0;
      const selectedFileIds = new Set();

      const itemKind = it => String(it.kind || it.media_kind || '').toLowerCase();

      function populateItems() {
        const dom = domain.inp.value;
        const filtered = allItems.filter(it => {
          const k = itemKind(it);
          if (!dom) return ['tv', 'series', 'movie', 'music'].includes(k);
          return k === dom || (dom === 'tv' && k === 'series');
        });
        const opts = [['', filtered.length ? 'Select a library item…' : 'No matching items']];
        for (const it of filtered) {
          const id = String(it.id ?? '');
          if (!id) continue;
          const lbl = (it.title || id) + ' [' + (it.kind || it.media_kind || 'media') + ']';
          opts.push([id, lbl]);
        }
        itemSelect.inp.classList.toggle('sensitive-text', true);
        const prev = itemSelect.inp.value || String(dataset.itemId || '');
        setSelectOptions(itemSelect.inp, opts);
        if (prev && filtered.some(it => String(it.id) === prev)) {
          itemSelect.inp.value = prev;
        }
      }

      async function fetchFiles() {
        const id = itemSelect.inp.value.trim();
        filesOut.replaceChildren();
        selectedFileIds.clear();
        const version = ++filesVersion;
        resultOut.replaceChildren();
        expert.sync();
        if (!id) {
          setStatus('info', 'Select a library item to inspect or edit files.');
          return;
        }
        try {
          setStatus('info', 'Loading files for ' + id + '…');
          const qs = domain.inp.value ? '?domain=' + enc(domain.inp.value) : '';
          const data = await api('/api/v1/library/' + enc(id) + '/files' + qs);
          const files = Array.isArray(data.files) ? data.files : (Array.isArray(data.items) ? data.items : (Array.isArray(data) ? data : []));
          if (version !== filesVersion || !pane.isConnected) return;
          setStatus('ok', 'Loaded ' + files.length + ' file(s).');
          if (!files.length) {
            filesOut.append(el('div', 'field-hint', 'No active files found for this item.'));
            return;
          }

          const selectAllCb = checkboxField('Select All (' + files.length + ')', false, 'select_all_files');
          const item = allItems.find(it => String(it.id) === id);
          const canVerifyAudio = item && itemKind(item) === 'music';
          const perFileCbs = [];
          selectAllCb.inp.addEventListener('change', () => {
            selectedFileIds.clear();
            for (const {fid, inp} of perFileCbs) {
              inp.checked = selectAllCb.inp.checked;
              if (inp.checked) selectedFileIds.add(fid);
            }
            expert.sync();
          });
          filesOut.append(selectAllCb.wrap);

          for (const f of files) {
            const fid = Number(f.id ?? f.file_id ?? f.compat_id);
            const row = el('div', 'row spread wrap g-8');
            const quality = [f.quality?.quality?.name, f.quality?.name, f.quality, f.quality_label]
              .find(value => typeof value === 'string' && value.trim());
            const cb = checkboxField(
              '#' + fid + ' · ' + (quality || 'unknown') + ' · ' + (f.releaseGroup || f.release_group || '-'),
              false,
              'file_select_' + fid,
            );
            cb.wrap.classList.toggle('sensitive-text', true);
            cb.inp.addEventListener('change', () => {
              if (cb.inp.checked) selectedFileIds.add(fid);
              else selectedFileIds.delete(fid);
              selectAllCb.inp.checked = selectedFileIds.size === files.length;
              selectAllCb.inp.indeterminate = selectedFileIds.size > 0 && selectedFileIds.size < files.length;
              expert.sync();
            });
            perFileCbs.push({fid, inp: cb.inp});

            row.append(cb.wrap);
            if (canVerifyAudio) row.append(btn('btn xs', 'Verify Audio', async () => {
              try {
                const proof = await api('/api/v1/library/' + enc(id) + '/files/' + enc(fid) + '/verify-audio', {
                  method: 'POST',
                  body: {},
                });
                if (version !== filesVersion) return;
                setStatus('ok', 'Verified audio middle-frame for file #' + fid + ' (' + (proof.codec || 'audio') + ').');
                resultOut.replaceChildren(preJson(proof));
              } catch (err) {
                if (version === filesVersion) setStatus('danger', err.message);
              }
            }, {'data-verify-audio': fid}));
            filesOut.append(row);
          }
        } catch (err) {
          if (version === filesVersion) setStatus('danger', err.message);
        }
      }

      const applyEditBtn = btn('btn sm primary', 'Apply Metadata Edit (0 Moves)', () => expert.submit());

      function fileDraft() {
        const patch = {};
        if (qualityInp.inp.value.trim()) patch.quality = qualityInp.inp.value.trim();
        const langs = langInp.inp.value.split(',').map(s => s.trim()).filter(Boolean);
        if (langs.length) patch.languages = langs;
        if (groupInp.inp.value.trim()) patch.releaseGroup = groupInp.inp.value.trim();
        if (editionInp.inp.value.trim()) patch.edition = editionInp.inp.value.trim();
        if (sceneInp.inp.value.trim()) patch.sceneName = sceneInp.inp.value.trim();
        return {
          catalog_item_id: itemSelect.inp.value.trim(),
          ...(domain.inp.value ? {domain: domain.inp.value} : {}),
          updates: Array.from(selectedFileIds, id => ({id, ...patch})),
        };
      }

      async function saveFiles(body, raw) {
        const itemId = itemSelect.inp.value.trim();
        const version = filesVersion;
        if (!itemId || !selectedFileIds.size) throw new Error('Select one or more files to edit.');
        const {updates} = body;
        if (body.catalog_item_id !== itemId || (body.domain ?? '') !== domain.inp.value
          || !Array.isArray(updates) || updates.length !== selectedFileIds.size
          || new Set(updates.map(row => row.id)).size !== selectedFileIds.size
          || updates.some(row => !Number.isSafeInteger(row.id) || row.id < 1 || !selectedFileIds.has(row.id))) {
          throw new Error('File IDs, item and domain must match the selection.');
        }
        if (updates.some(row => !Object.keys(row).some(k => k !== 'id'))) {
          throw new Error('Fill at least one metadata field for each selected file.');
        }
        if (raw && !await inlineConfirm(pane, 'Apply metadata edits to file IDs ' + updates.map(row => row.id).join(', ') + '?')) return;
        const qs = body.domain ? '?domain=' + enc(body.domain) : '';
        let res;
        if (updates.length === 1) {
          const {id, ...patch} = updates[0];
          res = await api('/api/v1/library/' + enc(itemId) + '/files/' + enc(id) + qs, {
            method: 'PATCH',
            body: patch,
          });
        } else {
          res = await api('/api/v1/library/files', {method: 'PATCH', body});
        }
        if (version !== filesVersion) return;
        resultOut.replaceChildren(preJson(res));
        setStatus('ok', 'Updated ' + updates.length + ' file(s) atomically (files_moved: 0).');
      }

      domain.inp.addEventListener('change', () => {
        populateItems();
        fetchFiles();
      });
      itemSelect.inp.addEventListener('change', fetchFiles);

      const pickerRow = el('div', 'row wrap g-8');
      pickerRow.append(domain.wrap, itemSelect.wrap, btn('btn sm', 'Reload Files', fetchFiles));
      const editRow = el('div', 'row wrap g-8');
      editRow.append(qualityInp.wrap, langInp.wrap, groupInp.wrap, editionInp.wrap, sceneInp.wrap, applyEditBtn);

      const expert = draftEditor('Submit Raw Bulk File Edit JSON', fileDraft, saveFiles, setStatus,
        [qualityInp, langInp, groupInp, editionInp, sceneInp]);

      pane.append(pickerRow, filesOut, editRow, resultOut, expert.details);
      populateItems();
      if (itemSelect.inp.value) await fetchFiles();
      else setStatus('info', 'Select a library item to inspect or edit files.');
    } else if (active === 'parse') {
      const row = el('div', 'row wrap g-8');
      const title = inputField('Release Title', {
        name: 'parse_title',
        cls: 'input-sm sensitive-text',
        placeholder: 'Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV.H.265-NTb',
      });
      const out = el('div', 'stack g-6');
      row.append(title.wrap, btn('btn sm primary', 'Parse Release', async () => {
        const raw = title.inp.value.trim();
        if (!raw) {
          setStatus('danger', 'Enter a release title to parse.');
          return;
        }
        try {
          const res = await api('/api/v1/library/parse', {method: 'POST', body: {title: raw}});
          out.replaceChildren(preJson(res));
          setStatus('ok', 'Parsed "' + (res.title || raw) + '" (' + (res.quality || 'unknown') + ').');
        } catch (err) {
          setStatus('danger', err.message);
        }
      }));
      pane.append(row, out);
      setStatus('info', 'Enter a release title to inspect canonical quality, languages, and custom formats.');
    } else if (active === 'filters') {
      const domain = inputField('Domain', {
        name: 'filter_domain',
        select: true,
        options: [['tv', 'TV'], ['movie', 'Movies'], ['music', 'Music'], ['indexers', 'Indexers']],
        value: 'tv',
      });
      const labelInp = inputField('Filter Label', {name: 'filter_label', placeholder: '4K HDR Monitored'});
      const condField = inputField('Field', {name: 'cond_field', placeholder: 'quality'});
      const condOp = inputField('Operator', {
        name: 'cond_op',
        select: true,
        options: [['equal', 'Equals'], ['notEqual', 'Not Equals'], ['contains', 'Contains'], ['greaterThan', 'Greater Than'], ['lessThan', 'Less Than']],
        value: 'equal',
      });
      const condVal = inputField('Value', {name: 'cond_value', placeholder: '2160p'});

      let editingFilter = null;
      let filterVersion = 0;
      const conditions = [];
      const condListEl = el('div', 'stack g-6');
      const listEl = el('div', 'ops-scroll-list');

      function renderConditions() {
        expert.changed();
        condListEl.replaceChildren();
        if (!conditions.length) {
          condListEl.append(el('div', 'field-hint', 'Add one or more filter conditions.'));
          return;
        }
        conditions.forEach((c, idx) => {
          const r = el('div', 'row spread g-8');
          r.append(el('span', 'fs-sm mono', c.key + ' ' + c.type + ' ' + JSON.stringify(c.value)));
          r.append(btn('btn xs danger', 'Remove', () => {
            conditions.splice(idx, 1);
            renderConditions();
          }));
          condListEl.append(r);
        });
      }

      const saveBtn = btn('btn sm primary', 'Save Filter', () => expert.submit());

      function resetFilter() {
        editingFilter = null;
        labelInp.inp.value = condField.inp.value = condVal.inp.value = '';
        condOp.inp.value = 'equal';
        conditions.length = 0;
        saveBtn.textContent = 'Save Filter';
        expert.sync();
        renderConditions();
      }

      async function saveFilter(body) {
        if (!body.label?.trim() || !Array.isArray(body.filters)) {
          throw new Error('Provide a filter label and conditions list.');
        }
        const version = filterVersion;
        const target = editingFilter;
        const kind = domain.inp.value;
        if (target && target.domain !== kind) throw new Error('Select a filter in this domain.');
        const url = '/api/v1/filters' + (target ? '/' + enc(target.id) : '') + '?domain=' + enc(kind);
        await api(url, {method: target ? 'PUT' : 'POST', body});
        if (version !== filterVersion || editingFilter !== target) return;
        resetFilter();
        await reloadFilters();
      }

      async function reloadFilters() {
        const version = ++filterVersion;
        const kind = domain.inp.value;
        listEl.replaceChildren();
        try {
          const data = await api('/api/v1/filters?domain=' + enc(kind));
          if (version !== filterVersion) return;
          const arr = Array.isArray(data) ? data : (Array.isArray(data.items) ? data.items : []);
          setStatus('ok', 'Loaded ' + arr.length + ' saved filter(s) for ' + domain.inp.value + '.');
          if (!arr.length) listEl.append(el('div', 'field-hint', 'No saved filters for this domain.'));
          for (const f of arr) {
            const r = el('div', 'row spread g-8');
            const id = f.id ?? '';
            r.append(el('span', 'fs-sm', '#' + id + ' · ' + (f.label || f.name || 'Filter')));
            const acts = el('div', 'flex g-6');
            acts.append(btn('btn xs', 'Edit', () => {
              editingFilter = {id, domain: kind};
              labelInp.inp.value = f.label || f.name || '';
              conditions.length = 0;
              if (Array.isArray(f.filters)) {
                for (const c of f.filters) conditions.push({...c});
              }
              saveBtn.textContent = 'Update Filter #' + id;
              expert.sync();
              renderConditions();
            }));
            if (id !== '') {
              acts.append(armBtn('btn xs danger', 'Delete', 'Confirm Delete', async () => {
                try {
                  await api('/api/v1/filters/' + enc(id) + '?domain=' + enc(kind), {method: 'DELETE'});
                  if (version !== filterVersion) return;
                  if (editingFilter?.id === id) resetFilter();
                  setStatus('ok', 'Deleted filter #' + id + '.');
                  await reloadFilters();
                } catch (err) {
                  setStatus('danger', err.message);
                }
              }));
            }
            r.append(acts);
            listEl.append(r);
          }
        } catch (err) {
          setStatus('danger', err.message);
        }
      }

      domain.inp.addEventListener('change', () => {
        resetFilter();
        reloadFilters();
      });
      const topRow = el('div', 'row wrap g-8');
      topRow.append(domain.wrap, labelInp.wrap, saveBtn);
      const condRow = el('div', 'row wrap g-8');
      condRow.append(
        condField.wrap,
        condOp.wrap,
        condVal.wrap,
        btn('btn sm', '+ Add Condition', () => {
          const k = condField.inp.value.trim();
          const v = condVal.inp.value.trim();
          if (!k || !v) {
            setStatus('danger', 'Enter both Field and Value for a condition.');
            return;
          }
          conditions.push({key: k, type: condOp.inp.value, value: v});
          condField.inp.value = '';
          condVal.inp.value = '';
          renderConditions();
        }),
      );
      const expert = draftEditor('Save Raw Filter JSON',
        () => ({label: labelInp.inp.value.trim(), filters: conditions.slice()}),
        saveFilter, setStatus, [labelInp]);

      pane.append(topRow, condRow, condListEl, listEl, expert.details);
      renderConditions();
      await reloadFilters();
    }
  });
}

function renderMusicWorkflow(container, setStatus) {
  const actions = el('div', 'row wrap g-8');
  const out = el('div', 'stack g-8');

  async function loadCatalog() {
    out.replaceChildren();
    try {
      setStatus('info', 'Loading native Music catalog…');
      const [artistsRes, albumsRes] = await Promise.all([
        api('/api/v1/music/artists'),
        api('/api/v1/music/albums'),
      ]);
      const artists = Array.isArray(artistsRes.artists) ? artistsRes.artists : [];
      const albums = Array.isArray(albumsRes.albums) ? albumsRes.albums : [];
      setStatus('ok', 'Loaded ' + artists.length + ' artist(s) and ' + albums.length + ' album(s).');

      const list = el('div', 'ops-scroll-list');
      if (!albums.length) list.append(el('div', 'field-hint', 'No Music albums found in catalog.'));
      for (const alb of albums.slice(0, 60)) {
        const row = el('div', 'row spread g-8');
        const id = alb.id ?? alb.album_id ?? '';
        const monitored = Boolean(alb.monitored);
        row.append(el('span', 'fs-sm sensitive-text', (alb.title || 'Album #' + id) + (monitored ? ' · Monitored' : ' · Unmonitored')));
        if (id !== '') {
          row.append(btn('btn xs', monitored ? 'Unmonitor' : 'Monitor', async () => {
            try {
              await api('/api/v1/music/albums/monitor', {
                method: 'POST',
                body: {album_ids: [String(id)], monitored: !monitored},
              });
              setStatus('ok', (monitored ? 'Unmonitored' : 'Monitored') + ' album #' + id + '.');
              await loadCatalog();
            } catch (err) {
              setStatus('danger', err.message);
            }
          }));
        }
        list.append(row);
      }
      out.append(list);
    } catch (err) {
      setStatus('danger', err.message);
    }
  }

  actions.append(
    btn('btn sm primary', 'Refresh Catalog', loadCatalog),
    btn('btn sm', 'Retag Preview', async () => {
      try {
        const res = await api('/api/v1/music/retag-preview');
        out.replaceChildren(el('div', 'banner info', 'Non-destructive Music retag preview (zero files modified):'), preJson(res));
        setStatus('ok', 'Loaded Music retag preview.');
      } catch (err) {
        setStatus('danger', err.message);
      }
    }),
    btn('btn sm', 'Music History', async () => {
      try {
        const res = await api('/api/v1/music/history?page_size=50');
        out.replaceChildren(preJson(res));
        setStatus('ok', 'Loaded Music history.');
      } catch (err) {
        setStatus('danger', err.message);
      }
    }),
    el('span', 'field-hint', 'Music RSS sync and metadata refresh are unavailable in the native engine.'),
  );

  container.append(actions, out);
  loadCatalog();
}

function renderOfflineImportWorkflow(container, setStatus) {
  const mode = inputField('Library Kind', {
    name: 'offline_kind',
    select: true,
    options: [['books', 'Books'], ['comics', 'Comics']],
    value: 'books',
  });
  const appSel = inputField('Source App', {
    name: 'offline_app',
    select: true,
    options: [['readarr', 'Readarr'], ['chaptarr', 'Chaptarr'], ['listenarr', 'Listenarr']],
    value: 'readarr',
  });
  mode.inp.addEventListener('change', () => {
    const opts = mode.inp.value === 'books'
      ? [['readarr', 'Readarr'], ['chaptarr', 'Chaptarr'], ['listenarr', 'Listenarr']]
      : [['kapowarr', 'Kapowarr'], ['mylar3', 'Mylar3'], ['suwayomi', 'Suwayomi'], ['kaizoku', 'Kaizoku']];
    setSelectOptions(appSel.inp, opts);
  });
  const snapPath = inputField('Detached SQLite Snapshot Path', {name: 'offline_snapshot_path', placeholder: '/backups/readarr.db'});
  snapPath.inp.classList.toggle('sensitive-text', true);
  const sourceInst = inputField('Source Instance Label', {name: 'offline_source_instance', placeholder: 'readarr-main'});
  sourceInst.inp.classList.toggle('sensitive-text', true);
  const stageCheck = checkboxField('Stage into shadow catalog (files_moved: 0; unchecked = read-only dry-run preview)', false, 'offline_stage');
  const stageWarn = el('div', 'banner warn', 'Live shadow-catalog staging armed: run Preview Dry-Run first to inspect parsed counts before writing to monarr.db.');
  stageWarn.hidden = true;
  stageCheck.inp.addEventListener('change', () => {
    stageWarn.hidden = !stageCheck.inp.checked;
  });
  const out = el('div', 'stack g-6');

  async function runOfflineImport(forcePreview = false) {
    const path = snapPath.inp.value.trim();
    if (!path) {
      setStatus('danger', 'Enter an absolute detached SQLite snapshot path.');
      return;
    }
    const doStage = !forcePreview && stageCheck.inp.checked;
    const controls = [mode, appSel, snapPath, sourceInst, stageCheck];
    for (const {inp} of controls) inp.disabled = true;
    out.replaceChildren();
    try {
      const endpoint = mode.inp.value === 'books'
        ? '/api/v1/transition/import/books'
        : '/api/v1/transition/import/comics';
      setStatus('info', (doStage ? 'Staging' : 'Previewing') + ' offline snapshot…');
      const body = {
        app: appSel.inp.value,
        snapshot_path: path,
        source_instance: sourceInst.inp.value.trim() || appSel.inp.value,
        stage_shadow: doStage,
        stage: doStage,
      };
      const res = await api(endpoint, {method: 'POST', body});
      if (typeof res.staged !== 'boolean') throw new Error('The server did not confirm the import mode. Check the staging records.');
      out.replaceChildren(
        el('div', 'banner ok', 'Snapshot processed (files_moved: ' + (res.files_moved ?? 0) + ', mode: ' + (res.staged ? 'staged' : 'dry-run preview') + ').'),
        preJson(res),
      );
      setStatus('ok', 'Offline snapshot ' + (res.staged ? 'staged.' : 'preview ready.'));
    } catch (err) {
      setStatus('danger', err.message);
    } finally {
      for (const {inp} of controls) inp.disabled = false;
    }
  }

  const runRow = el('div', 'row wrap g-8');
  runRow.append(
    mode.wrap,
    appSel.wrap,
    snapPath.wrap,
    sourceInst.wrap,
    stageCheck.wrap,
    btn('btn sm', 'Preview Dry-Run', () => runOfflineImport(true)),
    btn('btn sm primary', 'Run Offline Snapshot Import', () => runOfflineImport(false)),
  );

  // Structured Books Variant Evaluator (ReadingVariantTarget vs ReadingVariantCandidate)
  const variantBox = el('div', 'stack g-8');
  variantBox.append(el('div', 'field-label', 'Books Edition / Narrator Variant Evaluator'));

  const workId = inputField('Work ID', {name: 'var_work_id', value: 'work-dune'});
  const tMedium = inputField('Target Medium', {name: 'var_t_medium', select: true, options: [['ebook', 'Ebook'], ['audiobook', 'Audiobook']], value: 'audiobook'});
  const tLang = inputField('Target Language', {name: 'var_t_lang', value: 'en'});
  const tNarrator = inputField('Target Narrator', {name: 'var_t_narrator', placeholder: 'Scott Brick'});
  const tAbridge = inputField('Target Abridgement', {name: 'var_t_abridge', select: true, options: [['unabridged', 'Unabridged'], ['abridged', 'Abridged'], ['', 'Any']], value: 'unabridged'});
  const tEdition = inputField('Target Edition ID', {name: 'var_t_edition', placeholder: 'optional'});
  const tIsbn = inputField('Target ISBN-13', {name: 'var_t_isbn13', placeholder: 'optional'});
  const tAsin = inputField('Target ASIN', {name: 'var_t_asin', placeholder: 'optional'});
  const tParts = inputField('Expected Parts', {name: 'var_t_parts', type: 'number', min: 1, placeholder: 'optional'});

  const cMedium = inputField('Candidate Medium', {name: 'var_c_medium', select: true, options: [['ebook', 'Ebook'], ['audiobook', 'Audiobook']], value: 'audiobook'});
  const cLang = inputField('Candidate Language', {name: 'var_c_lang', value: 'en'});
  const cNarrator = inputField('Candidate Narrator', {name: 'var_c_narrator', placeholder: 'Scott Brick'});
  const cAbridge = inputField('Candidate Abridgement', {name: 'var_c_abridge', select: true, options: [['unabridged', 'Unabridged'], ['abridged', 'Abridged'], ['unknown', 'Unknown']], value: 'unabridged'});
  const cEdition = inputField('Candidate Edition ID', {name: 'var_c_edition', placeholder: 'optional'});
  const cIsbn = inputField('Candidate ISBN-13', {name: 'var_c_isbn13', placeholder: 'optional'});
  const cAsin = inputField('Candidate ASIN', {name: 'var_c_asin', placeholder: 'optional'});
  const cParts = inputField('Part Count', {name: 'var_c_parts', type: 'number', min: 1, placeholder: 'optional'});
  const cSample = checkboxField('Is Sample', false, 'var_c_sample');

  const variantOut = el('div', 'stack g-6');
  const evalBtn = btn('btn sm primary', 'Evaluate Variants', async () => {
    const wid = workId.inp.value.trim();
    if (!wid) {
      setStatus('danger', 'Enter a Work ID for variant evaluation.');
      return;
    }
    const target = {
      work_id: wid,
      edition_id: tEdition.inp.value.trim() || null,
      medium: tMedium.inp.value,
      format_slot: null,
      language: tLang.inp.value.trim() || 'en',
      narrator: tNarrator.inp.value.trim() || null,
      abridgement: tAbridge.inp.value || null,
      isbn13: tIsbn.inp.value.trim() || null,
      asin: tAsin.inp.value.trim() || null,
      expected_parts: tParts.inp.value.trim() ? Number(tParts.inp.value) : null,
    };
    const candidate = {
      work_id: wid,
      edition_id: cEdition.inp.value.trim() || null,
      medium: cMedium.inp.value,
      format_slot: null,
      language: cLang.inp.value.trim() || null,
      narrator: cNarrator.inp.value.trim() || null,
      abridgement: cAbridge.inp.value,
      isbn13: cIsbn.inp.value.trim() || null,
      asin: cAsin.inp.value.trim() || null,
      part_count: cParts.inp.value.trim() ? Number(cParts.inp.value) : null,
      is_sample: cSample.inp.checked,
    };
    try {
      const res = await api('/api/v1/books/variants/evaluate', {
        method: 'POST',
        body: {mode: 'match', target, candidate},
      });
      variantOut.replaceChildren(preJson(res));
      setStatus('ok', 'Evaluated Books variant match.');
    } catch (err) {
      setStatus('danger', err.message);
    }
  });

  const targetRow = el('div', 'row wrap g-8');
  targetRow.append(workId.wrap, tMedium.wrap, tLang.wrap, tNarrator.wrap, tAbridge.wrap, tEdition.wrap, tIsbn.wrap, tAsin.wrap, tParts.wrap);
  const candRow = el('div', 'row wrap g-8');
  candRow.append(cMedium.wrap, cLang.wrap, cNarrator.wrap, cAbridge.wrap, cEdition.wrap, cIsbn.wrap, cAsin.wrap, cParts.wrap, cSample.wrap, evalBtn);

  const expert = expertJsonDetails(
    {mode: 'match', target: {work_id: 'work-1', medium: 'ebook', language: 'en'}, candidate: {work_id: 'work-1', medium: 'ebook', language: 'en', abridgement: 'unabridged', is_sample: false}},
    'Evaluate Raw Variant JSON',
    async inp => {
      try {
        const body = parseJsonInput(inp.value, {});
        const res = await api('/api/v1/books/variants/evaluate', {method: 'POST', body});
        variantOut.replaceChildren(preJson(res));
        setStatus('ok', 'Evaluated raw Books variant payload.');
      } catch (err) {
        setStatus('danger', err.message);
      }
    },
  );

  variantBox.append(targetRow, candRow, variantOut, expert.details);
  container.append(runRow, stageWarn, out, variantBox);
  setStatus('info', 'Select a detached offline Books or Comics SQLite snapshot for read-only preview.');
}

// Scope prior results to the current authenticated shell, never to storage.
const indexerChecks = new WeakMap();

function renderIndexersWorkflow(container, setStatus) {
  const out = el('div', 'stack g-8');

  const shell = document.querySelector('.app-shell') || container;
  const checks = indexerChecks.get(shell) || {};
  indexerChecks.set(shell, checks);
  async function runTestAll() {
    checks.pending ||= api('/api/v1/indexers/test-all', {method: 'POST', body: {}});
    setStatus('info', 'Testing all enabled indexers…');
    try {
      const result = await checks.pending;
      checks.result = result;
      showResults(result);
      setStatus('ok', 'Completed indexer checks.');
    } catch (err) {
      setStatus('danger', err.message);
    } finally {
      checks.pending = null;
    }
  }

  function showResults(res) {
    out.replaceChildren();
    const summary = el('div', 'flex wrap g-8');
    summary.append(
      el('span', 'badge info', 'Tested: ' + (res.tested ?? 0)),
      el('span', 'badge ok', 'Passed: ' + (res.passed ?? 0)),
      el('span', (res.failed ?? 0) > 0 ? 'badge danger' : 'badge ok', 'Failed: ' + (res.failed ?? 0)),
    );
    out.append(summary);

    const list = el('div', 'ops-scroll-list');
    const rows = Array.isArray(res.results) ? res.results : [];
    if (!rows.length) list.append(el('div', 'field-hint', 'No enabled indexers to test.'));
    for (const r of rows) {
      const row = el('div', 'row spread g-8');
      const ok = Boolean(r.ok ?? r.passed);
      row.append(
        el('span', 'fs-sm sensitive-text', (r.name || r.id || 'Indexer') + (r.error ? ' — ' + r.error : '')),
        el('span', ok ? 'badge ok' : 'badge danger', ok ? 'OK' : 'Failed'),
      );
      list.append(row);
    }
    out.append(list);
  }

  const run = btn('btn sm primary', 'Run Test-All Now', runTestAll);
  container.append(run, out);
  setStatus('info', 'Choose Run Test-All Now to check the enabled providers.');
  if (checks.result) {
    showResults(checks.result);
    setStatus('info', 'Last results in this session. Run again to refresh.');
  }
  if (checks.pending) {
    run.disabled = true;
    runTestAll().finally(() => { run.disabled = false; });
  }
}

let currentClose = null;

export async function openWorkflow(dataset = {}) {
  if (currentClose) currentClose();

  const key = String(dataset.workflow || '').trim().toLowerCase();
  const meta = WORKFLOW_META[key];
  if (!meta) throw new Error('Unsupported workflow mode.');

  const returnFocus = (typeof HTMLElement !== 'undefined' && document.activeElement instanceof HTMLElement)
    ? document.activeElement
    : null;

  const dialog = el('dialog', 'modal-card workflow-modal fg-1');
  const titleId = 'monarr-workflow-title';
  dialog.setAttribute('aria-labelledby', titleId);

  const head = el('div', 'modal-head');
  const titleWrap = el('div', 'stack g-2');
  const titleEl = el('h2', 'card-title', meta.title);
  titleEl.id = titleId;
  const subEl = el('p', 'card-sub', meta.sub);
  titleWrap.append(titleEl, subEl);
  const closeTopBtn = el('button', 'btn sm', 'Close');
  closeTopBtn.type = 'button';
  closeTopBtn.setAttribute('aria-label', 'Close workflow dialog');
  head.append(titleWrap, closeTopBtn);

  const body = el('div', 'modal-body');
  const statusBanner = el('div', 'banner info sensitive-text', 'Loading…');
  statusBanner.setAttribute('role', 'status');
  statusBanner.setAttribute('aria-live', 'polite');

  const refreshedStamp = el('span', 'field-hint mono', '');
  refreshedStamp.dataset.wfRefreshed = '';
  function touchRefreshed() {
    const now = new Date();
    const hh = String(now.getHours()).padStart(2, '0');
    const mm = String(now.getMinutes()).padStart(2, '0');
    const ss = String(now.getSeconds()).padStart(2, '0');
    refreshedStamp.textContent = 'Last refreshed ' + hh + ':' + mm + ':' + ss;
  }
  touchRefreshed();

  function setStatus(tone, msg) {
    if (!dialog.isConnected) return;
    statusBanner.className = 'banner sensitive-text ' + tone;
    statusBanner.textContent = String(msg);
    if (tone === 'ok') touchRefreshed();
  }

  const content = el('div', 'stack g-8');
  body.append(statusBanner, content);

  const foot = el('div', 'modal-foot spread');
  const closeFootBtn = el('button', 'btn sm ghost', 'Close');
  closeFootBtn.type = 'button';
  foot.append(refreshedStamp, closeFootBtn);

  dialog.append(head, body, foot);
  document.body.append(dialog);
  dialog.showModal();
  closeTopBtn.focus();

  let closed = false;
  let dispose;
  function closeDialog() {
    if (closed) return;
    closed = true;
    dispose?.();
    if (currentClose === closeDialog) currentClose = null;
    if (dialog.open) dialog.close();
    dialog.remove();
    if (returnFocus && returnFocus.isConnected) returnFocus.focus();
  }
  currentClose = closeDialog;

  closeTopBtn.addEventListener('click', closeDialog);
  closeFootBtn.addEventListener('click', closeDialog);
  dialog.addEventListener('cancel', e => {
    e.preventDefault();
    closeDialog();
  });
  dialog.addEventListener('click', e => {
    if (e.target !== dialog) return;
    const r = dialog.getBoundingClientRect();
    if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) closeDialog();
  });

  if (key === 'requests') renderRequestsWorkflow(content, setStatus, dataset);
  else if (key === 'usenet') dispose = renderUsenetWorkflow(content, setStatus, dataset);
  else if (key === 'media') renderMediaWorkflow(content, setStatus, dataset);
  else if (key === 'music') renderMusicWorkflow(content, setStatus, dataset);
  else if (key === 'offline-import') renderOfflineImportWorkflow(content, setStatus, dataset);
  else if (key === 'indexers') renderIndexersWorkflow(content, setStatus, dataset);
}
