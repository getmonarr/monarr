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
  const summary = el('summary', 'field-hint', 'Advanced · Edit JSON');
  const editor = inputField('JSON to submit', {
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
  return {details, editor, sync, changed, submit: () => submit(false)};
}

function preJson(value) {
  const pre = el('pre', 'mono fs-xs');
  pre.style.whiteSpace = 'pre-wrap';
  pre.style.maxHeight = '260px';
  pre.style.overflow = 'auto';
  pre.textContent = typeof value === 'string' ? value : JSON.stringify(value, null, 2);
  const details = el('details', 'wf-manual');
  details.append(el('summary', '', 'Technical details'), pre);
  return details;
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
    title: 'Watchlist and requests',
    sub: 'Save a title for later, edit requests or manage which requests are allowed.',
  },
  usenet: {
    title: 'Usenet limits and schedules',
    sub: 'Limit usage by provider or time of day, or preview your feed and sorting rules.',
  },
  media: {
    title: 'Library file tools',
    sub: 'Edit file details, check how a release name is read or save filters.',
  },
  music: {
    title: 'Albums and tags',
    sub: 'Choose albums to monitor, preview tag changes and review music activity.',
  },
  'offline-import': {
    title: 'Book and comic backups',
    sub: 'Preview a database copy and save records separately for review.',
  },
  indexers: {
    title: 'Check search sources',
    sub: 'Check which sources Monarr can reach.',
  },
};

// Each load owns a fresh DOM subtree. Late responses can only populate a detached
// tree and cannot reload the active tab or replace its status.
function workflowTabs(container, tabs, dataset, report, render) {
  const nav = el('div', 'segmented');
  nav.setAttribute('role', 'tablist');
  const host = el('div', 'stack g-8');
  let selected;
  function select(active, force = false) {
    if (active === selected && !force) return;
    selected = active;
    for (const child of nav.children) {
      const on = child.dataset.tab === active;
      child.classList.toggle('active', on);
      child.setAttribute('aria-selected', String(on));
    }
    const pane = el('div', 'stack g-8');
    host.replaceChildren(pane);
    const status = (...args) => { if (pane.isConnected) report(...args); };
    const reload = () => { if (pane.isConnected) return select(active, true); };
    status('info', 'Loading…');
    return render(active, pane, status, reload).catch(err => {
      status('danger', err.message);
      if (pane.isConnected) pane.append(btn('btn sm', 'Try again', reload));
    });
  }
  for (const [key, label] of tabs) {
    nav.append(btn('seg-btn', label, () => { select(key); }, {'data-tab': key, role: 'tab', 'aria-selected': 'false'}));
  }
  container.append(nav, host);
  select(tabs.some(([key]) => key === dataset.tab) ? dataset.tab : tabs[0][0]);
}

function titlePicker(prefix, kind, tmdb, title) {
  const query = inputField('Find by title', {name: prefix + '_query', cls: 'input-sm sensitive-text', placeholder: 'Movie or series name'});
  const selected = el('div', 'field-hint sensitive-text');
  selected.setAttribute('role', 'status');
  const results = el('div', 'stack g-6');
  const manual = el('details', 'wf-manual');
  manual.append(el('summary', '', 'Enter a TMDB ID instead'),
    el('p', 'field-hint', 'Use the number in the movie or TV page address on The Movie Database.'),
    tmdb.wrap, title.wrap);
  let generation = 0;
  function clear() {
    generation++;
    selected.textContent = '';
    results.replaceChildren();
    tmdb.inp.value = title.inp.value = '';
  }
  function picked() {
    const id = Number(tmdb.inp.value);
    const label = title.inp.value.trim();
    selected.textContent = Number.isSafeInteger(id) && id > 0
      ? (label ? label + ' · ' : '') + (kind.inp.value === 'tv' ? 'TV series' : 'Movie') + ' · TMDB #' + id
      : '';
  }
  async function search() {
    const text = query.inp.value.trim();
    clear();
    manual.open = false;
    if (!text) {
      selected.textContent = 'Type a title or enter its TMDB ID below.';
      query.inp.focus();
      return;
    }
    const key = generation;
    const type = kind.inp.value;
    selected.textContent = 'Finding titles…';
    try {
      const data = await api('/api/v1/discover/search?q=' + enc(text) + '&kind=' + enc(type));
      if (key !== generation || !results.isConnected) return;
      const items = Array.isArray(data) ? data : data?.results || data?.items || data?.candidates || [];
      const seen = new Set();
      for (const item of items) {
        const id = Number(item.tmdb_id ?? item.tmdbId ?? (type === 'movie' ? item.id : undefined));
        if (!Number.isSafeInteger(id) || id < 1 || seen.has(id)) continue;
        const name = String(item.title || item.name || item.original_title || '').trim();
        // Discover puts studio matches before title matches.
        if (!name || (item.studio_match && !name.toLowerCase().includes(text.toLowerCase()))) continue;
        const year = String(item.year || item.release_date || item.first_air_date || '').slice(0, 4);
        const label = name + (/^\d{4}$/.test(year) ? ' (' + year + ')' : '');
        seen.add(id);
        results.append(btn('btn sm wf-choice sensitive-text', label, () => {
          clear();
          query.inp.value = label;
          title.inp.value = name;
          tmdb.inp.value = String(id);
          picked();
          query.inp.focus();
        }, {'aria-label': 'Choose ' + label + ' · TMDB ' + id}));
        if (seen.size >= 6) break;
      }
      selected.textContent = seen.size ? 'Choose a title.'
        : data?.tmdb_configured === false ? 'Add a TMDB key in Settings → Secrets Vault or enter an ID below.'
        : type === 'tv' && items.length ? 'These series have no TMDB IDs. Enter a TMDB ID below.'
        : 'No matching TMDB titles. Try another name or enter an ID.';
    } catch (err) {
      if (key === generation) selected.textContent = 'Title search failed. ' + err.message + ' You can enter a TMDB ID below.';
    }
  }
  const find = btn('btn sm', 'Search titles', search);
  query.inp.addEventListener('keydown', e => {
    if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); find.click(); }
  });
  query.inp.addEventListener('input', clear);
  kind.inp.addEventListener('change', clear);
  tmdb.inp.addEventListener('input', () => {
    generation++;
    results.replaceChildren();
    if (query.inp.value) title.inp.value = '';
    query.inp.value = '';
    picked();
  });
  title.inp.addEventListener('input', picked);
  const box = el('div', 'stack g-6');
  const fields = el('div', 'row wrap g-8');
  fields.append(kind.wrap, query.wrap, find);
  box.append(fields, selected, results, manual);
  return box;
}

function destination(path, label) {
  const link = el('a', 'btn sm', label);
  link.href = path;
  return link;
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
        setStatus('info', 'Save titles here to find them later. Requesting a title is optional.');

        const form = el('div', 'row wrap g-8');
        const tmdb = inputField('TMDB ID', {name: 'watchlist_tmdb', type: 'number', min: 1, placeholder: '603'});
        const kind = inputField('Kind', {name: 'watchlist_kind', select: true, options: [['movie', 'Movie'], ['tv', 'TV']], value: 'movie'});
        const title = inputField('Title (optional)', {name: 'watchlist_title', cls: 'input-sm sensitive-text', placeholder: 'The Matrix'});
        const autoReq = checkboxField('Also request this title if watchlist sync is enabled', false, 'watchlist_auto_request');
        const addBtn = btn('btn sm primary', 'Add to Watchlist', async () => {
          const id = Number(tmdb.inp.value);
          if (!Number.isSafeInteger(id) || id <= 0) {
            setStatus('danger', 'Choose a search result or enter a positive TMDB ID.');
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
        form.append(autoReq.wrap, addBtn);
        pane.append(titlePicker('watchlist', kind, tmdb, title), form);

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
        const listData = await api('/api/v1/requests');
        const items = Array.isArray(listData.items)
          ? listData.items
          : (Array.isArray(listData.requests) ? listData.requests : (Array.isArray(listData) ? listData : []));
        if (!items.length) {
          setStatus('info', 'No requests yet. Choose a movie or series in Discover to request it.');
          pane.append(destination('/requests', 'Find a title in Discover'));
          return;
        }
        const [profData, cfgData] = await Promise.all([
          api('/api/v1/profiles/quality').catch(() => []),
          api('/api/v1/config').catch(() => ({})),
        ]);
        const profiles = extractQualityProfiles(profData);
        const roots = extractStorageRoots(cfgData);
        setStatus('info', 'Choose a request to review it. You can edit pending requests and retry failed ones.');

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
        const seasons = inputField('Season numbers, separated by commas', {name: 'seasons', placeholder: '1, 2'});
        const note = inputField('Note', {name: 'note', cls: 'input-sm sensitive-text', placeholder: 'Optional note'});
        const is4k = checkboxField('4K', false, 'is_4k');

        let baseline = null;

        function selectRequestById(id) {
          const chosen = reqMap.get(String(id || ''));
          editBtn.disabled = chosen?.status !== 'pending';
          retryBtn.hidden = retryBtn.disabled = chosen?.status !== 'failed';
          editBtn.hidden = editBtn.disabled;
          fieldsRow.hidden = !chosen;
          seasons.wrap.hidden = ['movie', 'film'].includes(chosen?.mediaType || chosen?.media_type || chosen?.kind);
          btnRow.hidden = editBtn.hidden && retryBtn.hidden;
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
          revHint.textContent = editBtn.disabled
            ? retryBtn.disabled ? 'This request is read-only.' : 'This request failed. Retry it after fixing the original problem.'
            : 'Changes apply only to this request.';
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

        for (const it of items.slice(0, 50)) {
          const row = el('div', 'row spread g-8');
          const id = String(it.id ?? '');
          const is4kFlag = Boolean(it.is_4k ?? it.is4k ?? false);
          const txt = '#' + id + ' · ' + (it.title || it.media_title || 'Untitled')
            + ' [' + (it.status || 'unknown') + ']' + (is4kFlag ? ' · 4K' : '');
          row.append(el('span', 'fs-sm sensitive-text', txt));
          const acts = el('div', 'flex g-6');
          acts.append(btn('btn xs', it.status === 'pending' ? 'Edit request' : 'View request', () => { selectRequestById(id); reqSelect.inp.focus(); }, {'data-select-request': id}));
          if (id && it.status === 'failed') {
            acts.append(btn('btn xs', 'Retry', () => retryRequest(id)));
          }
          row.append(acts);
          list.append(row);
        }
        if (items.length > 1) {
          const all = el('details', 'wf-manual');
          all.append(el('summary', '', items.length > 50 ? 'Review the first 50 requests' : 'Review all ' + items.length + ' requests'), list);
          pane.append(all);
        }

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
        setStatus('info', '');

        const editBanner = el('div', 'banner info', 'Choose which requests match and which quality, folder or tags to use for them.');

        const profileOptions = [['', 'Default profile']];
        for (const p of profiles) {
          if (p.id) profileOptions.push([p.id, p.name + ' (#' + p.id + ')']);
        }
        const rootOptions = [['', 'Default root folder']];
        for (const r of roots) rootOptions.push([r, r]);

        const usersInp = inputField('Usernames, separated by commas', {name: 'rule_users', cls: 'input-sm sensitive-text', placeholder: 'alice, bob'});
        const langInp = inputField('Language', {name: 'rule_language', placeholder: 'en'});
        const genreInp = inputField('Genre', {name: 'rule_genre', placeholder: 'Animation'});
        const keywordsInp = inputField('Keywords', {name: 'rule_keywords', placeholder: 'anime'});
        const profileSel = inputField('Quality Profile', {name: 'rule_profile_id', select: true, options: profileOptions});
        const rootSel = inputField('Root Folder', {name: 'rule_root_folder', cls: 'input-sm sensitive-text', select: true, options: rootOptions});
        const tagsInp = inputField('Tag IDs, separated by commas', {name: 'rule_tags', placeholder: '1, 2'});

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
          editBanner.textContent = 'Choose which requests match and which quality, folder or tags to use for them.';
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
        setStatus('info', items.length ? items.length + ' blocklisted' : '');

        const form = el('div', 'row wrap g-8');
        const tmdb = inputField('TMDB ID', {name: 'blocklist_tmdb', type: 'number', min: 1, placeholder: '550'});
        const kind = inputField('Kind', {name: 'blocklist_kind', select: true, options: [['movie', 'Movie'], ['tv', 'TV']], value: 'movie'});
        const title = inputField('Title (optional)', {name: 'blocklist_title', cls: 'input-sm sensitive-text'});
        const reason = inputField('Reason (optional)', {name: 'blocklist_reason', placeholder: 'Do not request'});
        const addBtn = btn('btn sm primary', 'Blocklist Title', async () => {
          const id = Number(tmdb.inp.value);
          if (!Number.isSafeInteger(id) || id <= 0) {
            setStatus('danger', 'Enter a positive TMDB ID.');
            return;
          }
          try {
            await api('/api/v1/requests/blocklist', {
              method: 'POST',
              body: {tmdb_id: id, mediaType: kind.inp.value, title: title.inp.value.trim() || undefined, reason: reason.inp.value.trim() || undefined},
            });
            setStatus('ok', 'Added TMDB #' + id + ' to blocklist.');
            await loadTab();
          } catch (err) {
            setStatus('danger', err.message);
          }
        });
        form.append(reason.wrap, addBtn);
        pane.append(el('p', 'field-hint', 'Blocking prevents new requests for this title across accounts. You can unblock it here.'),
          titlePicker('blocklist', kind, tmdb, title), form);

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
        setStatus('info', items.length ? 'Choose an issue to review the conversation.' : '');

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
            setStatus('ok', 'Issue #' + issueId + ' · ' + comments.length + (comments.length === 1 ? ' comment' : ' comments'));
          } catch (err) {
            setStatus('danger', err.message);
          }
        }

        const list = el('div', 'ops-scroll-list');
        if (!items.length) list.append(el('div', 'field-hint', 'No issues reported.'), destination('/requests/issues', 'Report a problem'));
        for (const it of items.slice(0, 40)) {
          const row = el('div', 'row spread g-8');
          const id = String(it.id ?? '');
          row.append(el('span', 'fs-sm', '#' + id + ' · ' + (it.issue_type || it.type || 'issue') + ' · ' + (it.status || 'open')));
          const acts = el('div', 'flex g-6');
          if (id) {
            acts.append(btn('btn xs', 'Open comments', () => openIssueDetail(id), {'data-inspect-issue': id}));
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

function usenetBytes(bytes) {
  for (const [unit, divisor] of [['TiB', BYTE_UNITS.tib], ['GiB', BYTE_UNITS.gib], ['MiB', BYTE_UNITS.mib], ['KiB', 1024]]) {
    if (bytes >= divisor && bytes % divisor === 0) return (bytes / divisor) + ' ' + unit;
  }
  return Number(bytes).toLocaleString() + ' B';
}

// Save includes the row being typed. Adding to the list first is optional.
// Keep a separate baseline for the row so a base speed edit never adds a rule.
function usenetRow(inputs, remember) {
  const read = () => inputs.map(inp => inp.type === 'checkbox' ? inp.checked : inp.value);
  const initial = read();
  let baseline = initial;
  for (const inp of inputs) {
    inp.addEventListener('input', remember);
    inp.addEventListener('change', remember);
  }
  return {
    pending: () => read().some((v, i) => v !== baseline[i] || inputs[i].validity?.badInput),
    loaded() { baseline = read(); },
    reset() {
      inputs.forEach((inp, i) => {
        if (inp.type === 'checkbox') inp.checked = initial[i];
        else inp.value = initial[i];
      });
      baseline = initial;
    },
  };
}

function usenetPreview(pane, setStatus, kind, fields, request, describe) {
  const out = el('div', 'stack g-6');
  out.setAttribute('role', 'status');
  let version = 0;
  function clear() {
    version++;
    out.replaceChildren();
    setStatus('info', '');
  }
  const label = kind === 'rss' ? 'Preview RSS from JSON' : 'Preview sorting from JSON';
  // Raw previews can supply fields that are still missing from the sample form.
  function sample() {
    try { return request(); } catch { return {}; }
  }
  const expert = draftEditor(label, sample, async (body, raw) => {
    if (!raw) body = request();
    const current = ++version;
    out.replaceChildren(el('p', 'field-hint', 'Checking the sample…'));
    try {
      const result = await api('/api/v1/usenet/' + kind + '/preview', {method: 'POST', body});
      if (current !== version || !out.isConnected) return;
      out.replaceChildren(describe(result, body), preJson(result));
      out.scrollIntoView?.({block: 'nearest'});
    } catch (err) {
      if (current === version && out.isConnected) {
        out.replaceChildren();
        setStatus('danger', err.message);
      }
    }
  }, setStatus, fields);
  for (const {inp} of [...fields, expert.editor]) {
    inp.addEventListener('input', clear);
    inp.addEventListener('change', clear);
  }
  const run = btn('btn sm primary', kind === 'rss' ? 'Preview RSS rule' : 'Preview file path', () => {
    clear();
    return expert.submit();
  });
  pane.append(run, out, expert.details);
}

function renderUsenetWorkflow(container, setStatus, dataset = {}) {
  const statusWrap = el('div', 'stack g-8');
  const controlsWrap = el('div', 'row wrap g-8');
  const tabs = [
    ['quotas', 'Quotas'],
    ['schedule', 'Schedule'],
    ['rss', 'RSS preview'],
    ['sorting', 'Sorting preview'],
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
      const paused = st.paused ?? st.pause_state?.includes('paused');
      const source = {manual: 'manually', schedule: 'by schedule', both: 'manually and by schedule'}[st.pause_source];
      const state = paused ? 'Paused' + (source ? ' ' + source : '') : (paused === false ? 'Running' : 'Status unavailable');
      badges.append(el('span', paused ? 'badge warn' : 'badge info', state));
      if (st.effective_speed_limit_bps) badges.append(el('span', 'badge', 'Limit ' + usenetBytes(st.effective_speed_limit_bps) + '/s'));
      if (st.manual_pause_preserved) badges.append(el('span', 'badge warn', 'Manual pause preserved'));
      if (st.next_transition_at_utc) {
        const next = el('span', 'badge info');
        next.title = st.next_transition_at_utc;
        badges.append(next);
        countdown(next, 'Next change in ', st.next_transition_at_utc, st.next_transition_countdown_secs);
      }
      if (st.timed_pause_until_utc && st.timed_pause_until_utc !== st.next_transition_at_utc) {
        const until = el('span', 'badge info');
        badges.append(until);
        countdown(until, 'Timed pause: ', st.timed_pause_until_utc);
      }
      statusWrap.append(badges);

      if (Array.isArray(st.providers) && st.providers.length) {
        const usageDetails = el('details', 'wf-manual');
        const exhausted = st.providers.filter(p => p.exhausted).length;
        usageDetails.append(el('summary', '', 'Provider usage' + (exhausted ? ' · ' + exhausted + ' at limit' : '')));
        const list = el('div', 'ops-scroll-list');
        for (const p of st.providers) {
          const row = el('div', 'row spread g-8');
          const label = (p.name || p.provider_name || 'Provider') + ' · ' + p.window + ' · priority ' + (p.priority ?? '–');
          const usage = usenetBytes(p.used_bytes ?? 0) + (p.limit_bytes ? ' of ' + usenetBytes(p.limit_bytes) : ' used');
          const badge = el('span', p.exhausted ? 'badge danger' : 'badge ok', usage);
          countdown(badge, usage + ' · reset in ', p.next_reset_at_utc, p.reset_countdown_secs);
          row.append(el('span', 'fs-sm sensitive-text', label), badge);
          list.append(row);
        }
        usageDetails.append(list);
        statusWrap.append(usageDetails);
      }
      tick();
    } catch (err) {
      if (version === statusVersion) statusWrap.replaceChildren(el('div', 'banner danger', err.message));
    }
  }

  const durInput = inputField('Pause for (seconds)', {name: 'pause_duration', type: 'number', min: 1, placeholder: 'Until resumed'});
  const bpsInput = inputField('Overall speed (B/s)', {name: 'speed_limit_bps', type: 'number', min: 0, placeholder: '0 for unlimited'});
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
        const result = await api('/api/v1/usenet/resume', {method: 'POST', body: {clear_manual: clearManual.inp.checked}});
        setStatus(result.paused ? 'warn' : 'ok', result.paused ? 'Usenet is still paused. Check the pause source.' : 'Resumed Usenet.');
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
        setStatus('ok', bps ? 'Overall limit set to ' + usenetBytes(bps) + '/s.' : 'Cleared the overall speed limit.');
        await refreshStatus();
      } catch (err) {
        setStatus('danger', err.message);
      }
    }),
  );

  const controls = el('details', 'wf-manual stack g-8');
  const controlLabel = el('summary');
  controls.append(controlLabel, controlsWrap, speedRow);
  const pending = el('p', 'field-hint');
  container.append(statusWrap, controls, pending);
  refreshStatus();
  // Only unfinished policy edits survive a tab switch. Clean tabs reload and
  // previews always get fresh output. The original expected values still guard saves.
  const drafts = new Map();
  let currentTab;
  function showDrafts() {
    pending.hidden = !drafts.size;
    pending.textContent = drafts.size ? 'Unsaved ' + Array.from(drafts.keys()).join(' and ') + '. Save before closing.' : '';
    // The immediate speed control writes the same value as the schedule form.
    speedRow.hidden = currentTab === 'schedule' || drafts.has('schedule');
    controlLabel.textContent = speedRow.hidden ? 'Pause or resume downloads' : 'Pause, resume or set speed';
  }
  workflowTabs(container, tabs, dataset, setStatus, async (active, host, report, reload) => {
    currentTab = active;
    showDrafts();
    const existing = drafts.get(active);
    if (existing) {
      host.append(existing.pane);
      Object.assign(existing, {report, reload});
      report(...existing.status);
      return;
    }
    const pane = el('div', 'stack g-8');
    host.append(pane);
    const view = {pane, report, reload, status: ['info', '']};
    function setStatus(...args) {
      view.status = args;
      view.report(...args);
    }
    function remember() {
      drafts.set(active, view);
      showDrafts();
      if (view.status[0] === 'ok') setStatus('info', '');
    }
    function forget() {
      drafts.delete(active);
      showDrafts();
    }
    async function savePolicy(body) {
      pane.inert = true;
      try {
        await api('/api/v1/usenet/' + active, {method: 'PUT', body});
      } finally {
        pane.inert = false;
      }
    }
    async function saved(raw, message) {
      forget();
      if (raw) await view.reload();
      else setStatus('ok', message);
      await refreshStatus();
    }
    setStatus('info', '');
    try {
      if (active === 'quotas') {
        const [qData, cfgData] = await Promise.all([
          api('/api/v1/usenet/quotas'),
          api('/api/v1/config').catch(() => ({})),
        ]);
        const initialList = Array.isArray(qData?.providers) ? qData.providers : (Array.isArray(qData) ? qData : []);
        const policies = initialList.map(p => ({
          provider_name: String(p.provider_name || p.name || '').trim(),
          window: String(p.window || 'monthly').toLowerCase(),
          limit_bytes: Number(p.limit_bytes || 0),
        })).filter(p => p.provider_name);

        const knownProviders = new Set(extractUsenetServerNames(cfgData));
        for (const p of policies) knownProviders.add(p.provider_name);

        const providerOpts = Array.from(knownProviders).map(n => [n, n]);
        if (policies.length || knownProviders.size > 1) providerOpts.unshift(['', 'Choose a provider…']);
        providerOpts.push(['__custom__', 'Custom provider…']);
        const provSel = inputField('Provider', {name: 'quota_provider', cls: 'input-sm sensitive-text', select: true, options: providerOpts});
        provSel.wrap.hidden = !knownProviders.size;
        const customProv = inputField('Provider name', {name: 'quota_custom_provider', cls: 'input-sm sensitive-text', placeholder: 'Match the server name'});
        customProv.wrap.hidden = provSel.inp.value !== '__custom__';
        provSel.inp.addEventListener('change', () => {
          customProv.wrap.hidden = provSel.inp.value !== '__custom__';
        });

        const winSel = inputField('Reset period', {
          name: 'quota_window',
          select: true,
          options: [['daily', 'Daily (UTC)'], ['weekly', 'Weekly (UTC)'], ['monthly', 'Monthly (UTC)']],
          value: 'monthly',
        });
        const limitNum = inputField('Download limit', {name: 'quota_limit', type: 'number', min: 0, step: 'any', placeholder: 'e.g. 500'});
        const unitSel = inputField('Unit', {
          name: 'quota_unit',
          select: true,
          options: [['gib', 'GiB'], ['tib', 'TiB'], ['mib', 'MiB'], ['bytes', 'Bytes']],
          value: 'gib',
        });

        const rowsWrap = el('div', 'ops-scroll-list');
        const quota = usenetRow([provSel.inp, customProv.inp, winSel.inp, limitNum.inp, unitSel.inp], remember);
        let editingProvider = null;
        function resetQuota() {
          editingProvider = null;
          quota.reset();
          provSel.inp.disabled = customProv.inp.disabled = false;
          customProv.wrap.hidden = provSel.inp.value !== '__custom__';
          addOrUpdateBtn.textContent = 'Add quota to list';
        }

        function renderQuotaRows() {
          expert.changed();
          rowsWrap.replaceChildren();
          if (!policies.length) {
            rowsWrap.append(el('div', 'field-hint', 'No quotas in the list.'));
            return;
          }
          policies.forEach((p, idx) => {
            const r = el('div', 'row spread g-8');
            r.append(el('span', 'fs-sm sensitive-text', p.provider_name + ' · ' + usenetBytes(p.limit_bytes) + ' · ' + p.window + ' (UTC)'));
            const acts = el('div', 'flex g-6');
            acts.append(
              btn('btn xs', 'Edit', () => {
                if (quota.pending()) return setStatus('danger', 'Add your current quota to the list or clear the form before editing another.');
                editingProvider = p.provider_name;
                addOrUpdateBtn.textContent = 'Update quota in list';
                provSel.inp.disabled = customProv.inp.disabled = true;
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
                quota.loaded();
                winSel.inp.focus();
              }),
              btn('btn xs danger', 'Remove', () => {
                if (editingProvider === p.provider_name) {
                  if (quota.pending()) return setStatus('danger', 'Clear the form before removing the quota you’re editing.');
                  resetQuota();
                }
                policies.splice(idx, 1);
                remember();
                renderQuotaRows();
                setStatus('info', 'Quota removed from the list. Save quotas to apply the change.');
              }),
            );
            r.append(acts);
            rowsWrap.append(r);
          });
        }

        function stageQuota() {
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
            setStatus('danger', 'Enter a limit of at least 16 MiB.');
            return;
          }
          const entry = {
            provider_name: name,
            window: winSel.inp.value,
            limit_bytes: limitBytes,
          };
          const existingIdx = policies.findIndex(p => p.provider_name === name);
          if (existingIdx >= 0 && editingProvider !== name) {
            setStatus('danger', 'This provider already has a quota. Clear the form and choose Edit in the list.');
            return;
          }
          if (existingIdx >= 0) policies[existingIdx] = entry;
          else policies.push(entry);
          remember();
          resetQuota();
          renderQuotaRows();
          setStatus('info', 'Quota added to the list. Save quotas to apply changes.');
          return true;
        }

        const addOrUpdateBtn = btn('btn sm', 'Add quota to list', stageQuota);
        const saveQuotasBtn = btn('btn sm primary', 'Save quotas', () => {
          if (quota.pending() && !stageQuota()) return;
          if (!policies.length && !expected.providers.length) return setStatus('danger', 'Enter a provider and a download limit first.');
          return expert.submit();
        });
        const formRow = el('div', 'row wrap g-8');
        formRow.append(provSel.wrap, customProv.wrap, winSel.wrap, limitNum.wrap, unitSel.wrap);
        const actions = el('div', 'row wrap g-8');
        actions.append(saveQuotasBtn, addOrUpdateBtn, btn('btn sm ghost', 'Clear form', () => {
          resetQuota();
          if (expert.editor.inp.value === JSON.stringify(expected, null, 2) && JSON.stringify(policies) === JSON.stringify(expected.providers)) forget();
          setStatus('info', '');
        }));
        let expected = {providers: policies.slice()};
        const expert = draftEditor('Save Raw Quotas JSON', () => ({providers: policies.slice()}), async (body, raw) => {
          if (!Array.isArray(body.providers)) throw new Error('Expected a providers list.');
          if (quota.pending()) throw new Error('Add the quota to the list or clear the form before saving JSON.');
          if (raw && !await confirmRemovals(pane, expected.providers, body.providers, 'provider_name')) return;
          const providers = body.providers;
          await savePolicy({providers, expected});
          expected = {providers};
          await saved(raw, 'Provider quotas saved.');
        }, setStatus);
        expert.editor.inp.addEventListener('input', remember);
        pane.append(el('p', 'field-hint', 'Save one quota now or add several to the list before saving.'),
          formRow, actions, rowsWrap, expert.details);
        renderQuotaRows();
      } else if (active === 'schedule') {
        const sched = await api('/api/v1/usenet/schedule');
        let nextRuleUid = 1;
        const rules = Array.isArray(sched?.rules)
          ? sched.rules.map(r => ({...r, _uid: nextRuleUid++}))
          : [];
        const stripRuleUids = () => rules.map(({_uid, ...rest}) => rest);

        const baseDecomp = decomposeSpeedBps(Number(sched?.base_speed_limit_bps || 0), true);
        const baseSpeedNum = inputField('Maximum speed', {
          name: 'sched_base_speed',
          type: 'number',
          min: 0,
          step: 'any',
          value: baseDecomp.value,
          placeholder: 'Enter a limit',
        });
        const baseSpeedUnit = inputField('Overall speed limit', {
          name: 'sched_base_unit',
          select: true,
          options: [['unlimited', 'Unlimited'], ['mib', 'MiB/s'], ['kib', 'KiB/s'], ['bps', 'B/s']],
          value: baseDecomp.unit,
        });
        const syncBase = () => { baseSpeedNum.wrap.hidden = baseSpeedUnit.inp.value === 'unlimited'; };
        syncBase();
        baseSpeedUnit.inp.addEventListener('change', syncBase);
        const initialBaseDisplay = {
          value: baseSpeedNum.inp.value,
          unit: baseSpeedUnit.inp.value,
        };

        const ruleIdInp = inputField('Rule name', {name: 'sched_rule_id', placeholder: 'Optional'});
        const timeInp = inputField('Time (UTC)', {name: 'sched_time', type: 'time', value: '01:30'});
        const actionSel = inputField('Action', {
          name: 'sched_action',
          select: true,
          options: [['pause', 'Pause'], ['resume', 'Resume'], ['speed_limit', 'Limit speed']],
          value: 'speed_limit',
        });
        const actionSpeed = inputField('Scheduled limit', {
          name: 'sched_action_speed',
          type: 'number',
          min: 0,
          step: 'any',
          value: '10',
        });
        const actionSpeedUnit = inputField('Unit', {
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
        const enabledCheck = checkboxField('Enable rule', true, 'sched_enabled');

        const dayChecks = new Map();
        const daysWrap = el('div', 'flex wrap g-6');
        daysWrap.setAttribute('role', 'group');
        daysWrap.setAttribute('aria-label', 'Repeat on');
        for (const [key, lbl] of SCHEDULE_DAYS) {
          const cb = checkboxField(lbl, false, 'sched_day_' + key);
          dayChecks.set(key, cb.inp);
          daysWrap.append(cb.wrap);
        }
        daysWrap.append(
          btn('btn xs', 'Weekdays', () => {
            remember();
            for (const [k, inp] of dayChecks.entries()) {
              inp.checked = ['mon', 'tue', 'wed', 'thu', 'fri'].includes(k);
            }
          }),
          btn('btn xs', 'Every day', () => {
            remember();
            for (const inp of dayChecks.values()) inp.checked = true;
          }),
        );

        let editingUid = null;
        let editingOrigSpeedBps = null;
        let editingLoadedSpeedDisplay = null;
        const listEl = el('div', 'ops-scroll-list');
        const rule = usenetRow([ruleIdInp.inp, timeInp.inp, ...dayChecks.values(), actionSel.inp,
          actionSpeed.inp, actionSpeedUnit.inp, enabledCheck.inp], remember);
        function resetRule() {
          editingUid = editingOrigSpeedBps = editingLoadedSpeedDisplay = null;
          rule.reset();
          syncActionSpeedVisibility();
          addRuleBtn.textContent = 'Add rule to list';
        }

        function renderScheduleRows() {
          expert.changed();
          listEl.replaceChildren();
          if (!rules.length) {
            listEl.append(el('div', 'field-hint', 'No rules in the list.'));
            return;
          }
          rules.forEach(r => {
            const row = el('div', 'row spread g-8');
            const hh = String(r.hour_utc ?? 0).padStart(2, '0');
            const mm = String(r.minute_utc ?? 0).padStart(2, '0');
            const actDesc = r.action?.kind === 'speed_limit'
              ? 'Limit to ' + usenetBytes(r.action.bytes_per_second) + '/s'
              : (r.action?.kind === 'resume' ? 'Resume' : 'Pause');
            const days = SCHEDULE_DAYS.filter(([key]) => r.days?.includes(key)).map(([, label]) => label);
            row.append(el('span', 'fs-sm sensitive-text', r.id + ' · ' + (days.length === 7 ? 'Every day' : days.join(', ')) + ' at ' + hh + ':' + mm + ' UTC · ' + actDesc + (r.enabled === false ? ' (disabled)' : '')));
            const acts = el('div', 'flex g-6');
            acts.append(
              btn('btn xs', 'Edit', () => {
                if (rule.pending()) return setStatus('danger', 'Add your current rule to the list or clear the form before editing another.');
                editingUid = r._uid;
                addRuleBtn.textContent = 'Update rule in list';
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
                rule.loaded();
                ruleIdInp.inp.focus();
              }, {'data-edit-rule': r.id}),
              btn('btn xs danger', 'Remove', () => {
                if (editingUid === r._uid && rule.pending()) return setStatus('danger', 'Clear the form before removing the rule you’re editing.');
                const rmIdx = rules.findIndex(x => x._uid === r._uid);
                if (rmIdx >= 0) rules.splice(rmIdx, 1);
                if (editingUid === r._uid) {
                  editingUid = null;
                  editingOrigSpeedBps = null;
                  editingLoadedSpeedDisplay = null;
                  addRuleBtn.textContent = 'Add rule to list';
                }
                remember();
                renderScheduleRows();
                setStatus('info', 'Rule removed from the list. Save schedule to apply the change.');
              }, {'data-remove-rule': r.id}),
            );
            row.append(acts);
            listEl.append(row);
          });
        }

        function stageRule() {
          let id = ruleIdInp.inp.value.trim();
          if (!id) {
            let next = rules.length + 1;
            while (rules.some(r => r.id === 'rule-' + next)) next++;
            id = 'rule-' + next;
          }
          if (rules.some(r => r.id === id && r._uid !== editingUid)) {
            setStatus('danger', 'Choose a different rule name or edit the existing rule.');
            return;
          }
          const selectedDays = Array.from(dayChecks.entries()).filter(([, inp]) => inp.checked).map(([k]) => k);
          if (!selectedDays.length) {
            setStatus('danger', 'Select at least one day of the week.');
            return;
          }
          const parts = timeInp.inp.value.split(':');
          const hour_utc = Number(parts[0]);
          const minute_utc = Number(parts[1] ?? 0);
          if (!timeInp.inp.value || !Number.isInteger(hour_utc) || hour_utc < 0 || hour_utc > 23 || !Number.isInteger(minute_utc) || minute_utc < 0 || minute_utc > 59) {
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
          } else {
            rules.push({...entry, _uid: nextRuleUid++});
          }
          remember();
          resetRule();
          renderScheduleRows();
          setStatus('info', 'Rule added to the list. Save schedule to apply changes.');
          return true;
        }

        const addRuleBtn = btn('btn sm', 'Add rule to list', stageRule);
        const saveSchedBtn = btn('btn sm primary', 'Save schedule', () => {
          if (rule.pending() && !stageRule()) return;
          return expert.submit();
        });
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
        baseRow.append(baseSpeedUnit.wrap, baseSpeedNum.wrap);
        const ruleRow = el('div', 'row wrap g-8');
        ruleRow.append(
          ruleIdInp.wrap,
          timeInp.wrap,
          actionSel.wrap,
          actionSpeed.wrap,
          actionSpeedUnit.wrap,
          enabledCheck.wrap,
        );
        const actions = el('div', 'row wrap g-8');
        actions.append(saveSchedBtn, addRuleBtn, btn('btn sm ghost', 'Clear form', () => {
          resetRule();
          if (expert.editor.inp.value === JSON.stringify(expected, null, 2) && JSON.stringify(stripRuleUids()) === JSON.stringify(expected.rules)) forget();
          setStatus('info', '');
        }));
        const expert = draftEditor('Save Raw Schedule JSON', scheduleDraft, async (draft, raw) => {
          if (!Array.isArray(draft.rules)) throw new Error('Expected a schedule rules list.');
          if (rule.pending()) throw new Error('Add the rule to the list or clear the form before saving JSON.');
          if (raw && !await confirmRemovals(pane, expected.rules, draft.rules, 'id')) return;
          const body = {rules: draft.rules, expected};
          const value = baseSpeedNum.inp.value;
          const unit = baseSpeedUnit.inp.value;
          if ('base_speed_limit_bps' in draft && draft.base_speed_limit_bps !== expected.base_speed_limit_bps) {
            body.base_speed_limit_bps = draft.base_speed_limit_bps;
          }
          await savePolicy(body);
          expected = {rules: draft.rules, base_speed_limit_bps: 'base_speed_limit_bps' in body
            ? body.base_speed_limit_bps : expected.base_speed_limit_bps};
          Object.assign(initialBaseDisplay, {value, unit});
          await saved(raw, 'Schedule saved.');
        }, setStatus, [baseSpeedNum, baseSpeedUnit]);
        for (const field of [baseSpeedNum, baseSpeedUnit, expert.editor]) {
          field.inp.addEventListener('input', remember);
          field.inp.addEventListener('change', remember);
        }
        pane.append(baseRow, el('h3', 'fs-sm', 'Repeat on'), daysWrap, ruleRow,
          el('p', 'field-hint', 'Save now or add more rules first. A Resume rule ends scheduled limits and pauses. Manual pauses stay in place.'),
          actions, listEl, expert.details);
        renderScheduleRows();
      } else if (active === 'rss') {
        const action = inputField('If it matches', {
          name: 'rss_action', select: true,
          options: [['accept', 'Accept'], ['reject', 'Reject'], ['require', 'Require a match']],
        });
        const match = inputField('Match title by', {
          name: 'rss_match_kind', select: true,
          options: [['substring', 'Contains text'], ['regex', 'Regular expression']],
        });
        const pattern = inputField('Pattern', {name: 'rss_pattern', value: '2160p', placeholder: 'Any title'});
        const title = inputField('Sample title', {name: 'rss_item_title', cls: 'input-sm sensitive-text', value: 'Example.Show.S01E01.2160p.mkv'});
        const name = inputField('Rule name', {name: 'rss_rule_name', value: 'Sample rule'});
        const min = inputField('Minimum (MiB)', {name: 'rss_min_mib', type: 'number', min: 0, step: 'any'});
        const max = inputField('Maximum (MiB)', {name: 'rss_max_mib', type: 'number', min: 0, step: 'any'});
        const categories = inputField('Allowed categories', {name: 'rss_categories', placeholder: 'tv, movies'});
        const size = inputField('Sample size (MiB)', {name: 'rss_item_size_mib', type: 'number', min: 0, step: 'any', value: '2048'});
        const category = inputField('Sample category', {name: 'rss_item_category', value: 'tv'});
        const ruleRow = el('div', 'row wrap g-8');
        ruleRow.append(match.wrap, pattern.wrap, action.wrap);
        const options = el('details', 'wf-manual');
        const extra = el('div', 'row wrap g-8');
        extra.append(name.wrap, min.wrap, max.wrap, categories.wrap, size.wrap, category.wrap);
        options.append(el('summary', '', 'Rule name, sizes and categories'), extra);
        pane.append(el('p', 'field-hint', 'Try a rule on one sample. Nothing is saved or downloaded.'), title.wrap, ruleRow, options);
        function bytes({inp}) {
          if (inp.validity?.badInput) throw new Error('Enter a size in MiB.');
          if (!inp.value.trim()) return null;
          const value = Math.round(Number(inp.value) * BYTE_UNITS.mib);
          if (!Number.isSafeInteger(value) || value < 0) throw new Error('Enter sizes of zero or more MiB.');
          return value;
        }
        function request() {
          if (!title.inp.value.trim()) throw new Error('Enter a sample title.');
          const minBytes = bytes(min);
          const maxBytes = bytes(max);
          if (minBytes !== null && maxBytes !== null && minBytes > maxBytes) {
            throw new Error('The minimum size must be at most the maximum.');
          }
          return {
            rules: [{
              name: name.inp.value.trim() || 'Sample rule',
              action: action.inp.value,
              match_kind: match.inp.value,
              pattern: pattern.inp.value.trim() || null,
              categories: categories.inp.value.split(',').map(s => s.trim()).filter(Boolean),
              min_size_bytes: minBytes, max_size_bytes: maxBytes, enabled: true,
            }],
            items: [{id: 'sample-1', title: title.inp.value.trim(), category: category.inp.value.trim(), size_bytes: bytes(size)}],
          };
        }
        usenetPreview(pane, setStatus, 'rss', [action, match, pattern, title, name, min, max, categories, size, category], request, (result, body) => {
          if (!Array.isArray(result.items)) throw new Error('The server returned no RSS results.');
          const summary = el('div', 'stack g-6');
          if (result.items.length !== 1) {
            summary.append(el('strong', 'fs-sm', result.accepted + ' accepted · ' + result.rejected + ' rejected · ' + result.held + ' held'));
          }
          for (const item of result.items.slice(0, 10)) {
            const required = body.rules?.[item.matched_rule_index]?.action === 'require';
            const outcome = item.decision === 'accept' ? 'Would accept' : item.decision === 'reject' ? 'Would reject' : 'Would hold';
            const why = item.decision === 'hold' ? 'No accept or reject rule matched.'
              : (required ? 'Did not meet the requirement' : 'Matched') + ' “' + item.matched_rule_name + '”.';
            summary.append(el('strong', 'fs-sm sensitive-text', outcome + ' · ' + item.title), el('p', 'field-hint sensitive-text', why));
          }
          if (result.items.length > 10) summary.append(el('p', 'field-hint', 'Showing the first 10. See technical details for all results.'));
          return summary;
        });
      } else if (active === 'sorting') {
        const cfg = await api('/api/v1/config').catch(() => ({}));
        // Match the sorting endpoint's allowed folders, including download roots.
        const roots = Array.from(new Set([cfg?.storage?.media_roots, cfg?.storage?.download_roots]
          .filter(Array.isArray).flat().filter(r => typeof r === 'string' && r.trim()).map(r => r.trim())));
        const rootDlId = 'monarr-wf-sort-roots';
        pane.append(makeDatalist(rootDlId, roots));

        const templates = {
          movie: '{title} ({year})/{title}.{ext}',
          series: '{title}/S{season:02}E{episode:02}.{ext}',
          daily_dated: '{title}/{date}.{ext}',
        };
        const name = inputField('Preset name', {name: 'sort_name', value: 'Default Sort'});
        const kind = inputField('Media type', {
          name: 'sort_kind', select: true,
          options: [['movie', 'Movie'], ['series', 'TV series'], ['daily_dated', 'Dated episode']],
        });
        const root = inputField('Destination folder', {
          name: 'sort_root', cls: 'input-sm sensitive-text', list: rootDlId,
          value: roots[0] || '', placeholder: 'Media or download folder',
        });
        const template = inputField('File path template', {name: 'sort_template', value: templates.movie});
        const title = inputField('Sample title', {name: 'sort_title', cls: 'input-sm sensitive-text', value: 'The Matrix'});
        const year = inputField('Year', {name: 'sort_year', type: 'number', value: '1999'});
        const season = inputField('Season', {name: 'sort_season', type: 'number', min: 0, value: '1'});
        const episode = inputField('Episode', {name: 'sort_episode', type: 'number', min: 0, value: '1'});
        const date = inputField('Air date', {name: 'sort_air_date', type: 'date'});
        const ext = inputField('Extension', {name: 'sort_ext', value: 'mkv'});
        let previousKind = kind.inp.value;
        function syncTemplate() {
          const type = kind.inp.value;
          if (type !== previousKind && template.inp.value === templates[previousKind]) template.inp.value = templates[type];
          previousKind = type;
          const text = template.inp.value;
          year.wrap.hidden = !text.includes('{year}');
          season.wrap.hidden = type !== 'series' && !text.includes('{season');
          episode.wrap.hidden = type !== 'series' && !text.includes('{episode');
          date.wrap.hidden = type !== 'daily_dated' && !text.includes('{date');
        }
        syncTemplate();
        kind.inp.addEventListener('change', syncTemplate);
        template.inp.addEventListener('input', syncTemplate);
        const sample = el('div', 'row wrap g-8');
        sample.append(kind.wrap, title.wrap, year.wrap, season.wrap, episode.wrap, date.wrap);
        const options = el('details', 'wf-manual');
        const extra = el('div', 'row wrap g-8');
        extra.append(ext.wrap, name.wrap);
        options.append(el('summary', '', 'Extension and preset name'), extra);
        pane.append(el('p', 'field-hint', 'Check where a sample file would go. No files are moved.'), sample, root.wrap);
        if (!roots.length) pane.append(el('p', 'field-hint', 'Enter a folder inside a media or download location configured on the server.'));
        pane.append(template.wrap, options);
        function request() {
          const body = {
            name: name.inp.value.trim() || 'Default Sort', kind: kind.inp.value,
            approved_root: root.inp.value.trim(), template: template.inp.value.trim(),
            title: title.inp.value.trim(), extension: ext.inp.value.trim() || 'mkv',
          };
          if (!body.approved_root) throw new Error('Enter a configured media or download folder.');
          if (!body.template || !body.title) throw new Error('Enter a file path template and a sample title.');
          for (const [key, field] of [['year', year], ['season', season], ['episode', episode]]) {
            if (field.wrap.hidden) continue;
            const value = Number(field.inp.value);
            if (!field.inp.value || !Number.isSafeInteger(value) || value < 0) throw new Error('Enter a valid ' + key + ' number.');
            body[key] = value;
          }
          if (!date.wrap.hidden) {
            if (!date.inp.value) throw new Error('Choose an air date for this episode.');
            body.air_date = date.inp.value;
          }
          return body;
        }
        usenetPreview(pane, setStatus, 'sorting', [name, kind, root, template, title, year, season, episode, date, ext], request, result => {
          if (!result.safe || !result.resolved_path) throw new Error('The server could not verify this file path.');
          const summary = el('div', 'stack g-6');
          summary.append(el('strong', 'fs-sm', 'Proposed file path'), el('code', 'mono fs-sm sensitive-text', result.resolved_path));
          return summary;
        });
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
    ['files', 'Edit file details'],
    ['parse', 'Check release names'],
    ['filters', 'Saved filters'],
  ];
  workflowTabs(container, tabs, dataset, setStatus, async (active, pane, setStatus) => {
    if (active === 'files') {
      pane.append(el('div', 'banner info', 'Only the details saved in Monarr change. Your files keep their names and locations.'));

      const [libData, qDefData] = await Promise.all([
        api('/api/v1/library?limit=200'),
        api('/api/v1/profiles/quality-definitions').catch(() => []),
      ]);
      let allItems = Array.isArray(libData?.items) ? libData.items : (Array.isArray(libData) ? libData : []);
      const qDefs = Array.isArray(qDefData) ? qDefData : (Array.isArray(qDefData?.items) ? qDefData.items : []);
      const qualityNames = qDefs.map(q => String(q?.title || q?.name || q?.quality?.name || '').trim()).filter(Boolean);
      const qDlId = 'monarr-wf-media-qualities';
      pane.append(makeDatalist(qDlId, qualityNames));

      const domain = inputField('Media type', {
        name: 'media_domain',
        select: true,
        options: [['', 'All types'], ['tv', 'TV'], ['movie', 'Movies'], ['music', 'Music']],
        value: '',
      });
      const query = inputField('Find a library title', {name: 'media_filter', cls: 'input-sm sensitive-text', placeholder: 'Search the entire library'});
      let queryVersion = 0;
      async function searchLibrary() {
        const text = query.inp.value.trim();
        const version = ++queryVersion;
        setStatus('info', 'Looking for titles…');
        try {
          const data = await api('/api/v1/library?limit=200' + (text ? '&q=' + enc(text) : ''));
          if (version !== queryVersion || !pane.isConnected) return;
          allItems = Array.isArray(data.items) ? data.items : Array.isArray(data) ? data : [];
          itemSelect.inp.value = '';
          populateItems();
          await fetchFiles();
        } catch (err) {
          if (version === queryVersion) setStatus('danger', err.message);
        }
      }
      const search = btn('btn sm','Search library',searchLibrary);
      query.inp.addEventListener('input', () => { queryVersion++; });
      query.inp.addEventListener('keydown', e => {
        if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); search.click(); }
      });
      const itemSelect = inputField('Library title', {name: 'media_item_select', select: true, options: [['', 'Select a library item…']]});
      const filesOut = el('div', 'stack g-8');
      const resultOut = el('div', 'stack g-6');

      const qualityInp = inputField('Quality (optional)', {name: 'file_quality', list: qDlId, placeholder: 'WEBDL-2160p'});
      const langInp = inputField('Languages, separated by commas', {name: 'file_languages', placeholder: 'English'});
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
        const prev = itemSelect.inp.value || (filesVersion === 0 ? String(dataset.itemId || '') : '');
        itemSelect.inp.disabled = opts.length === 1;
        setSelectOptions(itemSelect.inp, opts);
        if (prev && filtered.some(it => String(it.id) === prev)) {
          itemSelect.inp.value = prev;
        }
      }

      function syncEdits() {
        editBox.hidden = !selectedFileIds.size;
        selectionLabel.textContent = selectedFileIds.size === 1
          ? 'Editing one file. Empty fields stay unchanged.'
          : 'Editing ' + selectedFileIds.size + ' files. Empty fields stay unchanged.';
        expert.sync();
      }
      async function fetchFiles() {
        const id = itemSelect.inp.value.trim();
        filesOut.replaceChildren();
        selectedFileIds.clear();
        const version = ++filesVersion;
        resultOut.replaceChildren();
        for (const field of editFields) field.inp.value = '';
        reload.hidden = !id;
        syncEdits();
        if (!id) {
          setStatus('info', itemSelect.inp.disabled
            ? 'No matching movies, series or music. Try another title or media type.'
            : 'Choose a library title to see its files.');
          return;
        }
        try {
          setStatus('info', 'Loading files for ' + id + '…');
          const qs = domain.inp.value ? '?domain=' + enc(domain.inp.value) : '';
          const data = await api('/api/v1/library/' + enc(id) + '/files' + qs);
          const files = [data?.files, data?.items, data].find(Array.isArray);
          if (!files) throw new Error('The server did not return a file list.');
          if (version !== filesVersion || !pane.isConnected) return;
          setStatus('info', files.length ? 'Select the files whose details you want to change.' : '');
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
            syncEdits();
          });
          filesOut.append(selectAllCb.wrap);

          for (const f of files) {
            const fid = Number(f.id ?? f.file_id ?? f.compat_id);
            const row = el('div', 'row spread wrap g-8');
            const quality = [f.quality?.quality?.name, f.quality?.name, f.quality, f.quality_label]
              .find(value => typeof value === 'string' && value.trim());
            const cb = checkboxField(
              (String(f.relativePath || f.relative_path || f.path || f.name || '').split(/[\\\\/]/).pop() || '#' + fid) + ' · ' + (quality || 'unknown') + ' · ' + (f.releaseGroup || f.release_group || '-'),
              false,
              'file_select_' + fid,
            );
            cb.wrap.classList.toggle('sensitive-text', true);
            cb.inp.addEventListener('change', () => {
              if (cb.inp.checked) selectedFileIds.add(fid);
              else selectedFileIds.delete(fid);
              selectAllCb.inp.checked = selectedFileIds.size === files.length;
              selectAllCb.inp.indeterminate = selectedFileIds.size > 0 && selectedFileIds.size < files.length;
              syncEdits();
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
          return err;
        }
      }

      const applyEditBtn = btn('btn sm primary', 'Save file details', () => expert.submit());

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
        if (version !== filesVersion || !pane.isConnected || selectedFileIds.size !== updates.length
          || updates.some(row => !selectedFileIds.has(row.id))) {
          throw new Error('Your selection changed. Review the selected files again.');
        }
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
        const error = await fetchFiles();
        if (version + 1 !== filesVersion || !pane.isConnected) return;
        resultOut.replaceChildren(preJson(res));
        const saved = 'Saved details for ' + updates.length + (updates.length === 1 ? ' file.' : ' files.');
        setStatus(error ? 'warn' : 'ok', error
          ? saved + ' Could not refresh the list. Choose Reload files to try again. ' + error.message
          : saved);
      }

      domain.inp.addEventListener('change', () => {
        populateItems();
        fetchFiles();
      });
      itemSelect.inp.addEventListener('change', fetchFiles);

      const searchRow = el('div', 'row wrap g-8');
      searchRow.append(query.wrap, search);
      const pickerRow = el('div', 'row wrap g-8');
      const reload = btn('btn sm', 'Reload files', fetchFiles);
      pickerRow.append(domain.wrap, itemSelect.wrap, reload);
      const editBox = el('div', 'stack g-8');
      const selectionLabel = el('strong');
      const editRow = el('div', 'row wrap g-8');
      const editFields = [qualityInp, langInp, groupInp, editionInp, sceneInp];
      editRow.append(...editFields.map(field => field.wrap), applyEditBtn);
      const expert = draftEditor('Submit Raw Bulk File Edit JSON', fileDraft, saveFiles, setStatus, editFields);
      editBox.append(selectionLabel, editRow, expert.details);
      pane.append(searchRow, pickerRow, filesOut, editBox, resultOut);
      populateItems();
      if (!allItems.length) {
        searchRow.hidden = pickerRow.hidden = editBox.hidden = true;
        pane.append(destination('/library/all', 'Open library to add a title'));
        setStatus('info', 'Add movies, series or music to the library to edit file details.');
      } else {
        await fetchFiles();
      }
    } else if (active === 'parse') {
      const row = el('div', 'row wrap g-8');
      const title = inputField('Release name', {
        name: 'parse_title', cls: 'input-sm sensitive-text',
        placeholder: 'Severance.S02E01.2160p.WEB-DL',
      });
      const out = el('div', 'stack g-6 sensitive-text');
      const hint = 'Preview what Monarr recognizes in a filename. Nothing is saved.';
      let version = 0;
      const check = btn('btn sm primary', 'Check name', async () => {
        const raw = title.inp.value.trim();
        const current = ++version;
        out.replaceChildren();
        if (!raw || /[\x00-\x1f\x7f-\x9f]/.test(raw) || new TextEncoder().encode(raw).length > 1024) {
          return setStatus('danger', 'Enter one release name up to 1,024 bytes.');
        }
        setStatus('info', 'Checking name…');
        try {
          const res = await api('/api/v1/library/parse', {method: 'POST', body: {title: raw}});
          if (current !== version) return;
          const p = res.parsed;
          const episodes = p.episodes?.join(', ') || p.episode;
          const parts = [res.title, p.year, p.season != null && 'Season ' + p.season,
            episodes && 'Episode ' + episodes].filter(Boolean);
          out.append(el('strong', '', parts.join(' · ') || 'Unknown title'),
            el('div', '', 'Quality · ' + (res.quality === 'Unknown-Unknown' ? 'Unknown' : res.quality)),
            el('div', '', 'Languages · ' + (res.languages.join(', ').replace(/_/g, ' ') || 'Unknown')),
            el('div', '', 'Formats · ' + (res.custom_formats.join(', ') || 'None detected')),
            preJson(res));
          setStatus('info', hint);
        } catch (err) {
          if (current === version) setStatus('danger', err.message);
        }
      });
      title.inp.addEventListener('input', () => {
        version++;
        out.replaceChildren();
        setStatus('info', hint);
      });
      title.inp.addEventListener('keydown', e => { if (e.key === 'Enter') check.click(); });
      row.append(title.wrap, check);
      pane.append(row, out);
      setStatus('info', hint);
    } else if (active === 'filters') {
      const domain = inputField('Save for', {
        name: 'filter_domain', select: true, value: 'tv',
        options: [['tv', 'TV'], ['movie', 'Movies'], ['music', 'Music'], ['indexers', 'Search sources']],
      });
      const labelInp = inputField('Filter name', {name: 'filter_label'});
      const condField = inputField('Field', {name: 'cond_field', placeholder: 'title'});
      const operators = {equal: 'Equals', notEqual: 'Does not equal', contains: 'Contains', greaterThan: 'Greater than', lessThan: 'Less than'};
      const condOp = inputField('Comparison', {
        name: 'cond_op', select: true, options: Object.entries(operators), value: 'equal',
      });
      const condVal = inputField('Value', {name: 'cond_value'});
      const conditions = [];
      const condListEl = el('div', 'stack g-6');
      const listEl = el('div', 'ops-scroll-list');
      const saveBtn = btn('btn sm primary', 'Save filter', () => expert.submit());
      const reset = btn('btn sm ghost', 'Start over', () => resetFilter());
      const example = btn('btn sm', '', () => {
        conditions.push({key: sources() ? 'enabled' : 'monitored', type: 'equal', value: true});
        renderConditions();
      });
      const sources = () => domain.inp.value === 'indexers';
      let editingFilter;
      let filterVersion = 0;

      function renderConditions() {
        expert.changed();
        condListEl.replaceChildren();
        if (!conditions.length) {
          example.textContent = sources() ? 'Use enabled sources only' : 'Use monitored items only';
          condListEl.append(example);
        }
        conditions.forEach((c, idx) => {
          const r = el('div', 'row spread g-8');
          r.append(el('span', 'fs-sm sensitive-text', [c?.key, operators[c?.type] || c?.type || 'Equals', c?.value].join(' ')));
          r.append(btn('btn xs danger', 'Remove', () => {
            conditions.splice(idx, 1);
            renderConditions();
          }));
          condListEl.append(r);
        });
      }

      function resetFilter(f) {
        editingFilter = f;
        labelInp.inp.value = f?.label || f?.name || '';
        condField.inp.value = condVal.inp.value = '';
        condField.inp.placeholder = sources() ? 'name' : 'title';
        condOp.inp.value = 'equal';
        conditions.length = 0;
        if (Array.isArray(f?.filters)) conditions.push(...f.filters);
        saveBtn.textContent = f ? 'Update filter' : 'Save filter';
        expert.sync();
        renderConditions();
      }

      async function saveFilter(body) {
        if (condField.inp.value.trim() || condVal.inp.value.trim()) throw new Error('Add or clear the pending condition first.');
        if (typeof body.label !== 'string' || !body.label.trim() || !Array.isArray(body.filters) || !body.filters.length
          || body.filters.some(c => !c?.key || c.value == null)) {
          throw new Error('Name the filter and add a condition.');
        }
        if (!sources() && ([...body.label.trim()].length > 128 || body.filters.length > 64 || new TextEncoder().encode(JSON.stringify(body)).length > 16384)) {
          throw new Error('Use up to 128 characters for the name, 64 conditions and 16 KB in total.');
        }
        const version = filterVersion;
        const target = editingFilter;
        const url = '/api/v1/filters' + (target ? '/' + enc(target.id) : '') + '?domain=' + enc(domain.inp.value);
        pane.inert = true;
        try {
          await api(url, {method: target ? 'PUT' : 'POST', body});
          if (version !== filterVersion || !pane.isConnected) return;
          resetFilter();
          await reloadFilters('Filter saved. ');
        } finally { pane.inert = false; }
      }

      async function reloadFilters(message = '') {
        const version = ++filterVersion;
        const kind = domain.inp.value;
        listEl.replaceChildren();
        try {
          const arr = await api('/api/v1/filters?domain=' + enc(kind));
          if (version !== filterVersion) return;
          setStatus('info', message + arr.length + ' of 64 filters saved. Saving does not apply a filter.');
          if (!arr.length) listEl.append(el('div', 'field-hint', 'No saved filters here yet.'));
          for (const f of arr) {
            const r = el('div', 'row spread g-8');
            r.append(el('span', 'fs-sm sensitive-text', f.label || f.name || 'Filter #' + f.id),
              btn('btn xs', 'Edit', () => { resetFilter(f); labelInp.inp.focus(); }),
              armBtn('btn xs danger', 'Delete', 'Confirm delete', async () => {
                try {
                  await api('/api/v1/filters/' + enc(f.id) + '?domain=' + enc(kind), {method: 'DELETE'});
                  if (version !== filterVersion) return;
                  if (editingFilter?.id === f.id) resetFilter();
                  await reloadFilters('Filter deleted. ');
                } catch (err) {
                  if (version === filterVersion) setStatus('danger', err.message);
                }
              }));
            listEl.append(r);
          }
        } catch (err) {
          if (version === filterVersion) {
            setStatus('danger', message + err.message);
            listEl.append(btn('btn sm', 'Try again', () => reloadFilters()));
          }
        }
      }

      domain.inp.addEventListener('change', () => {
        resetFilter();
        reloadFilters();
      });
      const topRow = el('div', 'row wrap g-8');
      topRow.append(domain.wrap, labelInp.wrap);
      const condRow = el('div', 'row wrap g-8');
      condRow.append(condField.wrap, condOp.wrap, condVal.wrap,
        btn('btn sm', 'Add condition', () => {
          const key = condField.inp.value.trim();
          const value = condVal.inp.value.trim();
          if (!key || !value) return setStatus('danger', 'Enter both field and value.');
          conditions.push({key, type: condOp.inp.value, value});
          condField.inp.value = condVal.inp.value = '';
          renderConditions();
        }));
      const expert = draftEditor('Save filter JSON',
        () => ({...editingFilter, label: labelInp.inp.value.trim(), filters: conditions.slice()}),
        saveFilter, setStatus, [labelInp]);
      const actions = el('div', 'row wrap g-8');
      actions.append(saveBtn, reset);
      pane.append(topRow, condRow, condListEl, actions, expert.details, listEl);
      resetFilter();
      await reloadFilters();
    }
  });
}

function renderMusicWorkflow(container, setStatus) {
  const tabs = [['albums', 'Albums'], ['tags', 'Preview tags'], ['history', 'History']];
  let page = 1;
  workflowTabs(container, tabs, {}, setStatus, async (active, pane, setStatus, reload) => {
    if (active !== 'history') page = 1;
    const list = el('div', 'ops-scroll-list sensitive-text');
    const words = s => s.replace(/[A-Z]/g, ' $&').toLowerCase();
    function show(rows, render) {
      let offset = 0;
      const more = btn('btn sm', 'Show more', add);
      function add() {
        for (const item of rows.slice(offset, offset + 50)) list.append(render(item));
        offset += 50;
        more.hidden = offset >= rows.length;
      }
      pane.append(list, more);
      add();
    }
    if (active === 'albums') {
      const [{artists}, {albums}] = await Promise.all([
        api('/api/v1/music/artists'), api('/api/v1/music/albums'),
      ]);
      const byId = new Map(artists.map(a => [a.id, a]));
      setStatus('info', albums.length ? 'Monitoring helps find missing tracks. Changes save immediately and leave files in place.'
        : 'No albums yet. Add music to your library, then refresh.');
      pane.append(btn('btn sm', 'Refresh albums', reload));
      show(albums, alb => {
        const row = el('div', 'row spread g-8');
        const artist = byId.get(alb.artistId);
        const name = [artist?.artistName, alb.title].filter(Boolean).join(' · ');
        const label = el('span', 'fs-sm');
        const toggle = btn('btn xs', '', async () => {
          try {
            const result = await api('/api/v1/music/albums/monitor', {
              method: 'POST', body: {album_ids: [String(alb.id)], monitored: !alb.monitored},
            });
            if (result.updated !== 1 || result.monitored !== !alb.monitored) throw new Error('Refresh albums to check the change.');
            alb.monitored = result.monitored;
            sync();
            setStatus('ok', label.textContent);
          } catch (err) { setStatus('danger', err.message); }
        });
        function sync() {
          label.textContent = name + (alb.monitored ? ' · Monitored' : ' · Unmonitored')
            + (alb.monitored && artist?.monitored === false ? ' · Artist monitoring is off' : '');
          toggle.textContent = alb.monitored ? 'Stop monitoring' : 'Monitor';
          toggle.setAttribute('aria-label', toggle.textContent + ' ' + name);
        }
        sync();
        row.append(label);
        if (alb.id) row.append(toggle);
        return row;
      });
      return;
    }
    if (active === 'history') {
      const res = await api('/api/v1/music/history?page=' + page + '&page_size=50');
      if (!pane.isConnected) return;
      const rows = res.records;
      setStatus('info', rows.length ? res.totalRecords + ' music events · Page ' + page : 'No music activity yet.');
      show(rows, r => el('div', 'fs-sm', [
        new Date(r.date).toLocaleString(), r.eventType === 'grabbed' ? 'Download requested' : words(r.eventType),
        r.artist?.artistName, r.track?.title || r.album?.title || r.sourceTitle,
      ].filter(Boolean).join(' · ')));
      if (page > 1) pane.append(btn('btn sm', 'Newer events', () => { page--; reload(); }));
      if (page * 50 < res.totalRecords) pane.append(btn('btn sm', 'Older events', () => { page++; reload(); }));
      pane.append(preJson(res));
      return;
    }
    const res = await api('/api/v1/music/retag-preview');
    if (!pane.isConnected) return;
    const suggestions = res.items.filter(r => r.changes.length);
    setStatus('info', suggestions.length ? 'Suggestions from library details and filenames. No file tags were read or changed.'
      : res.items.length ? 'No tag suggestions.' : 'Add music files to preview tags.');
    show(suggestions, r => {
      const row = el('div', 'stack g-2');
      row.append(el('strong', '', r.path.split(/[\\/]/).pop()));
      for (const c of r.changes) row.append(el('span', 'fs-sm', words(c.field) + ' · ' + c.newValue));
      return row;
    });
    pane.append(preJson(res));
  });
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
  const snapPath = inputField('Backup path on the Monarr server', {
    name: 'offline_snapshot_path', cls: 'input-sm sensitive-text', placeholder: '/backups/readarr.db',
  });
  const sourceInst = inputField('Source name (optional)', {
    name: 'offline_source_instance', cls: 'input-sm sensitive-text', placeholder: 'Uses the app name',
  });
  const controls = [mode, appSel, snapPath, sourceInst];
  const out = el('div', 'stack g-6');
  const review = el('div', 'stack g-8');
  const preview = btn('btn sm primary', 'Preview backup', () => run(false));
  const save = btn('btn sm', 'Save to review catalog', () => run(true));
  review.append(el('p', 'field-hint', 'This saves a copy of the records in a separate catalog for review. Your library and files stay unchanged.'), save);
  let approved, pending = false;
  const source = () => ({
    app: appSel.inp.value,
    snapshot_path: snapPath.inp.value.trim(),
    source_instance: sourceInst.inp.value.trim() || appSel.inp.value,
  });
  function reset() {
    approved = null;
    review.hidden = true;
    out.replaceChildren();
    setStatus('info', 'Choose a SQLite backup copy. Close the original app before copying its database.');
  }
  for (const {inp} of controls) {
    inp.addEventListener('change', reset);
    inp.addEventListener('input', reset);
  }
  async function run(stage) {
    if (pending) return;
    const body = source();
    const group = mode.inp.value;
    if (!body.snapshot_path) {
      setStatus('danger', 'Enter the full path of the backup copy on the server.');
      snapPath.inp.focus();
      return;
    }
    const context = JSON.stringify([group, body]);
    if (stage && (!approved || approved.context !== context)) {
      reset();
      setStatus('danger', 'The backup settings changed. Preview them again before saving.');
      return;
    }
    if (stage) body.reviewed_preview_digest = approved.digest;
    body.stage_shadow = body.stage = stage;
    pending = true;
    for (const {inp} of controls) inp.disabled = true;
    approved = null;
    review.hidden = true;
    out.replaceChildren();
    try {
      setStatus('info', stage ? 'Saving records for review…' : 'Reading the backup…');
      const result = await api('/api/v1/transition/import/' + group, {method: 'POST', body});
      if (!container.isConnected || JSON.stringify([mode.inp.value, source()]) !== context) return;
      if (result.staged !== stage || result.files_moved !== 0) {
        throw new Error('Monarr could not confirm the result. Check the server before trying again.');
      }
      if (stage) {
        const counts = result.shadow_outcome || {};
        const count = counts.inserted_editions ?? counts.inserted_entries;
        const held = Number(counts.conflicts_held || 0);
        const unchanged = counts.unchanged_editions ?? counts.unchanged_entries;
        out.append(el('strong', '', 'Saved in the review catalog'),
          el('p', 'field-hint', [count != null && count + ' new', unchanged != null && unchanged + ' unchanged',
            held > 0 && held + ' conflicts held for review'].filter(Boolean).join(' · ')), preJson(result));
        setStatus(held ? 'warn' : 'ok', 'Records staged for review. No files moved.');
        return;
      }
      const data = result.preview;
      if (!data || data.status !== 'ok') {
        out.append(preJson(result));
        throw new Error(data?.reason || 'This backup could not be read. Check the source app and file.');
      }
      const count = data.entry_count ?? data.entries?.length;
      const skipped = Number(data.skipped_rows || 0);
      const duplicates = Number(data.duplicate_keys || 0);
      const truncated = data.truncated || result.extracted?.truncated;
      out.append(el('strong', '', (count ?? 0) + (group === 'books' ? ' book editions' : ' comic entries') + ' found'));
      if (skipped || duplicates) out.append(el('div', 'field-hint', skipped + ' skipped · ' + duplicates + ' duplicates'));
      if (truncated) out.append(el('div', 'banner warn', 'Only part of this backup is shown. Only the previewed records can be saved.'));
      const sample = (data.entries || []).slice(0, 5).map(row => row.edition_title || row.work_title || row.title || row.run_title).filter(Boolean);
      if (sample.length) out.append(el('div', 'field-hint sensitive-text', sample.join(' · ')));
      out.append(preJson(result));
      if (count > 0 && result.preview_digest) {
        approved = {context, digest: result.preview_digest};
        review.hidden = false;
        setStatus('ok', 'Preview only. No records saved or files moved.');
      } else {
        setStatus('info', count > 0 ? 'The server must support preview checks before saving.' : 'No records to save. Check the backup and source app.');
      }
    } catch (err) {
      setStatus('danger', err.message);
    } finally {
      pending = false;
      for (const {inp} of controls) inp.disabled = false;
    }
  }
  const runRow = el('div', 'row wrap g-8');
  runRow.append(mode.wrap, appSel.wrap, snapPath.wrap, sourceInst.wrap, preview);
  reset();

  // Structured Books Variant Evaluator (ReadingVariantTarget vs ReadingVariantCandidate)
  const variantBox = el('details', 'wf-manual stack g-8');
  variantBox.append(el('summary', '', 'Compare two book editions'),
    el('p', 'field-hint', 'Check if an ebook or audiobook matches what you wanted. This comparison is separate from the backup and makes no changes.'));
  mode.inp.addEventListener('change', () => { variantBox.hidden = mode.inp.value !== 'books'; });

  const workId = inputField('Book name or ID', {name: 'var_work_id', placeholder: 'The same work for both editions'});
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
  let comparison = 0;
  function showComparison(result, version) {
    if (version !== comparison) return;
    const headline = result.matched === true ? 'The edition matches' : result.matched === false ? 'Different edition' : 'Comparison result';
    const reasons = (result.reasons || []).map(text => String(text).replace(/_/g, ' '));
    variantOut.replaceChildren(el('strong', '', headline), el('div', 'field-hint', reasons.join(' · ')), preJson(result));
    setStatus('info', headline + (reasons.length ? ' · ' + reasons.join(' · ') : ''));
  }
  variantBox.addEventListener('input', () => {
    if (variantOut.children.length) setStatus('info', 'Compare again to check these changes.');
    comparison++;
    variantOut.replaceChildren();
  });
  const evalBtn = btn('btn sm primary', 'Compare editions', async () => {
    const version = ++comparison;
    const wid = workId.inp.value.trim();
    if (!wid) {
      setStatus('danger', 'Enter a book name or ID for the comparison.');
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
      showComparison(res, version);
    } catch (err) {
      setStatus('danger', err.message);
    }
  });

  const targetRow = el('div', 'row wrap g-8');
  const wantedIds = el('details', 'wf-manual');
  wantedIds.append(el('summary', '', 'Match by identifier or number of parts'), tEdition.wrap, tIsbn.wrap, tAsin.wrap, tParts.wrap);
  targetRow.append(workId.wrap, tMedium.wrap, tLang.wrap, tNarrator.wrap, tAbridge.wrap, wantedIds);
  const candRow = el('div', 'row wrap g-8');
  const foundIds = el('details', 'wf-manual');
  foundIds.append(el('summary', '', 'Edition identifiers and number of parts'), cEdition.wrap, cIsbn.wrap, cAsin.wrap, cParts.wrap);
  candRow.append(cMedium.wrap, cLang.wrap, cNarrator.wrap, cAbridge.wrap, foundIds, cSample.wrap, evalBtn);

  const expert = expertJsonDetails(
    {mode: 'match', target: {work_id: 'work-1', medium: 'ebook', language: 'en'}, candidate: {work_id: 'work-1', medium: 'ebook', language: 'en', abridgement: 'unabridged', is_sample: false}},
    'Evaluate Raw Variant JSON',
    async inp => {
      try {
        const version = ++comparison;
        const body = parseJsonInput(inp.value, {});
        const res = await api('/api/v1/books/variants/evaluate', {method: 'POST', body});
        showComparison(res, version);
      } catch (err) {
        setStatus('danger', err.message);
      }
    },
  );

  variantBox.append(el('strong', '', 'Edition you want'), targetRow,
    el('strong', '', 'Edition you found'), candRow, variantOut, expert.details);
  container.append(runRow, out, review, variantBox);
}

// Scope prior results to the current authenticated shell, never to storage.
const indexerChecks = new WeakMap();

function renderIndexersWorkflow(container, setStatus) {
  const list = el('div', 'ops-scroll-list');
  const shell = document.querySelector('.app-shell') || container;
  const checks = indexerChecks.get(shell) || {};
  indexerChecks.set(shell, checks);

  async function runTestAll() {
    checks.rows = null;
    list.replaceChildren();
    setStatus('info', 'Checking enabled sources…');
    try {
      checks.pending ||= api('/api/v1/indexers/test-all', {method: 'POST', body: {}});
      const {results} = await checks.pending;
      if (!Array.isArray(results)) throw new Error('No results returned. Try again.');
      checks.rows = results;
      showResults('');
    } catch (err) {
      setStatus('danger', err.message);
    } finally {
      checks.pending = null;
    }
  }

  function showResults(prefix) {
    const rows = checks.rows;
    const failed = rows.filter(r => !r.ok).length;
    setStatus(failed ? 'danger' : rows.length ? 'ok' : 'info', prefix + (!rows.length
      ? 'Enable a search source in Settings to check it.'
      : failed ? failed + ' of ' + rows.length + ' checks failed. Review these sources in Settings.'
      : 'All ' + rows.length + ' checks passed.'));
    for (const r of rows.slice().sort((a, b) => a.ok - b.ok)) {
      const row = el('div', 'row spread g-8');
      row.append(
        el('span', 'fs-sm sensitive-text', (r.name || r.id) + (r.error ? ' — ' + r.error : '')),
        el('span', r.ok ? 'badge ok' : 'badge danger', r.ok ? 'Passed' : 'Failed'),
      );
      list.append(row);
    }
  }

  const run = btn('btn sm primary', 'Check enabled sources', runTestAll);
  container.append(run, list, destination('/settings/indexers', 'Manage search sources'));
  if (checks.pending) {
    run.disabled = true;
    runTestAll().finally(() => { run.disabled = false; });
  } else if (checks.rows) showResults('Last check in this session. ');
  else setStatus('info', 'This contacts each enabled search source. Disabled sources are skipped.');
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
  closeTopBtn.setAttribute('aria-label', 'Close ' + meta.title);
  head.append(titleWrap, closeTopBtn);

  const body = el('div', 'modal-body');
  const statusBanner = el('div', 'banner info sensitive-text', 'Loading…');
  statusBanner.setAttribute('role', 'status');
  statusBanner.setAttribute('aria-live', 'polite');

  function setStatus(tone, msg) {
    if (!dialog.isConnected) return;
    statusBanner.className = 'banner sensitive-text ' + tone;
    statusBanner.textContent = String(msg);
    statusBanner.hidden = !msg;
    if (tone === 'danger') statusBanner.scrollIntoView?.({block: 'nearest'});
  }

  const content = el('div', 'stack g-8');
  body.append(statusBanner, content);

  dialog.append(head, body);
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
  dialog.onclose = closeDialog;

  closeTopBtn.addEventListener('click', closeDialog);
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
