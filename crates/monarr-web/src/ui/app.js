(() => {
  'use strict';

  const TOKEN_KEY = 'monarr_token';
  const LEGACY_TOKEN_KEY = 'monarr_bearer';
  const TAB_TITLES = {
    overview: 'Overview',
    tv: 'TV Shows',
    movies: 'Movies & Collections',
    calendar: 'Release Calendar',
    horizon: 'Horizon Release Radar',
    wanted: 'Wanted & Activity',
    transfers: 'Transfers',
    indexers: 'Indexers & Scorer Lab',
    guardian: 'HnR Guardian',
    automation: 'Automation & Ops',
    rules: 'Rules & Naming',
    modules: 'Modules & *arr Port',
    config: 'Config & MCP',
  };

  const CAL_PREFS_KEY = 'monarr_cal_prefs';

  function localTodayKey() {
    const d = new Date();
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
  }

  function loadCalendarPrefs() {
    try {
      const raw = localStorage.getItem(CAL_PREFS_KEY);
      if (!raw) return {};
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === 'object' ? parsed : {};
    } catch (_) {
      return {};
    }
  }

  function saveCalendarPrefs() {
    try {
      localStorage.setItem(CAL_PREFS_KEY, JSON.stringify({
        view: state.calendar.view,
        weekStart: state.calendar.weekStart,
        includeUnmonitored: state.calendar.includeUnmonitored,
      }));
    } catch (_) {}
  }

  const savedCalPrefs = loadCalendarPrefs();
  const initialToday = localTodayKey();

  const state = {
    activeTab: 'overview',
    unlocked: false,
    mutationsLocked: false,
    ws: null,
    wsRetryMs: 1500,
    events: [],
    overview: { modules: [], filter: 'all', paused: false, pending: [], hydrated: false, wsState: 'connecting' },
    tv: { q: '', monitored: '', offset: 0, limit: 48, total: 0, view: 'grid' },
    movies: { sub: 'movies', q: '', status: '', offset: 0, limit: 48, total: 0, view: 'grid', collections: null },
    wanted: { sub: 'missing', stage: '', q: '', kind: '', offset: 0, limit: 50, total: 0 },
    calendar: {
      view: ['month', 'week', 'agenda', 'forecast'].includes(savedCalPrefs.view) ? savedCalPrefs.view : 'month',
      weekStart: savedCalPrefs.weekStart === 0 ? 0 : 1,
      anchorDate: initialToday,
      selectedDate: initialToday,
      statusFilter: 'all',
      kind: '',
      milestone: '',
      q: '',
      includeUnmonitored: Boolean(savedCalPrefs.includeUnmonitored),
      items: [],
      loadedRange: null,
    },
    horizon: {
      sub: 'premieres',
      month: new Date().toISOString().slice(0, 7),
      kind: '',
      milestone: '',
      network: '',
      genre: '',
      sort: 'date',
      inLibrary: false,
      hideInLibrary: false,
      q: '',
    },
    transfers: { q: '', state: '', offset: 0, limit: 50, total: 0 },
    guardian: { entries: [], summary: null, filter: 'all', offset: 0, limit: 50 },
    rules: { kind: 'tv', cfs: [] },
    modules: { list: [], eco: null, arch: 'all' },
    drawer: { kind: null, itemId: null, sub: 'main', data: null },
    isearch: { itemId: null, report: null, filter: 'all' },
    cmd: { items: [], sel: 0 },
  };

  const timers = {};

  function el(tag, props, ...children) {
    const node = document.createElement(tag);
    if (props) {
      for (const [k, v] of Object.entries(props)) {
        if (v == null) continue;
        if (k === 'class') node.className = v;
        else if (k === 'text') node.textContent = String(v);
        else if (k === 'title' || k === 'id' || k === 'type' || k === 'placeholder' || k === 'value') {
          node[k] = v;
        } else if (k.startsWith('on') && typeof v === 'function') {
          node.addEventListener(k.slice(2).toLowerCase(), v);
        } else if (k === 'style' && typeof v === 'string') {
          node.style.cssText = v;
        } else if (k === 'disabled' || k === 'checked' || k === 'open') {
          node[k] = Boolean(v);
        } else {
          node.setAttribute(k, String(v));
        }
      }
    }
    for (const c of children) {
      if (c == null || c === false) continue;
      node.appendChild(typeof c === 'string' || typeof c === 'number' ? document.createTextNode(String(c)) : c);
    }
    return node;
  }

  function pill(text, tone = 'muted') {
    return el('span', { class: 'pill ' + tone, text });
  }

  function toast(msg, tone = 'info') {
    const stack = document.getElementById('toast-stack');
    const item = el('div', { class: 'toast ' + tone, text: msg });
    stack.appendChild(item);
    setTimeout(() => item.remove(), 4200);
  }

  function fmtBytes(bytes) {
    if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes <= 0) return '-';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let idx = 0;
    let val = bytes;
    while (val >= 1024 && idx < units.length - 1) {
      val /= 1024;
      idx++;
    }
    return (idx >= 2 ? val.toFixed(1) : Math.round(val)) + ' ' + units[idx];
  }

  function fmtDate(iso) {
    if (!iso) return '-';
    return String(iso).slice(0, 10);
  }

  function fmtLocalTime(iso) {
    if (!iso) return '--:--:--';
    const dt = new Date(iso);
    if (Number.isNaN(dt.getTime())) return String(iso).slice(11, 19) || '--:--:--';
    return dt.toLocaleTimeString([], { hour12: false });
  }

  const SLUG_LABELS = {
    planned_copy_on_write: 'Copy-on-write required (hardlink/HnR)',
    blocked_hardlink_or_hnr: 'Blocked by hardlink / HnR lock',
    planned_in_place_dry_run: 'In-place plan (dry-run)',
    queued_in_place: 'Queued for in-place transcode',
    copy_on_write_required: 'Copy-on-write required',
    safe_in_place: 'Safe for in-place transcode',
  };

  function humanizeSlug(s) {
    if (!s) return '';
    const key = String(s).trim();
    if (SLUG_LABELS[key]) return SLUG_LABELS[key];
    return /^[a-z0-9_]+$/.test(key) ? key.replace(/_/g, ' ') : key;
  }

  function fmtRelative(iso) {
    if (!iso) return 'TBA';
    const ms = Date.parse(iso);
    if (!Number.isFinite(ms)) return 'TBA';
    const days = Math.round((ms - Date.now()) / 86400000);
    if (days === 0) return 'Today';
    if (days > 0) {
      if (days < 30) return `in ${days}d`;
      if (days < 365) return `in ${Math.round(days / 30)}mo`;
      return `in ${(days / 365).toFixed(1).replace(/\.0$/, '')}y`;
    }
    const ago = Math.abs(days);
    if (ago < 30) return `${ago}d ago`;
    if (ago < 365) return `${Math.round(ago / 30)}mo ago`;
    return `${(ago / 365).toFixed(1).replace(/\.0$/, '')}y ago`;
  }

  function availabilityBadge(availState, opts) {
    switch (availState) {
      case 'on_disk':
        return pill('On Disk', 'ok');
      case 'missing_released':
        return pill('Released · Missing', 'warn');
      case 'in_cinemas':
        return pill('In Cinemas', 'violet');
      case 'upcoming':
        return pill(opts?.countdown ? `Upcoming · ${opts.countdown}` : 'Upcoming', 'info');
      case 'tba':
        return pill('TBA · Unscheduled', 'muted');
      case 'unmonitored':
        return pill('Unmonitored', 'muted');
      default:
        return pill(availState || 'Unknown', 'muted');
    }
  }

  function bannerGradient(seedText) {
    let h = 2166136261;
    for (let i = 0; i < seedText.length; i++) {
      h ^= seedText.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    const hue1 = Math.abs(h) % 360;
    const hue2 = (hue1 + 42) % 360;
    return `linear-gradient(135deg, hsla(${hue1}, 55%, 24%, 0.92), hsla(${hue2}, 48%, 14%, 0.96)), radial-gradient(circle at 85% 20%, hsla(${hue2}, 70%, 42%, 0.25), transparent 60%)`;
  }

  function getStoredToken() {
    return (
      localStorage.getItem(TOKEN_KEY) ||
      sessionStorage.getItem(TOKEN_KEY) ||
      localStorage.getItem(LEGACY_TOKEN_KEY) ||
      sessionStorage.getItem(LEGACY_TOKEN_KEY) ||
      ''
    );
  }

  function setStoredToken(tok, remember) {
    localStorage.removeItem(TOKEN_KEY);
    localStorage.removeItem(LEGACY_TOKEN_KEY);
    sessionStorage.removeItem(TOKEN_KEY);
    sessionStorage.removeItem(LEGACY_TOKEN_KEY);
    if (!tok) return;
    if (remember) {
      localStorage.setItem(TOKEN_KEY, tok);
      localStorage.setItem(LEGACY_TOKEN_KEY, tok);
    } else {
      sessionStorage.setItem(TOKEN_KEY, tok);
      sessionStorage.setItem(LEGACY_TOKEN_KEY, tok);
    }
  }

  async function apiFetch(url, opts = {}) {
    const headers = Object.assign({}, opts.headers || {});
    const tok = getStoredToken();
    if (tok) headers['Authorization'] = 'Bearer ' + tok;
    const r = await fetch(url, Object.assign({}, opts, { headers }));
    if (r.status === 401 && state.unlocked) {
      showGate('Session expired or invalid token.');
    }
    return r;
  }

  async function apiJson(url, opts = {}) {
    const r = await apiFetch(url, opts);
    let body = null;
    try {
      body = await r.json();
    } catch (_) {}
    if (!r.ok) {
      const msg = (body && (body.error || body.message)) || `HTTP ${r.status}`;
      if (r.status === 403) toast('Blocked by Shadow Read-Only Lock: ' + msg, 'warn');
      else if (r.status !== 401) toast(msg, 'bad');
      throw new Error(msg);
    }
    return body;
  }

  function debounce(key, fn, ms = 180) {
    clearTimeout(timers[key]);
    timers[key] = setTimeout(fn, ms);
  }

  function showGate(errMsg) {
    state.unlocked = false;
    document.getElementById('app-shell').classList.add('hidden');
    document.getElementById('auth-gate').classList.remove('hidden');
    const errEl = document.getElementById('gate-error');
    if (errMsg) {
      errEl.textContent = errMsg;
      errEl.classList.remove('hidden');
    } else {
      errEl.classList.add('hidden');
    }
    setTimeout(() => document.getElementById('gate-token-input')?.focus(), 40);
  }

  function showApp() {
    state.unlocked = true;
    document.getElementById('auth-gate').classList.add('hidden');
    document.getElementById('app-shell').classList.remove('hidden');
    const lockBtn = document.getElementById('lock-btn');
    if (lockBtn) lockBtn.classList.toggle('hidden', !getStoredToken());
  }

  async function attemptUnlock(token, remember) {
    setStoredToken(token.trim(), remember);
    try {
      const status = await apiJson('/api/v1/status');
      applyStatusHeader(status);
      showApp();
      connectWs();
      loadOverview();
      refreshBadges();
    } catch (e) {
      setStoredToken('', false);
      showGate('Authentication failed: check your Bearer token.');
    }
  }

  window.lockSession = () => {
    setStoredToken('', false);
    if (state.ws) {
      try { state.ws.close(); } catch (_) {}
      state.ws = null;
    }
    showGate('');
  };

  window.toggleMobileSidebar = (open) => {
    const sb = document.getElementById('sidebar');
    const bd = document.getElementById('sidebar-backdrop');
    sb.classList.toggle('open', open);
    bd.classList.toggle('hidden', !open);
  };

  function applyStatusHeader(s) {
    state.mutationsLocked = Boolean(s.runtime_mutations_locked);
    document.getElementById('sb-instance').textContent = s.instance_name || 'monarr';
    document.getElementById('status-pill').textContent = `${s.running_modules}/${s.compiled_modules} modules`;
    document.getElementById('shadow-pill').classList.toggle('hidden', !state.mutationsLocked);

    const cb = document.getElementById('client-badges');
    const items = (s.clients || []).map(c => {
      const lbl = `${c.client_name || c.backend} ${c.app_version || ''}${c.read_only ? ' (RO)' : ''}`.trim();
      return pill(lbl, c.reachable ? 'ok' : 'bad');
    });
    cb.replaceChildren(...items);
  }

  function updateWsStatusUi() {
    const dot = document.getElementById('ws-dot');
    const lbl = document.getElementById('ws-label');
    const ovPill = document.getElementById('overview-ws-pill');
    const mode = state.overview.wsState;
    if (dot && lbl) {
      if (mode === 'live') {
        dot.className = 'dot ok';
        lbl.textContent = 'Live WS';
      } else if (mode === 'reconnecting') {
        dot.className = 'dot warn';
        lbl.textContent = 'WS reconnecting';
      } else {
        dot.className = 'dot';
        lbl.textContent = 'Connecting...';
      }
    }
    if (ovPill) {
      if (state.overview.paused) {
        const pendingCount = state.overview.pending.length;
        ovPill.className = 'pill warn';
        ovPill.textContent = pendingCount > 0 ? `Paused (+${pendingCount})` : 'Paused';
      } else if (mode === 'live') {
        ovPill.className = 'pill ok';
        ovPill.textContent = 'Live';
      } else if (mode === 'reconnecting') {
        ovPill.className = 'pill warn';
        ovPill.textContent = 'Reconnecting';
      } else {
        ovPill.className = 'pill muted';
        ovPill.textContent = 'Connecting';
      }
    }
  }

  function makeEventRecord(parsed) {
    const atIso = parsed?.at || new Date().toISOString();
    return { id: `${atIso}:${JSON.stringify(parsed)}`, atIso, data: parsed };
  }

  function connectWs() {
    if (state.ws || !state.unlocked) return;
    state.overview.wsState = 'connecting';
    updateWsStatusUi();
    const tok = getStoredToken();
    const proto = location.protocol === 'https:' ? 'wss://' : 'ws://';
    const url = proto + location.host + '/ws/events' + (tok ? '?token=' + encodeURIComponent(tok) : '');
    try {
      const ws = new WebSocket(url);
      state.ws = ws;
      ws.onopen = () => {
        state.wsRetryMs = 1500;
        state.overview.wsState = 'live';
        updateWsStatusUi();
      };
      ws.onmessage = (ev) => {
        try {
          const parsed = JSON.parse(ev.data);
          const rec = makeEventRecord(parsed);
          if (state.overview.paused) {
            state.overview.pending.unshift(rec);
            if (state.overview.pending.length > 100) state.overview.pending.length = 100;
            updateWsStatusUi();
            if (state.activeTab === 'overview') renderOverviewEventsToolbar();
            return;
          }
          state.events.unshift(rec);
          if (state.events.length > 100) state.events.length = 100;
          if (state.activeTab === 'overview') renderOverviewEvents();
        } catch (_) {}
      };
      ws.onclose = () => {
        state.ws = null;
        state.overview.wsState = 'reconnecting';
        updateWsStatusUi();
        if (state.unlocked) {
          setTimeout(connectWs, state.wsRetryMs);
          state.wsRetryMs = Math.min(state.wsRetryMs * 1.8, 15000);
        }
      };
    } catch (_) {}
  }

  async function refreshBadges() {
    try {
      const [tv, mv, tr, wm, wc, cal, dop] = await Promise.all([
        apiJson('/api/v1/library?kind=tv&limit=1').catch(() => null),
        apiJson('/api/v1/library?kind=movie&limit=1').catch(() => null),
        apiJson('/api/v1/transfers?limit=1').catch(() => null),
        apiJson('/api/v1/wanted/missing?limit=1&offset=0').catch(() => null),
        apiJson('/api/v1/wanted/cutoff?limit=1&offset=0').catch(() => null),
        apiJson('/api/v1/calendar').catch(() => null),
        apiJson('/api/v1/horizon/status').catch(() => null),
      ]);
      const setB = (id, val) => {
        const node = document.getElementById(id);
        if (!node || val == null) return;
        node.textContent = String(val);
        node.classList.remove('hidden');
      };
      if (tv) setB('nav-badge-tv', tv.total ?? 0);
      if (mv) setB('nav-badge-movies', mv.total ?? 0);
      if (tr) setB('nav-badge-transfers', tr.total ?? 0);
      if (wm && wc) setB('nav-badge-wanted', (wm.total ?? wm.count ?? 0) + (wc.total ?? wc.count ?? 0));
      if (cal) setB('nav-badge-calendar', cal.count ?? (cal.items || []).length);
      if (dop && dop.stats && dop.stats.open_conflicts > 0) {
        setB('nav-badge-horizon', dop.stats.open_conflicts);
      } else {
        const b = document.getElementById('nav-badge-horizon');
        if (b) b.classList.add('hidden');
      }
    } catch (_) {}
  }

  window.showTab = (tab, btn) => {
    state.activeTab = tab;
    window.toggleMobileSidebar(false);
    document.querySelectorAll('main.content > section').forEach(s => s.classList.add('hidden'));
    const mainContent = document.querySelector('main.content');
    if (mainContent) mainContent.classList.toggle('cal-wide', tab === 'calendar');
    const target = document.getElementById('tab-' + tab);
    if (target) target.classList.remove('hidden');
    document.querySelectorAll('.nav-item').forEach(n => n.classList.toggle('active', n.dataset.tab === tab));
    if (btn) btn.classList.add('active');
    document.getElementById('topbar-title').textContent = TAB_TITLES[tab] || tab;
    window.refreshActiveTab();
  };

  window.refreshActiveTab = (includeBadges = false) => {
    if (includeBadges) refreshBadges();
    const t = state.activeTab;
    if (t === 'overview') loadOverview();
    if (t === 'tv') loadTv();
    if (t === 'movies') loadMovies();
    if (t === 'calendar') loadCalendar();
    if (t === 'horizon') loadHorizon();
    if (t === 'wanted') loadWanted();
    if (t === 'transfers') loadTransfers();
    if (t === 'indexers') loadIndexers();
    if (t === 'guardian') loadGuardian();
    if (t === 'automation') loadAutomationOps();
    if (t === 'rules') loadRulesTab();
    if (t === 'modules') loadModulesTab();
    if (t === 'config') loadConfig();
  };

  // ---- OVERVIEW ----
  async function loadOverview() {
    const kpiBox = document.getElementById('overview-kpis');
    const upBox = document.getElementById('overview-upcoming');
    try {
      const shouldHydrate = !state.overview.hydrated || state.events.length === 0;
      const [status, tv, mv, tr, wm, wu, wc, cal, idx, mods, recent] = await Promise.all([
        apiJson('/api/v1/status'),
        apiJson('/api/v1/library?kind=tv&limit=1'),
        apiJson('/api/v1/library?kind=movie&limit=1'),
        apiJson('/api/v1/transfers?limit=1'),
        apiJson('/api/v1/wanted/missing?limit=1&offset=0'),
        apiJson('/api/v1/wanted/unreleased?limit=1&offset=0').catch(() => null),
        apiJson('/api/v1/wanted/cutoff?limit=1&offset=0'),
        apiJson('/api/v1/calendar'),
        apiJson('/api/v1/indexers'),
        apiJson('/api/v1/modules').catch(() => null),
        shouldHydrate ? apiJson('/api/v1/events/recent?limit=50').catch(() => null) : Promise.resolve(null),
      ]);
      applyStatusHeader(status);
      if (mods && Array.isArray(mods.modules)) {
        state.overview.modules = mods.modules;
      }
      if (recent && Array.isArray(recent.events)) {
        const seen = new Set(state.events.map(e => e.id));
        const hydrated = recent.events.map(makeEventRecord).filter(r => !seen.has(r.id));
        state.events = state.events.concat(hydrated).slice(0, 100);
        state.overview.hydrated = true;
      }
      const idxs = idx.indexers || [];
      const openCircuits = idxs.filter(i => i.circuit_open_until).length;
      const missingCount = wm.total ?? wm.count ?? 0;
      const unreleasedCount = wu?.stage_counts?.total ?? wu?.total ?? wu?.count ?? 0;
      const cutoffCount = wc.total ?? wc.count ?? 0;

      const inodeStats = status.inode_stats || {};
      const totalInodes = inodeStats.total_files ?? status.indexed_inodes ?? 0;
      const diskSub = totalInodes > 0
        ? `${fmtBytes(inodeStats.unique_bytes)} unique · ${Number(inodeStats.shared_hardlink_files || 0).toLocaleString()} hardlinked (${fmtBytes(inodeStats.saved_bytes)} saved)`
        : 'No disk roots scanned yet';

      const kpis = [
        { label: 'TV Series (Sonarr)', val: tv.total ?? 0, sub: 'Tracked in SQLite graph', tab: 'tv' },
        { label: 'Movies (Radarr)', val: mv.total ?? 0, sub: 'TMDb & availability tracked', tab: 'movies' },
        { label: 'Active Transfers', val: tr.total ?? 0, sub: (status.clients[0]?.client_name || 'Client') + ' live', tab: 'transfers' },
        { label: 'Missing (Released)', val: Number(missingCount).toLocaleString(), sub: `${Number(cutoffCount).toLocaleString()} cutoff upgrades · ${Number(unreleasedCount).toLocaleString()} unreleased`, tab: 'wanted' },
        { label: 'Disk Inventory', val: Number(totalInodes).toLocaleString(), sub: diskSub, tab: 'guardian' },
        { label: 'Indexers Healthy', val: `${idxs.length - openCircuits}/${idxs.length}`, sub: openCircuits ? `${openCircuits} circuit open` : 'All rate budgets nominal', tab: 'indexers' },
        { label: 'Release Calendar', val: cal.count ?? 0, sub: 'Windowed episode & movie dates', tab: 'calendar' },
      ];
      kpiBox.replaceChildren(...kpis.map(k =>
        el('div', { class: 'kpi-card', onclick: () => window.showTab(k.tab) },
          el('div', { class: 'kpi-label', text: k.label }),
          el('div', { class: 'kpi-val', text: k.val }),
          el('div', { class: 'kpi-sub', text: k.sub })
        )
      ));

      const todayKey = localTodayKey();
      const allCalItems = cal.items || [];
      const upcomingCal = allCalItems.filter(it => !it.release_date || String(it.release_date).slice(0, 10) >= todayKey);
      const calItems = (upcomingCal.length > 0 ? upcomingCal : allCalItems.slice(-7)).slice(0, 7);
      if (calItems.length === 0) {
        upBox.replaceChildren(el('div', { class: 'empty-state', text: 'No upcoming calendar events in window.' }));
      } else {
        upBox.replaceChildren(...calItems.map(c => renderCalendarRow(c)));
      }
      document.getElementById('overview-runtime-meta').textContent =
        `v${status.version} · SQLite ${String(status.db_journal_mode || 'unknown').toUpperCase()} · ${status.running_modules}/${status.compiled_modules} active`;
      updateWsStatusUi();
      renderActiveStack();
      renderOverviewEvents();
    } catch (_) {}
  }

  const MODULE_TAB_MAP = {
    indexers: 'indexers',
    'bt-external': 'transfers',
    'bt-native': 'transfers',
    usenet: 'transfers',
    'media-tv': 'tv',
    'media-movies': 'movies',
    guardian: 'guardian',
    web: 'config',
    mcp: 'config',
  };

  function renderActiveStack() {
    const box = document.getElementById('overview-stack');
    if (!box) return;
    const mods = state.overview.modules || [];
    if (mods.length === 0) {
      box.replaceChildren(el('span', { class: 'small muted', text: 'Loading module stack...' }));
      return;
    }
    const failed = mods.filter(m => m.state === 'failed');
    const running = mods.filter(m => m.state === 'running');
    const disabledCount = mods.filter(m => m.state !== 'running' && m.state !== 'failed').length;
    const nodes = [];
    for (const m of failed) {
      nodes.push(el('button', {
        type: 'button',
        class: 'stack-chip failed',
        title: m.last_error ? `${m.id} failed: ${m.last_error}` : `${m.id} failed`,
        onclick: () => window.showTab(MODULE_TAB_MAP[m.id] || 'modules'),
      },
        el('span', { class: 'dot bad' }),
        el('span', { text: `${m.display_name || m.id} (Fault)` })
      ));
    }
    for (const m of running) {
      nodes.push(el('button', {
        type: 'button',
        class: 'stack-chip',
        title: `${m.id}: ${m.description || 'Running'}`,
        onclick: () => window.showTab(MODULE_TAB_MAP[m.id] || 'modules'),
      },
        el('span', { class: 'dot ok' }),
        el('span', { text: m.display_name || m.id })
      ));
    }
    if (disabledCount > 0) {
      nodes.push(el('button', {
        type: 'button',
        class: 'stack-chip muted',
        title: 'View all modules in Modules & *arr Port',
        onclick: () => window.showTab('modules'),
      }, el('span', { text: `+${disabledCount} disabled` })));
    }
    box.replaceChildren(...nodes);
  }

  function formatEvent(d) {
    if (!d || typeof d !== 'object') {
      return { category: 'system', tone: 'muted', badge: 'Event', headline: 'Raw event', detail: String(d ?? ''), catalogId: null, dryRun: false, groupKey: 'raw' };
    }
    const t = d.type || 'unknown';
    const dryRun = Boolean(d.dry_run);
    switch (t) {
      case 'post_process_completed': {
        const mod = String(d.module || 'postops');
        const isRollup = d.catalog_item_id === 'library';
        const sum = humanizeSlug(d.summary || '');
        if (mod === 'integrity') {
          const allHealthy = isRollup && /\b0 failed\b/i.test(String(d.summary || ''));
          return {
            category: 'postops',
            secondaryWarn: !allHealthy,
            tone: allHealthy ? 'ok' : 'warn',
            badge: allHealthy ? 'Integrity OK' : 'Integrity Issue',
            headline: isRollup ? 'Library integrity scan completed' : 'Container header check failed',
            detail: isRollup ? sum : `${d.media_file_id || ''} — ${sum}`.trim(),
            catalogId: isRollup ? null : d.catalog_item_id || null,
            dryRun,
            groupKey: `post:${mod}:${isRollup ? 'lib' : d.catalog_item_id || ''}:${d.summary || ''}`,
          };
        }
        if (mod === 'transcode') {
          const blocked = String(d.summary || '').includes('blocked');
          return {
            category: 'postops',
            secondaryWarn: blocked,
            tone: blocked ? 'warn' : 'info',
            badge: 'Transcode Plan',
            headline: isRollup ? 'Library transcode plan generated' : 'Transcode job planned',
            detail: isRollup ? sum : `${d.media_file_id || ''} — ${sum}`.trim(),
            catalogId: isRollup ? null : d.catalog_item_id || null,
            dryRun,
            groupKey: `post:${mod}:${isRollup ? 'lib' : d.catalog_item_id || ''}:${d.summary || ''}`,
          };
        }
        return {
          category: 'postops',
          tone: 'info',
          badge: `Post-Op · ${mod}`,
          headline: `${mod} completed`,
          detail: `${d.media_file_id || ''} ${sum}`.trim(),
          catalogId: isRollup ? null : d.catalog_item_id || null,
          dryRun,
          groupKey: `post:${mod}:${d.catalog_item_id || ''}:${d.summary || ''}`,
        };
      }
      case 'module_state_changed': {
        const st = String(d.state || 'unknown');
        const isFailed = st === 'failed';
        return {
          category: 'system',
          secondaryWarn: isFailed,
          tone: isFailed ? 'bad' : (st === 'running' ? 'ok' : 'muted'),
          badge: isFailed ? 'Module Fault' : 'Module State',
          headline: `${d.module || 'module'} → ${st}`,
          detail: d.detail || '',
          catalogId: null,
          dryRun: false,
          groupKey: `mod:${d.module}:${st}`,
        };
      }
      case 'indexer_health_changed': {
        const healthy = Boolean(d.healthy);
        return {
          category: 'system',
          secondaryWarn: !healthy,
          tone: healthy ? 'ok' : 'bad',
          badge: healthy ? 'Indexer Healthy' : 'Indexer Down',
          headline: d.indexer_id || 'Indexer',
          detail: d.reason || (healthy ? 'Recovered and accepting queries' : 'Circuit opened'),
          catalogId: null,
          dryRun: false,
          groupKey: `idx:${d.indexer_id}:${healthy}`,
        };
      }
      case 'file_imported':
        return {
          category: 'activity',
          tone: 'ok',
          badge: d.hardlinked ? 'Imported · Hardlink' : 'Imported · Copy',
          headline: `Imported ${d.kind || 'media'}`,
          detail: d.dest_path || d.source_path || '',
          catalogId: d.catalog_item_id || null,
          dryRun: false,
          groupKey: `imp:${d.catalog_item_id || ''}`,
        };
      case 'transfer_added':
        return {
          category: 'activity',
          tone: 'info',
          badge: 'Transfer Added',
          headline: d.name || d.info_hash || 'Transfer',
          detail: `${d.backend || ''} (${String(d.info_hash || '').slice(0, 8)})`.trim(),
          catalogId: null,
          dryRun: false,
          groupKey: `txadd:${d.info_hash || ''}`,
        };
      case 'transfer_completed':
        return {
          category: 'activity',
          tone: 'ok',
          badge: 'Transfer Complete',
          headline: d.name || d.info_hash || 'Transfer',
          detail: d.save_path || '',
          catalogId: null,
          dryRun: false,
          groupKey: `txdone:${d.info_hash || ''}`,
        };
      case 'transfer_bound':
        return {
          category: 'activity',
          tone: 'info',
          badge: 'Transfer Bound',
          headline: `Bound ${String(d.info_hash || '').slice(0, 8)}`,
          detail: `${d.state || ''}${d.indexer_id ? ' via ' + d.indexer_id : ''}`.trim(),
          catalogId: d.catalog_item_id || null,
          dryRun: false,
          groupKey: `txbind:${d.catalog_item_id || ''}:${d.state || ''}`,
        };
      case 'release_announced':
        return {
          category: 'activity',
          tone: d.is_freeleech ? 'ok' : 'info',
          badge: d.is_freeleech ? 'Freeleech' : 'Release',
          headline: d.title || 'Release announced',
          detail: `${d.tracker || d.source || ''} · ${fmtBytes(d.size_bytes)}`,
          catalogId: null,
          dryRun: false,
          groupKey: `rel:${d.tracker || ''}`,
        };
      case 'cross_seed_matched':
        return {
          category: 'activity',
          tone: d.injected ? 'ok' : 'info',
          badge: d.injected ? 'Cross-Seed Injected' : 'Cross-Seed Match',
          headline: d.tracker || 'Cross-seed match',
          detail: `${String(d.source_info_hash || '').slice(0, 8)} -> ${String(d.candidate_info_hash || '').slice(0, 8)}`,
          catalogId: null,
          dryRun: false,
          groupKey: `xseed:${d.tracker || ''}:${Boolean(d.injected)}`,
        };
      case 'guardian_action':
        return {
          category: 'activity',
          tone: 'warn',
          badge: `Guardian · ${d.action || 'Action'}`,
          headline: String(d.info_hash || '').slice(0, 12),
          detail: d.reason || '',
          catalogId: null,
          dryRun,
          groupKey: `guard:${d.action || ''}:${d.reason || ''}`,
        };
      case 'release_blocklisted':
        return {
          category: 'warn',
          secondaryWarn: true,
          tone: 'bad',
          badge: 'Blocklisted',
          headline: d.release_title || String(d.info_hash || '').slice(0, 12),
          detail: d.reason || '',
          catalogId: d.catalog_item_id || null,
          dryRun: false,
          groupKey: `blk:${d.reason || ''}`,
        };
      case 'hunt_triggered':
        return {
          category: 'activity',
          tone: 'violet',
          badge: 'Backlog Hunt',
          headline: `Searched ${d.indexer_count ?? 0} indexers`,
          detail: d.module ? `Module: ${d.module}` : '',
          catalogId: d.catalog_item_id || null,
          dryRun: false,
          groupKey: `hunt:${d.module || ''}`,
        };
      case 'media_requested':
        return {
          category: 'activity',
          tone: 'violet',
          badge: 'Requested',
          headline: d.title || 'Media request',
          detail: `By ${d.requested_by || 'user'} (${d.kind || 'media'})`,
          catalogId: null,
          dryRun: false,
          groupKey: `req:${d.kind || ''}`,
        };
      case 'retention_evaluated':
        return {
          category: 'postops',
          secondaryWarn: Boolean(d.blocked_by_safety),
          tone: d.blocked_by_safety ? 'warn' : 'info',
          badge: d.blocked_by_safety ? 'Retention Blocked' : 'Retention',
          headline: d.blocked_by_safety ? 'Protected from deletion' : 'Retention evaluated',
          detail: d.reason || '',
          catalogId: d.catalog_item_id || null,
          dryRun,
          groupKey: `ret:${Boolean(d.blocked_by_safety)}:${d.reason || ''}`,
        };
      case 'watch_event_recorded':
        return {
          category: 'activity',
          tone: d.completed ? 'ok' : 'info',
          badge: d.completed ? 'Watched' : 'Playback',
          headline: d.profile_name || 'Viewer',
          detail: d.media_file_id || '',
          catalogId: d.catalog_item_id || null,
          dryRun: false,
          groupKey: `watch:${d.catalog_item_id || ''}`,
        };
      case 'policy_bundle_synced':
        return {
          category: 'postops',
          tone: 'info',
          badge: 'Policy Sync',
          headline: d.bundle_id || 'Policy bundle',
          detail: `${d.changes ?? 0} changes`,
          catalogId: null,
          dryRun,
          groupKey: `pol:${d.bundle_id || ''}`,
        };
      case 'notification_dispatched':
        return {
          category: 'system',
          tone: 'muted',
          badge: 'Notification',
          headline: d.channel || 'Channel',
          detail: d.event_kind || '',
          catalogId: null,
          dryRun,
          groupKey: `notif:${d.channel || ''}:${d.event_kind || ''}`,
        };
      case 'stream_lagged':
        return {
          category: 'system',
          secondaryWarn: true,
          tone: 'warn',
          badge: 'Stream Lagged',
          headline: `Skipped ${d.skipped ?? 0} burst events`,
          detail: 'Broadcast buffer overflowed during a high-volume burst; WebSocket stayed connected.',
          catalogId: null,
          dryRun: false,
          groupKey: 'stream_lagged',
        };
      default:
        return {
          category: 'system',
          tone: 'muted',
          badge: humanizeSlug(t),
          headline: d.summary || d.title || d.name || t,
          detail: JSON.stringify(d),
          catalogId: d.catalog_item_id || null,
          dryRun,
          groupKey: `other:${t}`,
        };
    }
  }

  function matchesEventFilter(meta, filter) {
    if (filter === 'all') return true;
    if (filter === 'warn') return meta.category === 'warn' || Boolean(meta.secondaryWarn);
    return meta.category === filter;
  }

  function renderOverviewEventsToolbar() {
    const bar = document.getElementById('overview-events-toolbar');
    if (!bar) return;
    const decorated = state.events.map(ev => ({ ev, meta: formatEvent(ev.data) }));
    const counts = {
      all: decorated.length,
      warn: decorated.filter(x => matchesEventFilter(x.meta, 'warn')).length,
      postops: decorated.filter(x => matchesEventFilter(x.meta, 'postops')).length,
      activity: decorated.filter(x => matchesEventFilter(x.meta, 'activity')).length,
      system: decorated.filter(x => matchesEventFilter(x.meta, 'system')).length,
    };
    const filters = [
      ['all', 'All'],
      ['warn', 'Warnings'],
      ['postops', 'Post-Ops'],
      ['activity', 'Activity'],
      ['system', 'System'],
    ];
    const pendingN = state.overview.pending.length;
    bar.replaceChildren(
      el('div', { class: 'chip-bar' }, ...filters.map(([key, label]) =>
        el('button', {
          type: 'button',
          class: 'chip' + (state.overview.filter === key ? ' active' : ''),
          text: `${label} (${counts[key]})`,
          onclick: () => {
            state.overview.filter = key;
            renderOverviewEvents();
          },
        })
      )),
      el('div', { class: 'flex' },
        el('button', {
          type: 'button',
          class: state.overview.paused ? 'btn sm primary' : 'btn sm',
          text: state.overview.paused
            ? (pendingN > 0 ? `Resume (+${pendingN})` : 'Resume')
            : 'Pause',
          onclick: () => {
            state.overview.paused = !state.overview.paused;
            if (!state.overview.paused && state.overview.pending.length > 0) {
              state.events = state.overview.pending.concat(state.events).slice(0, 100);
              state.overview.pending = [];
            }
            updateWsStatusUi();
            renderOverviewEvents();
          },
        }),
        state.events.length > 0
          ? el('button', {
              type: 'button',
              class: 'btn sm',
              text: 'Clear',
              onclick: () => {
                state.events = [];
                state.overview.pending = [];
                updateWsStatusUi();
                renderOverviewEvents();
              },
            })
          : null
      )
    );
  }

  function renderCatalogLink(catalogId) {
    if (!catalogId || catalogId === 'library') return null;
    if (catalogId.startsWith('sonarr:')) {
      return el('button', {
        type: 'button',
        class: 'event-link',
        title: 'Open TV series detail',
        text: catalogId,
        onclick: (e) => { e.stopPropagation(); openItemDrawer('tv', catalogId); },
      });
    }
    if (catalogId.startsWith('radarr:')) {
      return el('button', {
        type: 'button',
        class: 'event-link',
        title: 'Open movie detail',
        text: catalogId,
        onclick: (e) => { e.stopPropagation(); openItemDrawer('movie', catalogId); },
      });
    }
    return el('span', { class: 'mono small muted', text: catalogId });
  }

  function renderOverviewEvents() {
    renderOverviewEventsToolbar();
    const box = document.getElementById('overview-events');
    if (!box) return;
    const filtered = state.events
      .map(ev => ({ ev, meta: formatEvent(ev.data) }))
      .filter(x => matchesEventFilter(x.meta, state.overview.filter));

    if (filtered.length === 0) {
      const msg = state.events.length === 0
        ? 'Live stream ready — waiting for daemon activity (imports, grabs, guardian audits, post-ops)...'
        : 'No matching events in the current filter.';
      box.replaceChildren(el('div', { class: 'small muted', style: 'padding:10px 2px;', text: msg }));
      return;
    }

    const groups = [];
    for (const item of filtered) {
      const prev = groups[groups.length - 1];
      if (prev && prev.meta.groupKey === item.meta.groupKey) {
        prev.items.push(item.ev);
      } else {
        groups.push({ primary: item.ev, meta: item.meta, items: [item.ev] });
      }
    }

    box.replaceChildren(...groups.slice(0, 30).map(group => {
      const { primary, meta, items } = group;
      const detailNode = el('div', { class: 'event-detail hidden' },
        el('pre', {
          class: 'code-out',
          text: JSON.stringify(items.length > 1 ? items.map(i => i.data) : primary.data, null, 2),
        })
      );
      const expandBtn = el('button', {
        type: 'button',
        class: 'event-expand-btn',
        'aria-expanded': 'false',
        title: 'Inspect raw event JSON',
        text: '▸',
      });
      const toggle = (e) => {
        if (e) e.stopPropagation();
        const isHidden = detailNode.classList.toggle('hidden');
        expandBtn.textContent = isHidden ? '▸' : '▾';
        expandBtn.setAttribute('aria-expanded', isHidden ? 'false' : 'true');
      };
      expandBtn.addEventListener('click', toggle);

      return el('div', { class: `event-item tone-${meta.tone}` },
        el('div', { class: 'event-row', onclick: toggle },
          el('div', { class: 'event-main' },
            pill(meta.badge, meta.tone),
            meta.dryRun ? pill('Dry-Run', 'muted') : null,
            items.length > 1 ? pill(`×${items.length}`, 'info') : null,
            el('span', { class: 'event-headline', text: meta.headline }),
            renderCatalogLink(meta.catalogId),
            meta.detail ? el('span', { class: 'event-detail-text', text: meta.detail }) : null
          ),
          el('div', { class: 'event-meta' },
            el('span', { class: 'mono small muted', title: primary.atIso, text: fmtLocalTime(primary.atIso) }),
            expandBtn
          )
        ),
        detailNode
      );
    }));
  }

  window.runOverviewScorer = async () => {
    const title = document.getElementById('ov-scorer-input').value.trim();
    if (!title) return;
    const out = document.getElementById('ov-scorer-result');
    try {
      const d = await apiJson('/api/v1/scoring/explain?title=' + encodeURIComponent(title));
      out.replaceChildren(renderScoreExplanationCard(d));
    } catch (_) {}
  };

  function renderScoreExplanationCard(d) {
    const sp = d.sonarr_parse || {};
    const mp = d.radarr_parse || {};
    const epTag = sp.episode_numbers?.length ? `S${String(sp.season_number ?? 0).padStart(2, '0')}E${sp.episode_numbers.map(n => String(n).padStart(2, '0')).join('E')}` : null;
    return el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
      el('div', { class: 'row' },
        el('div', { class: 'flex' },
          pill(d.accepted ? 'ACCEPTED' : 'REJECTED', d.accepted ? 'ok' : 'bad'),
          pill(`Score ${d.total_score ?? 0}`, 'info'),
          d.parsed?.quality_label ? pill(d.parsed.quality_label, 'violet') : null
        ),
        d.parsed?.release_group ? el('span', { class: 'mono small muted', text: 'Group: ' + d.parsed.release_group }) : null
      ),
      el('div', { class: 'two-col', style: 'gap:8px;' },
        el('div', { class: 'small' },
          el('strong', { text: 'Sonarr Parse: ' }),
          el('span', { class: 'soft', text: `${sp.series_title || '-'} ${epTag || (sp.full_season ? 'Season ' + (sp.season_number ?? '') : '')} · ${sp.quality?.quality || '-'}` })
        ),
        el('div', { class: 'small' },
          el('strong', { text: 'Radarr Parse: ' }),
          el('span', { class: 'soft', text: `${mp.movie_title || '-'} ${mp.year ? '(' + mp.year + ')' : ''} ${mp.edition || ''} · ${mp.quality?.quality || '-'}` })
        )
      ),
      (d.reject_reasons || []).length > 0
        ? el('div', { class: 'small', style: 'color:#fca5a5;', text: 'Rejections: ' + d.reject_reasons.join('; ') })
        : null
    );
  }

  // ---- TV & MOVIES ----
  window.onTvFilterChange = () => debounce('tv', () => {
    state.tv.q = document.getElementById('tv-search').value.trim();
    state.tv.monitored = document.getElementById('tv-monitored-filter').value;
    state.tv.offset = 0;
    loadTv();
  });

  window.onMoviesFilterChange = () => debounce('movies', () => {
    state.movies.q = document.getElementById('movies-search').value.trim();
    state.movies.status = document.getElementById('movies-status-filter').value;
    state.movies.offset = 0;
    loadMovies();
  });

  window.setMediaView = (kind, view) => {
    state[kind].view = view;
    const prefix = kind === 'tv' ? 'tv' : 'mv';
    document.getElementById(`${prefix}-view-grid`).classList.toggle('active', view === 'grid');
    document.getElementById(`${prefix}-view-table`).classList.toggle('active', view === 'table');
    if (kind === 'tv') loadTv();
    else loadMovies();
  };

  window.setMoviesSub = (sub) => {
    state.movies.sub = sub;
    state.movies.offset = 0;
    document.getElementById('mv-sub-movies').classList.toggle('active', sub === 'movies');
    document.getElementById('mv-sub-collections').classList.toggle('active', sub === 'collections');
    document.getElementById('movies-status-filter').classList.toggle('hidden', sub !== 'movies');
    document.getElementById('mv-view-switch').classList.toggle('hidden', sub !== 'movies');
    loadMovies();
  };

  async function loadTv() {
    const box = document.getElementById('tv-container');
    const pager = document.getElementById('tv-pager');
    try {
      const url = `/api/v1/library?kind=tv&offset=${state.tv.offset}&limit=${state.tv.limit}` +
        (state.tv.q ? '&q=' + encodeURIComponent(state.tv.q) : '');
      const d = await apiJson(url);
      let items = d.items || [];
      if (state.tv.monitored === 'true') items = items.filter(i => i.monitored);
      if (state.tv.monitored === 'false') items = items.filter(i => !i.monitored);
      state.tv.total = d.total ?? items.length;
      document.getElementById('tv-summary').textContent = `TV (Sonarr) · ${state.tv.total} tracked series`;

      if (items.length === 0) {
        box.replaceChildren(el('div', { class: 'empty-state', text: 'No TV series match current filter.' }));
      } else if (state.tv.view === 'grid') {
        box.replaceChildren(el('div', { class: 'media-grid' }, ...items.map(renderTvCard)));
      } else {
        box.replaceChildren(renderMediaTable(items, 'tv'));
      }
      renderPager(pager, state.tv.offset, state.tv.limit, state.tv.total, (off) => {
        state.tv.offset = off;
        loadTv();
      });
    } catch (_) {}
  }

  function renderTvCard(item) {
    const m = item.metadata_json || {};
    const have = m.episode_file_count ?? 0;
    const total = m.episode_count ?? 0;
    const pct = total > 0 ? Math.min(100, Math.round((have / total) * 100)) : 0;
    const fillCls = pct === 100 ? '' : (pct > 0 ? 'info' : 'warn');

    return el('article', { class: 'media-card', onclick: () => openItemDrawer('tv', item.id) },
      el('div', { class: 'media-banner', style: `background:${bannerGradient(item.title || item.id)};` },
        el('div', { class: 'row' },
          pill(m.series_type || 'standard', 'info'),
          pill(item.monitored ? 'Monitored' : 'Unmonitored', item.monitored ? 'ok' : 'muted')
        ),
        el('div', { class: 'media-banner-title', text: item.title })
      ),
      el('div', { class: 'media-body' },
        el('div', { class: 'row' },
          el('span', { class: 'small muted trunc', text: [item.year, m.network, m.certification].filter(Boolean).join(' · ') || 'TV Series' }),
          el('span', { class: 'mono small soft', text: `${have}/${total}` })
        ),
        el('div', { class: 'progress-track' }, el('div', { class: `progress-fill ${fillCls}`, style: `width:${pct}%;` })),
        el('div', { class: 'row' },
          el('span', { class: 'small muted trunc', text: item.quality_profile || 'default' }),
          el('span', { class: 'mono small muted', text: fmtBytes(m.size_on_disk) })
        )
      )
    );
  }

  async function loadMovies() {
    const box = document.getElementById('movies-container');
    const pager = document.getElementById('movies-pager');
    if (state.movies.sub === 'collections') {
      try {
        if (!state.movies.collections) {
          state.movies.collections = await apiJson('/api/v1/movies/collections');
        }
        const q = state.movies.q.toLowerCase();
        const filtered = (state.movies.collections || []).filter(c =>
          !q || (c.title || '').toLowerCase().includes(q)
        );
        const slice = filtered.slice(state.movies.offset, state.movies.offset + state.movies.limit);
        document.getElementById('movies-summary').textContent = `Movies (Radarr) · ${filtered.length} TMDb collections`;
        if (slice.length === 0) {
          box.replaceChildren(el('div', { class: 'empty-state', text: 'No collections match filter.' }));
        } else {
          box.replaceChildren(el('div', { class: 'table-wrap' },
            el('table', {},
              el('thead', {}, el('tr', {},
                el('th', { text: 'Collection' }), el('th', { text: 'TMDb ID' }),
                el('th', { text: 'Monitored' }), el('th', { text: 'Profile' }), el('th', { text: 'Root Path' })
              )),
              el('tbody', {}, ...slice.map(c => el('tr', {},
                el('td', { text: c.title || '-' }),
                el('td', { class: 'mono', text: c.tmdb_id ?? '-' }),
                el('td', {}, pill(c.monitored ? 'Monitored' : 'Unmonitored', c.monitored ? 'ok' : 'muted')),
                el('td', { text: c.quality_profile || '-' }),
                el('td', { class: 'mono small muted', text: c.root_path || '-' })
              )))
            )
          ));
        }
        renderPager(pager, state.movies.offset, state.movies.limit, filtered.length, (off) => {
          state.movies.offset = off;
          loadMovies();
        });
      } catch (_) {}
      return;
    }

    try {
      const url = `/api/v1/library?kind=movie&offset=${state.movies.offset}&limit=${state.movies.limit}` +
        (state.movies.q ? '&q=' + encodeURIComponent(state.movies.q) : '') +
        (state.movies.status ? '&availability=' + encodeURIComponent(state.movies.status) : '');
      const d = await apiJson(url);
      const items = d.items || [];
      state.movies.total = d.total ?? items.length;
      document.getElementById('movies-summary').textContent = `Movies (Radarr) · ${state.movies.total} tracked films`;

      if (items.length === 0) {
        box.replaceChildren(el('div', { class: 'empty-state', text: 'No movies match current filter.' }));
      } else if (state.movies.view === 'grid') {
        box.replaceChildren(el('div', { class: 'media-grid' }, ...items.map(renderMovieCard)));
      } else {
        box.replaceChildren(renderMediaTable(items, 'movie'));
      }
      renderPager(pager, state.movies.offset, state.movies.limit, state.movies.total, (off) => {
        state.movies.offset = off;
        loadMovies();
      });
    } catch (_) {}
  }

  function renderMovieCard(item) {
    const m = item.metadata_json || {};
    const onDisk = item.status === 'available';
    const availState = item.availability_state || (onDisk ? 'on_disk' : (item.monitored ? 'missing_released' : 'unmonitored'));
    const countdown = availState === 'upcoming' && item.effective_release_date ? fmtRelative(item.effective_release_date) : null;
    const subLeft = availState === 'in_cinemas'
      ? ((m.digital_release || m.physical_release) ? `Digital ${fmtDate(m.digital_release || m.physical_release)}` : `In Cinemas ${fmtDate(m.in_cinemas)}`)
      : ([item.year, m.studio, availState === 'upcoming' ? fmtDate(item.effective_release_date) : m.minimum_availability].filter(Boolean).join(' · ') || 'Movie');
    return el('article', { class: 'media-card', onclick: () => openItemDrawer('movie', item.id) },
      el('div', { class: 'media-banner', style: `background:${bannerGradient(item.title || item.id)};` },
        el('div', { class: 'row' },
          availabilityBadge(availState, { countdown }),
          pill(item.monitored ? 'Monitored' : 'Unmonitored', item.monitored ? 'info' : 'muted')
        ),
        el('div', { class: 'media-banner-title', text: item.title })
      ),
      el('div', { class: 'media-body' },
        el('div', { class: 'row' },
          el('span', { class: 'small muted trunc', text: subLeft }),
          el('span', { class: 'mono small soft', text: fmtBytes(m.size_on_disk) })
        ),
        el('div', { class: 'row' },
          el('span', { class: 'small muted trunc', text: item.quality_profile || 'default' }),
          m.collection_title ? pill(m.collection_title, 'violet') : null
        )
      )
    );
  }

  function renderMediaTable(items, kind) {
    return el('div', { class: 'table-wrap' },
      el('table', {},
        el('thead', {}, el('tr', {},
          el('th', { text: 'Title' }), el('th', { text: 'Year' }),
          el('th', { text: kind === 'tv' ? 'Episodes' : 'Status' }),
          el('th', { text: 'Profile' }), el('th', { text: 'Disk' }), el('th', { text: 'Monitoring' })
        )),
        el('tbody', {}, ...items.map(it => {
          const m = it.metadata_json || {};
          const availState = it.availability_state || (it.status === 'available' ? 'on_disk' : (it.monitored ? 'missing_released' : 'unmonitored'));
          const statusCell = kind === 'tv'
            ? el('td', { class: 'mono', text: `${m.episode_file_count ?? 0}/${m.episode_count ?? 0}` })
            : el('td', {},
                el('div', { class: 'flex' },
                  availabilityBadge(availState, { countdown: availState === 'upcoming' && it.effective_release_date ? fmtRelative(it.effective_release_date) : null }),
                  (availState === 'in_cinemas' || availState === 'upcoming') && it.effective_release_date
                    ? el('span', { class: 'mono small muted', text: fmtDate(it.effective_release_date) })
                    : null
                )
              );
          return el('tr', { class: 'clickable', onclick: () => openItemDrawer(kind, it.id) },
            el('td', {}, el('strong', { text: it.title })),
            el('td', { class: 'mono', text: it.year ?? '-' }),
            statusCell,
            el('td', { text: it.quality_profile || '-' }),
            el('td', { class: 'mono', text: fmtBytes(m.size_on_disk) }),
            el('td', {}, pill(it.monitored ? 'Monitored' : 'Unmonitored', it.monitored ? 'ok' : 'muted'))
          );
        }))
      )
    );
  }

  function renderPager(container, offset, limit, total, onPage) {
    const start = total === 0 ? 0 : offset + 1;
    const end = Math.min(offset + limit, total);
    const hasPrev = offset > 0;
    const hasNext = offset + limit < total;
    container.replaceChildren(
      el('span', { class: 'mono', text: `Showing ${start}–${end} of ${total}` }),
      el('div', { class: 'flex' },
        el('button', { class: 'btn sm', disabled: !hasPrev, onclick: () => onPage(Math.max(0, offset - limit)) }, 'Previous'),
        el('button', { class: 'btn sm', disabled: !hasNext, onclick: () => onPage(offset + limit) }, 'Next')
      )
    );
  }

  // ---- DETAIL DRAWER (TV / MOVIE + PROVENANCE + RENAME) ----
  async function openItemDrawer(kind, itemId) {
    state.drawer = { kind, itemId, sub: 'main', data: null };
    document.getElementById('detail-drawer').classList.remove('hidden');
    document.getElementById('drawer-title').textContent = 'Loading...';
    document.getElementById('drawer-subtitle').textContent = itemId;
    document.getElementById('drawer-actions').replaceChildren();
    document.getElementById('drawer-tabs').replaceChildren();
    document.getElementById('drawer-body').replaceChildren(el('div', { class: 'muted', text: 'Fetching catalog detail...' }));
    await loadDrawerData();
  }

  window.closeDrawer = () => {
    document.getElementById('detail-drawer').classList.add('hidden');
  };

  async function loadDrawerData() {
    const { kind, itemId } = state.drawer;
    try {
      const url = kind === 'tv' ? `/api/v1/tv/${encodeURIComponent(itemId)}` : `/api/v1/movies/${encodeURIComponent(itemId)}`;
      const data = await apiJson(url);
      state.drawer.data = data;
      const item = data.item || {};
      const meta = (kind === 'tv' ? data.series_meta : data.movie_meta) || {};
      document.getElementById('drawer-title').textContent = `${item.title || itemId}${item.year ? ' (' + item.year + ')' : ''}`;
      document.getElementById('drawer-subtitle').textContent = [
        kind === 'tv' ? meta.series_type : meta.studio,
        meta.network || meta.collection_title,
        item.quality_profile,
        item.root_path,
      ].filter(Boolean).join(' · ');

      document.getElementById('drawer-actions').replaceChildren(
        el('button', { class: 'btn primary sm', onclick: () => window.openInteractiveSearch(itemId, {}) }, 'Interactive Search')
      );

      const tabs = [
        { id: 'main', label: kind === 'tv' ? 'Seasons & Episodes' : 'Movie & Availability' },
        { id: 'rename', label: 'Organizer Rename' },
        { id: 'provenance', label: 'Provenance & Inodes' },
      ];
      document.getElementById('drawer-tabs').replaceChildren(...tabs.map(t =>
        el('button', {
          class: 'chip' + (state.drawer.sub === t.id ? ' active' : ''),
          text: t.label,
          onclick: () => {
            state.drawer.sub = t.id;
            document.querySelectorAll('#drawer-tabs .chip').forEach(c => c.classList.toggle('active', c.textContent === t.label));
            renderDrawerBody();
          },
        })
      ));
      renderDrawerBody();
    } catch (_) {}
  }

  async function renderDrawerBody() {
    const body = document.getElementById('drawer-body');
    const { kind, itemId, sub, data } = state.drawer;
    if (!data) return;

    if (sub === 'rename') {
      body.replaceChildren(el('div', { class: 'muted', text: 'Computing Organizer rename plan...' }));
      try {
        const rep = await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/rename-preview`);
        const items = rep.items || [];
        body.replaceChildren(
          el('div', { class: 'row' },
            el('strong', { text: `${items.length} file(s) inspected` }),
            el('div', { class: 'flex' },
              el('button', { class: 'btn sm', onclick: () => applyRenameFromDrawer(itemId, true) }, 'Dry-Run'),
              el('button', {
                class: 'btn primary sm' + (state.mutationsLocked ? ' btn-locked' : ''),
                onclick: () => applyRenameFromDrawer(itemId, false),
              }, 'Apply Safe Renames')
            )
          ),
          items.length === 0
            ? el('div', { class: 'empty-state', text: 'No media files mapped yet for rename.' })
            : el('div', { class: 'view-stack', style: 'gap:8px;' }, ...items.map(it =>
              el('div', { class: 'subbox view-stack', style: 'gap:5px;' },
                el('div', { class: 'flex' },
                  pill(it.safe_to_rename ? 'SAFE (nlink <= 1)' : 'BLOCKED: ' + (it.block_reason || 'inode/HnR'), it.safe_to_rename ? 'ok' : 'bad')
                ),
                el('div', { class: 'mono small muted', text: 'From: ' + (it.current_path || '-') }),
                el('div', { class: 'mono small soft', text: 'To:   ' + (it.proposed_path || '-') })
              )
            ))
        );
      } catch (_) {}
      return;
    }

    if (sub === 'provenance') {
      body.replaceChildren(el('div', { class: 'muted', text: 'Inspecting Catalog <-> Indexer <-> Transfer <-> Inode provenance...' }));
      try {
        const pv = await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/provenance`);
        const ov = pv.overall_safety || {};
        body.replaceChildren(
          el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
            el('div', { class: 'flex' },
              pill(ov.safe_to_delete_file ? 'Safe Delete' : 'Protected Inode/HnR', ov.safe_to_delete_file ? 'ok' : 'bad'),
              pill(ov.safe_to_transcode_in_place ? 'Safe Transcode' : 'No In-Place Mutate', ov.safe_to_transcode_in_place ? 'ok' : 'warn'),
              ov.hnr_locked ? pill('HnR Locked', 'warn') : null
            ),
            el('div', { class: 'small soft', text: pv.explain_summary || (ov.reasons || []).join('; ') || '-' }),
            el('div', { class: 'flex' }, ...(pv.external_ids || []).map(x => pill(`${x.scheme}: ${x.value}`, 'info')))
          ),
          el('div', { class: 'subbox' },
            el('div', { style: 'font-weight:600;margin-bottom:6px;', text: `Disk Files (${(pv.files || []).length})` }),
            ...(pv.files || []).length === 0
              ? [el('div', { class: 'small muted', text: 'No tracked files.' })]
              : (pv.files || []).map(f => el('div', { class: 'small mono', style: 'margin-bottom:4px;' },
                `${f.file?.path || f.path || '-'} [nlink=${f.nlink ?? '?'}]`
              ))
          ),
          el('div', { class: 'subbox' },
            el('div', { style: 'font-weight:600;margin-bottom:6px;', text: `Transfers (${(pv.transfers || []).length})` }),
            ...(pv.transfers || []).length === 0
              ? [el('div', { class: 'small muted', text: 'No linked transfers.' })]
              : (pv.transfers || []).map(t => el('div', { class: 'small mono', style: 'margin-bottom:4px;' },
                `${t.binding?.release_title || '-'} [${t.binding?.state || '-'}]`
              ))
          )
        );
      } catch (_) {}
      return;
    }

    if (kind === 'tv') {
      const sm = data.series_meta || {};
      const st = data.stats || {};
      const presetSel = el('select', { id: 'drawer-tv-preset' },
        ...['all', 'future', 'missing', 'existing', 'firstSeason', 'latestSeason', 'pilot', 'recent', 'monitorSpecials', 'unmonitorSpecials', 'none']
          .map(p => el('option', { value: p, text: 'Preset: ' + p }))
      );
      const seasons = data.seasons || [];
      body.replaceChildren(
        el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
          el('div', { class: 'flex' },
            pill(`Files: ${st.episode_file_count ?? 0}/${st.episode_count ?? 0}`, 'info'),
            pill(`Monitored: ${st.monitored_count ?? 0}`, 'ok'),
            pill(`Disk: ${fmtBytes(st.total_size_bytes)}`, 'muted'),
            ...(data.tags || []).map(t => pill('#' + t, 'violet'))
          ),
          sm.overview ? el('div', { class: 'small soft', text: sm.overview }) : null,
          el('div', { class: 'row', style: 'flex-wrap:wrap;padding-top:4px;' },
            el('div', { class: 'flex' },
              presetSel,
              el('button', {
                class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
                onclick: async () => {
                  await apiJson(`/api/v1/tv/${encodeURIComponent(itemId)}/monitor`, {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ monitor_type: presetSel.value }),
                  });
                  toast('Updated monitoring preset: ' + presetSel.value, 'ok');
                  loadDrawerData();
                },
              }, 'Apply Monitor')
            )
          )
        ),
        ...seasons.map((s, idx) => {
          const sn = s.season_number ?? 0;
          const ss = s.stats || {};
          const eps = s.episodes || [];
          return el('details', { class: 'season-box', open: idx === seasons.length - 1 || seasons.length <= 2 },
            el('summary', {},
              el('span', { text: (sn === 0 ? 'Specials' : `Season ${sn}`) + ` (${ss.available_count ?? 0}/${ss.episode_count ?? eps.length})` }),
              el('button', {
                class: 'btn sm',
                onclick: (ev) => {
                  ev.preventDefault();
                  ev.stopPropagation();
                  window.openInteractiveSearch(itemId, { season: sn });
                },
              }, 'Search Season')
            ),
            el('div', { class: 'table-wrap', style: 'border:none;border-radius:0;' },
              el('table', {},
                el('thead', {}, el('tr', {},
                  el('th', { text: '#' }), el('th', { text: 'Episode' }), el('th', { text: 'Air Date' }),
                  el('th', { text: 'Quality' }), el('th', { text: 'Monitor' }), el('th', { text: '' })
                )),
                el('tbody', {}, ...eps.map(e => {
                  const ep = e.node || {};
                  const det = e.details;
                  const f = e.file;
                  const qLabel = f ? (det?.quality_json?.quality || f.quality_label || 'file') : null;
                  const airMs = ep.air_or_release_at ? Date.parse(ep.air_or_release_at) : NaN;
                  const isFuture = Number.isFinite(airMs) && airMs > Date.now();
                  const isTba = !ep.air_or_release_at;
                  let epPill;
                  let searchBtn;
                  if (f) {
                    epPill = pill(`${qLabel}${ep.cutoff_met ? ' ✓' : ' (upgrade)'}`, ep.cutoff_met ? 'ok' : 'warn');
                    searchBtn = el('button', { class: 'btn sm', onclick: () => window.openInteractiveSearch(itemId, { node_id: ep.id }) }, 'Search');
                  } else if (!ep.monitored) {
                    epPill = pill('Unmonitored', 'muted');
                    searchBtn = el('button', { class: 'btn sm', style: 'opacity:0.65;', onclick: () => window.openInteractiveSearch(itemId, { node_id: ep.id }) }, 'Search');
                  } else if (isTba) {
                    epPill = pill('TBA', 'muted');
                    searchBtn = el('button', { class: 'btn sm', style: 'opacity:0.55;', title: 'Not released yet — click to force interactive search', onclick: () => window.openInteractiveSearch(itemId, { node_id: ep.id }) }, 'Search');
                  } else if (isFuture) {
                    epPill = pill(`Airs ${fmtRelative(ep.air_or_release_at)}`, 'info');
                    searchBtn = el('button', { class: 'btn sm', style: 'opacity:0.55;', title: 'Not released yet — click to force interactive search', onclick: () => window.openInteractiveSearch(itemId, { node_id: ep.id }) }, 'Search');
                  } else {
                    epPill = pill('Released · Missing', 'warn');
                    searchBtn = el('button', { class: 'btn primary sm', onclick: () => window.openInteractiveSearch(itemId, { node_id: ep.id }) }, 'Search');
                  }
                  return el('tr', {},
                    el('td', { class: 'mono', text: 'E' + String(ep.secondary_index ?? 0).padStart(2, '0') }),
                    el('td', { text: ep.title || '-' }),
                    el('td', { class: 'mono small', text: ep.air_or_release_at ? `${fmtDate(ep.air_or_release_at)} (${fmtRelative(ep.air_or_release_at)})` : 'TBA' }),
                    el('td', {}, epPill),
                    el('td', {}, el('button', {
                      class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
                      onclick: async () => {
                        await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/nodes/${encodeURIComponent(ep.id)}`, {
                          method: 'PATCH',
                          headers: { 'Content-Type': 'application/json' },
                          body: JSON.stringify({ monitored: !ep.monitored }),
                        });
                        loadDrawerData();
                      },
                    }, ep.monitored ? 'Yes' : 'No')),
                    el('td', {}, searchBtn)
                  );
                }))
              )
            )
          );
        })
      );
      return;
    }

    // Movie drawer
    const mm = data.movie_meta || {};
    const stages = [
      { key: 'announced', label: 'Announced', date: null, reached: true },
      { key: 'in_cinemas', label: 'In Cinemas', date: mm.in_cinemas, reached: Boolean(mm.in_cinemas && new Date(mm.in_cinemas) <= new Date()) },
      { key: 'digital', label: 'Digital', date: mm.digital_release, reached: Boolean(mm.digital_release && new Date(mm.digital_release) <= new Date()) },
      { key: 'physical', label: 'Physical', date: mm.physical_release, reached: Boolean(mm.physical_release && new Date(mm.physical_release) <= new Date()) },
    ];
    body.replaceChildren(
      el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
        el('div', { class: 'flex' },
          pill(data.available_now ? 'Availability Met' : 'Waiting Window', data.available_now ? 'ok' : 'warn'),
          pill('MinAvail: ' + (mm.minimum_availability || 'released'), 'info'),
          mm.collection_title ? pill(mm.collection_title, 'violet') : null,
          ...(data.tags || []).map(t => pill('#' + t, 'muted'))
        ),
        mm.overview ? el('div', { class: 'small soft', text: mm.overview }) : null
      ),
      el('div', { class: 'avail-stepper' }, ...stages.map(st =>
        el('div', { class: 'avail-step' + (st.reached ? ' reached' : '') },
          el('span', { class: 'step-dot' }),
          el('strong', { class: 'small', text: st.label }),
          el('span', { class: 'mono small muted', text: fmtDate(st.date) })
        )
      )),
      el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
        el('strong', { class: 'small', text: `Tracked Files (${(data.files || []).length})` }),
        ...(data.files || []).length === 0
          ? [el('div', { class: 'small muted', text: 'No movie file on disk yet.' })]
          : (data.files || []).map(f => el('div', { class: 'subbox row', style: 'padding:8px 10px;' },
            el('div', { class: 'mono small soft trunc', text: f.path || '-' }),
            el('div', { class: 'flex' }, pill(f.quality_label || '-', 'info'), pill(fmtBytes(f.size_bytes), 'muted'))
          ))
      )
    );
  }

  async function applyRenameFromDrawer(itemId, dryRun) {
    try {
      const res = await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/rename-apply`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dry_run: dryRun }),
      });
      toast(`${dryRun ? 'Dry-run' : 'Applied'}: ${(res.renamed || []).length} renamed, ${(res.skipped || []).length} skipped`, 'ok');
      renderDrawerBody();
    } catch (_) {}
  }

  // ---- CALENDAR (HUMAN-FACTORS MULTI-VIEW WORKSPACE) ----
  function parseDateKey(ymd) {
    const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(ymd || '').slice(0, 10));
    if (!m) return null;
    return new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
  }
  window.loadCalendar = loadCalendar;

  function toDateKey(d) {
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
  }

  function addDays(ymd, delta) {
    const d = parseDateKey(ymd) || new Date();
    d.setDate(d.getDate() + delta);
    return toDateKey(d);
  }

  function startOfMonth(ymd) {
    const d = parseDateKey(ymd) || new Date();
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-01`;
  }

  function addMonths(ymd, delta) {
    const d = parseDateKey(ymd) || new Date();
    const day = d.getDate();
    const target = new Date(d.getFullYear(), d.getMonth() + delta, 1);
    const maxDay = new Date(target.getFullYear(), target.getMonth() + 1, 0).getDate();
    target.setDate(Math.min(day, maxDay));
    return toDateKey(target);
  }

  function startOfWeek(ymd, weekStart) {
    const d = parseDateKey(ymd) || new Date();
    const dow = d.getDay();
    const diff = (dow - weekStart + 7) % 7;
    d.setDate(d.getDate() - diff);
    return toDateKey(d);
  }

  function daysBetween(aYmd, bYmd) {
    const ma = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(aYmd || ''));
    const mb = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(bYmd || ''));
    if (!ma || !mb) return 0;
    const ua = Date.UTC(Number(ma[1]), Number(ma[2]) - 1, Number(ma[3]));
    const ub = Date.UTC(Number(mb[1]), Number(mb[2]) - 1, Number(mb[3]));
    return Math.round((ub - ua) / 86400000);
  }

  function formatRelativeDay(ymd, todayKey) {
    const diff = daysBetween(todayKey, ymd);
    if (diff === 0) return 'Today';
    if (diff === 1) return 'Tomorrow';
    if (diff === -1) return 'Yesterday';
    if (diff > 1) return `in ${diff}d`;
    return `${Math.abs(diff)}d ago`;
  }

  function formatHumanDay(ymd, includeWeekday = true) {
    const d = parseDateKey(ymd);
    if (!d) return ymd || '-';
    return d.toLocaleDateString(undefined, includeWeekday
      ? { weekday: 'long', month: 'short', day: 'numeric', year: 'numeric' }
      : { month: 'short', day: 'numeric', year: 'numeric' });
  }

  function extractAirTimeLocal(item) {
    const raw = item.air_date_utc || item.release_time_utc;
    if (!raw) return null;
    const s = String(raw);
    const dt = new Date(s);
    if (Number.isNaN(dt.getTime())) return null;
    const isUtcMidnight = dt.getUTCHours() === 0 && dt.getUTCMinutes() === 0 && dt.getUTCSeconds() === 0;
    if (item.has_exact_time === false || (item.has_exact_time == null && isUtcMidnight)) return null;
    return dt.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
  }

  function classifyCalendarItem(item, todayKey) {
    const dateKey = String(item.release_date || item.air_date_utc || item.release_time_utc || '').slice(0, 10);
    const kind = item.kind === 'movie' ? 'movie' : 'tv';
    const evType = item.event_type || item.milestone || (kind === 'tv' ? 'episode_air' : 'digital_release');

    let milestoneGroup = 'episode';
    let shortBadge = 'EP';
    let badgeText = 'Episode';
    if (kind === 'tv' && (evType === 'episode_air' || item.season != null || item.episode != null)) {
      milestoneGroup = 'episode';
      const s = String(item.season ?? 0).padStart(2, '0');
      const e = String(item.episode ?? 0).padStart(2, '0');
      shortBadge = item.season != null && item.episode != null ? `S${s}E${e}` : 'TV';
      badgeText = shortBadge;
    } else if (evType === 'in_cinemas' || evType === 'theatrical') {
      milestoneGroup = 'cinema';
      shortBadge = 'Cinema';
      badgeText = 'In Cinemas';
    } else if (evType === 'digital_release' || evType === 'digital') {
      milestoneGroup = 'digital';
      shortBadge = 'Digital';
      badgeText = 'Digital / VOD';
    } else if (evType === 'physical_release' || evType === 'physical_bluray' || evType === 'physical_4k') {
      milestoneGroup = 'physical';
      shortBadge = evType === 'physical_4k' ? '4K UHD' : 'Disc';
      badgeText = evType === 'physical_4k' ? '4K UHD' : 'Physical / Disc';
    } else if (evType === 'streaming') {
      milestoneGroup = 'streaming';
      shortBadge = 'Stream';
      badgeText = 'Streaming';
    } else if (kind === 'movie') {
      milestoneGroup = 'digital';
      shortBadge = 'Movie';
      badgeText = 'Movie Release';
    }

    const monitored = item.monitored !== false;
    let stateKey = 'upcoming';
    let label = 'Upcoming';
    let tone = kind === 'movie' ? 'violet' : 'info';
    let rail = kind === 'movie' ? 'cal-rail-upcoming-movie' : 'cal-rail-upcoming-tv';

    if (!monitored) {
      stateKey = 'unmonitored';
      label = 'Unmonitored';
      tone = 'muted';
      rail = 'cal-rail-unmonitored';
    } else if (item.has_file) {
      stateKey = 'downloaded';
      if (item.cutoff_met === false) {
        label = 'Upgradeable';
        tone = 'info';
        rail = 'cal-rail-upgrade';
      } else {
        label = 'Downloaded';
        tone = 'ok';
        rail = 'cal-rail-downloaded';
      }
    } else if (dateKey && dateKey === todayKey) {
      stateKey = 'today';
      label = kind === 'tv' ? 'Airs Today' : 'Releases Today';
      tone = 'warn';
      rail = 'cal-rail-today';
    } else if (dateKey && dateKey < todayKey) {
      stateKey = 'missing';
      label = 'Missing';
      tone = 'bad';
      rail = 'cal-rail-missing';
    }

    const primaryTitle = kind === 'tv'
      ? (item.series_title || item.title || 'Untitled Series')
      : `${item.title || 'Untitled Film'}${item.year ? ' (' + item.year + ')' : ''}`;
    const secondaryTitle = kind === 'tv'
      ? (item.series_title && item.title && item.title !== item.series_title ? item.title : '')
      : [badgeText, item.certification].filter(Boolean).join(' · ');
    const airTimeLocal = extractAirTimeLocal(item);
    const metaParts = [
      item.network || item.studio,
      airTimeLocal,
      item.runtime ? `${item.runtime}m` : null,
      item.quality_profile,
    ].filter(Boolean);

    return {
      dateKey,
      kind,
      monitored,
      stateKey,
      label,
      tone,
      rail,
      milestoneGroup,
      shortBadge,
      badgeText,
      airTimeLocal,
      primaryTitle,
      secondaryTitle,
      metaText: metaParts.join(' · '),
    };
  }

  function computeCalendarWindow(view, anchorDate, weekStart) {
    if (view === 'month') {
      const firstOfMonth = startOfMonth(anchorDate);
      const d = parseDateKey(firstOfMonth);
      const lastOfMonth = toDateKey(new Date(d.getFullYear(), d.getMonth() + 1, 0));
      const gridStart = startOfWeek(firstOfMonth, weekStart);
      const endWeekStart = startOfWeek(lastOfMonth, weekStart);
      const gridEnd = addDays(endWeekStart, 6);
      return { start: gridStart, end: gridEnd, firstOfMonth, lastOfMonth };
    }
    if (view === 'week') {
      const ws = startOfWeek(anchorDate, weekStart);
      return { start: ws, end: addDays(ws, 6) };
    }
    return { start: addDays(anchorDate, -14), end: addDays(anchorDate, 45) };
  }

  function formatCalendarPeriodTitle(view, anchorDate, win) {
    if (view === 'month') {
      const d = parseDateKey(startOfMonth(anchorDate));
      return d ? d.toLocaleDateString(undefined, { month: 'long', year: 'numeric' }) : anchorDate;
    }
    if (view === 'week') {
      const s = parseDateKey(win.start);
      const e = parseDateKey(win.end);
      if (!s || !e) return `${win.start} – ${win.end}`;
      const sameMonth = s.getMonth() === e.getMonth() && s.getFullYear() === e.getFullYear();
      const sStr = s.toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
      const eStr = e.toLocaleDateString(undefined, sameMonth
        ? { day: 'numeric', year: 'numeric' }
        : { month: 'short', day: 'numeric', year: 'numeric' });
      return `${sStr} – ${eStr}`;
    }
    if (view === 'agenda') return 'Release Agenda';
    return 'Release Forecast & Triage';
  }

  function syncCalendarControls() {
    const cal = state.calendar;
    document.querySelectorAll('#cal-view-switch .seg-btn').forEach(b => {
      b.classList.toggle('active', b.dataset.calView === cal.view);
    });
    document.querySelectorAll('#cal-kind-switch .seg-btn').forEach(b => {
      b.classList.toggle('active', (b.dataset.calKind || '') === cal.kind);
    });
    const wkBtn = document.getElementById('cal-week-start-btn');
    if (wkBtn) {
      wkBtn.classList.toggle('hidden', cal.view !== 'month' && cal.view !== 'week');
      wkBtn.textContent = cal.weekStart === 1 ? 'Mon Start' : 'Sun Start';
    }
    const msSel = document.getElementById('cal-milestone-filter');
    if (msSel) msSel.value = cal.milestone;
    const searchInp = document.getElementById('cal-search');
    if (searchInp && searchInp.value !== cal.q) searchInp.value = cal.q;
    const unmon = document.getElementById('cal-include-unmonitored');
    if (unmon) unmon.checked = cal.includeUnmonitored;
    const dateInp = document.getElementById('cal-date-jump');
    if (dateInp) dateInp.value = cal.selectedDate || cal.anchorDate;
  }

  window.setCalendarView = (view) => {
    if (!['month', 'week', 'agenda', 'forecast'].includes(view)) return;
    state.calendar.view = view;
    saveCalendarPrefs();
    loadCalendar(false);
  };

  window.setCalendarKind = (kind) => {
    state.calendar.kind = kind || '';
    renderCalendar();
  };

  window.setCalendarStatusFilter = (status) => {
    state.calendar.statusFilter = status || 'all';
    renderCalendar();
  };

  window.onCalendarFilterChange = () => {
    state.calendar.milestone = document.getElementById('cal-milestone-filter')?.value || '';
    renderCalendar();
  };

  window.onCalendarSearchInput = () => debounce('cal-search', () => {
    state.calendar.q = document.getElementById('cal-search')?.value.trim() || '';
    renderCalendar();
  }, 120);

  window.onCalendarUnmonitoredChange = () => {
    state.calendar.includeUnmonitored = Boolean(document.getElementById('cal-include-unmonitored')?.checked);
    saveCalendarPrefs();
    loadCalendar(true);
  };

  window.toggleCalendarWeekStart = () => {
    state.calendar.weekStart = state.calendar.weekStart === 1 ? 0 : 1;
    saveCalendarPrefs();
    loadCalendar(false);
  };

  window.stepCalendarPeriod = (delta) => {
    const cal = state.calendar;
    if (cal.view === 'month') cal.anchorDate = addMonths(cal.anchorDate, delta);
    else if (cal.view === 'week') cal.anchorDate = addDays(cal.anchorDate, delta * 7);
    else cal.anchorDate = addDays(cal.anchorDate, delta * 14);
    cal.selectedDate = cal.anchorDate;
    loadCalendar(false);
  };

  window.jumpCalendarToday = () => {
    const today = localTodayKey();
    state.calendar.anchorDate = today;
    state.calendar.selectedDate = today;
    loadCalendar(false);
  };

  window.jumpCalendarToDate = (ymd) => {
    if (!/^\d{4}-\d{2}-\d{2}$/.test(ymd || '')) return;
    state.calendar.anchorDate = ymd;
    state.calendar.selectedDate = ymd;
    loadCalendar(false);
  };

  window.selectCalendarDay = (ymd) => {
    if (!ymd) return;
    state.calendar.selectedDate = ymd;
    if (state.calendar.view === 'month') {
      const mAnchor = startOfMonth(state.calendar.anchorDate).slice(0, 7);
      if (ymd.slice(0, 7) !== mAnchor) {
        state.calendar.anchorDate = ymd;
        loadCalendar(false);
        return;
      }
    }
    renderCalendar();
  };

  async function loadCalendar(force = false) {
    syncCalendarControls();
    const cal = state.calendar;
    const win = computeCalendarWindow(cal.view, cal.anchorDate, cal.weekStart);
    const covered = !force
      && cal.loadedRange
      && cal.loadedRange.includeUnmonitored === cal.includeUnmonitored
      && cal.loadedRange.start <= win.start
      && cal.loadedRange.end >= win.end;

    if (!covered) {
      const stage = document.getElementById('cal-stage');
      if (stage && cal.items.length === 0) {
        stage.replaceChildren(el('div', { class: 'empty-state', text: 'Loading calendar releases...' }));
      }
      try {
        const fetchStart = cal.view === 'month' ? addDays(win.start, -7) : win.start;
        const fetchEnd = cal.view === 'month' ? addDays(win.end, 7) : win.end;
        const url = `/api/v1/calendar?start=${encodeURIComponent(fetchStart + 'T00:00:00Z')}`
          + `&end=${encodeURIComponent(fetchEnd + 'T23:59:59Z')}`
          + `&include_unmonitored=${cal.includeUnmonitored ? 'true' : 'false'}`;
        const d = await apiJson(url);
        cal.items = d.items || [];
        cal.loadedRange = { start: fetchStart, end: fetchEnd, includeUnmonitored: cal.includeUnmonitored };
        const badge = document.getElementById('nav-badge-calendar');
        if (badge) {
          badge.textContent = String(cal.items.length);
          badge.classList.remove('hidden');
        }
      } catch (_) {
        return;
      }
    }
    renderCalendar();
  }

  function getFilteredCalendarItems() {
    const cal = state.calendar;
    const todayKey = localTodayKey();
    const win = computeCalendarWindow(cal.view, cal.anchorDate, cal.weekStart);
    const qNeedle = cal.q.toLowerCase();

    const inWindow = [];
    for (const raw of cal.items) {
      const meta = classifyCalendarItem(raw, todayKey);
      if (!meta.dateKey) continue;
      if (meta.dateKey < win.start || meta.dateKey > win.end) continue;
      if (cal.kind && meta.kind !== cal.kind) continue;
      if (cal.milestone && meta.milestoneGroup !== cal.milestone) continue;
      if (qNeedle) {
        const hay = `${meta.primaryTitle} ${meta.secondaryTitle} ${meta.metaText} ${meta.badgeText}`.toLowerCase();
        if (!hay.includes(qNeedle)) continue;
      }
      inWindow.push({ raw, meta });
    }

    const counts = { all: inWindow.length, missing: 0, today: 0, upcoming: 0, downloaded: 0 };
    for (const entry of inWindow) {
      if (entry.meta.stateKey === 'missing') counts.missing++;
      else if (entry.meta.stateKey === 'today') counts.today++;
      else if (entry.meta.stateKey === 'upcoming') counts.upcoming++;
      else if (entry.meta.stateKey === 'downloaded') counts.downloaded++;
    }

    const visible = cal.statusFilter === 'all'
      ? inWindow
      : inWindow.filter(entry => entry.meta.stateKey === cal.statusFilter);

    return { win, todayKey, counts, visible };
  }

  function renderCalendarStatusChips(counts) {
    const box = document.getElementById('cal-status-chips');
    if (!box) return;
    const defs = [
      { id: 'all', label: 'All', dot: 'all', count: counts.all },
      { id: 'missing', label: 'Missing', dot: 'missing', count: counts.missing },
      { id: 'today', label: 'Today', dot: 'today', count: counts.today },
      { id: 'upcoming', label: 'Upcoming', dot: 'upcoming', count: counts.upcoming },
      { id: 'downloaded', label: 'Downloaded', dot: 'downloaded', count: counts.downloaded },
    ];
    box.replaceChildren(...defs.map(d =>
      el('button', {
        class: 'cal-pulse-chip' + (state.calendar.statusFilter === d.id ? ' active' : ''),
        type: 'button',
        onclick: () => window.setCalendarStatusFilter(d.id),
      },
        el('span', { class: 'cal-dot ' + d.dot }),
        el('span', { text: d.label }),
        el('span', { class: 'cal-pulse-count', text: d.count })
      )
    ));
  }

  function renderCalendarCard(entry, opts = {}) {
    const { raw, meta } = entry;
    const catId = raw.catalog_item_id || (raw.source !== 'horizon' ? raw.id : null);
    const showDatePill = Boolean(opts.showDate);
    const todayKey = opts.todayKey || localTodayKey();

    return el('article', {
      class: `cal-card ${meta.rail}`,
      onclick: () => catId && openItemDrawer(meta.kind, catId),
    },
      el('div', { class: 'cal-card-top' },
        el('div', { style: 'min-width:0;display:flex;flex-direction:column;gap:3px;' },
          el('div', { class: 'flex', style: 'gap:6px;' },
            pill(meta.shortBadge, meta.kind === 'tv' ? 'info' : 'violet'),
            showDatePill ? pill(`${meta.dateKey} (${formatRelativeDay(meta.dateKey, todayKey)})`, 'muted') : null
          ),
          el('div', { class: 'cal-card-title', text: meta.primaryTitle }),
          meta.secondaryTitle ? el('div', { class: 'cal-card-sub', text: meta.secondaryTitle }) : null
        ),
        pill(meta.label, meta.tone)
      ),
      el('div', { class: 'cal-card-meta' },
        el('span', { class: 'small muted trunc', text: meta.metaText || (meta.kind === 'tv' ? 'TV Series' : 'Movie') }),
        catId ? el('div', { class: 'flex', style: 'gap:6px;' },
          el('button', {
            class: 'btn sm',
            type: 'button',
            onclick: (ev) => {
              ev.stopPropagation();
              window.openInteractiveSearch(catId, raw.node_id ? { node_id: raw.node_id } : {});
            },
          }, 'Search')
        ) : null
      )
    );
  }

  function renderCalendar() {
    syncCalendarControls();
    const cal = state.calendar;
    const { win, todayKey, counts, visible } = getFilteredCalendarItems();

    const titleEl = document.getElementById('cal-period-title');
    if (titleEl) titleEl.textContent = formatCalendarPeriodTitle(cal.view, cal.anchorDate, win);

    const summaryEl = document.getElementById('cal-summary');
    if (summaryEl) {
      summaryEl.textContent = `${visible.length} of ${counts.all} event(s) · ${win.start} to ${win.end}`;
    }

    renderCalendarStatusChips(counts);

    const stage = document.getElementById('cal-stage');
    if (!stage) return;

    if (cal.view === 'month') renderCalendarMonth(stage, win, todayKey, visible);
    else if (cal.view === 'week') renderCalendarWeek(stage, win, todayKey, visible);
    else if (cal.view === 'agenda') renderCalendarAgenda(stage, todayKey, visible);
    else renderCalendarForecast(stage, todayKey, visible);
  }

  function renderCalendarMonth(stage, win, todayKey, visible) {
    const cal = state.calendar;
    if (cal.selectedDate < win.start || cal.selectedDate > win.end) {
      cal.selectedDate = (todayKey >= win.start && todayKey <= win.end)
        ? todayKey
        : (win.firstOfMonth || win.start);
    }

    const byDate = new Map();
    for (const entry of visible) {
      if (!byDate.has(entry.meta.dateKey)) byDate.set(entry.meta.dateKey, []);
      byDate.get(entry.meta.dateKey).push(entry);
    }

    const weekdayNames = cal.weekStart === 1
      ? ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun']
      : ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];

    const headRow = el('div', { class: 'cal-weekday-row' },
      ...weekdayNames.map((name, idx) => {
        const dow = (cal.weekStart + idx) % 7;
        const isWknd = dow === 0 || dow === 6;
        return el('div', { class: 'cal-weekday-head' + (isWknd ? ' is-weekend' : ''), text: name });
      })
    );

    const cells = [];
    const totalDays = daysBetween(win.start, win.end) + 1;
    const monthPrefix = (win.firstOfMonth || cal.anchorDate).slice(0, 7);

    for (let i = 0; i < totalDays; i++) {
      const ymd = addDays(win.start, i);
      const d = parseDateKey(ymd);
      const dow = d.getDay();
      const isWknd = dow === 0 || dow === 6;
      const isOutside = ymd.slice(0, 7) !== monthPrefix;
      const isToday = ymd === todayKey;
      const isSelected = ymd === cal.selectedDate;
      const dayEntries = byDate.get(ymd) || [];

      const dotStates = [];
      if (dayEntries.some(e => e.meta.stateKey === 'missing')) dotStates.push('missing');
      if (dayEntries.some(e => e.meta.stateKey === 'today')) dotStates.push('today');
      if (dayEntries.some(e => e.meta.stateKey === 'upcoming')) dotStates.push('upcoming');
      if (dayEntries.some(e => e.meta.stateKey === 'downloaded')) dotStates.push('downloaded');

      const maxShown = 3;
      const shown = dayEntries.slice(0, maxShown);
      const overflow = dayEntries.length - shown.length;

      cells.push(el('div', {
        class: 'cal-day-cell'
          + (isWknd ? ' is-weekend' : '')
          + (isOutside ? ' is-outside' : '')
          + (isToday ? ' is-today' : '')
          + (isSelected ? ' is-selected' : ''),
        onclick: () => window.selectCalendarDay(ymd),
      },
        el('div', { class: 'cal-day-head' },
          el('span', { class: 'cal-day-num', text: d.getDate() }),
          el('div', { class: 'cal-day-dots' },
            ...dotStates.slice(0, 3).map(st => el('span', { class: 'cal-dot ' + st })),
            dayEntries.length > 0 ? el('span', { class: 'cal-micro-count', text: dayEntries.length }) : null
          )
        ),
        el('div', { class: 'cal-cell-events' },
          ...shown.map(({ raw, meta }) => {
            const catId = raw.catalog_item_id || (raw.source !== 'horizon' ? raw.id : null);
            return el('button', {
              class: `cal-cell-ev ${meta.rail}`,
              type: 'button',
              title: `${meta.primaryTitle}${meta.secondaryTitle ? ' — ' + meta.secondaryTitle : ''} (${meta.label})`,
              onclick: (ev) => {
                ev.stopPropagation();
                state.calendar.selectedDate = ymd;
                if (catId) openItemDrawer(meta.kind, catId);
                else renderCalendar();
              },
            },
              el('span', { class: 'cal-cell-tag', text: meta.shortBadge }),
              el('span', { class: 'cal-cell-title', text: meta.primaryTitle })
            );
          }),
          overflow > 0 ? el('button', {
            class: 'cal-cell-more',
            type: 'button',
            text: `+${overflow} more`,
            onclick: (ev) => {
              ev.stopPropagation();
              window.selectCalendarDay(ymd);
            },
          }) : null
        )
      ));
    }

    const selectedEntries = byDate.get(cal.selectedDate) || [];
    const inspector = el('aside', { class: 'cal-inspector', 'aria-label': 'Selected day inspector' },
      el('div', { class: 'cal-inspector-head' },
        el('div', { style: 'min-width:0;' },
          el('div', { class: 'flex', style: 'gap:6px;' },
            el('strong', { text: formatHumanDay(cal.selectedDate, true) }),
            pill(formatRelativeDay(cal.selectedDate, todayKey), cal.selectedDate === todayKey ? 'warn' : 'muted')
          ),
          el('div', { class: 'small muted', text: `${selectedEntries.length} release(s) scheduled` })
        ),
        el('div', { class: 'flex', style: 'gap:4px;' },
          el('button', {
            class: 'btn sm',
            type: 'button',
            title: 'Previous day',
            onclick: () => window.selectCalendarDay(addDays(cal.selectedDate, -1)),
          }, '‹'),
          el('button', {
            class: 'btn sm',
            type: 'button',
            title: 'Next day',
            onclick: () => window.selectCalendarDay(addDays(cal.selectedDate, 1)),
          }, '›')
        )
      ),
      el('div', { class: 'cal-inspector-list' },
        ...(selectedEntries.length === 0
          ? [el('div', { class: 'empty-state', style: 'padding:24px 12px;', text: 'No releases match filters for this day.' })]
          : selectedEntries.map(entry => renderCalendarCard(entry, { todayKey })))
      )
    );

    stage.replaceChildren(
      el('div', { class: 'cal-month-layout' },
        el('div', { class: 'cal-month-surface' }, headRow, el('div', { class: 'cal-month-grid' }, ...cells)),
        inspector
      )
    );
  }

  function renderCalendarWeek(stage, win, todayKey, visible) {
    const byDate = new Map();
    for (const entry of visible) {
      if (!byDate.has(entry.meta.dateKey)) byDate.set(entry.meta.dateKey, []);
      byDate.get(entry.meta.dateKey).push(entry);
    }

    const cols = [];
    for (let i = 0; i < 7; i++) {
      const ymd = addDays(win.start, i);
      const d = parseDateKey(ymd);
      const isToday = ymd === todayKey;
      const dayEntries = byDate.get(ymd) || [];
      const wkLabel = d.toLocaleDateString(undefined, { weekday: 'short' });
      const dateLabel = d.toLocaleDateString(undefined, { month: 'short', day: 'numeric' });

      cols.push(el('div', { class: 'cal-week-col' + (isToday ? ' is-today' : '') },
        el('div', { class: 'cal-week-col-head' },
          el('div', {},
            el('div', { class: 'cal-week-dayname', text: wkLabel }),
            el('div', { class: 'cal-week-daydate', text: dateLabel })
          ),
          isToday ? pill('TODAY', 'warn') : pill(String(dayEntries.length), 'muted')
        ),
        el('div', { class: 'cal-week-col-body' },
          ...(dayEntries.length === 0
            ? [el('div', { class: 'cal-week-empty', text: 'Quiet day' })]
            : dayEntries.map(({ raw, meta }) => {
              const catId = raw.catalog_item_id || (raw.source !== 'horizon' ? raw.id : null);
              return el('article', {
                class: `cal-week-card ${meta.rail}`,
                onclick: () => catId && openItemDrawer(meta.kind, catId),
              },
                el('div', { class: 'row', style: 'gap:4px;' },
                  pill(meta.shortBadge, meta.kind === 'tv' ? 'info' : 'violet'),
                  pill(meta.label, meta.tone)
                ),
                el('div', { class: 'cal-week-card-title', text: meta.primaryTitle }),
                meta.secondaryTitle ? el('div', { class: 'small muted trunc', text: meta.secondaryTitle }) : null,
                el('div', { class: 'row', style: 'margin-top:auto;padding-top:4px;' },
                  el('span', { class: 'small muted trunc', text: meta.airTimeLocal || meta.metaText || '' }),
                  catId ? el('button', {
                    class: 'btn sm',
                    type: 'button',
                    onclick: (ev) => {
                      ev.stopPropagation();
                      window.openInteractiveSearch(catId, raw.node_id ? { node_id: raw.node_id } : {});
                    },
                  }, 'Search') : null
                )
              );
            }))
        )
      ));
    }

    stage.replaceChildren(el('div', { class: 'cal-week-board' }, ...cols));
  }

  function renderAgendaDayBlock(dateStr, rows, todayKey) {
    const d = parseDateKey(dateStr);
    const mon = d ? d.toLocaleDateString(undefined, { month: 'short' }) : '-';
    const dayNum = d ? String(d.getDate()).padStart(2, '0') : '--';
    const isToday = dateStr === todayKey;
    const rel = formatRelativeDay(dateStr, todayKey);
    const dlCount = rows.filter(r => r.meta.stateKey === 'downloaded').length;
    const missCount = rows.filter(r => r.meta.stateKey === 'missing').length;

    return el('div', { class: 'cal-agenda-day' + (isToday ? ' is-today' : '') },
      el('div', { class: 'cal-agenda-day-head' },
        el('div', { class: 'flex', style: 'gap:10px;' },
          el('div', { class: 'cal-date-badge' },
            el('span', { class: 'cal-date-badge-mon', text: mon }),
            el('span', { class: 'cal-date-badge-num', text: dayNum })
          ),
          el('div', {},
            el('div', { class: 'flex', style: 'gap:8px;' },
              el('strong', { text: formatHumanDay(dateStr, true) }),
              pill(rel, isToday ? 'warn' : (dateStr < todayKey ? 'muted' : 'info'))
            ),
            el('div', { class: 'small muted', text: `${rows.length} release(s)` })
          )
        ),
        el('div', { class: 'flex', style: 'gap:6px;' },
          missCount > 0 ? pill(`${missCount} missing`, 'bad') : null,
          dlCount > 0 ? pill(`${dlCount} downloaded`, 'ok') : null
        )
      ),
      el('div', { class: 'cal-cards-grid' }, ...rows.map(r => renderCalendarCard(r, { todayKey })))
    );
  }

  function renderCalendarAgenda(stage, todayKey, visible) {
    if (visible.length === 0) {
      stage.replaceChildren(el('div', { class: 'empty-state', text: 'No releases match current filters in this window.' }));
      return;
    }

    const groups = new Map();
    for (const entry of visible) {
      if (!groups.has(entry.meta.dateKey)) groups.set(entry.meta.dateKey, []);
      groups.get(entry.meta.dateKey).push(entry);
    }

    const pastDays = [];
    const currentAndFutureDays = [];
    for (const [dateStr, rows] of groups.entries()) {
      if (dateStr < todayKey) pastDays.push([dateStr, rows]);
      else currentAndFutureDays.push([dateStr, rows]);
    }

    const nodes = [];
    if (pastDays.length > 0) {
      const expandPastByDefault = currentAndFutureDays.length === 0
        || state.calendar.statusFilter === 'missing'
        || state.calendar.statusFilter === 'downloaded';
      const pastEventsCount = pastDays.reduce((acc, [, r]) => acc + r.length, 0);
      const pastMissing = pastDays.reduce((acc, [, r]) => acc + r.filter(x => x.meta.stateKey === 'missing').length, 0);
      nodes.push(
        el('details', { class: 'cal-collapse-group', open: expandPastByDefault },
          el('summary', {},
            el('div', { class: 'flex', style: 'gap:8px;' },
              el('span', { text: `Earlier in Window (${pastDays.length} days · ${pastEventsCount} releases)` }),
              pastMissing > 0 ? pill(`${pastMissing} missing`, 'bad') : null
            ),
            el('span', { class: 'small muted', text: 'Click to toggle history' })
          ),
          el('div', { class: 'cal-collapse-body' }, ...pastDays.map(([dt, rows]) => renderAgendaDayBlock(dt, rows, todayKey)))
        )
      );
    }

    for (const [dt, rows] of currentAndFutureDays) {
      nodes.push(renderAgendaDayBlock(dt, rows, todayKey));
    }

    stage.replaceChildren(el('div', { class: 'cal-agenda-wrap' }, ...nodes));
  }

  function renderCalendarForecast(stage, todayKey, visible) {
    if (visible.length === 0) {
      stage.replaceChildren(el('div', { class: 'empty-state', text: 'No releases match current filters in this window.' }));
      return;
    }

    const weekHorizon = addDays(todayKey, 7);
    const missing = [];
    const todayItems = [];
    const next7 = [];
    const later = [];
    const acquired = [];

    for (const entry of visible) {
      const { dateKey, stateKey } = entry.meta;
      if (stateKey === 'missing') missing.push(entry);
      else if (stateKey === 'downloaded') acquired.push(entry);
      else if (dateKey === todayKey) todayItems.push(entry);
      else if (dateKey > todayKey && dateKey <= weekHorizon) next7.push(entry);
      else if (dateKey > weekHorizon) later.push(entry);
      else acquired.push(entry);
    }

    // Newest missing releases first for immediate triage
    missing.sort((a, b) => b.meta.dateKey.localeCompare(a.meta.dateKey));
    acquired.sort((a, b) => b.meta.dateKey.localeCompare(a.meta.dateKey));

    const makeSection = (title, tone, entries, extraCls = '') => {
      if (entries.length === 0) return null;
      return el('section', { class: `cal-forecast-section ${extraCls}` },
        el('div', { class: 'cal-forecast-head' },
          el('div', { class: 'flex', style: 'gap:8px;' },
            el('strong', { text: title }),
            pill(String(entries.length), tone)
          )
        ),
        el('div', { class: 'cal-cards-grid' }, ...entries.map(e => renderCalendarCard(e, { showDate: true, todayKey })))
      );
    };

    const sections = [
      makeSection('Needs Attention — Aired & Missing', 'bad', missing, 'is-urgent'),
      makeSection('Dropping Today', 'warn', todayItems, 'is-today'),
      makeSection('Next 7 Days', 'info', next7),
      makeSection('Later in Window', 'muted', later),
    ].filter(Boolean);

    if (acquired.length > 0) {
      sections.push(
        el('details', { class: 'cal-collapse-group', open: sections.length === 0 || state.calendar.statusFilter === 'downloaded' },
          el('summary', {},
            el('div', { class: 'flex', style: 'gap:8px;' },
              el('span', { text: 'Completed & Past Unmonitored' }),
              pill(String(acquired.length), 'ok')
            ),
            el('span', { class: 'small muted', text: 'Click to toggle' })
          ),
          el('div', { class: 'cal-collapse-body' },
            el('div', { class: 'cal-cards-grid' }, ...acquired.map(e => renderCalendarCard(e, { showDate: true, todayKey })))
          )
        )
      );
    }

    stage.replaceChildren(el('div', { class: 'cal-forecast-wrap' }, ...sections));
  }

  window.exportCalendarIcs = () => {
    const { visible } = getFilteredCalendarItems();
    if (!visible.length) {
      toast('No visible calendar events to export.', 'warn');
      return;
    }
    const escIcs = (s) => String(s || '')
      .replace(/\\/g, '\\\\')
      .replace(/;/g, '\\;')
      .replace(/,/g, '\\,')
      .replace(/\r?\n/g, '\\n');
    const stamp = new Date().toISOString().replace(/[-:]/g, '').replace(/\.\d+Z$/, 'Z');
    const lines = [
      'BEGIN:VCALENDAR',
      'VERSION:2.0',
      'PRODID:-//Monarr//Release Calendar//EN',
      'CALSCALE:GREGORIAN',
      'X-WR-CALNAME:Monarr Release Calendar',
    ];
    visible.forEach(({ raw, meta }, idx) => {
      const dCompact = meta.dateKey.replace(/-/g, '');
      const nextCompact = addDays(meta.dateKey, 1).replace(/-/g, '');
      const uid = `${raw.node_id || raw.catalog_item_id || raw.id || idx}-${dCompact}@monarr.local`;
      const summary = meta.secondaryTitle
        ? `${meta.primaryTitle} (${meta.shortBadge}) - ${meta.secondaryTitle}`
        : `${meta.primaryTitle} (${meta.shortBadge})`;
      const desc = [meta.badgeText, meta.label, meta.metaText].filter(Boolean).join(' | ');
      lines.push(
        'BEGIN:VEVENT',
        `UID:${escIcs(uid)}`,
        `DTSTAMP:${stamp}`,
        `DTSTART;VALUE=DATE:${dCompact}`,
        `DTEND;VALUE=DATE:${nextCompact}`,
        `SUMMARY:${escIcs(summary)}`,
        `DESCRIPTION:${escIcs(desc)}`,
        'END:VEVENT'
      );
    });
    lines.push('END:VCALENDAR');
    const blob = new Blob([lines.join('\r\n') + '\r\n'], { type: 'text/calendar;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `monarr-calendar-${state.calendar.anchorDate}.ics`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1500);
    toast(`Exported ${visible.length} event(s) to .ics`, 'ok');
  };

  function renderCalendarRow(item) {
    const todayKey = localTodayKey();
    const meta = classifyCalendarItem(item, todayKey);
    const id = item.catalog_item_id || (item.source !== 'horizon' ? item.id : null);
    return el('div', {
      class: `row ${meta.rail}`,
      style: 'padding:8px 11px;border-radius:6px;background:var(--panel);border:1px solid var(--border);cursor:pointer;',
      onclick: () => id && openItemDrawer(meta.kind, id),
    },
      el('div', { class: 'flex', style: 'min-width:0;' },
        el('span', { class: 'mono small muted', text: meta.dateKey || '-' }),
        pill(meta.shortBadge, meta.kind === 'tv' ? 'info' : 'violet'),
        el('span', {
          class: 'soft trunc',
          text: meta.secondaryTitle ? `${meta.primaryTitle} — ${meta.secondaryTitle}` : meta.primaryTitle,
        })
      ),
      el('div', { class: 'flex' },
        meta.metaText ? el('span', { class: 'small muted', text: meta.metaText }) : null,
        pill(meta.label, meta.tone)
      )
    );
  }

  // ---- HORIZON ----
  function syncHorizonControls() {
    const sub = state.horizon.sub;
    document.querySelectorAll('#horizon-subtabs .seg-btn').forEach(b => b.classList.toggle('active', b.dataset.dsub === sub));
    const showFilters = sub === 'premieres' || sub === 'recent' || sub === 'next';
    document.getElementById('horizon-month-bar').classList.toggle('hidden', sub !== 'premieres');
    document.getElementById('horizon-filter-bar').classList.toggle('hidden', !showFilters);
    document.getElementById('horizon-milestone').classList.toggle('hidden', sub !== 'premieres' && sub !== 'next');
    document.getElementById('horizon-network').classList.toggle('hidden', sub !== 'premieres' && sub !== 'recent');
    document.getElementById('horizon-genre').classList.toggle('hidden', sub !== 'premieres' && sub !== 'recent');
    document.getElementById('horizon-sort').classList.toggle('hidden', sub !== 'premieres' && sub !== 'recent');
    document.getElementById('horizon-hide-in-library-wrap').classList.toggle('hidden', sub !== 'premieres' && sub !== 'recent');
    document.getElementById('horizon-in-library-wrap').classList.toggle('hidden', sub !== 'next');
    const monthInput = document.getElementById('horizon-month-input');
    if (monthInput && state.horizon.month) monthInput.value = state.horizon.month;
  }

  function populateHorizonSelect(selectId, values, currentVal, allLabel) {
    const sel = document.getElementById(selectId);
    if (!sel) return;
    const opts = [el('option', { value: '', text: allLabel })];
    const seen = new Set();
    for (const val of (values || [])) {
      if (!val || seen.has(val)) continue;
      seen.add(val);
      opts.push(el('option', { value: val, text: val }));
    }
    if (currentVal && !seen.has(currentVal)) {
      opts.push(el('option', { value: currentVal, text: currentVal }));
    }
    sel.replaceChildren(...opts);
    sel.value = currentVal || '';
  }

  window.setHorizonSub = (sub) => {
    state.horizon.sub = sub;
    syncHorizonControls();
    loadHorizon();
  };

  window.onHorizonFilterChange = () => {
    state.horizon.kind = document.getElementById('horizon-kind').value;
    state.horizon.milestone = document.getElementById('horizon-milestone').value;
    state.horizon.network = document.getElementById('horizon-network').value;
    state.horizon.genre = document.getElementById('horizon-genre').value;
    state.horizon.sort = document.getElementById('horizon-sort').value || 'date';
    state.horizon.inLibrary = document.getElementById('horizon-in-library').checked;
    state.horizon.hideInLibrary = document.getElementById('horizon-hide-in-library').checked;
    state.horizon.q = document.getElementById('horizon-search').value;
    debounce('horizon', loadHorizon, 180);
  };

  window.stepHorizonMonth = (delta) => {
    const m = /^(\d{4})-(\d{2})$/.exec(state.horizon.month || '');
    const now = new Date();
    const y = m ? Number(m[1]) : now.getUTCFullYear();
    const mo = m ? Number(m[2]) - 1 : now.getUTCMonth();
    const shifted = new Date(Date.UTC(y, mo + delta, 1));
    const ym = shifted.getUTCFullYear() + '-' + String(shifted.getUTCMonth() + 1).padStart(2, '0');
    state.horizon.month = ym;
    const inp = document.getElementById('horizon-month-input');
    if (inp) inp.value = ym;
    loadHorizon();
  };

  window.setHorizonMonth = (ym) => {
    if (!/^\d{4}-\d{2}$/.test(ym || '')) return;
    state.horizon.month = ym;
    loadHorizon();
  };

  window.trackHorizonTitle = async (titleId) => {
    try {
      await apiJson(`/api/v1/horizon/titles/${encodeURIComponent(titleId)}/track`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: '{}',
      });
      toast('Added title to Monarr tracking', 'ok');
      refreshBadges();
      loadHorizon();
    } catch (_) {}
  };

  window.hideHorizonTitle = async (titleId) => {
    try {
      await apiJson(`/api/v1/horizon/titles/${encodeURIComponent(titleId)}/state`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ curation_state: 'ignored' }),
      });
      toast('Hidden from Horizon views', 'ok');
      loadHorizon();
    } catch (_) {}
  };

  function fmtCountdown(isoUtc, hasExact) {
    if (!isoUtc) return '-';
    const diffMs = new Date(isoUtc).getTime() - Date.now();
    if (!Number.isFinite(diffMs)) return '-';
    if (!hasExact) {
      const days = Math.ceil(diffMs / 86400000);
      if (days === 0) return 'Today';
      if (days === 1) return 'Tomorrow';
      if (days < 0) return `${Math.abs(days)}d ago`;
      return `in ${days}d`;
    }
    const mins = Math.round(diffMs / 60000);
    if (mins <= 0) return `${Math.abs(mins)}m ago`;
    const d = Math.floor(mins / 1440);
    const h = Math.floor((mins % 1440) / 60);
    const m = mins % 60;
    if (d > 0) return `${d}d ${h}h`;
    return `${h}h ${m}m`;
  }

  function milestoneLabel(m) {
    const map = {
      episode_air: ['Air', 'info'],
      theatrical: ['Theatrical', 'violet'],
      digital: ['Digital / VOD', 'ok'],
      streaming: ['Streaming', 'info'],
      physical_bluray: ['Blu-ray', 'muted'],
      physical_4k: ['4K UHD', 'warn'],
    };
    return map[m] || [m || '-', 'muted'];
  }

  function safeHttpsUrl(url) {
    return typeof url === 'string' && url.startsWith('https://') ? url : null;
  }

  function makeBackdropFallback(card) {
    return el('div', {
      class: 'horizon-backdrop-fallback',
      style: `background:${bannerGradient(card.title || card.title_id || 'horizon')};`,
      text: card.network || (card.kind === 'movie' ? 'Movie' : 'TV Series'),
    });
  }

  function renderHorizonCard(card) {
    const imgUrl = safeHttpsUrl(card.backdrop_url) || safeHttpsUrl(card.poster_url);
    const backdropEl = el('div', { class: 'horizon-backdrop' });
    if (imgUrl) {
      const img = el('img', {
        src: imgUrl,
        alt: card.title || 'Backdrop',
        loading: 'lazy',
        onerror: () => {
          img.replaceWith(makeBackdropFallback(card));
        },
      });
      backdropEl.appendChild(img);
    } else {
      backdropEl.appendChild(makeBackdropFallback(card));
    }

    const leftBadges = el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;' });
    if (card.kind === 'movie') {
      leftBadges.appendChild(pill('MOVIE', 'violet'));
      if (card.milestone) {
        const [mLbl, mTone] = milestoneLabel(card.milestone);
        leftBadges.appendChild(pill(mLbl, mTone));
      }
    } else if (card.premiere_kind === 'new_series' || card.is_new_series) {
      leftBadges.appendChild(pill('NEW!', 'ok'));
    } else if (card.premiere_kind === 'returning_season') {
      const retLbl = card.season != null ? `RETURNING S${String(card.season).padStart(2, '0')}` : 'RETURNING';
      leftBadges.appendChild(pill(retLbl, 'info'));
    } else {
      leftBadges.appendChild(pill('TV', 'info'));
    }

    const rightBadges = el('div', { class: 'flex', style: 'gap:4px;' });
    if (card.popularity_users != null && card.popularity_users > 0) {
      rightBadges.appendChild(pill(`\u2605 ${Number(card.popularity_users).toLocaleString()} users`, 'warn'));
    }

    backdropEl.appendChild(el('div', { class: 'horizon-badges-top' }, leftBadges, rightBadges));

    const titleLine = `${card.title || 'Untitled'}${card.year ? ' (' + card.year + ')' : ''}`;
    const subLine = [card.network, card.genre].filter(Boolean).join(' // ');
    backdropEl.appendChild(
      el('div', { class: 'horizon-backdrop-overlay' },
        el('strong', { style: 'color:#fff;font-size:14.5px;line-height:1.25;', text: titleLine }),
        subLine ? el('span', { class: 'small', style: 'color:rgba(255,255,255,.78);', text: subLine }) : null
      )
    );

    const epTag = card.kind === 'tv' && card.season != null && card.episode != null
      ? `S${String(card.season).padStart(2, '0')}E${String(card.episode).padStart(2, '0')}`
      : null;
    const schedText = card.air_schedule
      || (card.release_time_utc
        ? `${fmtDate(card.release_time_utc)}${epTag ? ' \u2022 ' + epTag : ''}${card.episode_title ? ' \u2014 ' + card.episode_title : ''}`
        : 'Schedule TBA');

    const schedRow = el('div', { class: 'row', style: 'gap:6px;' },
      el('span', { class: 'small soft trunc', text: schedText }),
      card.release_time_utc ? pill(fmtCountdown(card.release_time_utc, card.has_exact_time), card.has_exact_time ? 'info' : 'muted') : null
    );

    const chips = el('div', { class: 'horizon-chips' });
    for (const ms of (card.milestones || [])) {
      const [mLbl, mTone] = milestoneLabel(ms.milestone);
      const dt = ms.release_time_utc ? ` ${fmtDate(ms.release_time_utc)}` : '';
      chips.appendChild(pill(`${mLbl}${dt}`, mTone));
    }
    if (card.primary_source) {
      chips.appendChild(pill(`${card.primary_source} (${card.source_count || 1}x)`, (card.confidence || 0) >= 0.85 ? 'ok' : 'warn'));
    }

    const synEl = card.overview
      ? el('div', {
          class: 'horizon-syn',
          text: card.overview,
          title: 'Click to expand synopsis',
          onclick: (ev) => ev.currentTarget.classList.toggle('expanded'),
        })
      : el('div', { class: 'small muted', text: 'No synopsis available yet.' });

    const leftAction = card.in_library && card.catalog_item_id
      ? el('button', {
          class: 'btn sm',
          type: 'button',
          text: 'In Library',
          onclick: () => openItemDrawer(card.kind === 'movie' ? 'movie' : 'tv', card.catalog_item_id),
        })
      : el('button', {
          class: 'btn sm primary',
          type: 'button',
          text: '+ Track in Monarr',
          onclick: () => trackHorizonTitle(card.title_id),
        });

    const rightAction = el('div', { class: 'flex', style: 'gap:6px;' });
    if (card.imdb_id && /^tt\d+$/.test(card.imdb_id)) {
      rightAction.appendChild(el('a', {
        class: 'btn sm',
        href: `https://www.imdb.com/title/${encodeURIComponent(card.imdb_id)}/`,
        target: '_blank',
        rel: 'noopener noreferrer',
        text: 'IMDb',
      }));
    }
    rightAction.appendChild(el('button', {
      class: 'btn sm',
      type: 'button',
      text: 'Hide',
      onclick: () => hideHorizonTitle(card.title_id),
    }));

    return el('article', { class: 'horizon-card' },
      backdropEl,
      el('div', { class: 'horizon-card-body' },
        schedRow,
        chips,
        synEl,
        el('div', { class: 'horizon-card-foot' }, leftAction, rightAction)
      )
    );
  }

  function renderHorizonSection(heading, cards) {
    if (!cards || !cards.length) return null;
    return el('div', { class: 'view-stack', style: 'gap:8px;margin-bottom:8px;' },
      el('div', { class: 'horizon-section-head' },
        el('strong', { text: heading }),
        pill(String(cards.length), 'muted')
      ),
      el('div', { class: 'horizon-grid' }, ...cards.map(renderHorizonCard))
    );
  }

  async function loadHorizon() {
    syncHorizonControls();
    const box = document.getElementById('horizon-container');
    const summary = document.getElementById('horizon-summary');
    try {
      if (state.horizon.sub === 'premieres') {
        const params = new URLSearchParams();
        if (state.horizon.month) params.set('month', state.horizon.month);
        if (state.horizon.kind) params.set('kind', state.horizon.kind);
        if (state.horizon.milestone) params.set('milestone', state.horizon.milestone);
        if (state.horizon.network) params.set('network', state.horizon.network);
        if (state.horizon.genre) params.set('genre', state.horizon.genre);
        if (state.horizon.hideInLibrary) params.set('hide_in_library', 'true');
        params.set('sort', state.horizon.sort || 'date');
        if (state.horizon.q) params.set('q', state.horizon.q);
        const d = await apiJson('/api/v1/horizon/premieres?' + params.toString());
        if (d.month) {
          state.horizon.month = d.month;
          const inp = document.getElementById('horizon-month-input');
          if (inp) inp.value = d.month;
        }
        const monthLbl = document.getElementById('horizon-month-label');
        if (monthLbl) monthLbl.textContent = d.month_label || d.month || 'Current Month';
        populateHorizonSelect('horizon-network', d.available_networks, state.horizon.network, 'All Networks');
        populateHorizonSelect('horizon-genre', d.available_genres, state.horizon.genre, 'All Genres');
        const newTv = d.new_tv || [];
        const retTv = d.returning_tv || [];
        const movies = d.movies || [];
        const total = newTv.length + retTv.length + movies.length;
        summary.textContent = `${d.month_label || d.month}: ${newTv.length} new TV, ${retTv.length} returning TV, ${movies.length} movie releases`;
        if (!total) {
          box.replaceChildren(el('div', { class: 'empty-state', text: 'No premieres or movie releases found for this month & filter. Try another month or click "Sync Now".' }));
          return;
        }
        const sections = [
          renderHorizonSection('New TV Series', newTv),
          renderHorizonSection('Returning TV Seasons', retTv),
          renderHorizonSection('Movie Releases', movies),
        ].filter(Boolean);
        box.replaceChildren(...sections);
      } else if (state.horizon.sub === 'recent') {
        const params = new URLSearchParams();
        if (state.horizon.kind) params.set('kind', state.horizon.kind);
        if (state.horizon.network) params.set('network', state.horizon.network);
        if (state.horizon.genre) params.set('genre', state.horizon.genre);
        if (state.horizon.hideInLibrary) params.set('hide_in_library', 'true');
        params.set('sort', state.horizon.sort === 'popularity' ? 'popularity' : 'recent');
        if (state.horizon.q) params.set('q', state.horizon.q);
        params.set('limit', '60');
        const d = await apiJson('/api/v1/horizon/recent?' + params.toString());
        populateHorizonSelect('horizon-network', d.available_networks, state.horizon.network, 'All Networks');
        populateHorizonSelect('horizon-genre', d.available_genres, state.horizon.genre, 'All Genres');
        const items = d.items || [];
        summary.textContent = `${d.total ?? items.length} recently added TV & Movie titles`;
        if (!items.length) {
          box.replaceChildren(el('div', { class: 'empty-state', text: 'No recent Horizon additions match the current filters. Click "Sync Now" to collect releases.' }));
          return;
        }
        box.replaceChildren(el('div', { class: 'horizon-grid' }, ...items.map(renderHorizonCard)));
      } else if (state.horizon.sub === 'next') {
        const params = new URLSearchParams();
        if (state.horizon.kind) params.set('kind', state.horizon.kind);
        if (state.horizon.milestone) params.set('milestone', state.horizon.milestone);
        if (state.horizon.inLibrary) params.set('in_library', 'true');
        if (state.horizon.q) params.set('q', state.horizon.q);
        params.set('limit', '120');
        const d = await apiJson('/api/v1/horizon/next?' + params.toString());
        const items = d.items || [];
        summary.textContent = `${d.total ?? items.length} upcoming events tracked`;
        if (!items.length) {
          box.replaceChildren(el('div', { class: 'empty-state', text: 'No upcoming Horizon events yet. Click "Sync Now" to collect TV & Movie schedules.' }));
          return;
        }
        box.replaceChildren(...items.map(it => {
          const [mLbl, mTone] = milestoneLabel(it.milestone);
          const epTag = it.kind === 'tv' && it.season != null && it.episode != null
            ? `S${String(it.season).padStart(2, '0')}E${String(it.episode).padStart(2, '0')}`
            : null;
          const titleText = epTag
            ? `${it.title} (${epTag})${it.episode_title ? ' — ' + it.episode_title : ''}`
            : `${it.title}${it.year ? ' (' + it.year + ')' : ''}`;
          return el('div', {
            class: 'row',
            style: 'padding:8px 12px;border-radius:6px;background:var(--panel);border:1px solid var(--border);',
          },
            el('div', { class: 'flex', style: 'min-width:0;gap:8px;' },
              el('span', { class: 'mono small muted', text: fmtDate(it.release_time_utc) }),
              pill(fmtCountdown(it.release_time_utc, it.has_exact_time), it.has_exact_time ? 'info' : 'muted'),
              pill(mLbl, mTone),
              el('span', { class: 'soft trunc', text: titleText }),
              it.network ? el('span', { class: 'small muted', text: it.network }) : null
            ),
            el('div', { class: 'flex', style: 'gap:6px;' },
              it.in_library ? pill('In Library', 'ok') : null,
              pill(`${it.primary_source} (${it.source_count}x)`, it.confidence >= 0.85 ? 'ok' : 'warn')
            )
          );
        }));
      } else if (state.horizon.sub === 'conflicts') {
        const d = await apiJson('/api/v1/horizon/conflicts?status=open&limit=50');
        const items = d.items || [];
        summary.textContent = `${items.length} open conflict(s) needing review`;
        if (!items.length) {
          box.replaceChildren(el('div', { class: 'empty-state', text: 'No open Horizon conflicts.' }));
          return;
        }
        box.replaceChildren(...items.map(c =>
          el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
            el('div', { class: 'row' },
              el('div', { class: 'flex' },
                pill(c.conflict_kind, 'warn'),
                el('strong', { text: c.summary })
              ),
              el('button', {
                class: 'btn sm',
                type: 'button',
                text: 'Dismiss',
                onclick: () => resolveHorizonConflict(c.id, { decision: 'dismiss', reasoning: 'Dismissed in UI' }),
              })
            ),
            ...(c.observations || []).map(obs =>
              el('div', { class: 'row', style: 'padding:6px 8px;background:var(--panel);border-radius:6px;' },
                el('div', { class: 'flex', style: 'min-width:0;gap:8px;' },
                  pill(obs.source, 'info'),
                  el('span', { class: 'mono small', text: fmtDate(obs.observed_time_utc) + (obs.has_exact_time ? ' ' + String(obs.observed_time_utc).slice(11, 16) + 'Z' : '') }),
                  el('span', { class: 'soft trunc', text: obs.raw_title + (obs.episode_title ? ' — ' + obs.episode_title : '') })
                ),
                el('button', {
                  class: 'btn sm primary',
                  type: 'button',
                  text: 'Pick This Source',
                  onclick: () => resolveHorizonConflict(c.id, {
                    decision: 'pick_observation',
                    chosen_observation_id: obs.id,
                    reasoning: 'Selected in UI',
                  }),
                })
              )
            ),
            ...(c.candidates || []).map(cand =>
              el('div', { class: 'row', style: 'padding:6px 8px;background:var(--panel);border-radius:6px;' },
                el('div', { class: 'flex', style: 'gap:8px;' },
                  pill(cand.kind, 'muted'),
                  el('span', { text: `${cand.title}${cand.year ? ' (' + cand.year + ')' : ''}` }),
                  el('span', { class: 'mono small muted', text: cand.id })
                ),
                cand.id !== c.title_id ? el('button', {
                  class: 'btn sm primary',
                  type: 'button',
                  text: 'Merge Into This',
                  onclick: () => resolveHorizonConflict(c.id, {
                    decision: 'merge_entities',
                    source_title_id: c.title_id,
                    target_title_id: cand.id,
                    reasoning: 'Merged in UI',
                  }),
                }) : pill('New Candidate', 'warn')
              )
            )
          )
        ));
      } else {
        const [st, aud] = await Promise.all([
          apiJson('/api/v1/horizon/status'),
          apiJson('/api/v1/horizon/audit?limit=30'),
        ]);
        const srcs = st.sources || [];
        const logs = aud.items || [];
        summary.textContent = `Titles: ${st.stats?.titles_total ?? 0} | Curator: ${st.curator_backend} (${st.curator_enabled ? 'enabled' : 'disabled'})`;
        box.replaceChildren(
          el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
            el('strong', { text: 'Source Sync Health' }),
            ...(srcs.length ? srcs.map(s =>
              el('div', { class: 'row' },
                el('div', { class: 'flex', style: 'gap:8px;' },
                  pill(s.source, s.consecutive_failures > 0 ? 'err' : 'ok'),
                  el('span', { class: 'small muted', text: `${s.last_item_count} items` }),
                  s.last_error ? el('span', { class: 'small err', text: s.last_error }) : null
                ),
                el('span', { class: 'mono small muted', text: fmtDate(s.last_success_at || s.last_sync_at) })
              )
            ) : [el('div', { class: 'small muted', text: 'No sources synced yet.' })])
          ),
          el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
            el('strong', { text: 'Curator & Resolution Audit Log' }),
            ...(logs.length ? logs.map(l =>
              el('div', { class: 'row' },
                el('div', { class: 'flex', style: 'gap:8px;min-width:0;' },
                  pill(l.actor, 'info'),
                  pill(l.decision, 'muted'),
                  pill(l.outcome, l.outcome === 'applied' ? 'ok' : (l.outcome === 'rejected_invalid_output' ? 'err' : 'warn')),
                  el('span', { class: 'small trunc muted', text: l.reasoning || '' })
                ),
                el('span', { class: 'mono small muted', text: fmtDate(l.created_at) })
              )
            ) : [el('div', { class: 'small muted', text: 'No audit entries yet.' })])
          )
        );
      }
    } catch (_) {}
  }

  window.syncHorizonNow = async () => {
    toast('Running Horizon multi-source sync...', 'info');
    try {
      const res = await apiJson('/api/v1/horizon/sync', { method: 'POST', body: '{}' });
      toast(`Synced ${res.observations_upserted ?? 0} sightings (${res.events_upserted ?? 0} events, ${res.conflicts_opened ?? 0} conflicts)`, 'ok');
      refreshBadges();
      loadHorizon();
    } catch (_) {}
  };

  window.curateHorizon = async (dryRun) => {
    try {
      const res = await apiJson('/api/v1/horizon/curate', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dry_run: dryRun }),
      });
      toast(`Curator (${res.backend}, ${dryRun ? 'dry-run' : 'applied'}): ${res.applied} ok, ${res.deferred} deferred, ${res.rejected} rejected`, 'ok');
      refreshBadges();
      loadHorizon();
    } catch (_) {}
  };

  window.resolveHorizonConflict = async (id, body) => {
    try {
      await apiJson(`/api/v1/horizon/conflicts/${encodeURIComponent(id)}/resolve`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
      toast('Conflict resolved', 'ok');
      refreshBadges();
      loadHorizon();
    } catch (_) {}
  };

  // ---- WANTED & ACTIVITY ----
  window.setWantedSub = (sub) => {
    state.wanted.sub = sub;
    state.wanted.stage = '';
    state.wanted.offset = 0;
    document.querySelectorAll('#wanted-subtabs .seg-btn').forEach(b => b.classList.toggle('active', b.dataset.wsub === sub));
    document.getElementById('wanted-filter-bar').classList.toggle('hidden', sub !== 'missing' && sub !== 'unreleased' && sub !== 'cutoff');
    const chipsBox = document.getElementById('wanted-stage-chips');
    if (chipsBox) chipsBox.classList.toggle('hidden', sub !== 'unreleased');
    loadWanted();
  };

  window.onWantedFilterChange = () => debounce('wanted', () => {
    state.wanted.q = document.getElementById('wanted-search').value.trim();
    state.wanted.kind = document.getElementById('wanted-kind').value;
    state.wanted.offset = 0;
    loadWanted();
  });

  async function loadWanted() {
    const box = document.getElementById('wanted-container');
    const pager = document.getElementById('wanted-pager');
    const chipsBox = document.getElementById('wanted-stage-chips');
    const sub = state.wanted.sub;
    pager.replaceChildren();
    if (chipsBox && sub !== 'unreleased') chipsBox.replaceChildren();

    try {
      if (sub === 'missing' || sub === 'unreleased' || sub === 'cutoff') {
        const url = `/api/v1/wanted/${sub}?offset=${state.wanted.offset}&limit=${state.wanted.limit}` +
          (state.wanted.kind ? '&kind=' + encodeURIComponent(state.wanted.kind) : '') +
          (sub === 'unreleased' && state.wanted.stage ? '&stage=' + encodeURIComponent(state.wanted.stage) : '') +
          (state.wanted.q ? '&q=' + encodeURIComponent(state.wanted.q) : '');
        const d = await apiJson(url);
        const items = d.items || [];
        state.wanted.total = d.total ?? d.count ?? items.length;
        const summaryEl = document.getElementById('wanted-summary');
        if (summaryEl) {
          summaryEl.textContent = sub === 'unreleased'
            ? `${Number(state.wanted.total).toLocaleString()} unreleased items (not yet downloadable) · soonest release first`
            : sub === 'missing'
              ? `${Number(state.wanted.total).toLocaleString()} released & missing items ready to search · newest first`
              : `${Number(state.wanted.total).toLocaleString()} cutoff-unmet items · newest aired/released first`;
        }

        if (sub === 'unreleased' && chipsBox) {
          const sc = d.stage_counts || {};
          const stageDefs = [
            { id: '', label: `All Unreleased (${Number(sc.total ?? state.wanted.total).toLocaleString()})` },
            { id: 'in_cinemas', label: `In Cinemas (${Number(sc.in_cinemas ?? 0).toLocaleString()})` },
            { id: 'upcoming', label: `Upcoming (${Number(sc.upcoming ?? 0).toLocaleString()})` },
            { id: 'tba', label: `TBA (${Number(sc.tba ?? 0).toLocaleString()})` },
          ];
          chipsBox.replaceChildren(...stageDefs.map(sd =>
            el('button', {
              class: 'chip' + (state.wanted.stage === sd.id ? ' active' : ''),
              text: sd.label,
              onclick: () => { state.wanted.stage = sd.id; state.wanted.offset = 0; loadWanted(); },
            })
          ));
        }

        if (items.length === 0) {
          box.replaceChildren(el('div', { class: 'empty-state', text: `No ${sub} items match filter.` }));
        } else if (sub === 'unreleased') {
          box.replaceChildren(el('div', { class: 'table-wrap' },
            el('table', {},
              el('thead', {}, el('tr', {},
                el('th', { text: 'Kind' }), el('th', { text: 'Title' }), el('th', { text: 'Stage' }), el('th', { text: 'Expected Release' }), el('th', { text: 'Actions' })
              )),
              el('tbody', {}, ...items.map(it => {
                const ttl = it.kind === 'tv'
                  ? `${it.series_title || '-'} · S${String(it.season ?? 0).padStart(2, '0')}E${String(it.episode ?? 0).padStart(2, '0')} — ${it.episode_title || it.title || ''}`
                  : `${it.title || '-'} (${it.year || '-'})`;
                const relIso = it.air_date || it.release_date || it.in_cinemas;
                const relDateStr = fmtDate(relIso);
                const relCountdown = fmtRelative(relIso);
                let subDateNote = relDateStr !== '-' ? `${relCountdown} · ${relDateStr}` : 'TBA · No release date';
                if (it.kind === 'movie' && it.availability_state === 'in_cinemas') {
                  const cinStr = fmtDate(it.in_cinemas);
                  const digStr = fmtDate(it.digital_release || it.physical_release);
                  subDateNote = digStr !== '-'
                    ? `In Cinemas ${cinStr} · Digital ${digStr} (${fmtRelative(it.digital_release || it.physical_release)})`
                    : `In Cinemas ${cinStr} · No Digital date yet`;
                }
                return el('tr', {},
                  el('td', {}, pill(it.kind || '-', it.kind === 'tv' ? 'info' : 'violet')),
                  el('td', {}, el('a', {
                    href: '#', style: 'color:var(--text);text-decoration:none;font-weight:500;',
                    onclick: (e) => { e.preventDefault(); openItemDrawer(it.kind, it.catalog_item_id); },
                  }, ttl)),
                  el('td', {},
                    el('div', { class: 'flex' },
                      availabilityBadge(it.availability_state, { countdown: it.availability_state === 'upcoming' ? relCountdown : null }),
                      it.availability_state === 'in_cinemas' && it.availability_label
                        ? el('span', { class: 'small muted', text: it.availability_label.replace('In Cinemas · ', '') })
                        : null
                    )
                  ),
                  el('td', { class: 'mono small soft', text: subDateNote }),
                  el('td', {}, el('button', {
                    class: 'btn sm',
                    onclick: () => openItemDrawer(it.kind, it.catalog_item_id),
                  }, 'Details'))
                );
              }))
            )
          ));
        } else {
          box.replaceChildren(el('div', { class: 'table-wrap' },
            el('table', {},
              el('thead', {}, el('tr', {},
                el('th', { text: 'Kind' }), el('th', { text: 'Title' }), el('th', { text: 'Profile' }), el('th', { text: sub === 'cutoff' ? 'Current / Air Date' : 'Released / Status' }), el('th', { text: 'Actions' })
              )),
              el('tbody', {}, ...items.map(it => {
                const ttl = it.kind === 'tv'
                  ? `${it.series_title || '-'} · S${String(it.season ?? 0).padStart(2, '0')}E${String(it.episode ?? 0).padStart(2, '0')} — ${it.episode_title || it.title || ''}`
                  : `${it.title || '-'} (${it.year || '-'})`;
                const rawIso = it.air_date || it.air_date_utc || it.release_date;
                const airVal = fmtDate(rawIso);
                const relAge = airVal !== '-' ? `${fmtRelative(rawIso)} · ${airVal}` : (it.status || '-');
                const statusCell = (sub === 'cutoff' && it.current_quality)
                  ? el('td', {},
                      el('div', { class: 'flex' },
                        pill(it.current_quality, 'warn'),
                        el('span', { class: 'mono small muted', text: airVal !== '-' ? airVal : '' })
                      )
                    )
                  : el('td', { class: 'mono small muted', text: relAge });
                return el('tr', {},
                  el('td', {}, pill(it.kind || '-', it.kind === 'tv' ? 'info' : 'violet')),
                  el('td', {}, el('a', {
                    href: '#', style: 'color:var(--text);text-decoration:none;font-weight:500;',
                    onclick: (e) => { e.preventDefault(); openItemDrawer(it.kind, it.catalog_item_id); },
                  }, ttl)),
                  el('td', { class: 'small soft', text: it.quality_profile || '-' }),
                  statusCell,
                  el('td', {}, el('button', {
                    class: 'btn primary sm',
                    onclick: () => window.openInteractiveSearch(it.catalog_item_id, it.node_id ? { node_id: it.node_id } : {}),
                  }, 'Search'))
                );
              }))
            )
          ));
        }
        renderPager(pager, state.wanted.offset, state.wanted.limit, state.wanted.total, (off) => {
          state.wanted.offset = off;
          loadWanted();
        });
        return;
      }

      if (sub === 'queue') {
        const d = await apiJson('/api/v1/activity/queue');
        const items = d.items || [];
        box.replaceChildren(items.length === 0
          ? el('div', { class: 'empty-state', text: 'Activity queue is empty.' })
          : el('div', { class: 'table-wrap' }, el('table', {},
            el('thead', {}, el('tr', {}, el('th', { text: 'Release' }), el('th', { text: 'Catalog' }), el('th', { text: 'Quality' }), el('th', { text: 'Progress' }), el('th', { text: 'Protection' }))),
            el('tbody', {}, ...items.map(q => el('tr', {},
              el('td', { class: 'small', text: q.name || q.info_hash || '-' }),
              el('td', { text: q.catalog_item?.title || '-' }),
              el('td', {}, pill(q.quality_label || '-', 'info')),
              el('td', { class: 'mono', text: `${Math.round((q.progress || 0) * 100)}% · ${fmtBytes(q.size_bytes)}` }),
              el('td', {}, pill(q.binding?.hnr_protected ? 'HnR Locked' : (q.backend || 'bt'), q.binding?.hnr_protected ? 'warn' : 'muted'))
            )))
          )));
        return;
      }

      if (sub === 'history') {
        const rows = await apiJson('/api/v1/activity/history?limit=100');
        box.replaceChildren((rows || []).length === 0
          ? el('div', { class: 'empty-state', text: 'No grab or import history recorded yet.' })
          : el('div', { class: 'table-wrap' }, el('table', {},
            el('thead', {}, el('tr', {}, el('th', { text: 'Release Title' }), el('th', { text: 'Indexer' }), el('th', { text: 'Outcome' }), el('th', { text: 'Score' }), el('th', { text: 'Date' }))),
            el('tbody', {}, ...rows.map(h => el('tr', {},
              el('td', { class: 'small', text: h.release_title || '-' }),
              el('td', { class: 'small', text: h.indexer_id || '-' }),
              el('td', {}, pill(h.outcome || '-', 'info')),
              el('td', { class: 'mono', text: h.score ?? 0 }),
              el('td', { class: 'mono small muted', text: fmtDate(h.created_at) })
            )))
          )));
        return;
      }

      const rows = await apiJson('/api/v1/activity/blocklist');
      box.replaceChildren((rows || []).length === 0
        ? el('div', { class: 'empty-state', text: 'Blocklist is empty.' })
        : el('div', { class: 'table-wrap' }, el('table', {},
          el('thead', {}, el('tr', {}, el('th', { text: 'Source Title' }), el('th', { text: 'Protocol' }), el('th', { text: 'Reason' }), el('th', { text: 'Date' }), el('th', { text: '' }))),
          el('tbody', {}, ...rows.map(b => el('tr', {},
            el('td', { class: 'small', text: b.source_title || '-' }),
            el('td', { text: b.protocol || '-' }),
            el('td', { class: 'small muted', text: b.message || '-' }),
            el('td', { class: 'mono small', text: fmtDate(b.created_at) }),
            el('td', {}, el('button', {
              class: 'btn sm',
              onclick: async () => {
                await apiJson(`/api/v1/activity/blocklist/${encodeURIComponent(b.id)}`, { method: 'DELETE' });
                loadWanted();
              },
            }, 'Remove'))
          )))
        )));
    } catch (_) {}
  }

  // ---- TRANSFERS ----
  window.onTransferFilterChange = () => debounce('transfers', () => {
    state.transfers.q = document.getElementById('transfer-search').value.trim();
    state.transfers.state = document.getElementById('transfer-state-filter').value;
    state.transfers.offset = 0;
    loadTransfers();
  });

  async function loadTransfers() {
    try {
      let url = `/api/v1/transfers?offset=${state.transfers.offset}&limit=${state.transfers.limit}`;
      if (state.transfers.q) url += '&q=' + encodeURIComponent(state.transfers.q);
      if (state.transfers.state) url += '&state=' + encodeURIComponent(state.transfers.state);
      const d = await apiJson(url);
      const rows = d.transfers || [];
      state.transfers.total = d.total ?? rows.length;
      document.getElementById('transfers-summary').textContent = `${state.transfers.total} transfers synced`;
      const tb = document.getElementById('transfers-body');
      if (rows.length === 0) {
        tb.replaceChildren(el('tr', {}, el('td', { colspan: '6' }, el('div', { class: 'empty-state', text: 'No transfers match filter.' }))));
      } else {
        tb.replaceChildren(...rows.map(t => {
          const pct = Math.round((t.progress || 0) * 100);
          const seedHrs = ((t.seed_time_secs || 0) / 3600).toFixed(1) + 'h';
          const stTone = t.state === 'seeding' ? 'ok' : (t.state === 'downloading' ? 'info' : (t.state === 'error' ? 'bad' : 'muted'));
          return el('tr', {},
            el('td', { style: 'max-width:420px;' },
              el('div', { class: 'trunc', style: 'font-weight:500;', text: t.name || t.info_hash }),
              el('div', { class: 'small muted trunc', text: `${t.tracker_domain || t.backend || '-'} · ${(t.info_hash || '').slice(0, 12)}` })
            ),
            el('td', {}, pill(t.state || '-', stTone)),
            el('td', { style: 'min-width:110px;' },
              el('div', { class: 'mono small', text: pct + '%' }),
              el('div', { class: 'progress-track' }, el('div', { class: 'progress-fill ' + (pct === 100 ? '' : 'info'), style: `width:${pct}%;` }))
            ),
            el('td', { class: 'mono', text: fmtBytes(t.total_bytes) }),
            el('td', { class: 'mono small', text: `${Number(t.ratio || 0).toFixed(2)} · ${seedHrs}` }),
            el('td', {},
              t.category ? pill(t.category, 'violet') : null,
              ' ',
              ...(t.tags || []).slice(0, 3).map(tag => pill(tag, 'muted'))
            )
          );
        }));
      }
      renderPager(document.getElementById('transfers-pager'), state.transfers.offset, state.transfers.limit, state.transfers.total, (off) => {
        state.transfers.offset = off;
        loadTransfers();
      });
    } catch (_) {}
  }

  // ---- INDEXERS & SCORER LAB ----
  async function loadIndexers() {
    try {
      const d = await apiJson('/api/v1/indexers');
      const list = d.indexers || [];
      document.getElementById('idx-summary').textContent = `${list.length} configured indexers`;
      const grid = document.getElementById('indexers-cards');
      grid.replaceChildren(...list.map(ix => {
        const st = ix.stats || {};
        return el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
          el('div', { class: 'row' },
            el('strong', { text: ix.name || ix.id }),
            pill(ix.circuit_open_until ? 'Circuit Open' : (ix.enabled ? 'Enabled' : 'Disabled'), ix.circuit_open_until ? 'bad' : (ix.enabled ? 'ok' : 'muted'))
          ),
          el('div', { class: 'flex' },
            pill(ix.source_app || 'manual', 'info'),
            pill(ix.privacy || 'private', ix.privacy === 'private' ? 'violet' : 'muted'),
            pill('prio ' + (ix.priority ?? 25), 'muted')
          ),
          el('div', { class: 'mono small soft', text: `Queries: ${st.queries ?? 0} · Grabs: ${st.grabs ?? 0} · Failed: ${st.failedQueries ?? 0}` }),
          el('div', { class: 'row' },
            el('span', { class: 'mono small muted trunc', text: ix.redacted_url || '-' }),
            el('button', {
              class: 'btn sm',
              onclick: async () => {
                const rep = await apiJson(`/api/v1/indexers/${encodeURIComponent(ix.id)}/test`, { method: 'POST' });
                toast(`${ix.name}: ${rep.ok ? 'OK' : (rep.error || 'Failed')}`, rep.ok ? 'ok' : 'bad');
              },
            }, 'Test')
          )
        );
      }));
    } catch (_) {}
  }
  window.loadIndexers = loadIndexers;

  window.syncIndexers = async () => {
    try {
      const d = await apiJson('/api/v1/indexers/sync', { method: 'POST' });
      toast(`Synced indexers (${d.synced ?? d.total ?? 'ok'})`, 'ok');
      loadIndexers();
    } catch (_) {}
  };

  window.runScorerLab = async () => {
    const title = document.getElementById('lab-title').value.trim();
    const prof = document.getElementById('lab-profile').value;
    if (!title) return;
    try {
      const d = await apiJson(`/api/v1/scoring/explain?title=${encodeURIComponent(title)}&profile=${encodeURIComponent(prof)}`);
      document.getElementById('lab-output').replaceChildren(
        renderScoreExplanationCard(d),
        el('details', { style: 'margin-top:8px;' },
          el('summary', { class: 'small muted', style: 'cursor:pointer;', text: 'Raw Decision Payload' }),
          el('pre', { class: 'code-out', style: 'margin-top:6px;', text: JSON.stringify(d, null, 2) })
        )
      );
    } catch (_) {}
  };

  // ---- HNR GUARDIAN ----
  async function loadGuardian() {
    try {
      const [d, stRep] = await Promise.all([
        apiJson('/api/v1/guardian/audit'),
        apiJson('/api/v1/storage/stats').catch(() => null),
      ]);
      state.guardian.summary = d;
      state.guardian.entries = d.entries || [];
      state.guardian.offset = 0;

      const byCls = {};
      for (const e of state.guardian.entries) {
        byCls[e.classification] = (byCls[e.classification] || 0) + 1;
      }
      document.getElementById('nav-badge-guardian').textContent = String(d.eligible_prune_count ?? 0);
      document.getElementById('nav-badge-guardian').classList.remove('hidden');

      const st = stRep?.stats || {};
      const hardlinkSub = st.total_files > 0
        ? `${Number(st.total_files).toLocaleString()} files indexed · ${Number(st.shared_hardlink_files || 0).toLocaleString()} hardlinked · ${fmtBytes(st.saved_bytes)} saved`
        : 'Shared library inodes';

      const kpis = [
        { label: 'Total Audited', val: state.guardian.entries.length, sub: `Completed in ${d.audit_duration_ms ?? 0}ms`, cls: 'all' },
        { label: 'Eligible Prune', val: d.eligible_prune_count ?? 0, sub: 'Dry-run safety default active', cls: 'eligible_prune' },
        { label: 'Tag Protected', val: byCls.protected_tag || 0, sub: 'keep / cross-seed rules', cls: 'protected_tag' },
        { label: 'Hardlink Protected', val: byCls.hardlink_protected || 0, sub: hardlinkSub, cls: 'hardlink_protected' },
      ];
      if (st.total_files !== undefined) {
        kpis.push({
          label: 'Disk Inodes Indexed',
          val: Number(st.total_files).toLocaleString(),
          sub: `${Number(st.unique_inodes || 0).toLocaleString()} unique · ${fmtBytes(st.unique_bytes)} on disk`,
          cls: 'all',
        });
      }
      document.getElementById('guardian-kpis').replaceChildren(...kpis.map(k =>
        el('div', { class: 'kpi-card', onclick: () => { state.guardian.filter = k.cls; state.guardian.offset = 0; renderGuardianTable(); } },
          el('div', { class: 'kpi-label', text: k.label }),
          el('div', { class: 'kpi-val', text: k.val }),
          el('div', { class: 'kpi-sub', text: k.sub })
        )
      ));
      const chips = ['all', ...Object.keys(byCls).sort()];
      document.getElementById('guardian-chips').replaceChildren(...chips.map(c =>
        el('button', {
          class: 'chip' + (state.guardian.filter === c ? ' active' : ''),
          text: c === 'all' ? `All (${state.guardian.entries.length})` : `${c} (${byCls[c]})`,
          onclick: () => { state.guardian.filter = c; state.guardian.offset = 0; renderGuardianTable(); },
        })
      ));
      renderGuardianTable();
    } catch (_) {}
  }
  window.loadGuardian = loadGuardian;

  window.renderGuardianTable = () => {
    const q = (document.getElementById('guard-search')?.value || '').trim().toLowerCase();
    document.querySelectorAll('#guardian-chips .chip').forEach(c => {
      c.classList.toggle('active', c.textContent.startsWith(state.guardian.filter === 'all' ? 'All (' : state.guardian.filter + ' ('));
    });
    const filtered = state.guardian.entries.filter(e =>
      (state.guardian.filter === 'all' || e.classification === state.guardian.filter) &&
      (!q || (e.name || '').toLowerCase().includes(q) || (e.tracker_domain || '').toLowerCase().includes(q))
    );
    const slice = filtered.slice(state.guardian.offset, state.guardian.offset + state.guardian.limit);
    document.getElementById('guardian-body').replaceChildren(...slice.map(e => {
      const clsTone = e.classification === 'eligible_prune' ? 'warn' : (e.classification?.includes('protected') ? 'ok' : 'info');
      return el('tr', {},
        el('td', { style: 'max-width:340px;' }, el('div', { class: 'trunc', text: e.name || e.info_hash })),
        el('td', { class: 'small soft', text: e.tracker_domain || '-' }),
        el('td', {}, pill(e.classification || '-', clsTone)),
        el('td', { class: 'mono small', text: `${Number(e.seed_time_hours || 0).toFixed(1)}h · r:${Number(e.ratio || 0).toFixed(2)}` }),
        el('td', { class: 'mono', text: `nlink:${e.shared_hardlinks ?? '?'}` }),
        el('td', { class: 'small soft', text: `${e.recommended_action || '-'} — ${e.reason || '-'}` })
      );
    }));
    renderPager(document.getElementById('guardian-pager'), state.guardian.offset, state.guardian.limit, filtered.length, (off) => {
      state.guardian.offset = off;
      renderGuardianTable();
    });
  };

  window.scanDiskInodes = async () => {
    try {
      toast('Scanning mounted storage roots...', 'info');
      const rep = await apiJson('/api/v1/storage/scan', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({}),
      });
      toast(`Indexed ${Number(rep.files_indexed || 0).toLocaleString()} files in ${rep.duration_ms ?? 0}ms`, 'ok');
      await Promise.all([loadGuardian(), loadOverview()]);
    } catch (_) {}
  };

  window.runGuardianDryPrune = async () => {
    try {
      const res = await apiJson('/api/v1/guardian/prune', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dry_run: true }),
      });
      const box = document.getElementById('guardian-prune-box');
      box.classList.remove('hidden');
      box.replaceChildren(
        el('div', { class: 'row', style: 'margin-bottom:6px;' },
          el('strong', { text: `Dry-Run Prune Preview · Evaluated ${res.evaluated ?? 0}, Would Prune ${res.pruned ?? 0}` }),
          el('button', { class: 'btn sm', onclick: () => box.classList.add('hidden') }, 'Dismiss')
        ),
        el('pre', { class: 'code-out', style: 'max-height:200px;', text: JSON.stringify(res, null, 2) })
      );
    } catch (_) {}
  };

  // ---- AUTOMATION & OPS ----
  async function loadAutomationOps() {
    loadPolicyBundles();
    loadOpsTab();
  }

  function summarizeAutoPreview(res) {
    const capArray = (arr) => arr.length > 25
      ? [...arr.slice(0, 25), `... (+${arr.length - 25} more omitted from preview)`]
      : arr;
    if (Array.isArray(res)) return capArray(res);
    if (!res || typeof res !== 'object') return res;
    const out = {};
    for (const [k, v] of Object.entries(res)) {
      if (Array.isArray(v)) out[k] = capArray(v);
      else out[k] = v;
    }
    return out;
  }

  window.runAutoAction = async (path, body, title) => {
    try {
      const res = await apiJson(path, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
      document.getElementById('auto-out').replaceChildren(
        el('div', { class: 'subbox' },
          el('div', { class: 'row', style: 'margin-bottom:6px;' }, el('strong', { text: title }), pill('Dry-Run OK', 'ok')),
          el('pre', { class: 'code-out', style: 'max-height:240px;', text: JSON.stringify(summarizeAutoPreview(res), null, 2) })
        )
      );
    } catch (_) {}
  };

  async function loadPolicyBundles() {
    try {
      const bundles = await apiJson('/api/v1/policy/bundles');
      document.getElementById('policy-bundles-list').replaceChildren(...(bundles || []).map(b =>
        el('div', { class: 'subbox row' },
          el('div', {},
            el('strong', { text: b.spec?.name || b.spec?.id || 'Bundle' }),
            el('div', { class: 'small muted', text: b.spec?.description || '' })
          ),
          el('button', {
            class: 'btn sm',
            onclick: async () => {
              const res = await apiJson('/api/v1/policy/sync', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ bundle_id: b.spec?.id, dry_run: true }),
              });
              toast('Synced bundle preview: ' + (res.matched_custom_formats ?? 'ok'), 'ok');
            },
          }, 'Preview Sync')
        )
      ));
    } catch (_) {}
  }
  window.loadPolicyBundles = loadPolicyBundles;

  async function loadOpsTab() {
    try {
      const [reqs, tel, notif, ch] = await Promise.all([
        apiJson('/api/v1/requests').catch(() => []),
        apiJson('/api/v1/telemetry').catch(() => ({})),
        apiJson('/api/v1/notifications').catch(() => []),
        apiJson('/api/v1/livetv/channels').catch(() => []),
      ]);
      const reqList = document.getElementById('requests-list');
      reqList.replaceChildren(...((reqs || []).length === 0
        ? [el('div', { class: 'small muted', text: 'No media requests yet.' })]
        : reqs.slice(0, 12).map(r => el('div', { class: 'subbox row', style: 'padding:8px 10px;' },
          el('span', { text: `[${r.kind}] ${r.title} · by ${r.requested_by}` }),
          pill(r.status || 'pending', r.status === 'approved' ? 'ok' : 'warn')
        ))
      ));
      document.getElementById('ops-summary-box').replaceChildren(
        el('div', { class: 'flex' },
          pill(`Plays: ${tel.total_events ?? 0}`, 'info'),
          pill(`Notifications: ${(notif || []).length}`, 'muted'),
          pill(`Live TV Channels: ${(ch || []).length}`, 'violet')
        )
      );
    } catch (_) {}
  }
  window.loadOpsTab = loadOpsTab;

  window.submitMediaRequest = async () => {
    const title = document.getElementById('req-title').value.trim();
    if (!title) return;
    try {
      await apiJson('/api/v1/requests', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          kind: document.getElementById('req-kind').value,
          title,
          requested_by: document.getElementById('req-user').value.trim() || 'admin',
        }),
      });
      document.getElementById('req-title').value = '';
      toast('Request submitted', 'ok');
      loadOpsTab();
    } catch (_) {}
  };

  window.runRetentionDry = async () => {
    try {
      const res = await apiJson('/api/v1/retention/evaluate', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dry_run: true }),
      });
      toast(`Retention evaluated (${(res.candidates || []).length} candidates, HnR-safe)`, 'ok');
    } catch (_) {}
  };

  // ---- RULES & NAMING ----
  window.setRulesKind = (k) => {
    state.rules.kind = k;
    document.getElementById('rules-kind-tv').classList.toggle('active', k === 'tv');
    document.getElementById('rules-kind-movie').classList.toggle('active', k === 'movie');
    loadRulesTab();
  };

  async function loadRulesTab() {
    const k = state.rules.kind;
    try {
      const [qps, cfs, dps, rps, nm] = await Promise.all([
        apiJson('/api/v1/profiles/quality?kind=' + k),
        apiJson('/api/v1/profiles/custom-formats?kind=' + k),
        apiJson('/api/v1/profiles/delay?kind=' + k),
        apiJson('/api/v1/profiles/release?kind=' + k),
        apiJson('/api/v1/naming/' + k),
      ]);
      state.rules.cfs = cfs || [];
      document.getElementById('rules-summary').replaceChildren(
        pill(`Quality Profiles: ${qps.length}`, 'info'),
        pill(`Custom Formats: ${cfs.length}`, 'ok'),
        pill(`Delay Profiles: ${dps.length}`, 'warn'),
        pill(`Release Profiles: ${rps.length}`, 'violet')
      );
      document.getElementById('qp-count').textContent = `${qps.length} profile(s)`;
      document.getElementById('rules-qp-cards').replaceChildren(...(qps.length === 0
        ? [el('div', { class: 'small muted', text: 'Built-in presets active.' })]
        : qps.map(p => {
          const pj = p.profile_json || {};
          return el('div', { class: 'subbox', style: 'background:var(--panel);padding:9px 12px;' },
            el('div', { class: 'row' }, el('strong', { text: p.name }), pill(p.source_app || 'monarr', 'info')),
            el('div', { class: 'mono small muted', text: `cutoff: ${pj.cutoff ?? '-'} · minCF: ${pj.min_format_score ?? pj.minFormatScore ?? 0} · upgrade: ${pj.upgrade_allowed ?? pj.upgradeAllowed ?? true}` })
          );
        })
      ));
      renderRulesCfList();
      document.getElementById('rules-dr-cards').replaceChildren(...[...dps, ...rps].map(x =>
        el('div', { class: 'subbox', style: 'background:var(--panel);padding:8px 11px;' },
          el('div', { class: 'row' }, el('strong', { class: 'small', text: x.name }), pill('order ' + (x.order_index ?? 0), 'muted')),
          el('div', { class: 'mono small muted trunc', text: JSON.stringify(x.profile_json || {}).slice(0, 120) })
        )
      ));
      document.getElementById('naming-editor').value = JSON.stringify(nm || {}, null, 2);
    } catch (_) {}
  }
  window.loadRulesTab = loadRulesTab;

  window.renderRulesCfList = () => {
    const q = (document.getElementById('cf-filter')?.value || '').trim().toLowerCase();
    const list = state.rules.cfs.filter(c => !q || (c.name || '').toLowerCase().includes(q));
    document.getElementById('rules-cf-cards').replaceChildren(...list.map(c =>
      el('div', { class: 'row', style: 'padding:6px 9px;border-radius:6px;background:var(--panel);border:1px solid var(--border);' },
        el('span', { class: 'small', text: c.name }),
        el('div', { class: 'flex' },
          c.include_when_renaming ? pill('Rename', 'info') : null,
          pill(`${Array.isArray(c.specs_json) ? c.specs_json.length : 0} specs`, 'muted')
        )
      )
    ));
  };

  window.saveNamingConfig = async () => {
    let parsed;
    try { parsed = JSON.parse(document.getElementById('naming-editor').value); }
    catch (e) { toast('Invalid JSON: ' + e.message, 'bad'); return; }
    try {
      await apiJson('/api/v1/naming/' + state.rules.kind, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(parsed),
      });
      toast('Saved Organizer naming config', 'ok');
    } catch (_) {}
  };

  // ---- MODULES & ARR PORT ----
  async function loadModulesTab() {
    window.discoverLocalArr();
    try {
      const [mods, eco] = await Promise.all([apiJson('/api/v1/modules'), apiJson('/api/v1/ecosystem')]);
      state.modules.list = mods.modules || [];
      state.modules.eco = eco;
      const archs = eco.archetypes || [];
      document.getElementById('ecosystem-summary').textContent =
        `${state.modules.list.length} active runtime modules · ${archs.length} architectural archetypes`;
      document.getElementById('mod-archetypes').replaceChildren(
        el('button', { class: 'chip' + (state.modules.arch === 'all' ? ' active' : ''), text: 'All', onclick: () => { state.modules.arch = 'all'; renderModulesGrid(); } }),
        ...archs.map(a => el('button', {
          class: 'chip' + (state.modules.arch === a.archetype ? ' active' : ''),
          text: `${a.display_name} (${a.module_count})`,
          onclick: () => { state.modules.arch = a.archetype; renderModulesGrid(); },
        }))
      );
      renderModulesGrid();
    } catch (_) {}
  }

  window.renderModulesGrid = () => {
    const q = (document.getElementById('mod-search')?.value || '').trim().toLowerCase();
    const archs = (state.modules.eco?.archetypes || []).filter(a => state.modules.arch === 'all' || a.archetype === state.modules.arch);
    document.querySelectorAll('#mod-archetypes .chip').forEach(c => {
      c.classList.toggle('active', c.textContent === 'All' ? state.modules.arch === 'all' : archs.length === 1 && c.textContent.startsWith(archs[0].display_name));
    });
    const grid = document.getElementById('modules-grid');
    grid.replaceChildren(...archs.map(a => {
      const mods = (a.modules || []).filter(m => !q || (m.display_name + ' ' + m.id).toLowerCase().includes(q));
      if (mods.length === 0) return null;
      return el('div', { class: 'subbox view-stack', style: 'gap:10px;' },
        el('div', { class: 'row' }, el('strong', { text: a.display_name }), el('span', { class: 'small muted', text: a.description })),
        el('div', { class: 'cards-grid' }, ...mods.map(m => el('div', { class: 'subbox view-stack', style: 'background:var(--panel);gap:8px;' },
          el('div', { class: 'row' },
            el('strong', { class: 'small', text: m.display_name }),
            pill(m.enabled ? 'Enabled' : (m.compiled ? 'Compiled Off' : 'Not Compiled'), m.enabled ? 'ok' : 'muted')
          ),
          el('div', { class: 'small muted', text: m.shared_foundation || '' }),
          el('div', { class: 'row' },
            el('span', { class: 'mono small muted', text: m.id }),
            el('button', {
              class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
              onclick: async () => {
                await apiJson(`/api/v1/modules/${encodeURIComponent(m.id)}/toggle`, {
                  method: 'POST',
                  headers: { 'Content-Type': 'application/json' },
                  body: JSON.stringify({ enabled: !m.enabled }),
                });
                loadModulesTab();
              },
            }, m.enabled ? 'Disable' : 'Enable')
          )
        )))
      );
    }).filter(Boolean));
  };

  window.discoverLocalArr = async () => {
    try {
      const d = await apiJson('/api/v1/arr/discover');
      document.getElementById('arr-apps-grid').replaceChildren(...(d.apps || []).map(a =>
        el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
          el('div', { class: 'row' },
            el('strong', { text: `${a.name} :${a.port}` }),
            pill(a.reachable ? 'Reachable' : 'Offline', a.reachable ? 'ok' : 'muted')
          ),
          el('div', { class: 'flex' },
            a.configured ? pill('Configured', 'info') : pill('Unconfigured', 'muted'),
            ...(a.recommended_modules || []).map(rm => pill(rm, 'violet'))
          )
        )
      ));
    } catch (_) {}
  };

  window.portLocalArr = async () => {
    const btn = document.getElementById('arr-port-btn');
    btn.disabled = true;
    btn.textContent = 'Porting...';
    try {
      const rep = await apiJson('/api/v1/arr/port', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ dry_run: false, enable_matching_modules: false }),
      });
      const box = document.getElementById('arr-port-summary');
      box.classList.remove('hidden');
      box.replaceChildren(
        el('div', { class: 'row', style: 'margin-bottom:6px;' },
          el('strong', { text: `Read-Only Port Completed (${rep.library_discover?.total ?? 'ok'} items)` }),
          pill('Zero Writes to *arr', 'ok')
        ),
        el('pre', { class: 'code-out', style: 'max-height:220px;', text: JSON.stringify(rep, null, 2) })
      );
      toast('Full read-only *arr port completed', 'ok');
      refreshBadges();
    } catch (_) {}
    btn.disabled = false;
    btn.textContent = 'Port Everything (Read-Only)';
  };

  // ---- CONFIG ----
  async function loadConfig() {
    document.getElementById('mcp-url-label').textContent = location.origin + '/mcp';
    try {
      const d = await apiJson('/api/v1/config');
      document.getElementById('config-out').textContent = JSON.stringify(d, null, 2);
    } catch (_) {}
  }
  window.loadConfig = loadConfig;

  window.copyMcpEndpoint = async () => {
    try {
      await navigator.clipboard.writeText(location.origin + '/mcp');
      toast('Copied MCP URL', 'ok');
    } catch (_) {}
  };

  // ---- INTERACTIVE SEARCH MODAL ----
  window.openInteractiveSearch = async (itemId, opts = {}) => {
    if (!itemId) return;
    state.isearch = { itemId, report: null, filter: 'all' };
    document.getElementById('interactive-search-modal').classList.remove('hidden');
    document.getElementById('isearch-title').textContent = 'Interactive Search — Querying Indexers...';
    document.getElementById('isearch-subtitle').textContent = '';
    document.getElementById('isearch-filters').replaceChildren();
    document.getElementById('isearch-summary').replaceChildren();
    document.getElementById('isearch-body').replaceChildren();

    try {
      const d = await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/interactive-search`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(Object.assign({ user_invoked: true }, opts)),
      });
      state.isearch.report = d;
      document.getElementById('isearch-title').textContent = 'Interactive Search — ' + (d.item?.title || itemId);
      document.getElementById('isearch-subtitle').textContent =
        `${d.total_results ?? 0} candidates · ${d.approved_count ?? 0} approved · ${d.duration_ms ?? 0}ms`;
      document.getElementById('isearch-summary').replaceChildren(
        ...(d.queries || []).map(q => pill('Query: ' + (q.text || q.imdb_id || q.tvdb_id || '-'), 'info')),
        ...Object.entries(d.errors || {}).map(([k, v]) => pill(`${k}: ${v}`, 'bad'))
      );
      renderInteractiveSearchRows();
    } catch (_) {}
  };

  function renderInteractiveSearchRows() {
    const resList = state.isearch.report?.results || [];
    const filters = [
      { id: 'all', label: `All (${resList.length})` },
      { id: 'approved', label: `Approved (${resList.filter(x => x.approved).length})` },
      { id: 'rejected', label: `Rejected (${resList.filter(x => !x.approved).length})` },
    ];
    document.getElementById('isearch-filters').replaceChildren(...filters.map(f =>
      el('button', {
        class: 'chip' + (state.isearch.filter === f.id ? ' active' : ''),
        text: f.label,
        onclick: () => { state.isearch.filter = f.id; renderInteractiveSearchRows(); },
      })
    ));
    const visible = resList.filter(x =>
      state.isearch.filter === 'all' || (state.isearch.filter === 'approved' ? x.approved : !x.approved)
    );
    document.getElementById('isearch-body').replaceChildren(...visible.map(res => {
      const c = res.candidate || {};
      const rev = res.quality?.revision || {};
      const qSuf = rev.is_repack ? ' REPACK' : ((rev.version || 1) > 1 ? ' PROPER' : '');
      return el('tr', {},
        el('td', {}, pill(res.approved ? 'APPROVED' : (res.temporarily_rejected ? 'DELAY' : 'REJECTED'), res.approved ? 'ok' : (res.temporarily_rejected ? 'warn' : 'bad'))),
        el('td', { style: 'max-width:300px;' }, el('div', { class: 'small', text: c.title || '-' })),
        el('td', {}, pill((res.quality_label || '-') + qSuf, 'info')),
        el('td', {},
          pill('CF ' + (res.custom_format_score ?? 0), (res.custom_format_score ?? 0) >= 0 ? 'ok' : 'bad'),
          ' ',
          ...(res.matched_custom_formats || []).slice(0, 3).map(m => pill(`${m[0]} (${m[1]})`, 'muted'))
        ),
        el('td', { class: 'mono small soft', text: `${c.indexer_name || c.indexer_id || '-'} · ${fmtBytes(c.size_bytes)} · S:${c.seeders ?? '-'}` }),
        el('td', { class: 'small muted', text: (res.rejections || []).map(x => x.message || x.reason).join('; ') || '-' }),
        el('td', {}, el('button', {
          class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
          onclick: async (ev) => {
            ev.target.disabled = true;
            try {
              await apiJson(`/api/v1/library/${encodeURIComponent(state.isearch.itemId)}/grab`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ candidate: c }),
              });
              toast('Grabbed release', 'ok');
              ev.target.textContent = 'Grabbed';
            } catch (_) { ev.target.disabled = false; }
          },
        }, 'Grab'))
      );
    }));
  }

  window.closeInteractiveSearch = () => {
    document.getElementById('interactive-search-modal').classList.add('hidden');
  };

  // ---- ADD MODALS & COMMAND PALETTE ----
  window.closeAddModal = () => document.getElementById('add-modal').classList.add('hidden');

  window.openAddMagnetModal = () => {
    document.getElementById('add-modal-title').textContent = 'Add Magnet Transfer';
    const mag = el('input', { type: 'text', placeholder: 'magnet:?xt=urn:btih:...', style: 'width:100%;' });
    const cat = el('input', { type: 'text', placeholder: 'Category (e.g. movies, tv)', style: 'width:100%;' });
    document.getElementById('add-modal-body').replaceChildren(
      mag, cat,
      el('div', { class: 'row', style: 'justify-content:flex-end;' },
        el('button', {
          class: 'btn primary' + (state.mutationsLocked ? ' btn-locked' : ''),
          onclick: async () => {
            await apiJson('/api/v1/transfers', {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ magnet: mag.value.trim(), category: cat.value.trim() || null }),
            });
            window.closeAddModal();
            toast('Added transfer', 'ok');
            loadTransfers();
          },
        }, 'Submit Transfer')
      )
    );
    document.getElementById('add-modal').classList.remove('hidden');
  };

  window.openAddLibraryModal = (kind) => {
    document.getElementById('add-modal-title').textContent = kind === 'tv' ? 'Add TV Series' : 'Add Movie';
    const title = el('input', { type: 'text', placeholder: 'Title...', style: 'width:100%;' });
    const yr = el('input', { type: 'text', placeholder: 'Year (optional)', style: 'width:100%;' });
    const ext = el('input', { type: 'text', placeholder: 'IMDb / TVDb / TMDb ID (optional)', style: 'width:100%;' });
    document.getElementById('add-modal-body').replaceChildren(
      title, yr, ext,
      el('div', { class: 'row', style: 'justify-content:flex-end;' },
        el('button', {
          class: 'btn primary' + (state.mutationsLocked ? ' btn-locked' : ''),
          onclick: async () => {
            await apiJson('/api/v1/library', {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({
                kind,
                title: title.value.trim(),
                year: yr.value ? Number(yr.value) : null,
                external_id: ext.value.trim() || null,
                monitored: true,
              }),
            });
            window.closeAddModal();
            toast('Added to library', 'ok');
            if (kind === 'tv') loadTv(); else loadMovies();
          },
        }, 'Add Item')
      )
    );
    document.getElementById('add-modal').classList.remove('hidden');
  };

  window.discoverLibraryFromUi = async () => {
    try {
      const rep = await apiJson('/api/v1/library/discover', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
      toast(`Discovered ${rep.total ?? rep.cataloged ?? 'ok'} items`, 'ok');
      refreshBadges();
      window.refreshActiveTab();
    } catch (_) {}
  };

  window.openCmdPalette = () => {
    document.getElementById('cmd-palette').classList.remove('hidden');
    const inp = document.getElementById('cmd-input');
    inp.value = '';
    updateCmdResults('');
    setTimeout(() => inp.focus(), 20);
  };

  window.closeCmdPalette = () => document.getElementById('cmd-palette').classList.add('hidden');

  async function updateCmdResults(q) {
    const viewHits = Object.entries(TAB_TITLES)
      .filter(([, label]) => !q || label.toLowerCase().includes(q.toLowerCase()))
      .map(([id, label]) => ({ badge: 'View', label, run: () => window.showTab(id) }));

    let mediaHits = [];
    if (q.trim().length >= 2) {
      try {
        const d = await apiJson(`/api/v1/library?q=${encodeURIComponent(q.trim())}&limit=8`);
        mediaHits = (d.items || []).map(it => ({
          badge: it.kind === 'tv' ? 'TV' : 'Movie',
          label: `${it.title}${it.year ? ' (' + it.year + ')' : ''}`,
          run: () => openItemDrawer(it.kind === 'tv' ? 'tv' : 'movie', it.id),
        }));
      } catch (_) {}
    }
    state.cmd.items = [...mediaHits, ...viewHits].slice(0, 12);
    state.cmd.sel = 0;
    renderCmdList();
  }

  function renderCmdList() {
    document.getElementById('cmd-results').replaceChildren(...state.cmd.items.map((it, idx) =>
      el('button', {
        class: 'cmd-item' + (idx === state.cmd.sel ? ' selected' : ''),
        onclick: () => { window.closeCmdPalette(); it.run(); },
      }, el('span', { text: it.label }), pill(it.badge, it.badge === 'View' ? 'muted' : 'info'))
    ));
  }

  // ---- BOOT ----
  document.getElementById('gate-unlock-btn').addEventListener('click', () => {
    attemptUnlock(document.getElementById('gate-token-input').value, document.getElementById('gate-remember').checked);
  });
  document.getElementById('gate-token-input').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') attemptUnlock(e.target.value, document.getElementById('gate-remember').checked);
  });
  document.getElementById('gate-reveal-btn').addEventListener('click', () => {
    const inp = document.getElementById('gate-token-input');
    const btn = document.getElementById('gate-reveal-btn');
    const isPw = inp.type === 'password';
    inp.type = isPw ? 'text' : 'password';
    btn.textContent = isPw ? 'Hide' : 'Show';
  });
  document.getElementById('cmd-input').addEventListener('input', (e) => debounce('cmd', () => updateCmdResults(e.target.value), 140));
  document.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      window.openCmdPalette();
      return;
    }
    if (!document.getElementById('cmd-palette').classList.contains('hidden')) {
      if (e.key === 'Escape') { window.closeCmdPalette(); return; }
      if (e.key === 'ArrowDown' && state.cmd.items.length) {
        e.preventDefault();
        state.cmd.sel = (state.cmd.sel + 1) % state.cmd.items.length;
        renderCmdList();
      } else if (e.key === 'ArrowUp' && state.cmd.items.length) {
        e.preventDefault();
        state.cmd.sel = (state.cmd.sel - 1 + state.cmd.items.length) % state.cmd.items.length;
        renderCmdList();
      } else if (e.key === 'Enter' && state.cmd.items[state.cmd.sel]) {
        e.preventDefault();
        const item = state.cmd.items[state.cmd.sel];
        window.closeCmdPalette();
        item.run();
      }
      return;
    }
    if (e.key === 'Escape') {
      window.closeInteractiveSearch();
      window.closeDrawer();
      window.closeAddModal();
      return;
    }
    if (state.activeTab === 'calendar' && !e.metaKey && !e.ctrlKey && !e.altKey) {
      const tag = (e.target && e.target.tagName) || '';
      const isTyping = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target && e.target.isContentEditable);
      const modalOpen = !document.getElementById('detail-drawer').classList.contains('hidden')
        || !document.getElementById('interactive-search-modal').classList.contains('hidden')
        || !document.getElementById('add-modal').classList.contains('hidden');
      if (!isTyping && !modalOpen) {
        if (e.key === '1') window.setCalendarView('month');
        else if (e.key === '2') window.setCalendarView('week');
        else if (e.key === '3') window.setCalendarView('agenda');
        else if (e.key === '4') window.setCalendarView('forecast');
        else if (e.key === 'ArrowLeft' || e.key === '[') { e.preventDefault(); window.stepCalendarPeriod(-1); }
        else if (e.key === 'ArrowRight' || e.key === ']') { e.preventDefault(); window.stepCalendarPeriod(1); }
        else if (e.key.toLowerCase() === 't') window.jumpCalendarToday();
      }
    }
  });

  (async function boot() {
    const tok = getStoredToken();
    try {
      const r = await fetch('/api/v1/status', tok ? { headers: { Authorization: 'Bearer ' + tok } } : {});
      if (r.ok) {
        const s = await r.json();
        applyStatusHeader(s);
        showApp();
        connectWs();
        loadOverview();
        refreshBadges();
        return;
      }
    } catch (_) {}
    showGate('');
  })();
})();
