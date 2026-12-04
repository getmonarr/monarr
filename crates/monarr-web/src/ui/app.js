(() => {
 'use strict';
 const TOKEN_KEY = 'monarr_token';
 const LEGACY_TOKEN_KEY = 'monarr_bearer';
 const THEME_KEY = 'monarr_theme';
 const UI_SCALE_KEY = 'monarr_ui_scale';
 const UI_SCALE_STEPS = [0.85, 0.9, 1, 1.1, 1.2, 1.3, 1.4, 1.5, 1.65, 1.8];
 const MEDIA_VIEW_KEY = 'monarr_media_views';
 const TAB_TITLES = {
  overview: 'System Status',
  tv: 'Series',
  movies: 'Movies & Collections',
  youtube: 'YouTube & yt-dlp',
  calendar: 'Calendar',
  wanted: 'Wanted & Activity',
  transfers: 'Transfers',
  globe: 'Swarm Globe',
  indexers: 'Indexers & Scorer',
  guardian: 'HnR Guardian',
  automation: 'Automation & Ops',
  rules: 'Profiles & Naming',
  plex: 'Plex Server',
  transition: 'Zero-Config *arr Transition',
  modules: 'Modules & *arr Port',
  config: 'Config & MCP',
 };
 const WANTED_SUB_TITLES = {
  missing: 'Wanted — Missing (Released)',
  cutoff: 'Wanted — Cutoff Unmet',
  unreleased: 'Wanted — Unreleased',
  queue: 'Activity — Queue',
  history: 'Activity — History',
  blocklist: 'Activity — Blocklist',
 };
 const TAB_GROUPS = {
  transfers: 'activity',
  rules: 'settings',
  indexers: 'settings',
  guardian: 'settings',
  automation: 'settings',
  plex: 'settings',
  overview: 'system',
  transition: 'system',
  modules: 'system',
  config: 'system',
 };
 const CAL_PREFS_KEY = 'monarr_cal_prefs';
 function loadSavedTheme() {
  try {
   const t = localStorage.getItem(THEME_KEY);
   return t === 'light' ? 'light' : 'dark';
  } catch (_) {
   return 'dark';
  }
 }
 function applyTheme(theme) {
  const resolved = theme === 'light' ? 'light' : 'dark';
  document.documentElement.dataset.theme = resolved;
  const lbl = document.getElementById('theme-toggle-label');
  if (lbl) lbl.textContent = resolved === 'light' ? 'Dark' : 'Light';
  try {
   localStorage.setItem(THEME_KEY, resolved);
  } catch (_) {}
 }
 window.toggleTheme = () => {
  const current = document.documentElement.dataset.theme === 'light' ? 'light' : 'dark';
  applyTheme(current === 'light' ? 'dark' : 'light');
 };
 function nearestUiScale(val) {
  const num = Number(val);
  if (!Number.isFinite(num)) return 1;
  let best = UI_SCALE_STEPS[0];
  let bestDiff = Math.abs(num - best);
  for (const step of UI_SCALE_STEPS) {
   const diff = Math.abs(num - step);
   if (diff < bestDiff) {
    best = step;
    bestDiff = diff;
   }
  }
  return best;
 }
 function loadSavedUiScale() {
  try {
   const raw = localStorage.getItem(UI_SCALE_KEY);
   return raw == null ? 1 : nearestUiScale(raw);
  } catch (_) {
   return 1;
  }
 }
 function applyUiScale(scale) {
  const resolved = nearestUiScale(scale);
  document.documentElement.style.setProperty('--ui-scale', String(resolved));
  document.documentElement.style.zoom = String(resolved);
  const lbl = document.getElementById('ui-scale-label');
  if (lbl) lbl.textContent = `${Math.round(resolved * 100)}%`;
  const idx = UI_SCALE_STEPS.indexOf(resolved);
  const dec = document.getElementById('scale-dec-btn');
  const inc = document.getElementById('scale-inc-btn');
  if (dec) dec.disabled = idx <= 0;
  if (inc) inc.disabled = idx >= UI_SCALE_STEPS.length - 1;
  const modPop = document.getElementById('modules-popover');
  if (modPop && !modPop.classList.contains('hidden')) positionModulesPopover();
  try {
   localStorage.setItem(UI_SCALE_KEY, String(resolved));
  } catch (_) {}
  return resolved;
 }
 window.stepUiScale = (delta) => {
  const cur = loadSavedUiScale();
  const curIdx = Math.max(0, UI_SCALE_STEPS.indexOf(cur));
  const nextIdx = Math.max(0, Math.min(UI_SCALE_STEPS.length - 1, curIdx + (delta > 0 ? 1 : -1)));
  applyUiScale(UI_SCALE_STEPS[nextIdx]);
 };
 window.resetUiScale = () => {
  applyUiScale(1);
 };
 function loadMediaViews() {
  try {
   const raw = localStorage.getItem(MEDIA_VIEW_KEY);
   if (!raw) return {};
   const parsed = JSON.parse(raw);
   return parsed && typeof parsed === 'object' ? parsed : {};
  } catch (_) {
   return {};
  }
 }
 function saveMediaViews() {
  try {
   localStorage.setItem(MEDIA_VIEW_KEY, JSON.stringify({
    tv: state.tv.view,
    movies: state.movies.view,
   }));
  } catch (_) {}
 }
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
    horizonMode: state.calendar.horizonMode,
    showNewSeries: state.calendar.showNewSeries,
    showSeasonPremieres: state.calendar.showSeasonPremieres,
    showHorizonMovies: state.calendar.showHorizonMovies,
    hotOnly: state.calendar.hotOnly,
    hideRealityTalk: state.calendar.hideRealityTalk,
   }));
  } catch (_) {}
 }
 const savedCalPrefs = loadCalendarPrefs();
 const savedMediaViews = loadMediaViews();
 const initialToday = localTodayKey();
 applyTheme(loadSavedTheme());
 applyUiScale(loadSavedUiScale());
 const state = {
  activeTab: 'overview',
  systemSub: null,
  _lastNavGroup: 'system',
  navExpanded: { activity: false, wanted: false, settings: false, system: true },
  unlocked: false,
  mutationsLocked: false,
  ws: null,
  wsRetryMs: 1500,
  events: [],
  overview: { modules: [], activeErrors: [], autoRemediate: true, incidents: [], autoTriageEnabled: true, incidentPollTimer: null, incidentWsDebounce: null, filter: 'all', paused: false, pending: [], hydrated: false, wsState: 'connecting', expandedGroupIds: new Set(), renderTimer: null, renderRaf: 0 },
  tv: {
   q: '',
   monitored: '',
   offset: 0,
   limit: 48,
   total: 0,
   sortKey: 'title',
   sortDir: 'asc',
   view: ['grid', 'overview', 'table'].includes(savedMediaViews.tv) ? savedMediaViews.tv : 'grid',
  },
  movies: {
   sub: 'movies',
   q: '',
   status: '',
   offset: 0,
   limit: 48,
   total: 0,
   sortKey: 'title',
   sortDir: 'asc',
   view: ['grid', 'overview', 'table'].includes(savedMediaViews.movies) ? savedMediaViews.movies : 'grid',
   collections: null,
   exclusions: null,
   confirmDelColl: null,
  },
  youtube: {
   loaded: false,
   subtab: 'channels',
   channelView: (() => {
    try { return localStorage.getItem('monarr_yt_view') === 'table' ? 'table' : 'cards'; } catch (_) { return 'cards'; }
   })(),
   q: '',
   filter: 'all',
   vq: '',
   vstatus: '',
   vchannel: '',
   selected: new Set(),
   lastCheckedIdx: null,
   oauthOpen: false,
   grabOpen: false,
   devicePollTimer: null,
   deviceCountdownTimer: null,
   deviceExpiresAt: 0,
   devicePollDelayMs: 5000,
   deviceCode: '',
   status: null,
   channels: [],
   videos: [],
   drawerVideos: [],
  },
  plex: {
   status: null,
   drift: null,
   driftBucket: 'missing_in_plex',
   oauthPhase: 'idle',
   pinPollTimer: null,
   pinId: null,
   servers: [],
  },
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
   horizonMode: ['off', 'premieres', 'all'].includes(savedCalPrefs.horizonMode) ? savedCalPrefs.horizonMode : 'premieres',
   showNewSeries: savedCalPrefs.showNewSeries !== false,
   showSeasonPremieres: savedCalPrefs.showSeasonPremieres !== false,
   showHorizonMovies: savedCalPrefs.showHorizonMovies !== false,
   hotOnly: Boolean(savedCalPrefs.hotOnly),
   hideRealityTalk: savedCalPrefs.hideRealityTalk !== false,
   horizonStats: null,
   items: [],
   loadedRange: null,
  },
  horizon: {
   sub: 'recent',
   open: false,
   month: new Date().toISOString().slice(0, 7),
   kind: '',
   milestone: '',
   network: '',
   genre: '',
   sort: 'popularity',
   inLibrary: false,
   hideInLibrary: false,
   q: '',
  },
  transfers: {
   q: '',
   state: '',
   offset: 0,
   limit: 50,
   total: 0,
   btPanelOpen: false,
   btPanelTab: 'telemetry',
   btTelemetry: null,
   btDials: null,
  },
  prevTab: 'overview',
  prevWantedSub: 'missing',
  _inPopstate: false,
  globePendingHash: '',
  globePendingBackend: '',
  guardian: { entries: [], summary: null, history: [], selected: [], readiness: null, filter: 'all', offset: 0, limit: 50 },
  rules: { kind: 'tv', cfs: [] },
  modules: { list: [], eco: null, arch: 'all' },
  drawer: { kind: null, itemId: null, sub: 'main', data: null },
  isearch: { itemId: null, report: null, filter: 'all' },
  cmd: { items: [], sel: 0 },
  assistant: { ctx: null, status: null, busy: false, tvAlerts: [] },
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
 function solidPill(text, tone = 'muted') {
  return el('span', { class: 'pill solid-' + tone, text });
 }
 const SVG_PATHS = {
  tv: [['rect', { x: 2, y: 7, width: 20, height: 15, rx: 2 }], ['polyline', { points: '17 2 12 7 7 2' }]],
  movie: [['rect', { x: 2, y: 4, width: 20, height: 16, rx: 2 }], ['path', { d: 'M7 4v16M17 4v16M2 9h5M2 15h5M17 9h5M17 15h5' }]],
  cal: [['rect', { x: 3, y: 4, width: 18, height: 18, rx: 2 }], ['line', { x1: 16, y1: 2, x2: 16, y2: 6 }], ['line', { x1: 8, y1: 2, x2: 8, y2: 6 }], ['line', { x1: 3, y1: 10, x2: 21, y2: 10 }]],
  radar: [['circle', { cx: 12, cy: 12, r: 9 }], ['circle', { cx: 12, cy: 12, r: 4.5 }], ['line', { x1: 12, y1: 12, x2: 18.5, y2: 5.5 }]],
  activity: [['circle', { cx: 12, cy: 12, r: 10 }], ['polyline', { points: '12 6 12 12 16 14' }]],
  wanted: [['path', { d: 'M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z' }], ['line', { x1: 12, y1: 9, x2: 12, y2: 13 }], ['line', { x1: 12, y1: 17, x2: 12.01, y2: 17 }]],
  settings: [['circle', { cx: 12, cy: 12, r: 3 }], ['path', { d: 'M12 1v3m0 16v3M4.22 4.22l2.12 2.12m11.32 11.32 2.12 2.12M1 12h3m16 0h3M4.22 19.78l2.12-2.12m11.32-11.32 2.12-2.12' }]],
  system: [['rect', { x: 2, y: 3, width: 20, height: 14, rx: 2 }], ['line', { x1: 8, y1: 21, x2: 16, y2: 21 }], ['line', { x1: 12, y1: 17, x2: 12, y2: 21 }]],
  chevron: [['polyline', { points: '9 18 15 12 9 6' }]],
  search: [['circle', { cx: 11, cy: 11, r: 8 }], ['path', { d: 'm21 21-4.3-4.3' }]],
  refresh: [['polyline', { points: '23 4 23 10 17 10' }], ['path', { d: 'M20.49 15a9 9 0 1 1-2.12-9.36L23 10' }]],
  plus: [['line', { x1: 12, y1: 5, x2: 12, y2: 19 }], ['line', { x1: 5, y1: 12, x2: 19, y2: 12 }]],
  folder: [['path', { d: 'M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z' }]],
  grid: [['rect', { x: 3, y: 3, width: 7, height: 7 }], ['rect', { x: 14, y: 3, width: 7, height: 7 }], ['rect', { x: 14, y: 14, width: 7, height: 7 }], ['rect', { x: 3, y: 14, width: 7, height: 7 }]],
  list: [['line', { x1: 8, y1: 6, x2: 21, y2: 6 }], ['line', { x1: 8, y1: 12, x2: 21, y2: 12 }], ['line', { x1: 8, y1: 18, x2: 21, y2: 18 }], ['circle', { cx: 3, cy: 6, r: 1 }], ['circle', { cx: 3, cy: 12, r: 1 }], ['circle', { cx: 3, cy: 18, r: 1 }]],
  table: [['rect', { x: 3, y: 3, width: 18, height: 18, rx: 2 }], ['line', { x1: 3, y1: 9, x2: 21, y2: 9 }], ['line', { x1: 3, y1: 15, x2: 21, y2: 15 }], ['line', { x1: 9, y1: 3, x2: 9, y2: 21 }]],
  sync: [['path', { d: 'M21 2v6h-6' }], ['path', { d: 'M3 12a9 9 0 0 1 15-6.7L21 8' }], ['path', { d: 'M3 22v-6h6' }], ['path', { d: 'M21 12a9 9 0 0 1-15 6.7L3 16' }]],
  shield: [['path', { d: 'M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z' }]],
  bolt: [['polygon', { points: '13 2 3 14 12 14 11 22 21 10 12 10 13 2' }]],
  check: [['polyline', { points: '20 6 9 17 4 12' }]],
  subs: [['rect', { x: 2, y: 5, width: 20, height: 14, rx: 2 }], ['line', { x1: 6, y1: 15, x2: 18, y2: 15 }]],
  play: [['polygon', { points: '5 3 19 12 5 21 5 3' }]],
  save: [['path', { d: 'M19 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h11l5 5v11a2 2 0 0 1-2 2z' }], ['polyline', { points: '17 21 17 13 7 13 7 21' }]],
  download: [['path', { d: 'M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4' }], ['polyline', { points: '7 10 12 15 17 10' }], ['line', { x1: 12, y1: 15, x2: 12, y2: 3 }]],
  upload: [['path', { d: 'M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4' }], ['polyline', { points: '17 8 12 3 7 8' }], ['line', { x1: 12, y1: 3, x2: 12, y2: 15 }]],
  rss: [['path', { d: 'M4 11a9 9 0 0 1 9 9' }], ['path', { d: 'M4 4a16 16 0 0 1 16 16' }], ['circle', { cx: 5, cy: 19, r: 1 }]],
  copy: [['rect', { x: 9, y: 9, width: 13, height: 13, rx: 2 }], ['path', { d: 'M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1' }]],
  brand: [['path', { d: 'M7 23V9l5.5 7.5L18 9v14' }], ['circle', { cx: 24, cy: 16, r: 3 }]],
  globe: [['circle', { cx: 12, cy: 12, r: 10 }], ['line', { x1: 2, y1: 12, x2: 22, y2: 12 }], ['path', { d: 'M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z' }]],
 };
 function svgIcon(name, size = 14) {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('width', String(size));
  svg.setAttribute('height', String(size));
  svg.setAttribute('viewBox', name === 'brand' ? '0 0 32 32' : '0 0 24 24');
  svg.setAttribute('fill', 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', name === 'brand' ? '2.7' : '2');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('stroke-linejoin', 'round');
  svg.setAttribute('aria-hidden', 'true');
  if (name === 'bookmarkOn' || name === 'bookmarkOff') {
   const p = document.createElementNS(ns, 'path');
   p.setAttribute('d', 'M19 21l-7-5-7 5V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2z');
   svg.setAttribute('fill', name === 'bookmarkOn' ? 'var(--accent)' : 'none');
   svg.setAttribute('stroke', name === 'bookmarkOn' ? 'var(--accent)' : 'var(--muted)');
   svg.appendChild(p);
   return svg;
  }
  if (name === 'chevron') svg.classList.add('nav-chevron');
  if (name === 'brand') svg.style.color = '#35c5f4';
  for (const [tag, attrs] of (SVG_PATHS[name] || [])) {
   const node = document.createElementNS(ns, tag);
   for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, String(v));
   svg.appendChild(node);
  }
  return svg;
 }
 function hydrateIcons() {
  document.querySelectorAll('[data-ico]').forEach(host => {
   const name = host.dataset.ico;
   const size = Number(host.dataset.icoSize || 15);
   if (name) host.replaceChildren(svgIcon(name, size));
  });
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
 function fmtFloat(val, maxDec = 3) {
  const n = Number(val);
  if (!Number.isFinite(n)) return '0';
  return String(Number(n.toFixed(maxDec)));
 }
 function fmtCount(n) {
  const num = Number(n ?? 0);
  return Number.isFinite(num) ? num.toLocaleString() : '0';
 }
 function cleanMarkupText(raw) {
  if (raw == null) return '';
  let s = String(raw);
  for (let pass = 0; pass < 2; pass++) {
   if (/<[^>]*>/.test(s)) {
    s = s.replace(/<[^>]*>/g, ' ');
   }
   if (/&(?:#\d+|#x[0-9a-f]+|[a-z][a-z0-9]+);/i.test(s)) {
    try {
     const doc = new DOMParser().parseFromString(s, 'text/html');
     const decoded = doc && doc.body && doc.body.textContent;
     if (decoded != null && decoded !== s) {
      s = decoded;
      continue;
     }
    } catch (_) {}
   }
   break;
  }
  if (/<[^>]*>/.test(s)) {
   s = s.replace(/<[^>]*>/g, ' ');
  }
  // Strip malformed tag fragments when upstream already stripped '<' and '>'
  s = s
   .replace(/\/font\b/gi, ' ')
   .replace(/\/(?:b|i|u|span|strong|em)\b/g, ' ')
   .replace(/\bb?font(?:\s+(?:color|size|face)\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'<>]+))+\s*/gi, ' ')
   .replace(/\bbfont\b\s*/gi, ' ');
  return s.replace(/\s+/g, ' ').trim();
 }
 function stripHtmlTags(raw) {
  return cleanMarkupText(raw);
 }
 function cleanTitleDisplay(rawTitle) {
  let t = cleanMarkupText(rawTitle || '');
  t = t.replace(/(\(\d{4}\))(?:\s*\1)+\s*$/g, '$1').trim();
  return t;
 }
 function formatTitleWithYear(rawTitle, year) {
  const t = cleanTitleDisplay(rawTitle || '');
  const y = year != null && String(year).trim() !== '' ? String(year).trim() : '';
  if (!t) return y ? `(${y})` : '';
  if (!y || /\(\d{4}\)\s*$/.test(t)) return t;
  return `${t} (${y})`;
 }
 function stripInlineCodeTicks(str) {
  if (str == null) return '';
  return String(str).replace(/`([^`]+)`/g, '$1');
 }
 function syncLayoutMetrics() {
  const root = document.documentElement;
  if (!root) return;
  const hdr = document.querySelector('.arr-header');
  const nag = document.getElementById('tv-nag-banner');
  const topH = hdr ? Math.max(48, Math.round(hdr.getBoundingClientRect().height || 54)) : 54;
  const nagH = (nag && !nag.classList.contains('hidden')) ? Math.max(0, Math.round(nag.getBoundingClientRect().height || 0)) : 0;
  root.style.setProperty('--topbar-h', `${topH}px`);
  root.style.setProperty('--nag-h', `${nagH}px`);
  const globeSec = document.getElementById('tab-globe');
  if (globeSec && !globeSec.classList.contains('hidden')) {
   const top = Math.max(topH + nagH, Math.round(globeSec.getBoundingClientRect().top + window.scrollY));
   root.style.setProperty('--globe-top', `${top}px`);
  }
 }
 function isMachineIdLike(val) {
  return /^[a-f0-9]{32,48}$/i.test(String(val || '').trim());
 }
 function friendlyPlexServerName(plex) {
  if (!plex) return 'Plex Media Server';
  const candidates = [plex.friendly_name, plex.health?.friendly_name, plex.server_name];
  for (const c of candidates) {
   const s = String(c || '').trim();
   if (s && !isMachineIdLike(s)) return s;
  }
  if (plex.url) {
   try {
    const u = new URL(plex.url);
    if (u.hostname) return `Plex (${u.hostname})`;
   } catch (_) {}
  }
  return plex.connected ? 'Plex Media Server' : 'Not connected';
 }
 function makeKeyboardActivatable(node, fn) {
  if (!node || typeof fn !== 'function') return node;
  if (!node.hasAttribute('tabindex')) node.setAttribute('tabindex', '0');
  if (!node.hasAttribute('role') && !['BUTTON', 'A', 'INPUT', 'SELECT', 'TEXTAREA'].includes(node.tagName)) {
   node.setAttribute('role', 'button');
  }
  node.addEventListener('keydown', (e) => {
   if (e.key !== 'Enter' && e.key !== ' ') return;
   const t = e.target;
   if (t && t !== node && ['BUTTON', 'A', 'INPUT', 'SELECT', 'TEXTAREA', 'SUMMARY'].includes(t.tagName)) return;
   e.preventDefault();
   fn(e);
  });
  return node;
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
 function fmtTime(iso) {
  if (!iso) return '-';
  const dt = new Date(iso);
  if (Number.isNaN(dt.getTime())) return '-';
  return `${fmtDate(iso)} ${fmtLocalTime(iso)}`;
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
 const viewAbortControllers = new Map();
 const readDedupeInflight = new Map();
 const readDedupeCache = new Map();
 const modalStack = [];

 function isAbortError(err) {
  return Boolean(err && (err.name === 'AbortError' || String(err.message || '').toLowerCase().includes('aborted')));
 }
 function nextAbortSignal(key) {
  const prev = viewAbortControllers.get(key);
  if (prev) {
   try { prev.abort(); } catch (_) {}
  }
  const ctrl = new AbortController();
  viewAbortControllers.set(key, ctrl);
  return ctrl.signal;
 }
 function invalidateReadCache() {
  readDedupeCache.clear();
 }
 function getModalFocusable(container) {
  if (!container) return [];
  return Array.from(container.querySelectorAll('button:not([disabled]), [href], input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])'))
   .filter(n => n.offsetParent !== null || n.getClientRects().length > 0);
 }
 function pushModal(id, closeFn) {
  const prevFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const idx = modalStack.findIndex(m => m.id === id);
  let preservedPrev = prevFocus;
  if (idx >= 0) {
   preservedPrev = modalStack[idx].prevFocus || prevFocus;
   modalStack.splice(idx, 1);
  }
  modalStack.push({ id, close: closeFn, prevFocus: preservedPrev });
  const node = document.getElementById(id);
  if (node) {
   setTimeout(() => {
    if (node.classList.contains('hidden')) return;
    if (document.activeElement && node.contains(document.activeElement)) return;
    const focusables = getModalFocusable(node);
    if (focusables.length > 0) focusables[0].focus();
   }, 20);
  }
 }
 function popModal(id) {
  const idx = modalStack.findIndex(m => m.id === id);
  if (idx < 0) return;
  const [removed] = modalStack.splice(idx, 1);
  if (removed && removed.prevFocus && removed.prevFocus.isConnected && modalStack.length === 0) {
   setTimeout(() => {
    try { removed.prevFocus.focus(); } catch (_) {}
   }, 10);
  }
 }
 function trapModalFocus(e) {
  if (e.key !== 'Tab') return false;
  let activeNode = null;
  const cmdNode = document.getElementById('cmd-palette');
  if (cmdNode && !cmdNode.classList.contains('hidden')) activeNode = cmdNode;
  if (!activeNode) {
   for (let i = modalStack.length - 1; i >= 0; i--) {
    const n = document.getElementById(modalStack[i].id);
    if (n && !n.classList.contains('hidden')) {
     activeNode = n;
     break;
    }
   }
  }
  if (!activeNode) return false;
  const focusables = getModalFocusable(activeNode);
  if (focusables.length === 0) return false;
  const first = focusables[0];
  const last = focusables[focusables.length - 1];
  if (e.shiftKey) {
   if (document.activeElement === first || !activeNode.contains(document.activeElement)) {
    e.preventDefault();
    last.focus();
    return true;
   }
  } else if (document.activeElement === last || !activeNode.contains(document.activeElement)) {
   e.preventDefault();
   first.focus();
   return true;
  }
  return false;
 }
 function closeTopModal() {
  for (let i = modalStack.length - 1; i >= 0; i--) {
   const entry = modalStack[i];
   const node = document.getElementById(entry.id);
   if (node && !node.classList.contains('hidden')) {
    entry.close();
    return true;
   }
  }
  const fallback = [
   ['vault-secret-modal', () => window.closeVaultModal()],
   ['indexer-add-modal', () => window.closeAddIndexerModal()],
   ['help-assistant-modal', () => window.closeHelpAssistant()],
   ['pr-merge-modal', () => window.closePrMergeModal()],
   ['interactive-search-modal', () => window.closeInteractiveSearch()],
   ['add-modal', () => window.closeAddModal()],
   ['onboarding-modal', () => window.closeOnboardingWizard()],
   ['horizon-drawer', () => window.closeHorizonDrawer()],
   ['detail-drawer', () => window.closeDrawer()],
   ['modules-popover', () => window.closeModulesPopover()],
  ];
  for (const [id, fn] of fallback) {
   const node = document.getElementById(id);
   if (node && !node.classList.contains('hidden')) {
    fn();
    return true;
   }
  }
  return false;
 }
 function closeAllModals() {
  window.closeCmdPalette?.();
  window.closeVaultModal?.();
  window.closeAddIndexerModal?.();
  window.closeHelpAssistant?.();
  window.closePrMergeModal?.();
  window.closeInteractiveSearch?.();
  window.closeAddModal?.();
  window.closeOnboardingWizard?.();
  window.closeHorizonDrawer?.();
  window.closeDrawer?.();
  window.closeModulesPopover?.();
  modalStack.length = 0;
 }
 async function apiFetch(url, opts = {}) {
  const fetchOpts = Object.assign({}, opts);
  const method = String(fetchOpts.method || 'GET').toUpperCase();
  if (method !== 'GET' && method !== 'HEAD') {
   invalidateReadCache();
  }
  if (fetchOpts.abortKey) {
   if (!fetchOpts.signal) fetchOpts.signal = nextAbortSignal(fetchOpts.abortKey);
   delete fetchOpts.abortKey;
  }
  const headers = Object.assign({}, fetchOpts.headers || {});
  const tok = getStoredToken();
  if (tok) headers['Authorization'] = 'Bearer ' + tok;
  let r;
  try {
   r = await fetch(url, Object.assign({}, fetchOpts, { headers }));
  } catch (netErr) {
   if (isAbortError(netErr)) throw netErr;
   if (state.unlocked && !String(url).includes('/api/v1/web/telemetry/client-error')) {
    reportClientError('api_error', netErr, { severity: 'error', source: String(url).slice(0, 120) });
   }
   throw netErr;
  }
  if (r.status === 401 && state.unlocked) {
   showGate('Session expired or invalid token.');
  } else if (r.status >= 500 && state.unlocked && !String(url).includes('/api/v1/web/telemetry/client-error')) {
   reportClientError('api_error', `HTTP ${r.status} from ${url}`, { severity: 'error', source: String(url).slice(0, 120) });
  }
  return r;
 }
 async function apiGetDeduped(url, opts = {}) {
  const ttlMs = Number.isFinite(opts.ttlMs) ? opts.ttlMs : 2500;
  const force = Boolean(opts.force);
  if (!force) {
   const inflight = readDedupeInflight.get(url);
   if (inflight) return inflight;
   const cached = readDedupeCache.get(url);
   if (cached && Date.now() - cached.at <= ttlMs) {
    return cached.data;
   }
  }
  const p = apiJson(url, opts.fetchOpts || {})
   .then((data) => {
    readDedupeCache.set(url, { at: Date.now(), data });
    return data;
   })
   .finally(() => {
    readDedupeInflight.delete(url);
   });
  readDedupeInflight.set(url, p);
  return p;
 }
 const telemetryReporter = { windowStart: 0, count: 0, lastMsg: '', lastAt: 0 };
 function reportClientError(kind, errObj, extra) {
  try {
   if (extra && extra._reporting) return;
   const msg = String(
    (errObj && (errObj.message || (typeof errObj === 'string' ? errObj : ''))) ||
    (extra && extra.message) ||
    errObj ||
    'Unknown client error'
   ).trim().slice(0, 500);
   if (!msg || msg.includes('/api/v1/web/telemetry/client-error')) return;
   const now = Date.now();
   if (now - telemetryReporter.windowStart > 60000) {
    telemetryReporter.windowStart = now;
    telemetryReporter.count = 0;
   }
   if (telemetryReporter.count >= 20) return;
   if (msg === telemetryReporter.lastMsg && now - telemetryReporter.lastAt < 5000) return;
   telemetryReporter.count += 1;
   telemetryReporter.lastMsg = msg;
   telemetryReporter.lastAt = now;
   const headers = { 'Content-Type': 'application/json' };
   const tok = getStoredToken();
   if (tok) headers['Authorization'] = 'Bearer ' + tok;
   fetch('/api/v1/web/telemetry/client-error', {
    method: 'POST',
    keepalive: true,
    headers,
    body: JSON.stringify({
     kind: String(kind || 'error').slice(0, 32),
     severity: String((extra && extra.severity) || 'error').slice(0, 16),
     message: msg,
     source: String((extra && extra.source) || '').slice(0, 200),
     line: extra && Number.isFinite(Number(extra.line)) ? Number(extra.line) : null,
     col: extra && Number.isFinite(Number(extra.col)) ? Number(extra.col) : null,
     tab: String(state.activeTab || '').slice(0, 64),
    }),
   }).catch(() => {});
  } catch (_) {}
 }
 window.addEventListener('error', (ev) => {
  reportClientError('error', ev.error || ev.message, {
   severity: 'error',
   message: ev.message,
   source: ev.filename,
   line: ev.lineno,
   col: ev.colno,
  });
 });
 window.addEventListener('unhandledrejection', (ev) => {
  reportClientError('unhandledrejection', ev.reason, { severity: 'error', source: 'promise' });
 });
 const origConsoleError = console.error.bind(console);
 console.error = (...args) => {
  origConsoleError(...args);
  try {
   if (!state.unlocked) return;
   const joined = args.map(a => (a && a.message) ? a.message : (typeof a === 'string' ? a : JSON.stringify(a))).join(' ').slice(0, 450);
   if (joined && !joined.includes('/api/v1/web/telemetry/client-error') && !joined.includes('401')) {
    reportClientError('console_error', joined, { severity: 'warning', source: 'console.error' });
   }
  } catch (_) {}
 };
 async function apiJson(url, opts = {}) {
  const { silent = false, ...fetchOpts } = opts || {};
  const r = await apiFetch(url, fetchOpts);
  let body = null;
  try {
   body = await r.json();
  } catch (_) {}
  if (!r.ok) {
   const msg = (body && (body.error || body.message)) || `HTTP ${r.status}`;
   if (!silent) {
    if (r.status === 403) toast('Blocked by Shadow Read-Only Lock: ' + msg, 'warn');
    else if (r.status !== 401) toast(msg, 'bad');
   }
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
  closeAllModals();
  document.getElementById('app-shell').classList.add('hidden');
  const gate = document.getElementById('auth-gate');
  gate.classList.remove('hidden');
  gate.removeAttribute('aria-hidden');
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
  const gate = document.getElementById('auth-gate');
  gate.classList.add('hidden');
  gate.setAttribute('aria-hidden', 'true');
  document.getElementById('app-shell').classList.remove('hidden');
  const lockBtn = document.getElementById('lock-btn');
  if (lockBtn) lockBtn.classList.toggle('hidden', !getStoredToken());
  syncLayoutMetrics();
 }
 async function attemptUnlock(token, remember) {
  await withBusyButton('gate-unlock-btn', 'Unlocking...', async () => {
   setStoredToken(token.trim(), remember);
   try {
    invalidateReadCache();
    const status = await apiGetDeduped('/api/v1/status', { force: true });
    applyStatusHeader(status);
    showApp();
    connectWs();
    const h = String(window.location.hash || '').replace(/^#\/?/, '').trim();
    if (h) routeFromHash(h, status);
    else {
     loadOverview({ initialStatus: status, syncBadges: true });
     syncNavTree(true);
    }
    syncLayoutMetrics();
    refreshTvNagBanner();
   } catch (e) {
    setStoredToken('', false);
    showGate('Authentication failed: check your Bearer token.');
   }
  });
 }
 window.lockSession = () => {
  setStoredToken('', false);
  if (state.ws) {
   try { state.ws.close(); } catch (_) {}
   state.ws = null;
  }
  showGate('');
 };
 let mobileSidebarPrevFocus = null;
 window.toggleMobileSidebar = (open) => {
  const sb = document.getElementById('sidebar');
  const bd = document.getElementById('sidebar-backdrop');
  if (!sb || !bd) return;
  const wasOpen = sb.classList.contains('open');
  const next = typeof open === 'boolean' ? open : !wasOpen;
  sb.classList.toggle('open', next);
  bd.classList.toggle('hidden', !next);
  if (next && !wasOpen) {
   mobileSidebarPrevFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
   const firstNav = sb.querySelector('.nav-item, .nav-subitem, button');
   if (firstNav) setTimeout(() => firstNav.focus(), 20);
  } else if (!next && wasOpen && mobileSidebarPrevFocus && mobileSidebarPrevFocus.isConnected) {
   const target = mobileSidebarPrevFocus;
   mobileSidebarPrevFocus = null;
   setTimeout(() => { try { target.focus(); } catch (_) {} }, 10);
  }
 };
 const modPopState = { filter: '', lastStatus: null };

 function extractModuleList(payload) {
  if (Array.isArray(payload)) return payload;
  if (payload && Array.isArray(payload.modules)) return payload.modules;
  return [];
 }

 function syncStatusPillTooltip(modules) {
  const pillBtn = document.getElementById('status-pill');
  if (!pillBtn) return;
  const list = Array.isArray(modules) ? modules : [];
  const running = list.filter(m => m.state === 'running' || m.enabled);
  if (running.length) {
   const names = running.map(m => m.display_name || m.id).join(', ');
   pillBtn.title = `Running (${running.length}): ${names} — Click to inspect all ${list.length || 34} modules`;
  }
 }

 function getFixedViewportMetrics() {
  const root = document.documentElement;
  const rawZoom = root ? parseFloat(getComputedStyle(root).zoom) : 1;
  const zoom = (Number.isFinite(rawZoom) && rawZoom > 0) ? rawZoom : 1;
  const hdr = document.querySelector('.arr-header');
  const hdrRect = hdr ? hdr.getBoundingClientRect() : null;
  const rectScale = (hdr && hdr.offsetWidth > 0 && hdrRect && hdrRect.width > 0)
   ? (hdrRect.width / hdr.offsetWidth)
   : zoom;
  const vw = (hdr && hdr.offsetWidth > 0) ? hdr.offsetWidth : (window.innerWidth / zoom);
  const vh = window.innerHeight / zoom;
  return { zoom, rectScale, vw, vh };
 }

 function positionModulesPopover() {
  const pop = document.getElementById('modules-popover');
  const btn = document.getElementById('status-pill');
  if (!pop || !btn || pop.classList.contains('hidden')) return;
  const { rectScale, vw, vh } = getFixedViewportMetrics();
  const r = btn.getBoundingClientRect();
  const btnRight = r.right / rectScale;
  const btnBottom = r.bottom / rectScale;
  const maxAvailW = Math.max(180, Math.floor(vw - 16));
  const popWidth = Math.min(460, maxAvailW);
  const desiredLeft = Math.round(btnRight - popWidth);
  const maxLeft = Math.max(8, Math.floor(vw - popWidth - 8));
  const left = Math.max(8, Math.min(maxLeft, desiredLeft));
  const maxTop = Math.max(8, Math.floor(vh - 180));
  const top = Math.max(8, Math.min(maxTop, Math.round(btnBottom + 8)));
  pop.style.width = `${popWidth}px`;
  pop.style.left = `${left}px`;
  pop.style.right = 'auto';
  pop.style.top = `${top}px`;
  pop.style.maxHeight = `${Math.max(160, Math.floor(vh - top - 12))}px`;
 }

 function ensureModulesPopoverShell(pop) {
  let bodyEl = document.getElementById('modules-pop-body');
  if (bodyEl && document.getElementById('modules-pop-search')) return;
  const searchInp = el('input', {
   id: 'modules-pop-search',
   type: 'text',
   value: modPopState.filter || '',
   placeholder: 'Filter modules (e.g. hunter, subtitles, rss, youtube)...',
   style: 'width:100%;',
   oninput: (e) => {
    modPopState.filter = e.target.value;
    renderModulesPopover();
   },
  });
  const countPill = el('span', { id: 'modules-pop-count', class: 'pill info', text: '0/0' });
  bodyEl = el('div', { id: 'modules-pop-body', class: 'mod-pop-body' });
  pop.replaceChildren(
   el('div', { class: 'mod-pop-head' },
    el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
     el('strong', { text: 'Modules Overview' }),
     countPill
    ),
    el('button', { class: 'btn sm', type: 'button', text: 'Close', onclick: () => window.closeModulesPopover() })
   ),
   el('div', { class: 'mod-pop-search' }, searchInp),
   bodyEl,
   el('div', { class: 'mod-pop-foot' },
    el('span', { class: 'small muted', text: 'Enable/toggle modules in monarr.toml or Ecosystem tab' }),
    el('button', {
     class: 'btn sm primary',
     type: 'button',
     text: 'Manage Modules ->',
     onclick: () => { window.closeModulesPopover(); window.showTab('modules'); },
    })
   )
  );
 }

 function renderModulesPopover() {
  const pop = document.getElementById('modules-popover');
  if (!pop) return;
  ensureModulesPopoverShell(pop);
  const searchInp = document.getElementById('modules-pop-search');
  if (searchInp && searchInp.value !== (modPopState.filter || '')) {
   searchInp.value = modPopState.filter || '';
  }
  const list = state.modules.list.length ? state.modules.list : (state.overview.modules || []);
  const q = (modPopState.filter || '').trim().toLowerCase();
  const runningCount = modPopState.lastStatus?.running_modules ?? list.filter(m => m.state === 'running' || m.enabled).length;
  const compiledCount = modPopState.lastStatus?.compiled_modules ?? list.length;

  const countPill = document.getElementById('modules-pop-count');
  if (countPill) countPill.textContent = `${runningCount}/${compiledCount}`;

  const filtered = list.filter(m => !q || (`${m.display_name || ''} ${m.id || ''} ${m.description || ''}`).toLowerCase().includes(q));
  const running = filtered.filter(m => m.state === 'running' || m.enabled);
  const disabled = filtered.filter(m => !(m.state === 'running' || m.enabled));

  const renderModRow = (m, isRunning) => {
   const tabTarget = MODULE_TAB_MAP[m.id];
   const hasErr = Boolean(m.last_error);
   const badge = hasErr ? pill('Error', 'bad') : pill(isRunning ? (m.enabled ? 'Running' : 'Active') : (m.compiled ? 'Off' : 'Uncompiled'), isRunning ? 'ok' : 'muted');
   return el('div', { class: 'mod-pop-item' },
    el('div', { style: 'min-width:0;flex:1;' },
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;align-items:center;' },
      el('strong', { class: 'small', text: m.display_name || m.id }),
      el('span', { class: 'small mono muted', text: m.id }),
      badge
     ),
     m.description ? el('div', { class: 'small muted', style: 'margin-top:2px;', text: m.description }) : null,
     hasErr ? el('div', { class: 'small bad', style: 'margin-top:2px;', text: m.last_error }) : null
    ),
    tabTarget ? el('button', {
     class: 'btn sm',
     type: 'button',
     text: 'Open',
     onclick: () => { window.closeModulesPopover(); window.showTab(tabTarget); },
    }) : null
   );
  };

  const bodyChildren = [];
  if (!list.length) {
   bodyChildren.push(el('div', { class: 'small muted', text: 'Loading module inventory...' }));
  } else {
   bodyChildren.push(
    el('div', { class: 'view-stack', style: 'gap:6px;' },
     el('div', { class: 'row' },
      el('strong', { class: 'small', text: `Running (${running.length})` }),
      el('span', { class: 'small muted', text: `${runningCount} daemon workers · ${compiledCount} compiled` })
     ),
     ...(running.length ? running.map(m => renderModRow(m, true)) : [el('div', { class: 'small muted', text: 'No running modules match filter.' })])
    )
   );
   if (disabled.length) {
    bodyChildren.push(
     el('details', { open: Boolean(q) },
      el('summary', { class: 'small soft', style: 'cursor:pointer;font-weight:700;', text: `Compiled & Disabled (${disabled.length})` }),
      el('div', { class: 'view-stack', style: 'gap:6px;margin-top:8px;' }, ...disabled.map(m => renderModRow(m, false)))
     )
    );
   }
  }

  const bodyEl = document.getElementById('modules-pop-body');
  if (bodyEl) bodyEl.replaceChildren(...bodyChildren);
  positionModulesPopover();
 }

 window.closeModulesPopover = () => {
  popModal('modules-popover');
  const pop = document.getElementById('modules-popover');
  const btn = document.getElementById('status-pill');
  if (pop) pop.classList.add('hidden');
  if (btn) btn.setAttribute('aria-expanded', 'false');
 };

 window.toggleModulesPopover = async (ev) => {
  if (ev && typeof ev.stopPropagation === 'function') ev.stopPropagation();
  const pop = document.getElementById('modules-popover');
  const btn = document.getElementById('status-pill');
  if (!pop || !btn) return;
  const opening = pop.classList.contains('hidden');
  if (!opening) {
   window.closeModulesPopover();
   return;
  }
  pop.classList.remove('hidden');
  pushModal('modules-popover', window.closeModulesPopover);
  btn.setAttribute('aria-expanded', 'true');
  renderModulesPopover();
  positionModulesPopover();
  if (!state.modules.list.length && !(state.overview.modules && state.overview.modules.length)) {
   try {
    const mods = await apiGetDeduped('/api/v1/modules');
    const list = extractModuleList(mods);
    state.modules.list = list;
    state.overview.modules = list;
    syncStatusPillTooltip(list);
    renderModulesPopover();
   } catch (_) {}
  }
 };

 function applyStatusHeader(s) {
  modPopState.lastStatus = s;
  state.mutationsLocked = Boolean(s.runtime_mutations_locked);
  state.lastClients = s.clients || [];
  document.getElementById('sb-instance').textContent = s.instance_name || 'monarr';
  document.getElementById('status-pill').textContent = `${s.running_modules}/${s.compiled_modules} modules`;
  document.getElementById('shadow-pill').classList.toggle('hidden', !state.mutationsLocked);
  renderTopbarBadges(state.lastClients);
  if (state.activeTab === 'plex') updatePlexOAuthUi();
  if (!state.modules.list.length && !state.overview.modules.length) {
   apiGetDeduped('/api/v1/modules').then((mods) => {
    const list = extractModuleList(mods);
    if (list.length) {
     state.overview.modules = list;
     syncStatusPillTooltip(list);
    }
   }).catch(() => {});
  }
 }
 function renderTopbarBadges(clients) {
  const cb = document.getElementById('client-badges');
  if (!cb) return;
  const items = (clients || []).map(c => {
   const rawName = String(c.client_name || c.backend || '').trim();
   const shortName = /^qbittorrent$/i.test(rawName)
    ? 'qBit'
    : (/^monarr\s+native\s+bt$/i.test(rawName) ? 'Native BT' : rawName);
   const rawVer = String(c.app_version || '').replace(/^Monarr\//i, '');
   const lbl = `${shortName}${rawVer ? ' ' + rawVer : ''}${c.read_only ? ' (RO)' : ''}`.trim();
   const b = String(c.backend || '').trim().toLowerCase();
   const bkey = b === 'monarr_bt' || b === 'monarr-bt' || b === 'native_bt' || b === 'native-bt'
    ? 'native_bt'
    : b.includes('qbit')
    ? 'qbittorrent'
    : '';
   if (bkey) {
    return el('button', {
     type: 'button',
     class: `pill ${c.reachable ? 'ok' : 'bad'}`,
     style: 'cursor:pointer;',
     title: `Inspect ${c.client_name || c.backend} peers on Swarm Globe`,
     onclick: () => window.openGlobeForBackend(bkey),
    }, lbl);
   }
   return pill(lbl, c.reachable ? 'ok' : 'bad');
  });
  const px = state.plex.status;
  if (px && px.configured) {
   const streams = (px.active_sessions || []).length;
   const transcodes = (px.active_sessions || []).filter(x => x.is_transcode).length;
   let lbl = 'Plex';
   let tone = 'muted';
   if (px.health?.state === 'connected') {
    const ver = px.health.version ? `v${String(px.health.version).split('.')[0]}.${String(px.health.version).split('.')[1] || '0'}` : '';
    if (streams > 0) {
     lbl = `Plex · ${streams} playing`;
     tone = transcodes > 0 ? 'warn' : 'info';
    } else {
     lbl = ver ? `Plex ${ver}` : 'Plex Ready';
     tone = 'ok';
    }
   } else if (px.health?.state === 'degraded' || px.health?.state === 'auth_failed') {
    lbl = 'Plex Offline';
    tone = 'bad';
   }
   items.push(el('button', {
    type: 'button',
    class: `pill ${tone}`,
    style: 'cursor:pointer;',
    title: px.health?.last_error || 'Open Plex Server settings & live sessions',
    onclick: () => window.showTab('plex'),
    text: lbl,
   }));
  }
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
  return { id: `${atIso}:${JSON.stringify(parsed)}`, atIso, data: parsed, meta: formatEvent(parsed) };
 }
 function scheduleOverviewEventsRender() {
  if (state.overview.renderTimer) return;
  state.overview.renderTimer = setTimeout(() => {
   state.overview.renderTimer = null;
   if (state.overview.renderRaf) cancelAnimationFrame(state.overview.renderRaf);
   state.overview.renderRaf = requestAnimationFrame(() => {
    state.overview.renderRaf = 0;
    if (state.activeTab === 'overview') renderOverviewEvents();
   });
  }, 250);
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
     if (parsed && (parsed.type === 'site_error_captured' || parsed.type === 'auto_remediation_updated')) {
      loadActiveErrorStack().catch(() => {});
     }
     if (parsed && parsed.type === 'plex_session_updated') {
      refreshPlexLiveHeader().catch(() => {});
     }
     if (parsed && parsed.type === 'file_imported' && parsed.kind === 'channel_feed') {
      refreshBadges();
      if (state.activeTab === 'youtube') {
       debounce('yt-ws-refresh', () => {
        loadYoutube();
        if (state.drawer && state.drawer.kind === 'youtube_channel' && !document.getElementById('detail-drawer')?.classList.contains('hidden')) {
         loadYoutubeDrawerVideos(state.drawer.itemId);
        }
       }, 400);
      }
     }
     const evMeta = rec.meta;
     if (evMeta.tone === 'bad' || evMeta.category === 'warn' || evMeta.secondaryWarn) {
      if (state.overview.incidentWsDebounce) clearTimeout(state.overview.incidentWsDebounce);
      state.overview.incidentWsDebounce = setTimeout(() => {
       state.overview.incidentWsDebounce = null;
       refreshAssistantIncidents();
      }, 1500);
     }
     if (state.overview.paused) {
      state.overview.pending.unshift(rec);
      if (state.overview.pending.length > 100) state.overview.pending.length = 100;
      updateWsStatusUi();
      if (state.activeTab === 'overview') renderOverviewEventsToolbar();
      return;
     }
     state.events.unshift(rec);
     if (state.events.length > 100) state.events.length = 100;
     if (state.activeTab === 'overview') scheduleOverviewEventsRender();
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
 function setNavBadge(id, val, hideZero = false) {
  const node = document.getElementById(id);
  if (!node || val == null) return;
  node.textContent = fmtCount(val);
  node.classList.toggle('hidden', hideZero && Number(val) === 0);
 }
 function applySharedBadgeCounts({ tv, mv, tr, wm, wc, cal }) {
  if (tv) setNavBadge('nav-badge-tv', tv.total ?? 0);
  if (mv) setNavBadge('nav-badge-movies', mv.total ?? 0);
  const trCount = tr ? (tr.total ?? 0) : null;
  if (trCount != null) setNavBadge('nav-badge-transfers', trCount);
  const missN = wm ? (wm.total ?? wm.count ?? 0) : null;
  const cutN = wc ? (wc.total ?? wc.count ?? 0) : null;
  if (missN != null) setNavBadge('nav-badge-missing', missN, true);
  if (cutN != null) setNavBadge('nav-badge-cutoff', cutN, true);
  if (wm && wc) setNavBadge('nav-badge-wanted', (missN ?? 0) + (cutN ?? 0), true);
  if (cal) setNavBadge('nav-badge-calendar', cal.count ?? (cal.items || []).length);
 }
 async function refreshBadges(opts = {}) {
  try {
   const skipShared = Boolean(opts.skipShared);
   const [tv, mv, tr, wm, wc, aq, cal, dop, yt, px, gl] = await Promise.all([
    skipShared ? Promise.resolve(opts.tv || null) : apiGetDeduped('/api/v1/library?kind=tv&limit=1').catch(() => null),
    skipShared ? Promise.resolve(opts.mv || null) : apiGetDeduped('/api/v1/library?kind=movie&limit=1').catch(() => null),
    skipShared ? Promise.resolve(opts.tr || null) : apiGetDeduped('/api/v1/transfers?limit=1').catch(() => null),
    skipShared ? Promise.resolve(opts.wm || null) : apiGetDeduped('/api/v1/wanted/missing?limit=1&offset=0').catch(() => null),
    skipShared ? Promise.resolve(opts.wc || null) : apiGetDeduped('/api/v1/wanted/cutoff?limit=1&offset=0').catch(() => null),
    apiGetDeduped('/api/v1/activity/queue').catch(() => null),
    skipShared ? Promise.resolve(opts.cal || null) : apiGetDeduped('/api/v1/calendar').catch(() => null),
    apiGetDeduped('/api/v1/horizon/status').catch(() => null),
    apiGetDeduped('/api/v1/youtube/status').catch(() => null),
    apiGetDeduped('/api/v1/plex/status').catch(() => null),
    apiGetDeduped('/api/v1/globe/snapshot').catch(() => null),
   ]);
   applySharedBadgeCounts({ tv, mv, tr, wm, wc, cal });
   if (yt && yt.stats) {
    const ytActive = (yt.stats.videos_queued || 0) + (yt.stats.videos_downloading || 0);
    setNavBadge('nav-badge-youtube', ytActive, true);
   }
   if (px) {
    state.plex.status = px;
    const activeN = (px.active_sessions || []).length;
    setNavBadge('nav-badge-plex', activeN, true);
    renderOverviewPlexSessions(px.active_sessions || []);
    renderTopbarBadges(state.lastClients || []);
   }
   const trCount = tr ? (tr.total ?? 0) : null;
   const glPeers = gl?.stats?.mapped_peers ?? null;
   if (glPeers != null) {
    setNavBadge('nav-badge-globe', glPeers, true);
    const glDot = document.getElementById('nav-globe-dot');
    if (glDot) glDot.classList.toggle('live', glPeers > 0);
   }
   const qCount = aq ? (aq.total ?? (aq.items || []).length) : null;
   if (qCount != null) setNavBadge('nav-badge-queue', qCount, true);
   if (qCount != null || trCount != null) {
    setNavBadge('nav-badge-activity', (qCount ?? 0) + (trCount ?? 0), true);
   }
   const radarBadge = document.getElementById('cal-radar-ops-badge');
   if (radarBadge) {
    const openConf = dop && dop.stats ? (dop.stats.open_conflicts || 0) : 0;
    radarBadge.textContent = String(openConf);
    radarBadge.classList.toggle('hidden', openConf <= 0);
   }
  } catch (_) {}
 }
 function activeNavGroup() {
  if (state.activeTab === 'wanted') {
   return ['queue', 'history', 'blocklist'].includes(state.wanted.sub) ? 'activity' : 'wanted';
  }
  return TAB_GROUPS[state.activeTab] || null;
 }
 function syncNavTree(forceExpandOwner = false) {
  const ownerGroup = activeNavGroup();
  if (ownerGroup && (forceExpandOwner || state._lastNavGroup !== ownerGroup)) {
   state.navExpanded[ownerGroup] = true;
   state._lastNavGroup = ownerGroup;
  }
  for (const grp of ['activity', 'wanted', 'settings', 'system']) {
   const node = document.getElementById('nav-group-' + grp);
   if (!node) continue;
   node.classList.toggle('open', Boolean(state.navExpanded[grp]));
   node.classList.toggle('has-active', ownerGroup === grp);
  }
  document.querySelectorAll('.nav-item[data-tab]').forEach(n => {
   n.classList.toggle('active', n.dataset.tab === state.activeTab);
  });
  document.querySelectorAll('.nav-subitem').forEach(n => {
   const isWantedSub = n.dataset.tab === 'wanted' && n.dataset.wsub;
   let active = false;
   if (isWantedSub) {
    active = state.activeTab === 'wanted' && n.dataset.wsub === state.wanted.sub;
   } else if (n.dataset.tab === 'vault') {
    active = state.activeTab === 'config' && state.systemSub === 'vault';
   } else if (n.dataset.tab === 'config') {
    active = state.activeTab === 'config' && state.systemSub !== 'vault';
   } else {
    active = n.dataset.tab === state.activeTab;
   }
   n.classList.toggle('active', active);
  });
 }
 window.toggleNavGroup = (group, defaultTab, defaultSub) => {
  const isOpen = Boolean(state.navExpanded[group]);
  const owner = activeNavGroup();
  if (isOpen && owner === group) {
   state.navExpanded[group] = false;
   syncNavTree();
   return;
  }
  state.navExpanded[group] = !isOpen;
  if (state.navExpanded[group] && owner !== group && defaultTab) {
   if (defaultTab === 'wanted' && defaultSub) {
    window.showWantedSub(defaultSub);
    return;
   }
   window.showTab(defaultTab);
   return;
  }
  syncNavTree();
 };
 function syncGlobeExitLabel() {
  const el = document.getElementById('globe-exit-label');
  if (!el) return;
  const prev = state.prevTab || 'overview';
  if (prev === 'overview') {
   el.textContent = 'Overview';
   return;
  }
  if (prev === 'wanted') {
   const sub = state.prevWantedSub || 'missing';
   const full = WANTED_SUB_TITLES[sub] || 'Wanted';
   el.textContent = full.split('—').pop().trim();
   return;
  }
  el.textContent = TAB_TITLES[prev] || 'Back';
 }
 function pushNavHistory(tab, sub, hashOverride = null) {
  if (state._inPopstate || !window.history || !window.history.pushState) return;
  const subHash = tab === 'wanted' && sub
   ? (['queue', 'history', 'blocklist'].includes(sub) ? `#activity/${sub}` : `#wanted/${sub}`)
   : `#${tab}`;
  const hash = hashOverride || subHash;
  const historyTab = hashOverride === '#vault' ? 'vault' : tab;
  if (window.location.hash === hash) return;
  try {
   window.history.pushState({ tab: historyTab, sub: sub || null }, '', hash);
  } catch (_) {}
 }
 function routeFromHash(rawHash, initialStatus = null) {
  const h = String(rawHash || '').replace(/^#\/?/, '').replace(/\/+$/, '').trim().toLowerCase();
  if (!h) {
   window.showTab('overview', { initialStatus });
   syncNavTree(true);
   return;
  }
  state._inPopstate = true;
  try {
   if (h === 'vault') {
    window.openSecretsVault(false);
   } else if (h.startsWith('wanted/')) {
    const sub = h.slice('wanted/'.length);
    window.showWantedSub(WANTED_SUB_TITLES[sub] ? sub : 'missing');
   } else if (h.startsWith('activity/')) {
    const sub = h.slice('activity/'.length);
    window.showWantedSub(WANTED_SUB_TITLES[sub] ? sub : 'queue');
   } else if (h === 'overview') {
    window.showTab('overview', { initialStatus });
   } else if (TAB_TITLES[h] && document.getElementById('tab-' + h)) {
    window.showTab(h);
   } else {
    window.showTab('overview', { initialStatus });
   }
  } finally {
   state._inPopstate = false;
  }
  syncNavTree(true);
 }
 window.showWantedSub = (sub) => {
  if (!WANTED_SUB_TITLES[sub]) sub = 'missing';
  if (state.activeTab === 'globe' && window.MonarrGlobe) {
   window.MonarrGlobe.pause();
  }
  state.systemSub = null;
  state.wanted.sub = sub;
  state.wanted.stage = '';
  state.wanted.offset = 0;
  state.activeTab = 'wanted';
  window.toggleMobileSidebar(false);
  document.querySelectorAll('main.content > section').forEach(s => s.classList.add('hidden'));
  const mainContent = document.querySelector('main.content');
  if (mainContent) {
   mainContent.classList.remove('cal-wide');
   mainContent.classList.remove('globe-wide');
  }
  const target = document.getElementById('tab-wanted');
  if (target) target.classList.remove('hidden');
  const heading = document.getElementById('wanted-heading');
  if (heading) heading.textContent = WANTED_SUB_TITLES[sub] || 'Wanted & Activity';
  document.getElementById('topbar-title').textContent = WANTED_SUB_TITLES[sub] || 'Wanted & Activity';
  syncNavTree();
  attachHelpBubbles();
  pushNavHistory('wanted', sub);
  window.scrollTo({ top: 0, behavior: 'auto' });
  window.setWantedSub(sub);
 };
 window.openTorrentOnGlobe = (infoHash) => {
  state.globePendingHash = infoHash || '';
  window.showTab('globe');
 };
 window.openGlobeForBackend = (backend) => {
  const b = String(backend || 'all').trim().toLowerCase() || 'all';
  if (state.activeTab === 'globe' && window.MonarrGlobe) {
   window.MonarrGlobe.setBackendFilter(b);
   return;
  }
  state.globePendingBackend = b;
  window.showTab('globe');
 };
 window.leaveGlobe = () => {
  const prev = state.prevTab;
  if (prev && prev !== 'globe') {
   if (prev === 'wanted') {
    window.showWantedSub(state.prevWantedSub || 'missing');
   } else {
    window.showTab(prev);
   }
  } else {
   window.showTab('overview');
  }
 };
 window.showTab = (tab, opts = {}) => {
  if (tab === 'horizon') {
   window.showTab('calendar');
   window.openHorizonDrawer('recent');
   return;
  }
  let resolvedSystemSub = null;
  let hashOverride = opts && opts.hash ? opts.hash : null;
  if (tab === 'vault' || (tab === 'config' && opts && opts.systemSub === 'vault')) {
   tab = 'config';
   resolvedSystemSub = 'vault';
   hashOverride = '#vault';
  }
  if (!TAB_TITLES[tab] || !document.getElementById('tab-' + tab)) {
   tab = 'overview';
   resolvedSystemSub = null;
   hashOverride = null;
  }
  const prevTab = state.activeTab;
  if (prevTab === 'globe' && tab !== 'globe' && window.MonarrGlobe) {
   window.MonarrGlobe.pause();
  }
  if (tab === 'globe' && prevTab && prevTab !== 'globe') {
   state.prevTab = prevTab;
   state.prevWantedSub = state.wanted.sub;
   syncGlobeExitLabel();
  }
  state.systemSub = resolvedSystemSub;
  state.activeTab = tab;
  window.toggleMobileSidebar(false);
  document.querySelectorAll('main.content > section').forEach(s => s.classList.add('hidden'));
  const mainContent = document.querySelector('main.content');
  if (mainContent) {
   mainContent.classList.toggle('cal-wide', tab === 'calendar');
   mainContent.classList.toggle('globe-wide', tab === 'globe');
  }
  const target = document.getElementById('tab-' + tab);
  if (target) target.classList.remove('hidden');
  syncNavTree(true);
  attachHelpBubbles();
  window.scrollTo({ top: 0, behavior: 'auto' });
  syncLayoutMetrics();
  if (tab === 'globe') {
   requestAnimationFrame(() => {
    syncLayoutMetrics();
    window.dispatchEvent(new Event('resize'));
   });
  }
  const title = tab === 'wanted'
   ? (WANTED_SUB_TITLES[state.wanted.sub] || TAB_TITLES.wanted)
   : (resolvedSystemSub === 'vault' ? 'Secrets Vault' : (TAB_TITLES[tab] || tab));
  document.getElementById('topbar-title').textContent = title;
  pushNavHistory(tab, null, hashOverride);
  window.refreshActiveTab(false, opts);
 };
 window.refreshActiveTab = (includeBadges = false, opts = {}) => {
  const t = state.activeTab;
  if (includeBadges && t !== 'overview') refreshBadges();
  if (t === 'overview') loadOverview({ initialStatus: opts.initialStatus || null, syncBadges: includeBadges });
  if (t === 'tv') loadTv();
  if (t === 'movies') loadMovies();
  if (t === 'youtube') loadYoutube();
  if (t === 'calendar') loadCalendar(includeBadges);
  if (t === 'wanted') loadWanted();
  if (t === 'transfers') loadTransfers();
  if (t === 'globe' && window.MonarrGlobe) {
   const h = state.globePendingHash;
   const b = state.globePendingBackend;
   state.globePendingHash = '';
   state.globePendingBackend = '';
   if (b) window.MonarrGlobe.backendFilter = b;
   window.MonarrGlobe.mount(h);
  }
  if (t === 'indexers') loadIndexers();
  if (t === 'guardian') loadGuardian();
  if (t === 'automation') loadAutomationOps();
  if (t === 'rules') loadRulesTab();
  if (t === 'plex') loadPlexTab();
  if (t === 'transition') loadTransitionStudio();
  if (t === 'modules') loadModulesTab();
  if (t === 'config') loadConfig();
 };
 // ---- OVERVIEW ----
 async function loadOverview(opts = {}) {
  const kpiBox = document.getElementById('overview-kpis');
  const upBox = document.getElementById('overview-upcoming');
  try {
   const shouldHydrate = !state.overview.hydrated || state.events.length === 0;
   const [status, tv, mv, tr, wm, wu, wc, cal, idx, mods, errStack, recent] = await Promise.all([
    opts.initialStatus ? Promise.resolve(opts.initialStatus) : apiGetDeduped('/api/v1/status'),
    apiGetDeduped('/api/v1/library?kind=tv&limit=1'),
    apiGetDeduped('/api/v1/library?kind=movie&limit=1'),
    apiGetDeduped('/api/v1/transfers?limit=1'),
    apiGetDeduped('/api/v1/wanted/missing?limit=1&offset=0'),
    apiGetDeduped('/api/v1/wanted/unreleased?limit=1&offset=0').catch(() => null),
    apiGetDeduped('/api/v1/wanted/cutoff?limit=1&offset=0'),
    apiGetDeduped('/api/v1/calendar'),
    apiGetDeduped('/api/v1/indexers'),
    apiGetDeduped('/api/v1/modules').catch(() => null),
    apiGetDeduped('/api/v1/web/errors').catch(() => null),
    shouldHydrate ? apiGetDeduped('/api/v1/events/recent?limit=50').catch(() => null) : Promise.resolve(null),
   ]);
   applyStatusHeader(status);
   applySharedBadgeCounts({ tv, mv, tr, wm, wc, cal });
   const modsList = extractModuleList(mods);
   if (modsList.length) {
    state.overview.modules = modsList;
    syncStatusPillTooltip(modsList);
   }
   if (errStack && Array.isArray(errStack.items)) {
    state.overview.activeErrors = errStack.items;
    state.overview.autoRemediate = Boolean(errStack.auto_remediate_enabled);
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
    { label: 'TV Series', val: fmtCount(tv.total ?? 0), sub: 'Tracked in SQLite graph', tab: 'tv' },
    { label: 'Movies', val: fmtCount(mv.total ?? 0), sub: 'TMDb & availability tracked', tab: 'movies' },
    { label: 'Active Transfers', val: fmtCount(tr.total ?? 0), sub: (status.clients[0]?.client_name || 'Client') + ' live', tab: 'transfers' },
    { label: 'Missing (Released)', val: fmtCount(missingCount), sub: `${fmtCount(cutoffCount)} cutoff upgrades · ${fmtCount(unreleasedCount)} unreleased`, tab: 'wanted' },
    { label: 'Disk Inventory', val: fmtCount(totalInodes), sub: diskSub, tab: 'guardian' },
    { label: 'Indexers Healthy', val: `${idxs.length - openCircuits}/${idxs.length}`, sub: openCircuits ? `${openCircuits} circuit open` : 'All rate budgets nominal', tab: 'indexers' },
    { label: 'Release Calendar', val: fmtCount(cal.count ?? 0), sub: 'Windowed episode & movie dates', tab: 'calendar' },
   ];
   kpiBox.replaceChildren(...kpis.map(k =>
    makeKeyboardActivatable(
     el('div', { class: 'kpi-card', onclick: () => window.showTab(k.tab) },
      makeHelpBtn(`kpi:${k.tab}`, k.label, `${k.val} — ${k.sub}`),
      el('div', { class: 'kpi-label', text: k.label }),
      el('div', { class: 'kpi-val', text: k.val }),
      el('div', { class: 'kpi-sub', text: k.sub })
     ),
     () => window.showTab(k.tab)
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
    `v${status.version}${status.git_sha && status.git_sha !== 'unknown' ? ` (${String(status.git_sha).slice(0, 8)})` : ''} · SQLite ${String(status.db_journal_mode || 'unknown').toUpperCase()} · ${status.running_modules}/${status.compiled_modules} active`;
   updateWsStatusUi();
   renderActiveStack();
   renderOverviewEvents();
   refreshAssistantIncidents();
   attachHelpBubbles();
   loadOverviewTransitionBanner();
   loadOverviewOnboardingBanner();
   loadOverviewGuardianBanner();
   loadCutoverReadiness(false);
   if (opts.syncBadges) {
    refreshBadges({ skipShared: true, tv, mv, tr, wm, wc, cal });
   }
  } catch (_) {}
 }
 function renderCutoverReadiness(data) {
  const modePill = document.getElementById('cutover-mode-pill');
  const overallPill = document.getElementById('cutover-overall-pill');
  const summaryBox = document.getElementById('cutover-summary-row');
  const checksBox = document.getElementById('cutover-checks-list');
  if (!modePill || !overallPill || !summaryBox || !checksBox) return;
  const rawMode = String(data?.mode || 'shadow_locked').toLowerCase();
  const modeMeta = (rawMode === 'live' || rawMode === 'cutover_active')
   ? { label: 'cutover_active', tone: 'ok' }
   : (rawMode === 'canary_shadow'
    ? { label: 'canary_shadow', tone: 'info' }
    : { label: 'shadow_read_only', tone: 'warn' });
  modePill.className = 'pill ' + modeMeta.tone;
  modePill.textContent = modeMeta.label;
  modePill.title = 'Raw server policy mode: ' + rawMode;

  const checks = Array.isArray(data?.checks) ? data.checks : [];
  const order = ['shadow_lock', 'qbittorrent', 'plex_paths', 'guardian', 'bt_whitelist', 'memory_headroom'];
  const orderedChecks = checks.slice().sort((a, b) => {
   const ia = order.indexOf(a?.id);
   const ib = order.indexOf(b?.id);
   return (ia === -1 ? 99 : ia) - (ib === -1 ? 99 : ib);
  });
  const blockCount = orderedChecks.filter(c => ['block', 'bad', 'err'].includes(String(c?.status || '').toLowerCase())).length;
  const warnCount = orderedChecks.filter(c => String(c?.status || '').toLowerCase() === 'warn').length;
  if (blockCount > 0) {
   overallPill.className = 'pill bad';
   overallPill.textContent = 'Attention';
   overallPill.title = `${blockCount} blocked, ${warnCount} warning(s)`;
  } else if (warnCount > 0) {
   overallPill.className = 'pill warn';
   overallPill.textContent = 'Attention';
   overallPill.title = `${warnCount} warning(s)`;
  } else if (orderedChecks.length > 0) {
   overallPill.className = 'pill ok';
   overallPill.textContent = 'Ready';
   overallPill.title = 'All cutover safety interlocks nominal';
  } else {
   overallPill.className = 'pill muted';
   overallPill.textContent = 'Attention';
   overallPill.title = 'No cutover checks returned';
  }

  const tv = data?.tv_automation || {};
  const tvBadge = tv.enabled ? (tv.dry_run ? pill('Dry-Run', 'warn') : pill('Enabled', 'ok')) : pill('Disabled', 'muted');
  const tvCanaries = Number(tv.canary_count || 0);
  const tvMeta = `${tv.enabled ? 'Enabled' : 'Off'} · ${tv.dry_run ? 'Dry-Run' : 'Live'} · ${tvCanaries} ${tvCanaries === 1 ? 'canary' : 'canaries'}`;

  const mv = data?.movie_automation || {};
  const mvBadge = mv.enabled ? (mv.dry_run ? pill('Dry-Run', 'warn') : pill('Enabled', 'ok')) : pill('Disabled', 'muted');
  const mvCanaries = Number(mv.canary_count || 0);
  const mvMeta = `${mv.enabled ? 'Enabled' : 'Off'} · ${mv.dry_run ? 'Dry-Run' : 'Live'} · ${mvCanaries} ${mvCanaries === 1 ? 'canary' : 'canaries'}`;

  const qbit = data?.qbittorrent || {};
  const cats = Array.isArray(qbit.allowed_write_categories) ? qbit.allowed_write_categories : [];
  const qbitBadge = !qbit.configured
   ? pill('Unconfigured', 'bad')
   : (qbit.read_only
    ? (cats.length > 0 ? pill('Scoped', 'ok') : pill('Read-Only', 'warn'))
    : pill('Full Write', 'ok'));
  const qbitMeta = !qbit.configured
   ? 'qBittorrent not configured'
   : (cats.length > 0 ? cats.join(', ') : (qbit.read_only ? 'No write categories' : 'All categories'));

  const rssVal = (typeof data?.rss_mib === 'number' && Number.isFinite(data.rss_mib)) ? data.rss_mib : null;
  const rssPct = rssVal !== null ? Math.min(100, Math.max(0, (rssVal / 256) * 100)) : 0;
  const rssTone = rssVal === null ? 'muted' : (rssVal >= 180 ? 'bad' : (rssVal >= 140 ? 'warn' : 'ok'));
  const rssLabel = rssVal !== null ? `${rssVal.toFixed(1)} MiB / 256 MiB` : 'N/A / 256 MiB';

  summaryBox.replaceChildren(
   el('div', { class: 'cutover-summary-tile' },
    el('div', { class: 'cutover-summary-top' },
     el('span', { class: 'cutover-summary-label', text: 'TV Automation' }),
     tvBadge
    ),
    el('div', { class: 'cutover-summary-val', text: tvMeta })
   ),
   el('div', { class: 'cutover-summary-tile' },
    el('div', { class: 'cutover-summary-top' },
     el('span', { class: 'cutover-summary-label', text: 'Movie Automation' }),
     mvBadge
    ),
    el('div', { class: 'cutover-summary-val', text: mvMeta })
   ),
   el('div', { class: 'cutover-summary-tile' },
    el('div', { class: 'cutover-summary-top' },
     el('span', { class: 'cutover-summary-label', text: 'qBittorrent Scope' }),
     qbitBadge
    ),
    el('div', { class: 'cutover-summary-val mono', text: qbitMeta, title: qbitMeta })
   ),
   el('div', { class: 'cutover-summary-tile' },
    el('div', { class: 'cutover-summary-top' },
     el('span', { class: 'cutover-summary-label', text: 'RSS Memory' }),
     el('span', { class: 'cutover-summary-rss mono', text: rssLabel })
    ),
    el('div', { class: 'cutover-rss-track', role: 'progressbar', 'aria-valuenow': String(Math.round(rssPct)), 'aria-valuemin': '0', 'aria-valuemax': '100' },
     el('div', { class: 'cutover-rss-fill ' + rssTone, style: `width:${rssPct.toFixed(1)}%` })
    )
   )
  );

  if (orderedChecks.length === 0) {
   checksBox.replaceChildren(el('div', { class: 'empty-state', text: 'No safety interlock checks reported.' }));
   return;
  }
  checksBox.replaceChildren(...orderedChecks.map(c => {
   const st = String(c?.status || 'warn').toLowerCase();
   const tone = st === 'ok' ? 'ok' : ((st === 'block' || st === 'bad' || st === 'err') ? 'bad' : 'warn');
   const stText = st === 'ok' ? 'OK' : ((st === 'block' || st === 'bad' || st === 'err') ? 'BLOCK' : 'WARN');
   const detail = c?.detail ? String(c.detail) : '-';
   return el('div', { class: 'cutover-check-row tone-' + tone },
    el('div', { class: 'cutover-check-main' },
     pill(stText, tone),
     el('span', { class: 'cutover-check-label', text: c?.label || c?.id || 'Check' })
    ),
    el('div', { class: 'cutover-check-detail mono', title: detail, text: detail })
   );
  }));
 }
 async function loadCutoverReadiness(manual = false) {
  const btn = document.getElementById('btn-refresh-cutover');
  const modePill = document.getElementById('cutover-mode-pill');
  const overallPill = document.getElementById('cutover-overall-pill');
  const checksBox = document.getElementById('cutover-checks-list');
  if (btn) btn.disabled = true;
  try {
   const data = await apiGetDeduped('/api/v1/system/cutover-readiness', { force: Boolean(manual) });
   renderCutoverReadiness(data);
   if (manual) toast('Cutover readiness refreshed.', 'ok');
  } catch (err) {
   if (modePill) {
    modePill.className = 'pill muted';
    modePill.textContent = 'unavailable';
   }
   if (overallPill) {
    overallPill.className = 'pill bad';
    overallPill.textContent = 'Attention';
   }
   if (checksBox) {
    checksBox.replaceChildren(
     el('div', { class: 'small muted', text: 'Unable to load cutover readiness: ' + String(err?.message || err || 'request failed') })
    );
   }
  } finally {
   if (btn) btn.disabled = false;
  }
 }
 window.refreshCutoverReadiness = () => loadCutoverReadiness(true);
 const MODULE_TAB_MAP = {
  indexers: 'indexers',
  'bt-external': 'transfers',
  'bt-native': 'transfers',
  usenet: 'transfers',
  'media-tv': 'tv',
  'media-movies': 'movies',
  'media-feeds': 'youtube',
  guardian: 'guardian',
  horizon: 'calendar',
  'cross-seed': 'guardian',
  'policy-sync': 'rules',
  plex: 'plex',
  web: 'config',
  mcp: 'config',
 };
 async function loadActiveErrorStack() {
  try {
   const data = await apiJson('/api/v1/web/errors');
   if (data && Array.isArray(data.items)) {
    state.overview.activeErrors = data.items;
    state.overview.autoRemediate = Boolean(data.auto_remediate_enabled);
    renderActiveStack();
   }
  } catch (_) {}
 }
 function openErrorDetailsModal(errItem) {
  window.openHelpAssistant({
   id: `site-error:${errItem.fingerprint}`,
   label: `${errItem.kind || 'Site Error'}: ${errItem.route_or_tab || errItem.source}`,
   what: `First seen ${fmtLocalTime(errItem.first_seen)} · Seen ${errItem.count}x · AGY Stage: ${errItem.remediation_stage}`,
   errorText: errItem.message,
  });
  const out = document.getElementById('help-ai-output');
  if (!out) return;
  const stageTone = errItem.remediation_stage === 'pr_ready' || errItem.remediation_stage === 'branch_ready'
   ? 'ok'
   : (errItem.remediation_stage === 'researching_and_planning' ? 'info' : (errItem.remediation_stage === 'failed' ? 'bad' : 'muted'));
  out.replaceChildren(
   el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
     pill(`AGY Stage: ${errItem.remediation_stage}`, stageTone),
     errItem.branch ? pill(errItem.branch, 'info') : null,
     errItem.pr_url ? el('a', { class: 'btn sm primary', href: errItem.pr_url, target: '_blank', rel: 'noopener noreferrer', text: 'Open PR' }) : null,
     el('button', {
      class: 'btn sm primary',
      type: 'button',
      text: 'Re-run AGY Plan & Fix',
      onclick: async () => {
       await apiJson(`/api/v1/web/errors/${encodeURIComponent(errItem.fingerprint)}/remediate`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
       toast('Dispatched autonomous AGY first-principles planning & fix!', 'info');
       await loadActiveErrorStack();
      },
     }),
     el('button', {
      class: 'btn sm',
      type: 'button',
      text: 'Dismiss',
      onclick: async () => {
       await apiJson(`/api/v1/web/errors/${encodeURIComponent(errItem.fingerprint)}/dismiss`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
       window.closeHelpAssistant();
       await loadActiveErrorStack();
      },
     })
    ),
    errItem.root_cause ? el('div', { class: 'small', style: 'white-space:pre-wrap;line-height:1.4;' }, el('strong', { text: 'Root Cause:\n' }), errItem.root_cause) : null,
    errItem.plan ? el('div', { class: 'small', style: 'white-space:pre-wrap;line-height:1.4;' }, el('strong', { text: 'First-Principles Plan:\n' }), errItem.plan) : null,
    errItem.diff_stat ? el('pre', { class: 'code-out', text: errItem.diff_stat }) : null,
    errItem.summary ? el('div', { class: 'small muted', style: 'white-space:pre-wrap;', text: errItem.summary }) : null
   )
  );
 }
 function renderActiveStack() {
  const box = document.getElementById('overview-stack');
  if (!box) return;
  const mods = state.overview.modules || [];
  if (mods.length === 0) {
   box.replaceChildren(el('span', { class: 'small muted', text: 'Loading module stack...' }));
   return;
  }
  const activeErrs = (state.overview.activeErrors || []).filter(e => !e.dismissed);
  const failed = mods.filter(m => m.state === 'failed');
  const running = mods.filter(m => m.state === 'running');
  const disabledCount = mods.filter(m => m.state !== 'running' && m.state !== 'failed').length;
  const autoOn = Boolean(state.overview.autoTriageEnabled ?? state.overview.autoRemediate ?? true);
  const nodes = [];
  nodes.push(el('button', {
   type: 'button',
   id: 'active-stack-auto-agy-btn',
   class: `stack-chip ${autoOn ? '' : 'muted'}`,
   title: 'Toggle autonomous AGY Auto-Triage & planning across EventBus and site errors',
   onclick: () => window.toggleAutoTriage(),
  },
   el('span', { class: `dot ${autoOn ? 'ok' : ''}` }),
   el('span', { text: `Auto-AGY: ${autoOn ? 'ON' : 'OFF'}` })
  ));
  for (const errItem of activeErrs) {
   const stageLabel = errItem.remediation_stage === 'researching_and_planning'
    ? 'AGY Planning…'
    : (errItem.remediation_stage === 'pr_ready' ? 'PR Ready' : (errItem.remediation_stage === 'branch_ready' ? 'Fix Branched' : errItem.remediation_stage));
   nodes.push(el('button', {
    type: 'button',
    class: 'stack-chip failed',
    title: `${errItem.message}\nStage: ${errItem.remediation_stage}`,
    onclick: () => openErrorDetailsModal(errItem),
   },
    el('span', { class: `dot ${errItem.severity === 'warning' ? 'warn' : 'bad'}` }),
    el('span', { text: `${errItem.route_or_tab || errItem.source} (${errItem.count}x · ${stageLabel})` })
   ));
  }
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
 function updateAutoTriagePill() {
  const pillEl = document.getElementById('overview-autotriage-pill');
  if (!pillEl) return;
  const on = Boolean(state.overview.autoTriageEnabled);
  const activeN = (state.overview.incidents || []).filter(i =>
   ['queued', 'researching', 'remediating', 'verifying'].includes(i.status)
  ).length;
  pillEl.className = `pill ${activeN > 0 ? 'info' : (on ? 'ok' : 'muted')}`;
  pillEl.textContent = activeN > 0
   ? `AGY Investigating (${activeN})`
   : (on ? 'AGY Auto-Triage: ON' : 'AGY Auto-Triage: OFF');
 }
 function closePrMergeModal() {
  popModal('pr-merge-modal');
  const m = document.getElementById('pr-merge-modal');
  if (m) m.classList.add('hidden');
 }
 window.closePrMergeModal = closePrMergeModal;
 function openPrMergeModal(inc) {
  const modal = document.getElementById('pr-merge-modal');
  const body = document.getElementById('pr-merge-body');
  const titleEl = document.getElementById('pr-merge-title');
  const subEl = document.getElementById('pr-merge-sub');
  const blastEl = document.getElementById('pr-merge-blast-pill');
  if (!modal || !body) return;
  pushModal('pr-merge-modal', closePrMergeModal);

  const prNum = inc.pr_number || '';
  const prUrl = inc.pr_url || inc.repair?.pr_url || '';
  const headSha = inc.head_sha || inc.repair?.head_sha || '';
  const blast = String(inc.blast_radius || 'medium').toLowerCase();
  const ver = inc.verification || {};
  const changedFiles = Array.isArray(inc.changed_files) ? inc.changed_files : [];
  const allowUiMerge = Boolean(state.overview.allowUiMerge);

  titleEl.textContent = `Review & Merge PR #${prNum}`;
  subEl.textContent = `${inc.title || 'Assistant Fix'} · HEAD ${headSha ? headSha.slice(0, 12) : 'unknown'}`;
  blastEl.className = `pill ${blast === 'high' ? 'bad' : (blast === 'medium' ? 'warn' : 'muted')}`;
  blastEl.textContent = `${blast.toUpperCase()} Blast Radius`;

  const errBox = el('div', { class: 'small hidden', style: 'color:var(--bad-fg);padding:8px;border:1px solid var(--bad);border-radius:4px;' });
  const submitBtn = el('button', {
   type: 'button',
   class: 'btn primary',
   text: 'Confirm Squash Merge to main',
  });

  let ackBox = null;
  let phraseInput = null;
  const updateConfirmEnabled = () => {
   if (!allowUiMerge) {
    submitBtn.disabled = true;
    return;
   }
   if (blast === 'high') {
    submitBtn.disabled = (phraseInput?.value?.trim() || '') !== `merge #${prNum}`;
   } else if (blast === 'medium') {
    submitBtn.disabled = !Boolean(ackBox?.checked);
   } else {
    submitBtn.disabled = false;
   }
  };

  submitBtn.onclick = async () => {
   errBox.classList.add('hidden');
   submitBtn.disabled = true;
   submitBtn.textContent = 'Merging...';
   try {
    const res = await apiJson(`/api/v1/assistant/incidents/${encodeURIComponent(inc.id)}/merge`, {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({
      head_sha: headSha,
      confirm_phrase: phraseInput ? phraseInput.value.trim() : '',
     }),
    });
    if (!res || res.ok === false) {
     throw new Error(res?.error || 'Merge failed');
    }
    toast(`PR #${prNum} squash-merged to main (not deployed to NAS).`, 'ok');
    closePrMergeModal();
    refreshAssistantIncidents();
   } catch (err) {
    errBox.textContent = String(err?.message || err || 'Merge rejected');
    errBox.classList.remove('hidden');
    submitBtn.textContent = 'Confirm Squash Merge to main';
    updateConfirmEnabled();
   }
  };

  const gateNodes = [];
  if (!allowUiMerge) {
   gateNodes.push(el('div', { class: 'small', style: 'color:var(--warn-fg);', text: 'UI merge is disabled on this server (set web.assistant_allow_ui_merge = true in monarr.toml to allow fail-closed UI merges).' }));
  } else if (blast === 'high') {
   phraseInput = el('input', {
    type: 'text',
    placeholder: `Type "merge #${prNum}" to confirm`,
    oninput: updateConfirmEnabled,
   });
   gateNodes.push(
    el('div', { class: 'view-stack', style: 'gap:6px;' },
     el('label', { class: 'small soft', text: `High blast-radius confirmation: type merge #${prNum}` }),
     phraseInput
    )
   );
  } else if (blast === 'medium') {
   ackBox = el('input', { type: 'checkbox', onchange: updateConfirmEnabled });
   gateNodes.push(
    el('label', { class: 'flex small', style: 'gap:8px;cursor:pointer;' },
     ackBox,
     el('span', { text: `I reviewed the diff & Mac verifier results for PR #${prNum} at ${headSha.slice(0, 12)}` })
    )
   );
  }
  updateConfirmEnabled();

  body.replaceChildren(
   el('div', { class: 'merge-warn-box small', text: 'Scope: Merges PR to main only (--squash --match-head-commit --delete-branch) — does NOT deploy to NAS.' }),
   el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
    el('div', { class: 'small' }, el('strong', { text: 'Mac Verifier: ' }), el('span', { text: ver.summary || 'Passed' })),
    Array.isArray(ver.tests_run) && ver.tests_run.length > 0
     ? el('div', { class: 'small muted', text: 'Checks: ' + ver.tests_run.join(' · ') })
     : null,
    prUrl ? el('a', { class: 'small', href: prUrl, target: '_blank', rel: 'noopener noreferrer', text: prUrl }) : null
   ),
   changedFiles.length > 0
    ? el('div', { class: 'view-stack', style: 'gap:4px;' },
       el('div', { class: 'small soft', text: `Changed Files (${changedFiles.length}):` }),
       el('pre', { class: 'code-out', text: changedFiles.join('\n') })
      )
    : null,
   ...gateNodes,
   errBox,
   el('div', { class: 'flex', style: 'justify-content:flex-end;gap:8px;' },
    el('button', { type: 'button', class: 'btn sm', text: 'Cancel', onclick: closePrMergeModal }),
    submitBtn
   )
  );
  modal.classList.remove('hidden');
 }
 function renderOverviewIncidents() {
  const box = document.getElementById('overview-incidents');
  if (!box) return;
  const items = (state.overview.incidents || []).filter(i => !i.dismissed);
  if (items.length === 0) {
   box.classList.add('hidden');
   box.replaceChildren();
   return;
  }
  box.classList.remove('hidden');
  const statusMeta = (st, inc) => {
   switch (st) {
    case 'queued': return { label: 'Queued', tone: 'info', cls: 'status-active' };
    case 'researching': return { label: 'Researching…', tone: 'info', cls: 'status-active' };
    case 'remediating': return { label: 'Remediating…', tone: 'info', cls: 'status-active' };
    case 'pr_open': return { label: 'PR Open', tone: 'info', cls: 'status-remediated' };
    case 'verifying': return { label: 'Verifying…', tone: 'info', cls: 'status-active' };
    case 'verified_pass': return { label: 'Verified ✓', tone: 'ok', cls: 'status-remediated' };
    case 'verified_fail': return { label: 'Verify Failed', tone: 'bad', cls: 'status-failed' };
    case 'pr_merged': return { label: 'PR Merged', tone: 'ok', cls: 'status-remediated' };
    case 'deployed': return { label: 'Deployed ✓', tone: 'ok', cls: 'status-deployed' };
    case 'pr_closed': return { label: 'PR Closed', tone: 'muted', cls: 'status-closed' };
    case 'resolved': return { label: 'Resolved ✓', tone: 'ok', cls: 'status-deployed' };
    case 'remediated': return {
     label: (inc?.pr_url || inc?.repair?.pr_url) ? 'PR Open' : 'Fix Branched',
     tone: 'ok',
     cls: 'status-remediated',
    };
    case 'needs_repo_auth': return { label: 'GH Auth Needed', tone: 'warn', cls: 'status-warn' };
    case 'diagnosed': return { label: 'Diagnosed', tone: 'info', cls: 'status-warn' };
    case 'dismissed_benign':
    case 'no_action': return { label: 'Benign', tone: 'muted', cls: '' };
    case 'failed': return {
     label: inc?.error === 'interrupted_by_restart' ? 'Interrupted' : 'Failed',
     tone: inc?.error === 'interrupted_by_restart' ? 'warn' : 'bad',
     cls: inc?.error === 'interrupted_by_restart' ? 'status-warn' : 'status-failed',
    };
    default: return { label: humanizeSlug(st || 'unknown'), tone: 'muted', cls: '' };
   }
  };
  box.replaceChildren(...items.slice(0, 8).map(inc => {
   const sm = statusMeta(inc.status, inc);
   const verdict = inc.verdict || {};
   const rep = inc.repair || {};
   const prUrl = inc.pr_url || rep.pr_url;
   const prNum = inc.pr_number || rep.pr_number;
   const branch = inc.branch || rep.branch;
   const validPr = typeof prUrl === 'string' && prUrl.startsWith('https://');
   const ver = inc.verification || null;
   const blast = inc.blast_radius ? String(inc.blast_radius).toLowerCase() : null;
   const bodyNodes = [];
   if (verdict.root_cause) {
    bodyNodes.push(el('div', {}, el('strong', { text: 'Root Cause: ' }), el('span', { text: verdict.root_cause })));
   } else if (inc.summary) {
    bodyNodes.push(el('div', {}, el('span', { text: inc.summary.slice(0, 320) })));
   }
   if (verdict.proposed_fix) {
    bodyNodes.push(el('div', {}, el('strong', { text: 'Fix: ' }), el('span', { text: verdict.proposed_fix })));
   }
   if (ver && ver.summary) {
    bodyNodes.push(el('div', { class: `small ${ver.status === 'pass' ? '' : 'muted'}`, text: `Verifier (${ver.runner || 'mac'}): ${ver.summary}` }));
   }
   if (inc.resolution_reason) {
    bodyNodes.push(el('div', { class: 'small muted', text: `Resolution: ${inc.resolution_reason}` }));
   }
   if (inc.sync_warning) {
    bodyNodes.push(el('div', { class: 'small', style: 'color:var(--warn-fg);', text: inc.sync_warning }));
   }
   if (inc.error) {
    bodyNodes.push(el('div', { class: 'small', style: 'color:var(--bad-fg);', text: inc.error }));
   }
   if (Array.isArray(verdict.operator_steps) && verdict.operator_steps.length > 0) {
    bodyNodes.push(el('div', { class: 'small muted', text: 'Next: ' + verdict.operator_steps.join(' · ') }));
   }
   if (rep.pr_note) {
    bodyNodes.push(el('div', { class: 'small muted', text: rep.pr_note }));
   }
   let diffDetails = null;
   if (rep.diff_stat || rep.diff_preview) {
    const pre = el('pre', { class: 'code-out hidden', text: [rep.diff_stat, rep.diff_preview].filter(Boolean).join('\n\n') });
    const diffBtn = el('button', {
     type: 'button',
     class: 'btn sm',
     text: 'Diff',
     onclick: () => pre.classList.toggle('hidden'),
    });
    diffDetails = { pre, diffBtn };
   }
   const isBusy = ['queued', 'researching', 'remediating', 'verifying'].includes(inc.status);
   const canReviewMerge = inc.status === 'verified_pass' && Boolean(prNum);
   const allowUiMerge = Boolean(state.overview.allowUiMerge);
   return el('div', { class: `incident-card ${sm.cls}` },
    el('div', { class: 'incident-head' },
     el('div', { class: 'incident-title-row' },
      pill(sm.label, sm.tone),
      blast ? pill(`Blast: ${blast.toUpperCase()}`, blast === 'high' ? 'bad' : (blast === 'medium' ? 'warn' : 'muted')) : null,
      inc.severity ? pill(String(inc.severity).toUpperCase(), inc.severity === 'critical' ? 'bad' : (inc.severity === 'warning' ? 'warn' : 'muted')) : null,
      el('strong', { style: 'font-size:12.6px;', text: inc.title || inc.event_type || 'Incident' }),
      (inc.occurrences || 1) > 1 ? pill(`×${inc.occurrences}`, 'info') : null,
      branch ? pill(branch, 'muted') : null
     ),
     el('div', { class: 'incident-actions' },
      validPr ? el('a', { class: 'btn sm', href: prUrl, target: '_blank', rel: 'noopener noreferrer', text: prNum ? `PR #${prNum}` : 'Open GitHub PR' }) : null,
      canReviewMerge ? el('button', {
       type: 'button',
       class: `btn sm ${allowUiMerge ? 'primary' : ''}`,
       disabled: !allowUiMerge,
       title: allowUiMerge ? 'Review verified diff & squash-merge PR to main' : 'Disabled in config (web.assistant_allow_ui_merge = false)',
       onclick: () => openPrMergeModal(inc),
      }, 'Review & Merge PR') : null,
      diffDetails ? diffDetails.diffBtn : null,
      !isBusy ? el('button', { type: 'button', class: 'btn sm', text: 'Retry', onclick: () => retryAssistantIncident(inc.id) }) : null,
      el('button', { type: 'button', class: 'btn sm', text: 'Dismiss', onclick: () => dismissAssistantIncident(inc.id) })
     )
    ),
    bodyNodes.length > 0 ? el('div', { class: 'incident-body' }, ...bodyNodes) : null,
    diffDetails ? diffDetails.pre : null
   );
  }));
 }
 async function refreshAssistantIncidents() {
  try {
   const d = await apiJson('/api/v1/assistant/incidents');
   if (!d || d.ok === false) return;
   state.overview.incidents = Array.isArray(d.incidents) ? d.incidents : [];
   state.overview.allowUiMerge = Boolean(d.allow_ui_merge);
   if (typeof d.auto_triage_enabled === 'boolean') {
    state.overview.autoTriageEnabled = d.auto_triage_enabled;
    state.overview.autoRemediate = d.auto_triage_enabled;
   }
   updateAutoTriagePill();
   renderActiveStack();
   renderOverviewIncidents();
   const activeCount = Number(d.active_count || 0);
   if (activeCount > 0) {
    if (!state.overview.incidentPollTimer) {
     state.overview.incidentPollTimer = setTimeout(() => {
      state.overview.incidentPollTimer = null;
      refreshAssistantIncidents();
     }, 5000);
    }
   } else if (state.overview.incidentPollTimer) {
    clearTimeout(state.overview.incidentPollTimer);
    state.overview.incidentPollTimer = null;
   }
  } catch (_) {}
 }
 window.toggleAutoTriage = async () => {
  try {
   const next = !Boolean(state.overview.autoTriageEnabled);
   const res = await apiJson('/api/v1/assistant/config', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ auto_triage_enabled: next }),
   });
   await apiJson('/api/v1/web/errors/config', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ auto_remediate_enabled: next }),
   }).catch(() => null);
   if (typeof res?.auto_triage_enabled === 'boolean') {
    state.overview.autoTriageEnabled = res.auto_triage_enabled;
    state.overview.autoRemediate = res.auto_triage_enabled;
   } else {
    state.overview.autoTriageEnabled = next;
    state.overview.autoRemediate = next;
   }
   updateAutoTriagePill();
   renderActiveStack();
   toast(`AGY Auto-Triage ${state.overview.autoTriageEnabled ? 'enabled' : 'paused'}`, 'ok');
  } catch (_) {}
 };
 async function triggerManualAutoRemediate(eventData, meta) {
  try {
   const evType = String(eventData?.type || 'warning');
   const fp = `manual:${evType}:${String(eventData?.info_hash || eventData?.indexer_id || eventData?.module || meta?.headline || 'warn').slice(0, 48)}`;
   await apiJson('/api/v1/assistant/auto-remediate', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
     fingerprint: fp,
     severity: meta?.tone === 'bad' ? 'critical' : 'warning',
     event_type: evType,
     title: meta?.headline || evType,
     summary: meta?.detail || '',
     raw_event: eventData || {},
     force: true,
     async_mode: true,
    }),
   });
   toast('Queued AGY root-cause research & auto-fix', 'info');
   refreshAssistantIncidents();
  } catch (_) {}
 }
 async function dismissAssistantIncident(id) {
  try {
   await apiJson('/api/v1/assistant/incidents/dismiss', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ incident_id: id }),
   });
   refreshAssistantIncidents();
  } catch (_) {}
 }
 async function retryAssistantIncident(id) {
  try {
   await apiJson('/api/v1/assistant/incidents/retry', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ incident_id: id }),
   });
   toast('Re-queued AGY investigation', 'info');
   refreshAssistantIncidents();
  } catch (_) {}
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
   case 'plex_session_updated':
    return {
     category: 'activity',
     tone: (d.transcode_count || 0) > 0 ? 'warn' : 'info',
     badge: 'Plex Playback',
     headline: `${d.active_count || 0} active stream(s)${(d.transcode_count || 0) > 0 ? ` (${d.transcode_count} transcoding)` : ''}`,
     detail: (d.sessions_summary || []).join(' · ') || 'Playback stopped',
     catalogId: null,
     dryRun: false,
     groupKey: 'plex:sessions',
    };
   case 'plex_scan_triggered':
    return {
     category: 'activity',
     tone: 'ok',
     badge: 'Plex Scan',
     headline: `Section ${d.section_key || '?'} refreshed (${d.batched_files || 1} file${(d.batched_files || 1) === 1 ? '' : 's'})`,
     detail: d.path || 'Full section scan',
     catalogId: null,
     dryRun: Boolean(d.dry_run),
     groupKey: `plex:scan:${d.section_key || ''}:${d.path || ''}`,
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
   case 'guardian_action': {
    const act = String(d.action || 'Action');
    const isAlert = act === 'btn_account_alert' || /alert|error|fail/i.test(act);
    const ih = String(d.info_hash || '');
    const headline = ih.includes('.') ? ih : ih.slice(0, 12);
    if (isAlert) {
     return {
      category: 'warn',
      secondaryWarn: true,
      tone: 'bad',
      badge: act === 'btn_account_alert' ? 'Guardian · BTN Alert' : `Guardian · ${humanizeSlug(act)}`,
      headline,
      detail: d.reason || '',
      catalogId: null,
      dryRun,
      groupKey: `guard:${act}:${d.reason || ''}`,
     };
    }
    return {
     category: 'activity',
     tone: (act === 'would_prune' && dryRun) ? 'info' : 'warn',
     badge: (act === 'would_prune' && dryRun) ? 'Guardian · Would Prune' : `Guardian · ${act}`,
     headline,
     detail: d.reason || '',
     catalogId: null,
     dryRun,
     groupKey: `guard:${act}:${d.reason || ''}`,
    };
   }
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
   case 'site_error_captured':
    return {
     category: 'warn',
     secondaryWarn: true,
     tone: d.severity === 'warning' ? 'warn' : 'bad',
     badge: d.severity === 'warning' ? 'Site Warning' : 'Site Error',
     headline: `${d.route_or_tab || d.source || 'monarr'} (${d.count || 1}x)`,
     detail: d.message || '',
     catalogId: null,
     dryRun: false,
     groupKey: `siteerr:${d.fingerprint || ''}`,
    };
   case 'auto_remediation_updated':
    return {
     category: 'warn',
     secondaryWarn: d.stage === 'failed',
     tone: (d.stage === 'pr_ready' || d.stage === 'branch_ready') ? 'ok' : (d.stage === 'failed' ? 'bad' : 'info'),
     badge: `AGY · ${humanizeSlug(d.stage || 'update')}`,
     headline: d.branch ? `Branch ${d.branch}` : `Error ${(d.fingerprint || '').slice(0, 8)}`,
     detail: d.summary || d.plan_excerpt || '',
     catalogId: null,
     dryRun: false,
     groupKey: `autoremed:${d.fingerprint || ''}:${d.stage || ''}`,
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
  const decorated = state.events.map(ev => ({ ev, meta: ev.meta || (ev.meta = formatEvent(ev.data)) }));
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
  const prevScroll = box.scrollTop;
  const filtered = state.events
   .map(ev => ({ ev, meta: ev.meta || (ev.meta = formatEvent(ev.data)) }))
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
  const expandedSet = state.overview.expandedGroupIds || (state.overview.expandedGroupIds = new Set());
  box.replaceChildren(...groups.slice(0, 30).map(group => {
   const { primary, meta, items } = group;
   const groupId = primary.id || `${meta.groupKey}:${primary.atIso}`;
   const isExpanded = expandedSet.has(groupId);
   const detailNode = el('div', { class: 'event-detail' + (isExpanded ? '' : ' hidden') },
    el('pre', {
     class: 'code-out',
     text: JSON.stringify(items.length > 1 ? items.map(i => i.data) : primary.data, null, 2),
    })
   );
   const expandBtn = el('button', {
    type: 'button',
    class: 'event-expand-btn',
    'aria-expanded': isExpanded ? 'true' : 'false',
    title: 'Inspect raw event JSON',
    text: isExpanded ? '▾' : '▸',
   });
   const toggle = (e) => {
    if (e) e.stopPropagation();
    const isHidden = detailNode.classList.toggle('hidden');
    if (isHidden) expandedSet.delete(groupId);
    else expandedSet.add(groupId);
    expandBtn.textContent = isHidden ? '▸' : '▾';
    expandBtn.setAttribute('aria-expanded', isHidden ? 'false' : 'true');
   };
   expandBtn.addEventListener('click', toggle);
   return el('div', { class: `event-item tone-${meta.tone}` },
    makeKeyboardActivatable(el('div', { class: 'event-row', onclick: toggle },
     el('div', { class: 'event-main' },
      pill(meta.badge, meta.tone),
      meta.dryRun ? pill('Dry-Run', 'muted') : null,
      items.length > 1 ? pill(`×${items.length}`, 'info') : null,
      el('span', { class: 'event-headline', text: meta.headline }),
      renderCatalogLink(meta.catalogId),
      meta.detail ? el('span', { class: 'event-detail-text', text: meta.detail }) : null
     ),
     el('div', { class: 'event-meta' },
      (meta.tone === 'bad' || meta.tone === 'warn')
       ? el('button', {
        type: 'button',
        class: 'btn sm',
        title: 'Have AGY research root cause & prepare fix',
        text: 'Research',
        onclick: (e) => {
         e.stopPropagation();
         triggerManualAutoRemediate(items.length > 1 ? items[0].data : primary.data, meta);
        },
       })
       : null,
      makeHelpBtn(
       'event:live',
       meta.headline,
       JSON.stringify(items.length > 1 ? items[0].data : primary.data, null, 2),
       meta.tone === 'bad' || meta.tone === 'warn' ? meta.tone : ''
      ),
      el('span', { class: 'mono small muted', title: primary.atIso, text: fmtLocalTime(primary.atIso) }),
      expandBtn
     )
    ), toggle),
    detailNode
   );
  }));
  box.scrollTop = prevScroll;
 }
 window.runOverviewScorer = async () => {
  const title = document.getElementById('ov-scorer-input').value.trim();
  const out = document.getElementById('ov-scorer-result');
  if (!title) {
   if (out) out.replaceChildren(el('div', { class: 'small warn', text: 'Enter a release title to score (e.g. Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV-NTb).' }));
   return;
  }
  try {
   const d = await apiJson('/api/v1/scoring/explain?title=' + encodeURIComponent(title));
   out.replaceChildren(renderScoreExplanationCard(d));
  } catch (_) {}
 };
 function renderScoreExplanationCard(d) {
  const sp = d.sonarr_parse || {};
  const mp = d.radarr_parse || {};
  const seasonNum = Array.isArray(sp.season_numbers) && sp.season_numbers.length
   ? sp.season_numbers[0]
   : (sp.season_number ?? d.parsed?.season ?? null);
  const epTag = sp.episode_numbers?.length
   ? `S${String(seasonNum ?? 0).padStart(2, '0')}E${sp.episode_numbers.map(n => String(n).padStart(2, '0')).join('E')}`
   : (sp.full_season && seasonNum != null ? `Season ${seasonNum}` : '');
  const movieTitle = (Array.isArray(mp.movie_titles) && mp.movie_titles[0])
   || mp.primary_movie_title
   || mp.movie_title
   || d.parsed?.clean_title
   || mp.clean_title
   || '-';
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
     el('span', { class: 'soft', text: `${sp.series_title || '-'}${epTag ? ' ' + epTag : ''} · ${sp.quality?.quality || '-'}` })
    ),
    el('div', { class: 'small' },
     el('strong', { text: 'Radarr Parse: ' }),
     el('span', { class: 'soft', text: `${movieTitle}${mp.year ? ' (' + mp.year + ')' : ''}${mp.edition ? ' ' + mp.edition : ''} · ${mp.quality?.quality || '-'}` })
    )
   ),
   (d.reject_reasons || []).length > 0
    ? el('div', { class: 'small', style: 'color:var(--bad-fg);', text: 'Rejections: ' + d.reject_reasons.join('; ') })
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
 function syncMediaViewButtons(kind) {
  const prefix = kind === 'tv' ? 'tv' : 'mv';
  const view = state[kind].view;
  document.getElementById(`${prefix}-view-grid`)?.classList.toggle('active', view === 'grid');
  document.getElementById(`${prefix}-view-overview`)?.classList.toggle('active', view === 'overview');
  document.getElementById(`${prefix}-view-table`)?.classList.toggle('active', view === 'table');
 }
 window.setMediaView = (kind, view) => {
  state[kind].view = view;
  saveMediaViews();
  syncMediaViewButtons(kind);
  if (kind === 'tv') loadTv();
  else loadMovies();
 };
 window.setMoviesSub = (sub) => {
  state.movies.sub = sub;
  state.movies.offset = 0;
  document.getElementById('mv-sub-movies').classList.toggle('active', sub === 'movies');
  document.getElementById('mv-sub-collections').classList.toggle('active', sub === 'collections');
  document.getElementById('mv-sub-exclusions').classList.toggle('active', sub === 'exclusions');
  document.getElementById('movies-status-filter').classList.toggle('hidden', sub !== 'movies');
  document.getElementById('mv-view-switch').classList.toggle('hidden', sub !== 'movies');
  loadMovies();
 };
 function tvStatusTone(item) {
  const m = item.metadata_json || {};
  const have = m.episode_file_count ?? 0;
  const total = m.episode_count ?? 0;
  if (!item.monitored) return 'muted';
  if (total === 0) return 'muted';
  if (have >= total) {
   return String(m.series_status || '').toLowerCase() === 'ended' ? 'ok' : 'info';
  }
  return 'bad';
 }
 function movieStatusTone(availState) {
  switch (availState) {
   case 'on_disk': return 'ok';
   case 'missing_released': return 'bad';
   case 'in_cinemas': return 'violet';
   case 'upcoming': return 'info';
   default: return 'muted';
  }
 }
 function movieStatusText(item, availState) {
  const countdown = availState === 'upcoming' && item.effective_release_date ? fmtRelative(item.effective_release_date) : null;
  switch (availState) {
   case 'on_disk': return 'On Disk';
   case 'missing_released': return 'Released · Missing';
   case 'in_cinemas': return 'In Cinemas';
   case 'upcoming': return countdown ? `Upcoming · ${countdown}` : 'Upcoming';
   case 'tba': return 'TBA';
   case 'unmonitored': return 'Unmonitored';
   default: return availState || 'Unknown';
  }
 }
 function buildPosterMedia(title, year, eyebrow, monitored, posterUrl, seedText, cls = 'media-poster', watchedCount = 0) {
  const cleanTitle = cleanTitleDisplay(title);
  const cleanEyebrow = cleanMarkupText(eyebrow);
  const box = el('div', { class: cls, style: `background:${bannerGradient(seedText)};` });
  const safeUrl = safePosterUrl(posterUrl);
  if (safeUrl) {
   const img = el('img', {
    class: 'media-poster-img',
    src: safeUrl,
    alt: cleanTitle || 'Poster',
    loading: 'lazy',
    onerror: () => img.remove(),
   });
   box.appendChild(img);
  }
  if (cls === 'media-poster') {
   const rightBadges = el('div', { class: 'flex', style: 'gap:4px;align-items:center;' },
    watchedCount > 0 ? el('span', { class: 'media-poster-watched', title: `Watched ${watchedCount}x in Plex`, text: watchedCount > 1 ? `✓ ${watchedCount}×` : '✓' }) : null,
    year ? el('span', { class: 'media-poster-year', text: String(year) }) : null
   );
   box.appendChild(
    el('div', { class: 'media-poster-top' },
     el('span', { title: monitored ? 'Monitored' : 'Unmonitored' }, svgIcon(monitored ? 'bookmarkOn' : 'bookmarkOff', 14)),
     rightBadges
    )
   );
   box.appendChild(
    el('div', {},
     cleanEyebrow ? el('div', { class: 'media-poster-eyebrow', text: cleanEyebrow }) : null,
     el('div', { class: 'media-poster-title', text: cleanTitle })
    )
   );
  } else {
   box.appendChild(el('span', { text: cleanTitle || '-' }));
  }
  return box;
 }
 function renderMediaLegend(kind) {
  const defs = kind === 'tv'
   ? [
     ['var(--info)', 'Continuing (All Aired)'],
     ['var(--ok)', 'Ended (Complete)'],
     ['var(--bad)', 'Missing Episodes (Monitored)'],
     ['var(--unmon)', 'Unmonitored / TBA'],
    ]
   : [
     ['var(--ok)', 'On Disk'],
     ['var(--bad)', 'Released · Missing'],
     ['var(--violet)', 'In Cinemas'],
     ['var(--info)', 'Upcoming'],
     ['var(--unmon)', 'Unmonitored / TBA'],
    ];
  return el('div', { class: 'arr-legend' },
   el('div', { class: 'arr-legend-items' },
    ...defs.map(([color, label]) =>
     el('span', { class: 'arr-legend-item' },
      el('span', { class: 'arr-legend-swatch', style: `background:${color};` }),
      el('span', { text: label })
     )
    )
   ),
   el('span', {
    class: 'small muted',
    text: kind === 'tv'
     ? 'Click any item to open Hero Detail, Seasons & Provenance'
     : 'Click any item to open Hero Detail & Provenance',
   })
  );
 }
 window.openOverviewPortArr = async () => {
  openAddModalCard('Port Local *arr Instances (Read-Only Shadow)', true);
  const body = document.getElementById('add-modal-body');
  if (!body) return;
  body.replaceChildren(el('div', { class: 'small muted', text: 'Probing local Sonarr / Radarr / Prowlarr instances...' }));
  try {
   const d = await apiJson('/api/v1/arr/discover');
   const apps = Array.isArray(d?.apps) ? d.apps : [];
   const out = el('div', { class: 'view-stack', style: 'gap:8px;' });
   body.replaceChildren(
    el('div', { class: 'small soft', text: 'Shadow-port imports catalogs, quality profiles, custom formats, and indexers read-only into Monarr SQLite without altering existing *arr apps.' }),
    el('div', { class: 'cards-grid' }, ...apps.map(a =>
     el('div', { class: 'subbox row' },
      el('div', {},
       el('strong', { text: `${a.name} :${a.port}` }),
       el('div', { class: 'small muted', text: a.configured ? 'Configured in monarr.toml' : 'Not configured' })
      ),
      pill(a.reachable ? 'Reachable' : 'Offline', a.reachable ? 'ok' : 'muted')
     )
    )),
    el('div', { class: 'flex', style: 'gap:8px;justify-content:flex-end;flex-wrap:wrap;' },
     el('button', {
      type: 'button',
      class: 'btn sm',
      text: 'Open Modules & *arr Port',
      onclick: () => { window.closeAddModal(); window.showTab('modules'); },
     }),
     el('button', {
      type: 'button',
      class: 'btn sm primary',
      text: 'Confirm & Run Shadow Port',
      onclick: async (ev) => {
       await withBusyButton(ev.currentTarget, 'Porting...', async () => {
        const rep = await apiJson('/api/v1/arr/port', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
        toast(`Shadow ported *arr stacks`, 'ok');
        out.replaceChildren(el('pre', { class: 'code-out', style: 'max-height:220px;', text: JSON.stringify(rep, null, 2) }));
        refreshBadges();
       });
      },
     })
    ),
    out
   );
  } catch (e) {
   body.replaceChildren(el('div', { class: 'alert-err', text: `Discovery failed: ${e?.message || 'error'}` }));
  }
 };
 async function loadTv() {
  syncMediaViewButtons('tv');
  const box = document.getElementById('tv-container');
  const pager = document.getElementById('tv-pager');
  try {
   const needFullSet = state.tv.view === 'table' || Boolean(state.tv.monitored);
   const url = `/api/v1/library?kind=tv` +
    (needFullSet ? '' : `&offset=${state.tv.offset}&limit=${state.tv.limit}`) +
    (state.tv.q ? '&q=' + encodeURIComponent(state.tv.q) : '');
   const d = await apiJson(url, { abortKey: 'view:tv' });
   let items = d.items || [];
   if (state.tv.monitored === 'true') items = items.filter(i => i.monitored);
   if (state.tv.monitored === 'false') items = items.filter(i => !i.monitored);
   const totalCount = needFullSet ? items.length : (d.total ?? items.length);
   state.tv.total = totalCount;
   if (state.tv.offset >= totalCount && totalCount > 0) state.tv.offset = 0;
   let displayItems = items;
   if (state.tv.view === 'table') {
    const sortedAll = sortMediaItems(items, 'tv', state.tv.sortKey || 'title', state.tv.sortDir || 'asc');
    state.tv.fullItems = items;
    displayItems = sortedAll.slice(state.tv.offset, state.tv.offset + state.tv.limit);
   } else if (needFullSet) {
    state.tv.fullItems = items;
    displayItems = items.slice(state.tv.offset, state.tv.offset + state.tv.limit);
   }
   document.getElementById('tv-summary').textContent = `TV Series · ${fmtCount(state.tv.total)} tracked`;
   loadMetadataCoverageBadge('tv');
   if (displayItems.length === 0) {
    const hasFilter = Boolean(state.tv.q || state.tv.monitored);
    box.replaceChildren(
     el('div', { class: 'empty-state view-stack', style: 'gap:10px;align-items:center;' },
      el('div', { text: hasFilter ? 'No TV series match current filter.' : 'No TV series tracked yet.' }),
      el('div', { class: 'flex', style: 'gap:8px;justify-content:center;' },
       hasFilter ? el('button', {
        type: 'button',
        class: 'btn sm primary',
        text: 'Clear Filters',
        onclick: () => {
         state.tv.q = ''; state.tv.monitored = ''; state.tv.offset = 0;
         const s = document.getElementById('tv-search'); if (s) s.value = '';
         const m = document.getElementById('tv-monitored-filter'); if (m) m.value = '';
         loadTv();
        },
       }) : el('button', { type: 'button', class: 'btn sm primary', text: 'Discover Disk Library', onclick: () => window.discoverLibraryFromUi() }),
       el('button', { type: 'button', class: 'btn sm', text: '+ Add Series', onclick: () => window.openAddLibraryModal('tv') })
      )
     )
    );
   } else if (state.tv.view === 'grid') {
    box.replaceChildren(
     el('div', { class: 'media-grid' }, ...displayItems.map(renderTvCard)),
     renderMediaLegend('tv')
    );
   } else if (state.tv.view === 'overview') {
    box.replaceChildren(
     renderTvOverview(displayItems),
     renderMediaLegend('tv')
    );
   } else {
    box.replaceChildren(renderMediaTable(displayItems, 'tv', items));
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
  const tone = tvStatusTone(item);
  const title = cleanTitleDisplay(item.title);
  const network = cleanMarkupText(m.network);
  const cert = cleanMarkupText(m.certification);
  const eyebrow = [network, cert].filter(Boolean).join(' · ') || 'TV Series';
  return makeKeyboardActivatable(el('article', { class: 'media-card', onclick: () => openItemDrawer('tv', item.id) },
   buildPosterMedia(title, item.year, eyebrow, item.monitored, m.poster_url, title || item.id, 'media-poster', item.plex?.view_count || 0),
   el('div', { class: 'poster-progress' },
    el('div', { class: `poster-progress-fill ${tone}`, style: `width:${pct}%;` })
   ),
   el('div', { class: 'media-body' },
    el('div', { class: 'media-title trunc', text: title }),
    el('div', { class: 'media-meta-line' },
     solidPill(`${have} / ${total}`, tone),
     el('span', { class: 'trunc', text: item.quality_profile || 'default' })
    )
   )
  ), () => openItemDrawer('tv', item.id));
 }
 function renderTvOverview(items) {
  return el('div', { class: 'arr-overview-list' }, ...items.map(item => {
   const m = item.metadata_json || {};
   const have = m.episode_file_count ?? 0;
   const total = m.episode_count ?? 0;
   const tone = tvStatusTone(item);
   const title = cleanTitleDisplay(item.title);
   const showYear = Boolean(item.year && !/\(\d{4}\)\s*$/.test(title));
   const network = cleanMarkupText(m.network);
   const overview = cleanMarkupText(m.overview);
   return makeKeyboardActivatable(el('article', { class: 'arr-overview-row', onclick: () => openItemDrawer('tv', item.id) },
    buildPosterMedia(title, item.year, network, item.monitored, m.poster_url, title || item.id, 'arr-mini-poster'),
    el('div', { style: 'flex:1;min-width:0;display:flex;flex-direction:column;gap:6px;' },
     el('div', { class: 'row' },
      el('div', { class: 'flex', style: 'min-width:0;' },
       svgIcon(item.monitored ? 'bookmarkOn' : 'bookmarkOff', 14),
       el('strong', { style: 'font-size:15px;', text: title }),
       showYear ? el('span', { class: 'small muted', text: `(${item.year})` }) : null
      ),
      solidPill(`${have} / ${total} Episodes`, tone)
     ),
     overview ? el('div', { class: 'small muted', style: 'display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;', text: overview }) : null,
     el('div', { class: 'flex', style: 'margin-top:auto;' },
      network ? pill(network, 'muted') : null,
      pill(item.quality_profile || 'default', 'info'),
      m.series_status ? pill(m.series_status, 'muted') : null,
      pill(fmtBytes(m.size_on_disk), 'muted')
     )
    )
   ), () => openItemDrawer('tv', item.id));
  }));
 }
 async function loadMovies() {
  syncMediaViewButtons('movies');
  const box = document.getElementById('movies-container');
  const pager = document.getElementById('movies-pager');
  if (state.movies.sub === 'collections') {
   try {
    if (!state.movies.collections) {
     state.movies.collections = await apiJson('/api/v1/movies/collections', { abortKey: 'view:movies' });
    }
    const q = state.movies.q.toLowerCase();
    const filtered = (state.movies.collections || []).filter(c =>
     !q || (c.title || '').toLowerCase().includes(q)
    );
    const slice = filtered.slice(state.movies.offset, state.movies.offset + state.movies.limit);
    document.getElementById('movies-summary').textContent = `Movies · ${filtered.length} TMDb collections`;
    if (slice.length === 0) {
     box.replaceChildren(el('div', { class: 'empty-state', text: 'No collections match filter.' }));
    } else {
     box.replaceChildren(el('div', { class: 'table-wrap' },
      el('table', {},
       el('thead', {}, el('tr', {},
        el('th', { text: 'Collection' }), el('th', { text: 'TMDb ID' }),
        el('th', { text: 'Monitored' }), el('th', { text: 'Profile' }), el('th', { text: 'Root Path' }),
        el('th', { text: 'Actions' })
       )),
       el('tbody', {}, ...slice.map(c => {
        const isArmed = state.movies.confirmDelColl === c.id;
        return el('tr', {},
         el('td', { text: c.title || '-' }),
         el('td', { class: 'mono', text: c.tmdb_id ?? '-' }),
         el('td', {}, pill(c.monitored ? 'Monitored' : 'Unmonitored', c.monitored ? 'ok' : 'muted')),
         el('td', { text: c.quality_profile || '-' }),
         el('td', { class: 'mono small muted', text: c.root_path || '-' }),
         el('td', {},
          el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
           el('button', {
            type: 'button',
            class: 'btn sm',
            onclick: async () => {
             await apiJson(`/api/v1/movies/collections/${encodeURIComponent(c.id)}`, {
              method: 'PATCH',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ monitored: !c.monitored }),
             });
             state.movies.collections = null;
             toast(`${c.title || 'Collection'} ${c.monitored ? 'unmonitored' : 'monitored'}`, 'ok');
             loadMovies();
            },
           }, c.monitored ? 'Unmonitor' : 'Monitor'),
           el('button', {
            type: 'button',
            class: isArmed ? 'btn sm bad' : 'btn sm',
            onclick: async () => {
             if (!isArmed) {
              state.movies.confirmDelColl = c.id;
              loadMovies();
              return;
             }
             state.movies.confirmDelColl = null;
             await apiJson(`/api/v1/movies/collections/${encodeURIComponent(c.id)}`, { method: 'DELETE' });
             state.movies.collections = null;
             toast(`Deleted collection ${c.title || c.id}`, 'ok');
             loadMovies();
            },
           }, isArmed ? 'Confirm Delete' : 'Delete')
          )
         )
        );
       }))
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
  if (state.movies.sub === 'exclusions') {
   try {
    if (!state.movies.exclusions) {
     state.movies.exclusions = await apiJson('/api/v1/movies/exclusions', { abortKey: 'view:movies' });
    }
    const q = state.movies.q.toLowerCase();
    const filtered = (state.movies.exclusions || []).filter(x =>
     !q || (x.title || '').toLowerCase().includes(q) || String(x.tmdb_id || '').includes(q)
    );
    const slice = filtered.slice(state.movies.offset, state.movies.offset + state.movies.limit);
    document.getElementById('movies-summary').textContent = `Movies · ${filtered.length} import exclusions`;
    const tmdbIn = el('input', { type: 'number', min: 1, placeholder: 'TMDb ID (required)', style: 'width:150px;' });
    const titleIn = el('input', { type: 'text', placeholder: 'Movie title...', style: 'flex:1;min-width:180px;' });
    const yearIn = el('input', { type: 'number', min: 1888, max: 2100, placeholder: 'Year', style: 'width:95px;' });
    const addBar = el('div', { class: 'subbox flex', style: 'gap:8px;flex-wrap:wrap;margin-bottom:10px;align-items:center;' },
     tmdbIn, titleIn, yearIn,
     el('button', {
      type: 'button',
      class: 'btn sm primary',
      onclick: async () => {
       const tmdb = Number(tmdbIn.value);
       if (!Number.isInteger(tmdb) || tmdb <= 0) {
        toast('Valid numeric TMDb ID required', 'warn');
        return;
       }
       await apiJson('/api/v1/movies/exclusions', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         tmdb_id: tmdb,
         title: titleIn.value.trim() || `TMDb #${tmdb}`,
         year: yearIn.value ? Number(yearIn.value) : null,
        }),
       });
       state.movies.exclusions = null;
       toast(`Added exclusion for TMDb #${tmdb}`, 'ok');
       loadMovies();
      },
     }, '+ Add Exclusion')
    );
    const tableNode = slice.length === 0
     ? el('div', { class: 'empty-state', text: 'No import exclusions match current filter.' })
     : el('div', { class: 'table-wrap' },
      el('table', {},
       el('thead', {}, el('tr', {},
        el('th', { text: 'TMDb ID' }), el('th', { text: 'Title' }),
        el('th', { text: 'Year' }), el('th', { text: 'Actions' })
       )),
       el('tbody', {}, ...slice.map(x => el('tr', {},
        el('td', { class: 'mono', text: x.tmdb_id ?? '-' }),
        el('td', { text: x.title || '-' }),
        el('td', { class: 'mono', text: x.year ?? '-' }),
        el('td', {},
         el('button', {
          type: 'button',
          class: 'btn sm',
          onclick: async () => {
           await apiJson(`/api/v1/movies/exclusions/${encodeURIComponent(x.id)}`, { method: 'DELETE' });
           state.movies.exclusions = null;
           toast(`Removed exclusion ${x.title || x.tmdb_id}`, 'ok');
           loadMovies();
          },
         }, 'Remove')
        )
       )))
      )
     );
    box.replaceChildren(addBar, tableNode);
    renderPager(pager, state.movies.offset, state.movies.limit, filtered.length, (off) => {
     state.movies.offset = off;
     loadMovies();
    });
   } catch (_) {}
   return;
  }
  try {
   const isTable = state.movies.view === 'table';
   const url = `/api/v1/library?kind=movie` +
    (isTable ? '' : `&offset=${state.movies.offset}&limit=${state.movies.limit}`) +
    (state.movies.q ? '&q=' + encodeURIComponent(state.movies.q) : '') +
    (state.movies.status ? '&availability=' + encodeURIComponent(state.movies.status) : '');
   const d = await apiJson(url, { abortKey: 'view:movies' });
   const items = d.items || [];
   const totalCount = isTable ? items.length : (d.total ?? items.length);
   state.movies.total = totalCount;
   if (state.movies.offset >= totalCount && totalCount > 0) state.movies.offset = 0;
   let displayItems = items;
   if (isTable) {
    const sortedAll = sortMediaItems(items, 'movie', state.movies.sortKey || 'title', state.movies.sortDir || 'asc');
    state.movies.fullItems = items;
    displayItems = sortedAll.slice(state.movies.offset, state.movies.offset + state.movies.limit);
   }
   document.getElementById('movies-summary').textContent = `Movies · ${fmtCount(state.movies.total)} tracked films`;
   loadMetadataCoverageBadge('movie');
   if (displayItems.length === 0) {
    const hasFilter = Boolean(state.movies.q || state.movies.status);
    box.replaceChildren(
     el('div', { class: 'empty-state view-stack', style: 'gap:10px;align-items:center;' },
      el('div', { text: hasFilter ? 'No movies match current filter.' : 'No movies tracked yet.' }),
      el('div', { class: 'flex', style: 'gap:8px;justify-content:center;' },
       hasFilter ? el('button', {
        type: 'button',
        class: 'btn sm primary',
        text: 'Clear Filters',
        onclick: () => {
         state.movies.q = ''; state.movies.status = ''; state.movies.offset = 0;
         const s = document.getElementById('movies-search'); if (s) s.value = '';
         const stSel = document.getElementById('movies-status-filter'); if (stSel) stSel.value = '';
         loadMovies();
        },
       }) : el('button', { type: 'button', class: 'btn sm primary', text: '+ Add Movie', onclick: () => window.openAddLibraryModal('movie') })
      )
     )
    );
   } else if (state.movies.view === 'grid') {
    box.replaceChildren(
     el('div', { class: 'media-grid' }, ...displayItems.map(renderMovieCard)),
     renderMediaLegend('movie')
    );
   } else if (state.movies.view === 'overview') {
    box.replaceChildren(
     renderMovieOverview(displayItems),
     renderMediaLegend('movie')
    );
   } else {
    box.replaceChildren(renderMediaTable(displayItems, 'movie', items));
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
  const tone = movieStatusTone(availState);
  const statusText = movieStatusText(item, availState);
  const title = cleanTitleDisplay(item.title);
  const studio = cleanMarkupText(m.studio);
  const coll = cleanMarkupText(m.collection_title);
  const eyebrow = studio || coll || 'Movie';
  return makeKeyboardActivatable(el('article', { class: 'media-card', onclick: () => openItemDrawer('movie', item.id) },
   buildPosterMedia(title, item.year, eyebrow, item.monitored, m.poster_url, title || item.id, 'media-poster', item.plex?.view_count || 0),
   el('div', { class: 'poster-progress' },
    el('div', { class: `poster-progress-fill ${tone}`, style: 'width:100%;' })
   ),
   el('div', { class: 'media-body' },
    el('div', { class: 'media-title trunc', text: title }),
    el('div', { class: 'media-meta-line' },
     solidPill(statusText, tone),
     el('span', { class: 'trunc', text: item.quality_profile || 'default' })
    )
   )
  ), () => openItemDrawer('movie', item.id));
 }
 function renderMovieOverview(items) {
  return el('div', { class: 'arr-overview-list' }, ...items.map(item => {
   const m = item.metadata_json || {};
   const onDisk = item.status === 'available';
   const availState = item.availability_state || (onDisk ? 'on_disk' : (item.monitored ? 'missing_released' : 'unmonitored'));
   const tone = movieStatusTone(availState);
   const statusText = movieStatusText(item, availState);
   const title = cleanTitleDisplay(item.title);
   const showYear = Boolean(item.year && !/\(\d{4}\)\s*$/.test(title));
   const studio = cleanMarkupText(m.studio);
   const overview = cleanMarkupText(m.overview);
   const coll = cleanMarkupText(m.collection_title);
   return makeKeyboardActivatable(el('article', { class: 'arr-overview-row', onclick: () => openItemDrawer('movie', item.id) },
    buildPosterMedia(title, item.year, studio, item.monitored, m.poster_url, title || item.id, 'arr-mini-poster'),
    el('div', { style: 'flex:1;min-width:0;display:flex;flex-direction:column;gap:6px;' },
     el('div', { class: 'row' },
      el('div', { class: 'flex', style: 'min-width:0;' },
       svgIcon(item.monitored ? 'bookmarkOn' : 'bookmarkOff', 14),
       el('strong', { style: 'font-size:15px;', text: title }),
       showYear ? el('span', { class: 'small muted', text: `(${item.year})` }) : null
      ),
      solidPill(statusText, tone)
     ),
     overview ? el('div', { class: 'small muted', style: 'display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;', text: overview }) : null,
     el('div', { class: 'flex', style: 'margin-top:auto;' },
      studio ? pill(studio, 'muted') : null,
      pill(item.quality_profile || 'default', 'info'),
      coll ? pill(coll, 'violet') : null,
      pill(fmtBytes(m.size_on_disk), 'muted')
     )
    )
   ), () => openItemDrawer('movie', item.id));
  }));
 }
 function sortMediaItems(items, kind, sortKey, sortDir) {
  const mult = sortDir === 'desc' ? -1 : 1;
  return items.slice().sort((a, b) => {
   const ma = a.metadata_json || {};
   const mb = b.metadata_json || {};
   let cmp = 0;
   if (sortKey === 'title') {
    cmp = cleanTitleDisplay(a.title || '').localeCompare(cleanTitleDisplay(b.title || ''), undefined, { sensitivity: 'base' });
   } else if (sortKey === 'network') {
    const va = cleanMarkupText(kind === 'tv' ? (ma.network || '') : (ma.studio || ''));
    const vb = cleanMarkupText(kind === 'tv' ? (mb.network || '') : (mb.studio || ''));
    cmp = va.localeCompare(vb, undefined, { sensitivity: 'base' });
   } else if (sortKey === 'profile') {
    cmp = String(a.quality_profile || 'default').localeCompare(String(b.quality_profile || 'default'), undefined, { sensitivity: 'base' });
   } else if (sortKey === 'status') {
    if (kind === 'tv') {
     const pa = (ma.episode_count || 0) > 0 ? (ma.episode_file_count || 0) / ma.episode_count : (ma.episode_file_count || 0);
     const pb = (mb.episode_count || 0) > 0 ? (mb.episode_file_count || 0) / mb.episode_count : (mb.episode_file_count || 0);
     cmp = pa - pb || ((ma.episode_file_count || 0) - (mb.episode_file_count || 0));
    } else {
     const sa = a.availability_state || a.status || '';
     const sb = b.availability_state || b.status || '';
     cmp = String(sa).localeCompare(String(sb));
    }
   } else if (sortKey === 'size') {
    cmp = Number(ma.size_on_disk || 0) - Number(mb.size_on_disk || 0);
   }
   return cmp !== 0 ? cmp * mult : cleanTitleDisplay(a.title || '').localeCompare(cleanTitleDisplay(b.title || '')) * mult;
  });
 }
 function renderMediaTable(items, kind, fullDataset = null) {
  const bucket = kind === 'tv' ? state.tv : state.movies;
  const sortKey = bucket.sortKey || 'title';
  const sortDir = bucket.sortDir || 'asc';
  const dataset = Array.isArray(fullDataset) ? fullDataset : (Array.isArray(bucket.fullItems) ? bucket.fullItems : items);
  const pageItems = Array.isArray(fullDataset)
   ? items
   : sortMediaItems(dataset, kind, sortKey, sortDir).slice(bucket.offset || 0, (bucket.offset || 0) + (bucket.limit || 48));
  const cols = [
   { key: 'title', label: 'Title' },
   { key: 'network', label: kind === 'tv' ? 'Network' : 'Studio' },
   { key: 'profile', label: 'Profile' },
   { key: 'status', label: kind === 'tv' ? 'Episodes' : 'Status' },
   { key: 'size', label: 'Size on Disk' },
  ];
  const toggleSort = (key) => {
   if (bucket.sortKey === key) bucket.sortDir = bucket.sortDir === 'asc' ? 'desc' : 'asc';
   else {
    bucket.sortKey = key;
    bucket.sortDir = key === 'size' || key === 'status' ? 'desc' : 'asc';
   }
   bucket.offset = 0;
   const fullSorted = sortMediaItems(dataset, kind, bucket.sortKey, bucket.sortDir);
   const nextSlice = fullSorted.slice(0, bucket.limit || 48);
   const container = document.getElementById(kind === 'tv' ? 'tv-container' : 'movies-container');
   if (container) container.replaceChildren(renderMediaTable(nextSlice, kind, dataset));
   const pager = document.getElementById(kind === 'tv' ? 'tv-pager' : 'movies-pager');
   if (pager) {
    renderPager(pager, 0, bucket.limit || 48, dataset.length, (off) => {
     bucket.offset = off;
     if (kind === 'tv') loadTv();
     else loadMovies();
    });
   }
  };
  return el('div', { class: 'table-wrap' },
   el('table', {},
    el('thead', {}, el('tr', {},
     el('th', { style: 'width:34px;', text: '' }),
     ...cols.map(c => {
      const isActive = sortKey === c.key;
      const ariaSort = isActive ? (sortDir === 'asc' ? 'ascending' : 'descending') : 'none';
      const arrow = isActive ? (sortDir === 'asc' ? '▲' : '▼') : '⇅';
      return el('th', { 'aria-sort': ariaSort },
       el('button', {
        type: 'button',
        class: 'th-sort-btn' + (isActive ? ' active' : ''),
        onclick: () => toggleSort(c.key),
       }, el('span', { text: c.label }), el('span', { class: 'small', text: arrow }))
      );
     })
    )),
    el('tbody', {}, ...pageItems.map(it => {
     const m = it.metadata_json || {};
     const availState = it.availability_state || (it.status === 'available' ? 'on_disk' : (it.monitored ? 'missing_released' : 'unmonitored'));
     const title = cleanTitleDisplay(it.title);
     const showYear = Boolean(it.year && !/\(\d{4}\)\s*$/.test(title));
     const netOrStudio = cleanMarkupText(kind === 'tv' ? m.network : m.studio);
     const statusCell = kind === 'tv'
      ? el('td', {}, solidPill(`${m.episode_file_count ?? 0} / ${m.episode_count ?? 0}`, tvStatusTone(it)))
      : el('td', {},
        el('div', { class: 'flex' },
         solidPill(movieStatusText(it, availState), movieStatusTone(availState)),
         (availState === 'in_cinemas' || availState === 'upcoming') && it.effective_release_date
          ? el('span', { class: 'mono small muted', text: fmtDate(it.effective_release_date) })
          : null
        )
       );
     return makeKeyboardActivatable(el('tr', { class: 'clickable', onclick: () => openItemDrawer(kind, it.id) },
      el('td', {}, svgIcon(it.monitored ? 'bookmarkOn' : 'bookmarkOff', 14)),
      el('td', {},
       el('strong', { text: title }),
       showYear ? el('span', { class: 'small muted', text: ` (${it.year})` }) : null
      ),
      el('td', { class: 'small soft', text: netOrStudio || '-' }),
      el('td', {}, pill(it.quality_profile || 'default', 'muted')),
      statusCell,
      el('td', { class: 'mono', text: fmtBytes(m.size_on_disk) })
     ), () => openItemDrawer(kind, it.id));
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
   el('span', { class: 'mono', text: `Showing ${fmtCount(start)}–${fmtCount(end)} of ${fmtCount(total)}` }),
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
  pushModal('detail-drawer', window.closeDrawer);
  document.getElementById('drawer-title').textContent = 'Loading...';
  document.getElementById('drawer-subtitle').textContent = itemId;
  document.getElementById('drawer-actions').replaceChildren();
  document.getElementById('drawer-tabs').replaceChildren();
  document.getElementById('drawer-body').replaceChildren(el('div', { class: 'muted', text: 'Fetching catalog detail...' }));
  await loadDrawerData();
 }
 window.closeDrawer = () => {
  popModal('detail-drawer');
  document.getElementById('detail-drawer').classList.add('hidden');
 };
 async function loadDrawerData() {
  const { kind, itemId } = state.drawer;
  try {
   const [url, qps] = kind === 'tv'
    ? [`/api/v1/tv/${encodeURIComponent(itemId)}`, null]
    : [`/api/v1/movies/${encodeURIComponent(itemId)}`, await apiJson('/api/v1/profiles/quality?kind=movie').catch(() => [])];
   const data = await apiJson(url);
   if (qps) data.quality_profiles = qps;
   state.drawer.data = data;
   const item = data.item || {};
   const meta = (kind === 'tv' ? data.series_meta : data.movie_meta) || {};
   document.getElementById('drawer-title').textContent = formatTitleWithYear(item.title || itemId, item.year);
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
       el('button', { class: 'btn sm', type: 'button', onclick: (ev) => withBusyButton(ev.currentTarget, 'Previewing...', () => applyRenameFromDrawer(itemId, true)) }, 'Dry-Run'),
       el('button', {
        type: 'button',
        class: 'btn primary sm' + (state.mutationsLocked ? ' btn-locked' : ''),
        onclick: (ev) => withBusyButton(ev.currentTarget, 'Applying...', () => applyRenameFromDrawer(itemId, false)),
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
    const px = pv.plex || {};
    const firstFile = pv.files && pv.files[0] && (pv.files[0].file?.path || pv.files[0].path);
    const scanDir = firstFile ? String(firstFile).replace(/\/[^/]+$/, '') : (pv.item?.root_path ? String(pv.item.root_path) : '');
    const plexWebUrl = safeHttpsUrl(px.web_url);
    const plexBox = el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
     el('div', { class: 'row', style: 'flex-wrap:wrap;gap:8px;' },
      el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
       pill(px.matched ? `Matched in Plex${px.section_key ? ' · Sec ' + px.section_key : ''}` : 'Not Indexed in Plex', px.matched ? 'ok' : 'warn'),
       px.match_confidence ? pill(px.match_confidence, 'info') : null,
       px.matched ? pill(px.view_count > 0 ? `Watched ${px.view_count}×` : 'Unwatched', px.view_count > 0 ? 'ok' : 'muted') : null
      ),
      el('div', { class: 'flex', style: 'gap:6px;' },
       scanDir ? el('button', {
        type: 'button',
        class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
        onclick: (ev) => withBusyButton(ev.currentTarget, 'Scanning...', () => scanPlexFolder(scanDir, px.section_key || null)),
        text: 'Scan Folder in Plex',
       }) : null,
       plexWebUrl ? el('a', {
        class: 'btn sm primary',
        href: plexWebUrl,
        target: '_blank',
        rel: 'noopener noreferrer',
        text: 'Open in Plex',
       }) : null
      )
     ),
     px.last_viewed_at ? el('div', { class: 'small muted', text: `Last watched: ${fmtDate(px.last_viewed_at)}` }) : null,
     px.file_path ? el('div', { class: 'small mono muted', text: `Plex file: ${px.file_path}` }) : null
    );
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
     plexBox,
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
   const item = data.item || {};
   const sm = data.series_meta || {};
   const st = data.stats || {};
   const presetSel = el('select', { id: 'drawer-tv-preset' },
    ...['all', 'future', 'missing', 'existing', 'firstSeason', 'latestSeason', 'pilot', 'recent', 'monitorSpecials', 'unmonitorSpecials', 'none']
     .map(p => el('option', { value: p, text: 'Preset: ' + p }))
   );
   const seasons = data.seasons || [];
   const heroPoster = buildPosterMedia(item.title || itemId, item.year, sm.network, item.monitored, sm.poster_url, item.title || itemId, 'arr-hero-poster');
   const heroFanart = safePosterUrl(sm.fanart_url || item.metadata_json?.fanart_url);
   const tvNet = cleanMarkupText(sm.network);
   const tvOverview = cleanMarkupText(sm.overview);
   const hero = el('div', { class: 'arr-hero' + (heroFanart ? ' has-fanart' : ''), style: `background:${bannerGradient(item.title || itemId)};` },
    heroPoster,
    el('div', { style: 'flex:1;min-width:0;' },
     el('div', { class: 'flex', style: 'gap:8px;margin-bottom:8px;flex-wrap:wrap;' },
      el('h3', { class: 'arr-hero-title', text: formatTitleWithYear(item.title || itemId, item.year) }),
      solidPill(sm.series_status || 'continuing', String(sm.series_status || '').toLowerCase() === 'ended' ? 'ok' : 'info')
     ),
     el('div', { class: 'flex', style: 'gap:6px;margin-bottom:8px;flex-wrap:wrap;' },
      tvNet ? solidPill(tvNet, 'muted') : null,
      solidPill(item.quality_profile || 'default', 'muted'),
      solidPill(`${st.episode_file_count ?? 0}/${st.episode_count ?? 0} Episodes`, (st.episode_file_count ?? 0) >= (st.episode_count ?? 0) ? 'ok' : 'bad'),
      solidPill(fmtBytes(st.total_size_bytes), 'muted'),
      ...(data.tags || []).map(t => solidPill('#' + t, 'violet'))
     ),
     tvOverview ? el('p', { class: 'arr-hero-overview', text: tvOverview }) : null,
     el('div', { class: 'flex', style: 'gap:6px;margin-top:8px;flex-wrap:wrap;' },
      el('button', { type: 'button', class: 'btn sm', onclick: () => window.openArtworkPickerModal(itemId, item.title || itemId) }, 'Change Artwork'),
      el('button', { type: 'button', class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''), onclick: (ev) => withBusyButton(ev.currentTarget, 'Refreshing...', () => window.refreshSingleMetadataFromUi(itemId)) }, 'Refresh Metadata')
     )
    )
   );
   if (heroFanart) {
    hero.style.backgroundImage = `linear-gradient(90deg, rgba(11,15,24,0.92) 0%, rgba(11,15,24,0.72) 55%, rgba(11,15,24,0.88) 100%), url(${JSON.stringify(heroFanart)})`;
   }
   body.replaceChildren(
    hero,
    el('div', { class: 'subbox row', style: 'flex-wrap:wrap;' },
     el('div', { class: 'flex' },
      pill(`Monitored: ${st.monitored_count ?? 0}`, 'ok'),
      item.root_path ? el('span', { class: 'mono small muted', text: item.root_path }) : null
     ),
     el('div', { class: 'flex' },
      presetSel,
      el('button', {
       type: 'button',
       class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
       onclick: (ev) => withBusyButton(ev.currentTarget, 'Applying...', async () => {
        await apiJson(`/api/v1/tv/${encodeURIComponent(itemId)}/monitor`, {
         method: 'POST',
         headers: { 'Content-Type': 'application/json' },
         body: JSON.stringify({ monitor_type: presetSel.value }),
        });
        toast('Updated monitoring preset: ' + presetSel.value, 'ok');
        loadDrawerData();
       }),
      }, 'Apply Monitor')
     )
    ),
    ...seasons.map((s, idx) => {
     const sn = s.season_number ?? 0;
     const ss = s.stats || {};
     const eps = s.episodes || [];
     const sAvail = ss.available_count ?? 0;
     const sTotal = ss.episode_count ?? eps.length;
     return el('details', { class: 'season-box', open: idx === seasons.length - 1 || seasons.length <= 2 },
      el('summary', {},
       el('span', { class: 'flex' },
        svgIcon(s.monitored !== false ? 'bookmarkOn' : 'bookmarkOff', 13),
        el('span', { text: sn === 0 ? 'Specials' : `Season ${sn}` }),
        solidPill(`${sAvail}/${sTotal}`, sAvail >= sTotal && sTotal > 0 ? 'ok' : (sAvail > 0 ? 'warn' : 'bad'))
       ),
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
          }, svgIcon(ep.monitored ? 'bookmarkOn' : 'bookmarkOff', 12), ep.monitored ? 'Yes' : 'No')),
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
  if (kind === 'transfer') {
   await renderTransferInspectorBody(body, data);
   return;
  }
  // Movie drawer
  const item = data.item || {};
  const mm = data.movie_meta || {};
  const movieProfiles = Array.isArray(data.quality_profiles) ? data.quality_profiles : [];
  let monDraft = item.monitored !== false;
  const monChk = el('input', { type: 'checkbox', checked: monDraft, disabled: state.mutationsLocked });
  monChk.addEventListener('change', () => { monDraft = Boolean(monChk.checked); });
  const profOpts = [];
  const seenProfIds = new Set();
  const seenProfNames = new Set();
  for (const p of movieProfiles) {
   const pid = String(p.id ?? p.name ?? '').trim();
   const label = String(p.name || pid).trim();
   const normName = label.toLowerCase();
   if (!pid || seenProfIds.has(pid) || (normName && seenProfNames.has(normName))) continue;
   seenProfIds.add(pid);
   if (normName) seenProfNames.add(normName);
   profOpts.push({ id: pid, label });
  }
  const curProfId = String(item.quality_profile_id || item.quality_profile || 'default').trim();
  const curProfLabel = String(item.quality_profile || curProfId).trim();
  const curProfNorm = curProfLabel.toLowerCase();
  if (curProfId && !seenProfIds.has(curProfId) && (!curProfNorm || !seenProfNames.has(curProfNorm))) {
   profOpts.unshift({ id: curProfId, label: curProfLabel });
  }
  const hasIdMatch = profOpts.some(p => p.id === curProfId);
  const profSel = el('select', { disabled: state.mutationsLocked, style: 'min-width:170px;' },
   ...profOpts.map(p => el('option', {
    value: p.id,
    selected: hasIdMatch ? p.id === curProfId : (Boolean(curProfNorm) && p.label.trim().toLowerCase() === curProfNorm),
    text: p.label,
   }))
  );
  const stages = [
   { key: 'announced', label: 'Announced', date: null, reached: true },
   { key: 'in_cinemas', label: 'In Cinemas', date: mm.in_cinemas, reached: Boolean(mm.in_cinemas && new Date(mm.in_cinemas) <= new Date()) },
   { key: 'digital', label: 'Digital', date: mm.digital_release, reached: Boolean(mm.digital_release && new Date(mm.digital_release) <= new Date()) },
   { key: 'physical', label: 'Physical', date: mm.physical_release, reached: Boolean(mm.physical_release && new Date(mm.physical_release) <= new Date()) },
  ];
  const movieHeroPoster = buildPosterMedia(item.title || itemId, item.year, mm.studio, item.monitored, mm.poster_url, item.title || itemId, 'arr-hero-poster');
  const movieHeroFanart = safePosterUrl(mm.fanart_url || item.metadata_json?.fanart_url);
  const mvStudio = cleanMarkupText(mm.studio);
  const mvColl = cleanMarkupText(mm.collection_title);
  const mvOverview = cleanMarkupText(mm.overview);
  const movieHero = el('div', { class: 'arr-hero' + (movieHeroFanart ? ' has-fanart' : ''), style: `background:${bannerGradient(item.title || itemId)};` },
   movieHeroPoster,
   el('div', { style: 'flex:1;min-width:0;' },
    el('div', { class: 'flex', style: 'gap:8px;margin-bottom:8px;flex-wrap:wrap;' },
     el('h3', { class: 'arr-hero-title', text: formatTitleWithYear(item.title || itemId, item.year) }),
     solidPill(data.available_now ? 'Availability Met' : 'Waiting Window', data.available_now ? 'ok' : 'warn')
    ),
    el('div', { class: 'flex', style: 'gap:6px;margin-bottom:8px;flex-wrap:wrap;' },
     mvStudio ? solidPill(mvStudio, 'muted') : null,
     solidPill(item.quality_profile || 'default', 'muted'),
     solidPill('MinAvail: ' + (mm.minimum_availability || 'released'), 'info'),
     mvColl ? solidPill(mvColl, 'violet') : null,
     ...(data.tags || []).map(t => solidPill('#' + t, 'muted'))
    ),
    mvOverview ? el('p', { class: 'arr-hero-overview', text: mvOverview }) : null,
    el('div', { class: 'flex', style: 'gap:6px;margin-top:8px;flex-wrap:wrap;' },
     el('button', { class: 'btn sm', onclick: () => window.openArtworkPickerModal(itemId, item.title || itemId) }, 'Change Artwork'),
     el('button', { class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''), onclick: () => window.refreshSingleMetadataFromUi(itemId) }, 'Refresh Metadata')
    )
   )
  );
  if (movieHeroFanart) {
   movieHero.style.backgroundImage = `linear-gradient(90deg, rgba(11,15,24,0.92) 0%, rgba(11,15,24,0.72) 55%, rgba(11,15,24,0.88) 100%), url(${JSON.stringify(movieHeroFanart)})`;
  }
  body.replaceChildren(
   movieHero,
   el('div', { class: 'subbox row', style: 'flex-wrap:wrap;gap:10px;' },
    el('div', { class: 'flex', style: 'gap:12px;flex-wrap:wrap;align-items:center;' },
     el('label', { class: 'check-label' }, monChk, el('span', { text: 'Monitored' })),
     el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' },
      el('span', { class: 'muted', text: 'Quality Profile' }),
      profSel
     )
    ),
    el('button', {
     type: 'button',
     class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
     disabled: state.mutationsLocked,
     title: state.mutationsLocked ? 'Disabled in Shadow Read-Only mode' : 'Save movie monitoring & quality profile',
     onclick: (ev) => withBusyButton(ev.currentTarget, 'Saving...', async () => {
      await apiJson(`/api/v1/movies/${encodeURIComponent(itemId)}`, {
       method: 'PATCH',
       headers: { 'Content-Type': 'application/json' },
       body: JSON.stringify({
        monitored: monDraft,
        quality_profile_id: profSel.value,
       }),
      });
      toast('Updated movie settings', 'ok');
      await loadDrawerData();
      if (state.activeTab === 'movies') loadMovies();
     }),
    }, 'Save Movie Settings')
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
 function formatHeatBreakdown(heatScore, heatSignals, rating) {
  const parts = [];
  const sig = heatSignals && typeof heatSignals === 'object' ? heatSignals : {};
  if (heatScore > 0) parts.push(`Heat ${heatScore}/100`);
  if (sig.tvmaze_weight > 0) parts.push(`TVMaze ${sig.tvmaze_weight}`);
  if (sig.pogdesign_users > 0) parts.push(`${Number(sig.pogdesign_users).toLocaleString()} followers`);
  if (sig.tmdb_trending_rank > 0) parts.push(`TMDb #${sig.tmdb_trending_rank}`);
  else if (sig.tmdb_popularity > 0) parts.push(`TMDb pop ${Math.round(sig.tmdb_popularity)}`);
  if (sig.reddit_mentions > 0) parts.push(`${sig.reddit_mentions} Reddit thread${sig.reddit_mentions === 1 ? '' : 's'}`);
  if (typeof rating === 'number' && rating > 0) parts.push(`\u2605 ${rating.toFixed(1)}`);
  return parts.join(' \u00b7 ');
 }
 function renderHeatMeter(heatScore, heatSignals, rating, opts = {}) {
  const score = Number(heatScore || 0);
  if (score <= 0 && !opts.alwaysShow) return null;
  if (opts.compact && score < 30) return null;
  const tier = score >= 80 ? 'blazing' : (score >= 55 ? 'hot' : (score >= 30 ? 'warm' : 'quiet'));
  const barsOn = score >= 80 ? 4 : (score >= 55 ? 3 : (score >= 30 ? 2 : 1));
  const heights = [4, 6, 8, 10];
  const tip = formatHeatBreakdown(score, heatSignals, rating) || `Heat ${score}/100`;
  return el('span', { class: `cal-heat-meter ${tier}`, title: tip },
   score >= 80 ? el('span', { text: '\uD83D\uDD25' }) : null,
   el('span', { class: 'cal-heat-bars', 'aria-hidden': 'true' },
    ...heights.map((h, idx) => el('span', {
     class: 'cal-heat-bar' + (idx < barsOn ? ' on' : ''),
     style: `height:${h}px;`,
    }))
   ),
   opts.compact ? null : el('span', { text: score })
  );
 }
 function shortLanguageCode(lang) {
  if (!lang) return null;
  const l = String(lang).trim();
  if (!l || l.toLowerCase() === 'english' || l.toLowerCase() === 'en') return null;
  const map = {
   japanese: 'JA', korean: 'KO', spanish: 'ES', french: 'FR', german: 'DE',
   italian: 'IT', portuguese: 'PT', chinese: 'ZH', mandarin: 'ZH', cantonese: 'ZH',
   hindi: 'HI', turkish: 'TR', danish: 'DA', swedish: 'SV', norwegian: 'NO',
   polish: 'PL', dutch: 'NL', russian: 'RU', thai: 'TH', arabic: 'AR',
  };
  return map[l.toLowerCase()] || l.slice(0, 2).toUpperCase();
 }
 function classifyCalendarItem(item, todayKey) {
  const dateKey = String(item.release_date || item.air_date_utc || item.release_time_utc || '').slice(0, 10);
  const kind = item.kind === 'movie' ? 'movie' : 'tv';
  const evType = item.event_type || item.milestone || (kind === 'tv' ? 'episode_air' : 'digital_release');
  const isOverlay = item.source === 'horizon' && !item.catalog_item_id;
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
  const rawFlags = new Set(Array.isArray(item.flags) ? item.flags : []);
  const isNewSeries = Boolean(
   item.is_new_series
   || item.premiere_kind === 'new_series'
   || rawFlags.has('new_series')
   || (kind === 'tv' && item.season === 1 && item.episode === 1)
  );
  const isSeasonPremiere = !isNewSeries && kind === 'tv' && Boolean(
   item.premiere_kind === 'returning_season'
   || rawFlags.has('returning_season')
   || (item.season > 1 && item.episode === 1)
  );
  if (isNewSeries) rawFlags.add('new_series');
  else if (isSeasonPremiere) rawFlags.add('season_premiere');
  if (kind === 'tv' && item.season === 0) rawFlags.add('special');
  if (item.show_type && String(item.show_type).toLowerCase() === 'mini-series') rawFlags.add('limited');
  if (item.is_streaming) rawFlags.add('streaming');
  const langCode = shortLanguageCode(item.language);
  const showType = item.show_type || '';
  const isNoiseShowType = ['reality', 'talk show', 'news', 'variety', 'game show'].includes(String(showType).toLowerCase());
  const heatScore = Number(item.heat_score || 0);
  const heatSignals = item.heat_signals || {};
  const rating = typeof item.rating === 'number' ? item.rating : null;

  const monitored = item.monitored !== false;
  let stateKey = 'upcoming';
  let label = 'Upcoming';
  let tone = kind === 'movie' ? 'violet' : 'info';
  let rail = kind === 'movie' ? 'cal-rail-upcoming-movie' : 'cal-rail-upcoming-tv';
  if (isOverlay) {
   stateKey = 'radar';
   if (kind === 'movie') {
    label = 'Radar Movie';
    tone = 'violet';
    rail = 'cal-radar-movie';
   } else if (isNewSeries) {
    label = 'New Series';
    tone = 'ok';
    rail = 'cal-radar-new';
   } else if (isSeasonPremiere) {
    label = 'Premiere';
    tone = 'info';
    rail = 'cal-radar-returning';
   } else {
    label = 'Horizon';
    tone = 'info';
    rail = 'cal-radar-returning';
   }
  } else if (!monitored) {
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
   ? cleanTitleDisplay(item.series_title || item.title || 'Untitled Series')
   : formatTitleWithYear(item.title || 'Untitled Film', item.year);
  const rawSecondary = kind === 'tv'
   ? (item.series_title && item.title && item.title !== item.series_title ? item.title : '')
   : [badgeText, cleanMarkupText(item.certification)].filter(Boolean).join(' · ');
  const secondaryTitle = cleanMarkupText(rawSecondary);
  const airTimeLocal = extractAirTimeLocal(item);
  const metaParts = [
   cleanMarkupText(item.network || item.studio || item.distributor || ''),
   airTimeLocal,
   item.runtime ? `${item.runtime}m` : null,
   item.quality_profile,
  ].filter(Boolean);
  return {
   dateKey,
   kind,
   monitored,
   isOverlay,
   isNewSeries,
   isSeasonPremiere,
   flags: Array.from(rawFlags),
   langCode,
   showType,
   isNoiseShowType,
   heatScore,
   heatSignals,
   rating,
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
 function collapseBingeDrops(entries) {
  const groups = new Map();
  const order = [];
  for (const entry of entries) {
   const { raw, meta } = entry;
   if (meta.kind === 'tv' && meta.milestoneGroup === 'episode' && raw.season != null && raw.episode != null) {
    const showKey = raw.catalog_item_id || raw.title_id || meta.primaryTitle.toLowerCase();
    const gKey = `${meta.dateKey}|${showKey}|s${raw.season}`;
    if (!groups.has(gKey)) {
     groups.set(gKey, []);
     order.push({ type: 'group', key: gKey });
    }
    groups.get(gKey).push(entry);
   } else {
    order.push({ type: 'single', entry });
   }
  }
  const out = [];
  for (const item of order) {
   if (item.type === 'single') {
    out.push(item.entry);
    continue;
   }
   const list = groups.get(item.key) || [];
   if (list.length < 3) {
    out.push(...list);
    continue;
   }
   const sorted = list.slice().sort((a, b) => (a.raw.episode ?? 0) - (b.raw.episode ?? 0));
   const first = sorted[0];
   const last = sorted[sorted.length - 1];
   const sNum = String(first.raw.season ?? 0).padStart(2, '0');
   const eMin = String(first.raw.episode ?? 1).padStart(2, '0');
   const eMax = String(last.raw.episode ?? sorted.length).padStart(2, '0');
   const dlCount = sorted.filter(x => x.raw.has_file).length;
   const anyOverlay = sorted.every(x => x.meta.isOverlay);
   const maxHeat = sorted.reduce((m, x) => Math.max(m, x.meta.heatScore || 0), 0);
   const flagSet = new Set(['binge_drop']);
   for (const x of sorted) {
    for (const f of (x.meta.flags || [])) {
     if (f !== 'special') flagSet.add(f);
    }
   }
   const baseMeta = Object.assign({}, first.meta);
   baseMeta.isBingeDrop = true;
   baseMeta.bingeEpisodes = sorted;
   baseMeta.shortBadge = `S${sNum}E${eMin}\u2013E${eMax}`;
   baseMeta.badgeText = `${sorted.length} Episodes (Binge Drop)`;
   baseMeta.secondaryTitle = `${sorted.length} episodes dropping${dlCount > 0 && !anyOverlay ? ` \u00b7 ${dlCount}/${sorted.length} on disk` : ''}`;
   baseMeta.heatScore = maxHeat;
   baseMeta.flags = Array.from(flagSet);
   if (!anyOverlay) {
    if (dlCount === sorted.length) {
     baseMeta.stateKey = 'downloaded';
     baseMeta.label = `${dlCount}/${sorted.length} Downloaded`;
     baseMeta.tone = 'ok';
     baseMeta.rail = 'cal-rail-downloaded';
    } else if (first.meta.stateKey === 'missing') {
     baseMeta.label = `${sorted.length - dlCount} Missing`;
    } else if (dlCount > 0) {
     baseMeta.label = `${dlCount}/${sorted.length} Ready`;
     baseMeta.tone = 'info';
    }
   }
   out.push({ raw: first.raw, meta: baseMeta });
  }
  return out;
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
  return 'Horizon Radar & Triage';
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
  document.querySelectorAll('#cal-horizon-mode .seg-btn').forEach(b => {
   b.classList.toggle('active', b.dataset.hmode === cal.horizonMode);
  });
  const layersBox = document.getElementById('cal-horizon-layers');
  if (layersBox) {
   layersBox.classList.toggle('hidden', cal.horizonMode === 'off');
   const activeMap = {
    new_series: cal.showNewSeries,
    season_premiere: cal.showSeasonPremieres,
    movies: cal.showHorizonMovies,
    hot_only: cal.hotOnly,
    hide_reality: cal.hideRealityTalk,
   };
   layersBox.querySelectorAll('.cal-layer-pill').forEach(btn => {
    btn.classList.toggle('active', Boolean(activeMap[btn.dataset.hlayer]));
   });
  }
  const emptyBanner = document.getElementById('cal-horizon-empty-banner');
  if (emptyBanner) {
   const titlesTotal = cal.horizonStats ? Number(cal.horizonStats.titles_total || 0) : null;
   emptyBanner.classList.toggle('hidden', cal.horizonMode === 'off' || titlesTotal == null || titlesTotal > 0);
  }
 }
 window.setCalendarHorizonMode = (mode) => {
  if (!['off', 'premieres', 'all'].includes(mode)) return;
  state.calendar.horizonMode = mode;
  saveCalendarPrefs();
  loadCalendar(true);
 };
 window.toggleHorizonLayer = (layer) => {
  const cal = state.calendar;
  if (layer === 'new_series') cal.showNewSeries = !cal.showNewSeries;
  else if (layer === 'season_premiere') cal.showSeasonPremieres = !cal.showSeasonPremieres;
  else if (layer === 'movies') cal.showHorizonMovies = !cal.showHorizonMovies;
  else if (layer === 'hot_only') cal.hotOnly = !cal.hotOnly;
  else if (layer === 'hide_reality') cal.hideRealityTalk = !cal.hideRealityTalk;
  saveCalendarPrefs();
  renderCalendar();
 };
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
 // ---- YOUTUBE & YT-DLP (HUMAN-FACTORS WORKSPACE) ----
 function clearYoutubeDeviceTimers() {
  if (state.youtube.devicePollTimer) {
   clearTimeout(state.youtube.devicePollTimer);
   state.youtube.devicePollTimer = null;
  }
  if (state.youtube.deviceCountdownTimer) {
   clearInterval(state.youtube.deviceCountdownTimer);
   state.youtube.deviceCountdownTimer = null;
  }
  state.youtube.deviceExpiresAt = 0;
 }
 async function withBusyButton(btnOrId, busyLabel, fn) {
  const btn = typeof btnOrId === 'string' ? document.getElementById(btnOrId) : btnOrId;
  if (!btn) return fn();
  if (btn.disabled) return;
  const origDisabled = btn.disabled;
  const labelSpan = Array.from(btn.children || []).find(c => c.tagName === 'SPAN' && !c.hasAttribute('data-ico'));
  const hasIconOnly = !labelSpan && Boolean(btn.querySelector('[data-ico]'));
  const prevText = labelSpan ? labelSpan.textContent : (hasIconOnly ? '' : btn.textContent);
  btn.disabled = true;
  btn.setAttribute('aria-busy', 'true');
  if (busyLabel && !hasIconOnly) {
   if (labelSpan) labelSpan.textContent = busyLabel;
   else btn.textContent = busyLabel;
  }
  try {
   return await fn();
  } finally {
   btn.disabled = origDisabled;
   btn.removeAttribute('aria-busy');
   if (busyLabel && !hasIconOnly) {
    if (labelSpan) labelSpan.textContent = prevText;
    else btn.textContent = prevText;
   }
  }
 }
 function fmtDurationSecs(sec) {
  const s = Number(sec || 0);
  if (!Number.isFinite(s) || s <= 0) return '';
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const rem = Math.floor(s % 60);
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(rem).padStart(2, '0')}`;
  return `${m}:${String(rem).padStart(2, '0')}`;
 }
 function buildYoutubeVideosUrl() {
  const p = new URLSearchParams();
  p.set('limit', '200');
  if (state.youtube.vstatus) p.set('status', state.youtube.vstatus);
  if (state.youtube.vchannel) p.set('channel_id', state.youtube.vchannel);
  if (state.youtube.vq) p.set('q', state.youtube.vq);
  return '/api/v1/youtube/videos?' + p.toString();
 }
 async function loadYoutube() {
  syncYoutubeViewButtons();
  try {
   const [st, chData, vidData] = await Promise.all([
    apiJson('/api/v1/youtube/status'),
    apiJson('/api/v1/youtube/channels?limit=500'),
    apiJson(buildYoutubeVideosUrl()),
   ]);
   state.youtube.status = st;
   state.youtube.channels = chData.items || [];
   state.youtube.videos = vidData.items || [];
   state.youtube.loaded = true;
   renderYoutubeHeader(st, chData.total ?? state.youtube.channels.length, vidData.total ?? state.youtube.videos.length);
   renderYoutubeKpis(st);
   renderYoutubeOnboarding(st);
   populateYoutubeChannelSelect(state.youtube.channels);
   renderYoutubeChannelChips();
   renderYoutubeVideoChips(st);
   syncYoutubeBulkBar();
   if (state.youtube.subtab === 'channels') renderYoutubeChannels();
   else renderYoutubeVideos();
   attachHelpBubbles();
  } catch (e) {
   toast('YouTube load error: ' + (e && e.message ? e.message : e), 'bad');
  }
 }
 function syncYoutubeViewButtons() {
  const v = state.youtube.channelView === 'table' ? 'table' : 'cards';
  document.getElementById('yt-view-cards')?.classList.toggle('active', v === 'cards');
  document.getElementById('yt-view-table')?.classList.toggle('active', v === 'table');
 }
 function getYoutubeConnectedAccount(st) {
  const accounts = st?.oauth?.accounts || [];
  return accounts.find(a => a.status === 'connected') || accounts[0] || null;
 }
 function renderYoutubeHeader(st, chTotal, vidTotal) {
  const pills = document.getElementById('yt-health-pills');
  const oauthPanel = document.getElementById('yt-oauth-panel');
  const grabPanel = document.getElementById('yt-grab-panel');
  const acctBadge = document.getElementById('yt-account-badge');
  const discBtn = document.getElementById('yt-disconnect-btn');
  const syncBtn = document.getElementById('yt-sync-subs-btn');
  const pollBtn = document.getElementById('yt-poll-enabled-btn');
  const queueBtn = document.getElementById('yt-run-queue-btn');
  const addChBtn = document.getElementById('yt-add-channel-btn');
  const grabBtn = document.getElementById('yt-grab-submit-btn');
  const cidInput = document.getElementById('yt-client-id');
  const ruriInput = document.getElementById('yt-redirect-uri');
  const statsBox = document.getElementById('yt-stats-summary');
  const chCountEl = document.getElementById('yt-count-channels');
  const vidCountEl = document.getElementById('yt-count-videos');
  const ytBin = st?.binaries?.yt_dlp;
  const ffBin = st?.binaries?.ffmpeg;
  const connected = getYoutubeConnectedAccount(st);
  const locked = Boolean(state.mutationsLocked);
  if (pills) {
   const ytChip = el('button', {
    type: 'button',
    class: 'pill yt-clickable ' + (ytBin && ytBin.available ? 'ok' : 'bad'),
    title: ytBin && ytBin.available ? `yt-dlp ${ytBin.version || 'ready'}` : 'yt-dlp missing — click to open setup',
    onclick: () => { state.youtube.oauthOpen = true; renderYoutubePanelsVisibility(); },
    text: ytBin && ytBin.available ? `yt-dlp ${ytBin.version || 'ok'}` : 'yt-dlp missing',
   });
   const ffChip = el('button', {
    type: 'button',
    class: 'pill yt-clickable ' + (ffBin && ffBin.available ? 'ok' : 'warn'),
    title: ffBin && ffBin.available ? 'ffmpeg ready' : 'ffmpeg missing — required for merging 1080p/4K streams',
    onclick: () => { state.youtube.oauthOpen = true; renderYoutubePanelsVisibility(); },
    text: ffBin && ffBin.available ? 'ffmpeg ok' : 'ffmpeg missing',
   });
   const oauthChip = el('button', {
    type: 'button',
    class: 'pill yt-clickable ' + (connected && connected.status === 'connected' ? 'ok' : 'muted'),
    title: 'Click to configure or view YouTube OAuth account',
    onclick: () => window.toggleYoutubeOAuthPanel(),
    text: connected ? `OAuth: ${connected.account_label}` : 'OAuth: Not Linked',
   });
   pills.replaceChildren(ytChip, ffChip, oauthChip);
  }
  if (syncBtn) {
   syncBtn.disabled = locked || !connected || connected.status !== 'connected';
   syncBtn.title = locked
    ? 'Disabled in Shadow Read-Only mode'
    : (!connected ? 'Connect YouTube OAuth first to sync subscriptions' : 'Fetch your YouTube subscriptions without changing existing selections');
  }
  for (const b of [pollBtn, queueBtn, addChBtn, grabBtn]) {
   if (b) {
    b.disabled = locked;
    if (locked) b.title = 'Disabled in Shadow Read-Only mode';
   }
  }
  if (cidInput && st?.oauth?.client_id && !cidInput.value) cidInput.value = st.oauth.client_id;
  if (ruriInput && st?.oauth?.redirect_uri && !ruriInput.value) ruriInput.value = st.oauth.redirect_uri;
  if (discBtn) discBtn.classList.toggle('hidden', !connected || locked);
  if (acctBadge) {
   if (connected) {
    acctBadge.replaceChildren(
     connected.thumbnail_url ? el('img', { class: 'yt-avatar', src: connected.thumbnail_url, alt: '' }) : null,
     el('span', { class: 'small', text: connected.account_label }),
     pill(connected.status, connected.status === 'connected' ? 'ok' : 'warn')
    );
   } else {
    acctBadge.replaceChildren(pill('Not Linked', 'muted'));
   }
  }
  if (oauthPanel) oauthPanel.classList.toggle('hidden', !state.youtube.oauthOpen);
  if (grabPanel) grabPanel.classList.toggle('hidden', !state.youtube.grabOpen);
  if (chCountEl) chCountEl.textContent = String(chTotal);
  if (vidCountEl) vidCountEl.textContent = String(vidTotal);
  if (statsBox && st?.stats) {
   const s = st.stats;
   statsBox.textContent = `${s.channels_enabled}/${s.channels_total} auto-downloading · ${s.videos_queued} queued · ${s.videos_downloaded} saved`;
  }
 }
 function renderYoutubePanelsVisibility() {
  document.getElementById('yt-oauth-panel')?.classList.toggle('hidden', !state.youtube.oauthOpen);
  document.getElementById('yt-grab-panel')?.classList.toggle('hidden', !state.youtube.grabOpen);
 }
 function renderYoutubeKpis(st) {
  const box = document.getElementById('yt-kpis');
  if (!box) return;
  const s = st?.stats || {};
  const enabledN = s.channels_enabled ?? 0;
  const totalCh = s.channels_total ?? 0;
  const queuedN = (s.videos_queued ?? 0) + (s.videos_downloading ?? 0);
  const savedN = s.videos_downloaded ?? 0;
  const attentionN = (s.videos_failed ?? 0) + (st?.binaries?.yt_dlp?.available === false ? 1 : 0);
  const cards = [
   {
    id: 'kpi:yt-selected',
    label: 'Selected Channels',
    val: `${enabledN} / ${totalCh}`,
    sub: enabledN === 0 ? 'Toggle channels ON to auto-mirror' : 'Auto-polling RSS feeds',
    tone: enabledN > 0 ? 'ok' : 'info',
    run: () => { state.youtube.filter = 'enabled'; window.setYoutubeSubtab('channels'); },
   },
   {
    id: 'kpi:yt-queue',
    label: 'Download Queue',
    val: String(queuedN),
    sub: (s.videos_downloading || 0) > 0 ? `${s.videos_downloading} downloading now` : 'Pending yt-dlp jobs',
    tone: queuedN > 0 ? 'info' : 'muted',
    run: () => { state.youtube.vstatus = 'queued'; window.setYoutubeSubtab('videos'); },
   },
   {
    id: 'kpi:yt-saved',
    label: 'Library Saved',
    val: String(savedN),
    sub: 'Plex/Jellyfin Season layout + .nfo',
    tone: savedN > 0 ? 'ok' : 'muted',
    run: () => { state.youtube.vstatus = 'downloaded'; window.setYoutubeSubtab('videos'); },
   },
   {
    id: 'kpi:yt-attention',
    label: 'Attention Needed',
    val: String(attentionN),
    sub: (s.videos_failed || 0) > 0 ? `${s.videos_failed} failed video(s)` : (st?.binaries?.yt_dlp?.available === false ? 'yt-dlp binary missing' : 'All systems healthy'),
    tone: attentionN > 0 ? 'bad' : 'ok',
    run: () => {
     if (st?.binaries?.yt_dlp?.available === false) {
      state.youtube.oauthOpen = true;
      renderYoutubePanelsVisibility();
     } else {
      state.youtube.vstatus = 'failed';
      window.setYoutubeSubtab('videos');
     }
    },
   },
  ];
  box.replaceChildren(...cards.map(k =>
   el('div', { class: 'kpi-card', onclick: k.run },
    makeHelpBtn(k.id, k.label, `${k.val} — ${k.sub}`, k.tone === 'bad' ? 'bad' : ''),
    el('div', { class: 'kpi-label', text: k.label }),
    el('div', { class: 'kpi-val', text: k.val }),
    el('div', { class: 'kpi-sub', text: k.sub })
   )
  ));
 }
 function renderYoutubeOnboarding(st) {
  const card = document.getElementById('yt-onboarding-card');
  const stepsBox = document.getElementById('yt-onboarding-steps');
  if (!card || !stepsBox) return;
  const ytOk = Boolean(st?.binaries?.yt_dlp?.available);
  const ffOk = Boolean(st?.binaries?.ffmpeg?.available);
  const connected = getYoutubeConnectedAccount(st);
  const oauthOk = Boolean(connected && connected.status === 'connected');
  const modOn = st?.module_enabled !== false;
  const chTotal = st?.stats?.channels_total || 0;
  const chEnabled = st?.stats?.channels_enabled || 0;
  const allReady = ytOk && modOn && (oauthOk || chTotal > 0) && chEnabled > 0;
  card.classList.toggle('hidden', allReady);
  if (allReady) return;

  const s1Class = ytOk && ffOk ? 'done' : (ytOk ? 'warn' : 'warn');
  const s2Class = oauthOk || chTotal > 0 ? 'done' : 'active';
  const s3Class = chEnabled > 0 && modOn ? 'done' : ((oauthOk || chTotal > 0) ? 'active' : '');

  stepsBox.replaceChildren(
   el('div', { class: 'yt-step ' + s1Class },
    el('div', {},
     el('div', { class: 'yt-step-head' },
      el('span', { class: 'yt-step-num', text: ytOk ? '✓' : '1' }),
      el('strong', { style: 'font-size:13px;', text: 'yt-dlp & ffmpeg' })
     ),
     el('div', { class: 'small muted', style: 'margin-top:6px;', text: ytOk ? (ffOk ? 'Both binaries detected on PATH.' : 'yt-dlp ready; install ffmpeg to merge 1080p/4K.') : 'Install yt-dlp + ffmpeg in PATH or set [arr.feeds].yt_dlp_bin.' })
    ),
    el('div', { class: 'flex', style: 'gap:6px;' },
     el('button', { class: 'btn sm', type: 'button', onclick: () => { state.youtube.oauthOpen = true; renderYoutubePanelsVisibility(); } }, 'Engine Info')
    )
   ),
   el('div', { class: 'yt-step ' + s2Class },
    el('div', {},
     el('div', { class: 'yt-step-head' },
      el('span', { class: 'yt-step-num', text: (oauthOk || chTotal > 0) ? '✓' : '2' }),
      el('strong', { style: 'font-size:13px;', text: 'Link Account or Add Channel' })
     ),
     el('div', { class: 'small muted', style: 'margin-top:6px;', text: oauthOk ? `Linked ${connected.account_label}. Sync subscriptions anytime.` : 'Sign in via Google OAuth (Device or Browser) or paste any @handle below.' })
    ),
    el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
     !oauthOk
      ? el('button', { class: 'btn sm primary', type: 'button', onclick: () => { state.youtube.oauthOpen = true; renderYoutubePanelsVisibility(); } }, 'Configure OAuth')
      : el('button', { class: 'btn sm primary', type: 'button', disabled: Boolean(state.mutationsLocked), onclick: () => window.syncYoutubeSubscriptions() }, 'Sync Subs'),
     el('button', { class: 'btn sm', type: 'button', onclick: () => window.focusYoutubeAddChannel() }, 'Add @handle')
    )
   ),
   el('div', { class: 'yt-step ' + s3Class },
    el('div', {},
     el('div', { class: 'yt-step-head' },
      el('span', { class: 'yt-step-num', text: (chEnabled > 0 && modOn) ? '✓' : '3' }),
      el('strong', { style: 'font-size:13px;', text: 'Select Channels & Enable Poll' })
     ),
     el('div', { class: 'small muted', style: 'margin-top:6px;', text: !modOn ? 'Background scheduler (media-feeds) is paused.' : (chEnabled > 0 ? `${chEnabled} channel(s) mirroring automatically.` : 'Flip Auto-Download ON for only the channels you want on your media server.') })
    ),
    el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
     !modOn ? el('button', { class: 'btn sm primary', type: 'button', disabled: Boolean(state.mutationsLocked), onclick: () => window.enableMediaFeedsModule() }, 'Enable Auto-Polling') : null,
     chEnabled > 0 && modOn ? pill('Ready', 'ok') : null
    )
   )
  );
 }
 function populateYoutubeChannelSelect(channels) {
  const sel = document.getElementById('yt-vid-channel');
  if (!sel) return;
  const cur = state.youtube.vchannel || '';
  const opts = [el('option', { value: '', text: 'All Channels' })];
  for (const ch of channels) {
   opts.push(el('option', { value: ch.channel_id, text: ch.title || ch.channel_id }));
  }
  sel.replaceChildren(...opts);
  sel.value = cur;
 }
 function renderYoutubeChannelChips() {
  const box = document.getElementById('yt-ch-chips');
  if (!box) return;
  const all = state.youtube.channels || [];
  const defs = [
   { key: 'all', label: 'All', count: all.length },
   { key: 'enabled', label: 'Auto-Download ON', count: all.filter(c => c.download_enabled).length },
   { key: 'disabled', label: 'OFF', count: all.filter(c => !c.download_enabled).length },
   { key: 'oauth', label: 'OAuth Synced', count: all.filter(c => c.source === 'oauth_subscription').length },
   { key: 'manual', label: 'Manual', count: all.filter(c => c.source === 'manual').length },
  ];
  box.replaceChildren(...defs.map(d =>
   el('button', {
    type: 'button',
    class: 'chip' + (state.youtube.filter === d.key ? ' active' : ''),
    onclick: () => {
     state.youtube.filter = d.key;
     renderYoutubeChannelChips();
     renderYoutubeChannels();
    },
   }, `${d.label} (${d.count})`)
  ));
 }
 function renderYoutubeVideoChips(st) {
  const box = document.getElementById('yt-vid-chips');
  if (!box) return;
  const s = st?.stats || {};
  const defs = [
   { key: '', label: 'All', count: s.videos_total ?? (state.youtube.videos || []).length },
   { key: 'queued', label: 'Queued', count: s.videos_queued ?? 0 },
   { key: 'downloading', label: 'Downloading', count: s.videos_downloading ?? 0 },
   { key: 'downloaded', label: 'Downloaded', count: s.videos_downloaded ?? 0 },
   { key: 'failed', label: 'Failed', count: s.videos_failed ?? 0 },
   { key: 'skipped', label: 'Skipped', count: s.videos_skipped ?? 0 },
   { key: 'discovered', label: 'Discovered', count: null },
  ];
  box.replaceChildren(...defs.map(d =>
   el('button', {
    type: 'button',
    class: 'chip' + (state.youtube.vstatus === d.key ? ' active' : ''),
    onclick: () => {
     state.youtube.vstatus = d.key;
     renderYoutubeVideoChips(state.youtube.status);
     loadYoutube();
    },
   }, d.count == null ? d.label : `${d.label} (${d.count})`)
  ));
 }
 function filteredYoutubeChannels() {
  const q = (state.youtube.q || '').trim().toLowerCase();
  const f = state.youtube.filter || 'all';
  return (state.youtube.channels || []).filter(ch => {
   if (q) {
    const hay = `${ch.title || ''} ${ch.handle || ''} ${ch.channel_id || ''}`.toLowerCase();
    if (!hay.includes(q)) return false;
   }
   if (f === 'enabled' && !ch.download_enabled) return false;
   if (f === 'disabled' && ch.download_enabled) return false;
   if (f === 'oauth' && ch.source !== 'oauth_subscription') return false;
   if (f === 'manual' && ch.source !== 'manual') return false;
   return true;
  });
 }
 function syncYoutubeBulkBar() {
  const bar = document.getElementById('yt-bulk-bar');
  const cnt = document.getElementById('yt-bulk-count');
  const enBtn = document.getElementById('yt-bulk-enable-btn');
  const disBtn = document.getElementById('yt-bulk-disable-btn');
  if (!bar) return;
  const n = state.youtube.selected.size;
  bar.classList.toggle('hidden', n === 0);
  if (cnt) cnt.textContent = `${n} channel${n === 1 ? '' : 's'} selected`;
  const locked = Boolean(state.mutationsLocked);
  if (enBtn) enBtn.disabled = locked;
  if (disBtn) disBtn.disabled = locked;
 }
 function handleYoutubeChannelCheckbox(ev, rows, idx, channelId) {
  const checked = Boolean(ev.target.checked);
  if (ev.shiftKey && state.youtube.lastCheckedIdx != null && state.youtube.lastCheckedIdx < rows.length) {
   const lo = Math.min(state.youtube.lastCheckedIdx, idx);
   const hi = Math.max(state.youtube.lastCheckedIdx, idx);
   for (let i = lo; i <= hi; i++) {
    if (checked) state.youtube.selected.add(rows[i].channel_id);
    else state.youtube.selected.delete(rows[i].channel_id);
   }
   renderYoutubeChannels();
  } else {
   if (checked) state.youtube.selected.add(channelId);
   else state.youtube.selected.delete(channelId);
  }
  state.youtube.lastCheckedIdx = idx;
  syncYoutubeBulkBar();
 }
 function makeYoutubeSwitch(ch) {
  return el('button', {
   type: 'button',
   role: 'switch',
   class: 'yt-switch',
   'aria-checked': ch.download_enabled ? 'true' : 'false',
   'aria-label': `Auto-download for ${ch.title || ch.channel_id}`,
   disabled: Boolean(state.mutationsLocked),
   title: state.mutationsLocked ? 'Disabled in Shadow Read-Only mode' : (ch.download_enabled ? 'Auto-Download ON (click to pause)' : 'Auto-Download OFF (click to enable)'),
   onclick: (ev) => {
    ev.stopPropagation();
    toggleYoutubeChannelDownload(ch.channel_id, !ch.download_enabled, ev.currentTarget);
   },
  }, el('span', { class: 'yt-switch-knob' }));
 }
 function renderYoutubeChannels() {
  const box = document.getElementById('yt-channels-container');
  if (!box) return;
  const rows = filteredYoutubeChannels();
  if (rows.length === 0) {
   box.replaceChildren(
    el('div', { class: 'panel empty-state view-stack', style: 'gap:10px;align-items:center;' },
     el('div', { text: (state.youtube.channels || []).length === 0 ? 'No YouTube channels tracked yet.' : 'No channels match your current filter.' }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      el('button', { class: 'btn sm primary', type: 'button', onclick: () => { state.youtube.oauthOpen = true; renderYoutubePanelsVisibility(); } }, 'Connect Google OAuth'),
      el('button', { class: 'btn sm', type: 'button', onclick: () => window.focusYoutubeAddChannel() }, 'Add Channel by @handle')
     )
    )
   );
   return;
  }
  const locked = Boolean(state.mutationsLocked);
  if (state.youtube.channelView === 'cards') {
   box.replaceChildren(
    el('div', { class: 'yt-channel-grid' }, ...rows.map((ch, idx) => {
     const isSel = state.youtube.selected.has(ch.channel_id);
     const cb = el('input', {
      type: 'checkbox',
      checked: isSel,
      'aria-label': `Select ${ch.title || ch.channel_id}`,
      onclick: (ev) => ev.stopPropagation(),
      onchange: (ev) => handleYoutubeChannelCheckbox(ev, rows, idx, ch.channel_id),
     });
     return el('div', { class: 'yt-channel-card' + (ch.download_enabled ? ' is-enabled' : '') + (isSel ? ' is-selected' : '') },
      el('div', { class: 'yt-card-top' },
       el('div', { class: 'flex', style: 'gap:10px;align-items:flex-start;min-width:0;flex:1;' },
        cb,
        ch.thumbnail_url ? el('img', { class: 'yt-avatar', src: ch.thumbnail_url, alt: '' }) : null,
        el('div', { style: 'min-width:0;flex:1;' },
         el('button', {
          type: 'button',
          class: 'yt-card-title trunc',
          style: 'max-width:100%;display:block;',
          onclick: () => openYoutubeChannelDrawer(ch.channel_id, 'videos'),
          text: ch.title || ch.channel_id,
         }),
         el('div', { class: 'small muted mono trunc', text: ch.handle || ch.channel_id })
        )
       ),
       makeYoutubeSwitch(ch)
      ),
      el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;' },
       pill(ch.source === 'oauth_subscription' ? 'OAuth Sub' : 'Manual', ch.source === 'oauth_subscription' ? 'info' : 'muted'),
       !ch.still_subscribed ? pill('Unsubscribed on YT', 'warn') : null,
       ch.quality_override ? pill(ch.quality_override, 'muted') : null,
       ch.last_error ? pill('Poll Error', 'bad') : null
      ),
      el('div', { class: 'yt-card-metrics' },
       el('span', { class: 'mono', text: `${ch.downloaded_count || 0} saved · ${ch.queued_count || 0} queued` }),
       el('span', { text: ch.last_polled_at ? fmtTime(ch.last_polled_at) : 'Not polled' })
      ),
      el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
       el('button', { class: 'btn sm', type: 'button', onclick: () => openYoutubeChannelDrawer(ch.channel_id, 'videos') }, 'Browse Videos'),
       el('button', { class: 'btn sm', type: 'button', disabled: locked, onclick: (ev) => pollSingleYoutubeChannel(ch.channel_id, null, ev.currentTarget) }, 'Poll'),
       el('button', { class: 'btn sm', type: 'button', onclick: () => openYoutubeChannelDrawer(ch.channel_id, 'rules') }, 'Rules'),
       el('button', { class: 'btn sm danger', type: 'button', disabled: locked, onclick: () => confirmDeleteYoutubeChannel(ch) }, 'Remove')
      )
     );
    }))
   );
   return;
  }

  const tbody = el('tbody', {}, ...rows.map((ch, idx) => {
   const isSel = state.youtube.selected.has(ch.channel_id);
   const cb = el('input', {
    type: 'checkbox',
    checked: isSel,
    'aria-label': `Select ${ch.title || ch.channel_id}`,
    onchange: (ev) => handleYoutubeChannelCheckbox(ev, rows, idx, ch.channel_id),
   });
   return el('tr', {},
    el('td', { style: 'width:32px;' }, cb),
    el('td', {},
     el('div', { class: 'flex', style: 'gap:10px;align-items:center;' },
      ch.thumbnail_url ? el('img', { class: 'yt-avatar', src: ch.thumbnail_url, alt: '' }) : null,
      el('div', { style: 'min-width:0;' },
       el('button', { type: 'button', class: 'yt-card-title', onclick: () => openYoutubeChannelDrawer(ch.channel_id, 'videos'), text: ch.title || ch.channel_id }),
       el('div', { class: 'small muted mono trunc' }, ch.handle || ch.channel_id),
       el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;margin-top:3px;' },
        pill(ch.source === 'oauth_subscription' ? 'OAuth Sub' : 'Manual', ch.source === 'oauth_subscription' ? 'info' : 'muted'),
        !ch.still_subscribed ? pill('Unsubscribed on YT', 'warn') : null,
        ch.quality_override ? pill(ch.quality_override, 'muted') : null,
        ch.last_error ? pill('Error', 'bad') : null
       )
      )
     )
    ),
    el('td', {}, makeYoutubeSwitch(ch)),
    el('td', { class: 'mono small' }, `${ch.downloaded_count || 0} / ${ch.queued_count || 0}`),
    el('td', { class: 'small muted' }, ch.last_polled_at ? fmtTime(ch.last_polled_at) : 'never'),
    el('td', {},
     el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;' },
      el('button', { class: 'btn sm', type: 'button', onclick: () => openYoutubeChannelDrawer(ch.channel_id, 'videos') }, 'Videos'),
      el('button', { class: 'btn sm', type: 'button', disabled: locked, onclick: (ev) => pollSingleYoutubeChannel(ch.channel_id, null, ev.currentTarget) }, 'Poll'),
      el('button', { class: 'btn sm', type: 'button', disabled: locked, onclick: () => openBackfillModal(ch) }, 'Backfill...'),
      el('button', { class: 'btn sm', type: 'button', onclick: () => openYoutubeChannelDrawer(ch.channel_id, 'rules') }, 'Rules'),
      el('button', { class: 'btn sm danger', type: 'button', disabled: locked, onclick: () => confirmDeleteYoutubeChannel(ch) }, 'Remove')
     )
    )
   );
  }));
  const allChecked = rows.length > 0 && rows.every(r => state.youtube.selected.has(r.channel_id));
  const selectAll = el('input', {
   type: 'checkbox',
   checked: allChecked,
   'aria-label': 'Select all visible channels',
   onchange: (ev) => {
    for (const r of rows) {
     if (ev.target.checked) state.youtube.selected.add(r.channel_id);
     else state.youtube.selected.delete(r.channel_id);
    }
    syncYoutubeBulkBar();
    renderYoutubeChannels();
   },
  });
  box.replaceChildren(
   el('div', { class: 'panel', style: 'padding:0;overflow-x:auto;' },
    el('table', {},
     el('thead', {},
      el('tr', {},
       el('th', { style: 'width:32px;' }, selectAll),
       el('th', {}, 'Channel'),
       el('th', {}, 'Auto-Download'),
       el('th', {}, 'Saved / Queued'),
       el('th', {}, 'Last Polled'),
       el('th', {}, 'Actions')
      )
     ),
     tbody
    )
   )
  );
 }
 function makeYoutubeVideoRow(v, includeChannelName = true) {
  const locked = Boolean(state.mutationsLocked);
  const statusTone = (st) => {
   if (st === 'downloaded') return 'ok';
   if (st === 'queued' || st === 'downloading') return 'info';
   if (st === 'failed') return 'bad';
   if (st === 'skipped') return 'warn';
   return 'muted';
  };
  const actions = [];
  if (v.status !== 'downloaded' && v.status !== 'downloading') {
   actions.push(el('button', {
    class: 'btn sm primary',
    type: 'button',
    disabled: locked,
    onclick: (ev) => runYoutubeVideoAction(v.video_id, 'download', ev.currentTarget),
   }, v.status === 'failed' ? 'Retry' : 'Download'));
  }
  if (v.status === 'queued' || v.status === 'discovered') {
   actions.push(el('button', {
    class: 'btn sm',
    type: 'button',
    disabled: locked,
    onclick: (ev) => runYoutubeVideoAction(v.video_id, 'skip', ev.currentTarget),
   }, 'Skip'));
  }
  if (v.status === 'downloaded' && v.file_path) {
   actions.push(el('button', {
    class: 'btn sm danger',
    type: 'button',
    disabled: locked,
    onclick: () => confirmDeleteYoutubeVideoFile(v),
   }, 'Delete File'));
  }
  const dur = fmtDurationSecs(v.duration_secs);
  const thumbNode = v.thumbnail_url
   ? el('div', { class: 'yt-vthumb-wrap' },
      el('img', { class: 'yt-vthumb', src: v.thumbnail_url, alt: '' }),
      dur ? el('span', { class: 'yt-dur-badge', text: dur }) : null
     )
   : null;
  return el('tr', {},
   el('td', {},
    el('div', { class: 'flex', style: 'gap:10px;align-items:center;' },
     thumbNode,
     el('div', { style: 'min-width:0;' },
      el('div', { style: 'font-weight:600;' }, v.title || v.video_id),
      el('div', { class: 'small muted' }, `${includeChannelName ? (v.channel_title || v.extractor) + ' · ' : ''}${v.video_id}${v.is_short ? ' · Short' : ''}`),
      v.error_message ? el('div', { class: 'yt-video-err' }, v.error_message) : null,
      v.skip_reason ? el('div', { class: 'small muted' }, `Filtered: ${v.skip_reason}`) : null
     )
    )
   ),
   el('td', {}, pill(v.status, statusTone(v.status))),
   el('td', { class: 'small mono' }, v.quality_label || '-'),
   el('td', { class: 'small mono' }, v.file_size_bytes ? fmtBytes(v.file_size_bytes) : '-'),
   el('td', { class: 'small muted' }, v.published_at ? fmtTime(v.published_at) : '-'),
   el('td', {}, el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;' }, ...actions))
  );
 }
 function renderYoutubeVideos() {
  const box = document.getElementById('yt-videos-container');
  if (!box) return;
  const rows = state.youtube.videos || [];
  if (rows.length === 0) {
   box.replaceChildren(el('div', { class: 'panel empty-state', text: 'No YouTube videos match this filter. Poll an enabled channel or click Quick Grab above.' }));
   return;
  }
  const tbody = el('tbody', {}, ...rows.map(v => makeYoutubeVideoRow(v, true)));
  box.replaceChildren(
   el('div', { class: 'panel', style: 'padding:0;overflow-x:auto;' },
    el('table', {},
     el('thead', {},
      el('tr', {},
       el('th', {}, 'Video'),
       el('th', {}, 'Status'),
       el('th', {}, 'Quality'),
       el('th', {}, 'Size'),
       el('th', {}, 'Published'),
       el('th', {}, 'Actions')
      )
     ),
     tbody
    )
   )
  );
 }
 async function toggleYoutubeChannelDownload(channelId, enabled, switchEl) {
  const ch = (state.youtube.channels || []).find(c => c.channel_id === channelId);
  const prev = ch ? ch.download_enabled : !enabled;
  if (ch) {
   ch.download_enabled = enabled;
   if (switchEl) switchEl.setAttribute('aria-checked', enabled ? 'true' : 'false');
   renderYoutubeChannelChips();
   renderYoutubeChannels();
  }
  try {
   const updated = await apiJson(`/api/v1/youtube/channels/${encodeURIComponent(channelId)}`, {
    method: 'PATCH',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ download_enabled: enabled }),
   });
   if (ch && updated) Object.assign(ch, updated);
   toast(`Auto-download ${enabled ? 'enabled' : 'disabled'} for ${ch ? ch.title : channelId}`, 'ok');
   apiJson('/api/v1/youtube/status').then(st => {
    state.youtube.status = st;
    renderYoutubeKpis(st);
    renderYoutubeOnboarding(st);
   }).catch(() => {});
  } catch (e) {
   if (ch) ch.download_enabled = prev;
   renderYoutubeChannelChips();
   renderYoutubeChannels();
   toast('Update failed: ' + (e && e.message ? e.message : e), 'bad');
  }
 }
 async function pollSingleYoutubeChannel(channelId, backfillLimit, btnEl) {
  await withBusyButton(btnEl, backfillLimit ? 'Backfilling...' : 'Polling...', async () => {
   try {
    const body = backfillLimit ? { backfill_limit: backfillLimit } : {};
    const res = await apiJson(`/api/v1/youtube/channels/${encodeURIComponent(channelId)}/poll`, {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify(body),
    });
    toast(`Polled: ${res.queued || 0} queued, ${res.discovered_new || 0} new`, 'ok');
    await loadYoutube();
    if (state.drawer && state.drawer.kind === 'youtube_channel' && state.drawer.itemId === channelId) {
     await loadYoutubeDrawerVideos(channelId);
    }
    refreshBadges();
   } catch (e) {
    toast('Poll failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 }
 async function runYoutubeVideoAction(videoId, action, btnEl) {
  await withBusyButton(btnEl, 'Working...', async () => {
   try {
    await apiJson(`/api/v1/youtube/videos/${encodeURIComponent(videoId)}/action`, {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ action }),
    });
    toast(`Video action '${action}' applied`, 'ok');
    await loadYoutube();
    if (state.drawer && state.drawer.kind === 'youtube_channel') {
     await loadYoutubeDrawerVideos(state.drawer.itemId);
    }
    refreshBadges();
   } catch (e) {
    toast('Action failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 }
 function openYoutubeConfirmModal({ title, message, detail, confirmLabel, danger = true, onConfirm }) {
  document.getElementById('add-modal-title').textContent = title;
  const confirmBtn = el('button', {
   class: 'btn ' + (danger ? 'danger' : 'primary'),
   type: 'button',
   onclick: async () => {
    await withBusyButton(confirmBtn, 'Applying...', async () => {
     await onConfirm();
     window.closeAddModal();
    });
   },
  }, confirmLabel);
  document.getElementById('add-modal-body').replaceChildren(
   el('div', { class: 'view-stack', style: 'gap:12px;' },
    el('div', { class: 'soft', text: message }),
    detail ? el('div', { class: 'subbox small mono muted', text: detail }) : null,
    el('div', { class: 'flex', style: 'justify-content:flex-end;gap:8px;' },
     el('button', { class: 'btn', type: 'button', onclick: () => window.closeAddModal() }, 'Cancel'),
     confirmBtn
    )
   )
  );
  document.getElementById('add-modal').classList.remove('hidden');
 }
 function confirmDeleteYoutubeChannel(ch) {
  openYoutubeConfirmModal({
   title: `Remove ${ch.title || ch.channel_id}?`,
   message: 'This removes the channel and its queue history from Monarr. Video files already downloaded to disk will NOT be deleted.',
   detail: ch.channel_url,
   confirmLabel: 'Remove Channel',
   danger: true,
   onConfirm: async () => {
    await apiJson(`/api/v1/youtube/channels/${encodeURIComponent(ch.channel_id)}`, { method: 'DELETE' });
    state.youtube.selected.delete(ch.channel_id);
    if (state.drawer && state.drawer.kind === 'youtube_channel' && state.drawer.itemId === ch.channel_id) {
     window.closeDrawer();
    }
    toast('Channel removed from Monarr', 'ok');
    await loadYoutube();
   },
  });
 }
 function confirmDeleteYoutubeVideoFile(v) {
  openYoutubeConfirmModal({
   title: 'Delete Video File from Disk?',
   message: 'This permanently deletes the media file and .nfo metadata from disk and removes it from Monarr MediaServer.',
   detail: `${v.file_path || v.title} (${v.file_size_bytes ? fmtBytes(v.file_size_bytes) : 'unknown size'})`,
   confirmLabel: 'Delete File Permanently',
   danger: true,
   onConfirm: async () => {
    await runYoutubeVideoAction(v.video_id, 'delete_file');
   },
  });
 }
 function openBackfillModal(ch) {
  document.getElementById('add-modal-title').textContent = `Backfill History — ${ch.title || ch.channel_id}`;
  const countSel = el('select', {},
   el('option', { value: '5', text: 'Last 5 uploads' }),
   el('option', { value: '10', selected: true, text: 'Last 10 uploads' }),
   el('option', { value: '25', text: 'Last 25 uploads' }),
   el('option', { value: '50', text: 'Last 50 uploads' })
  );
  const goBtn = el('button', {
   class: 'btn primary',
   type: 'button',
   onclick: async () => {
    const limit = Number(countSel.value || 10);
    await pollSingleYoutubeChannel(ch.channel_id, limit, goBtn);
    window.closeAddModal();
   },
  }, 'Start Backfill');
  document.getElementById('add-modal-body').replaceChildren(
   el('div', { class: 'view-stack', style: 'gap:12px;' },
    el('div', { class: 'small soft', text: 'Fetches historical uploads using yt-dlp --flat-playlist and queues items matching this channel’s Shorts/duration/regex filters (ignoring the download_after cutoff date).' }),
    el('label', { class: 'small soft', text: 'How many recent uploads to scan?' }),
    countSel,
    el('div', { class: 'flex', style: 'justify-content:flex-end;gap:8px;' },
     el('button', { class: 'btn', type: 'button', onclick: () => window.closeAddModal() }, 'Cancel'),
     goBtn
    )
   )
  );
  document.getElementById('add-modal').classList.remove('hidden');
 }
 async function openYoutubeChannelDrawer(channelId, initialTab = 'videos') {
  const ch = (state.youtube.channels || []).find(c => c.channel_id === channelId);
  if (!ch) return;
  state.drawer = { kind: 'youtube_channel', itemId: channelId, sub: initialTab === 'rules' ? 'rules' : 'videos', data: ch };
  document.getElementById('detail-drawer').classList.remove('hidden');
  document.getElementById('drawer-title').textContent = ch.title || ch.channel_id;
  document.getElementById('drawer-subtitle').textContent = [ch.handle, ch.channel_id, ch.source === 'oauth_subscription' ? 'OAuth Subscription' : 'Manual Channel'].filter(Boolean).join(' · ');
  const locked = Boolean(state.mutationsLocked);
  document.getElementById('drawer-actions').replaceChildren(
   el('button', { class: 'btn sm', type: 'button', disabled: locked, onclick: (ev) => pollSingleYoutubeChannel(ch.channel_id, null, ev.currentTarget) }, 'Poll RSS'),
   el('button', { class: 'btn sm primary', type: 'button', disabled: locked, onclick: () => openBackfillModal(ch) }, 'Backfill...')
  );
  const tabs = [
   { id: 'videos', label: 'Videos & Cherry-Pick' },
   { id: 'rules', label: 'Rules & Filters' },
  ];
  document.getElementById('drawer-tabs').replaceChildren(...tabs.map(t =>
   el('button', {
    class: 'chip' + (state.drawer.sub === t.id ? ' active' : ''),
    text: t.label,
    onclick: () => {
     state.drawer.sub = t.id;
     document.querySelectorAll('#drawer-tabs .chip').forEach(c => c.classList.toggle('active', c.textContent === t.label));
     renderYoutubeDrawerBody();
    },
   })
  ));
  await renderYoutubeDrawerBody();
 }
 async function loadYoutubeDrawerVideos(channelId) {
  try {
   const res = await apiJson(`/api/v1/youtube/videos?channel_id=${encodeURIComponent(channelId)}&limit=100`);
   state.youtube.drawerVideos = res.items || [];
   if (state.drawer && state.drawer.kind === 'youtube_channel' && state.drawer.sub === 'videos') {
    renderYoutubeDrawerVideosBody();
   }
  } catch (_) {}
 }
 async function renderYoutubeDrawerBody() {
  const ch = (state.youtube.channels || []).find(c => c.channel_id === state.drawer.itemId) || state.drawer.data;
  if (!ch) return;
  if (state.drawer.sub === 'videos') {
   document.getElementById('drawer-body').replaceChildren(el('div', { class: 'muted', text: 'Loading channel videos...' }));
   await loadYoutubeDrawerVideos(ch.channel_id);
   return;
  }
  renderYoutubeDrawerRulesBody(ch);
 }
 function renderYoutubeDrawerVideosBody() {
  const body = document.getElementById('drawer-body');
  const ch = (state.youtube.channels || []).find(c => c.channel_id === state.drawer.itemId) || state.drawer.data;
  const vids = state.youtube.drawerVideos || [];
  const hero = el('div', { class: 'subbox row', style: 'gap:12px;align-items:center;' },
   el('div', { class: 'flex', style: 'gap:12px;align-items:center;min-width:0;' },
    ch.thumbnail_url ? el('img', { class: 'yt-avatar-lg', src: ch.thumbnail_url, alt: '' }) : null,
    el('div', { style: 'min-width:0;' },
     el('div', { style: 'font-weight:600;', text: ch.download_enabled ? 'Auto-Download ON' : 'Auto-Download OFF (cherry-pick individual videos below)' }),
     el('div', { class: 'small muted', text: ch.download_after ? `Auto-downloads uploads after ${fmtDate(ch.download_after)}` : 'No cutoff date set' })
    )
   ),
   makeYoutubeSwitch(ch)
  );
  if (vids.length === 0) {
   body.replaceChildren(
    hero,
    el('div', { class: 'panel empty-state view-stack', style: 'gap:8px;align-items:center;' },
     el('div', { text: 'No videos discovered for this channel yet.' }),
     el('button', { class: 'btn sm primary', type: 'button', disabled: Boolean(state.mutationsLocked), onclick: (ev) => pollSingleYoutubeChannel(ch.channel_id, null, ev.currentTarget) }, 'Poll RSS Feed Now')
    )
   );
   return;
  }
  body.replaceChildren(
   hero,
   el('div', { class: 'panel', style: 'padding:0;overflow-x:auto;' },
    el('table', {},
     el('thead', {},
      el('tr', {},
       el('th', {}, 'Video'),
       el('th', {}, 'Status'),
       el('th', {}, 'Quality'),
       el('th', {}, 'Size'),
       el('th', {}, 'Published'),
       el('th', {}, 'Action')
      )
     ),
     el('tbody', {}, ...vids.map(v => makeYoutubeVideoRow(v, false)))
    )
   )
  );
 }
 function renderYoutubeDrawerRulesBody(ch) {
  const body = document.getElementById('drawer-body');
  const g = state.youtube.status?.config || {};
  const qSel = el('select', {},
   el('option', { value: '', text: `Global Default (${g.default_quality || '1080p'})` }),
   el('option', { value: '2160p', text: '2160p (4K)' }),
   el('option', { value: '1440p', text: '1440p' }),
   el('option', { value: '1080p', text: '1080p' }),
   el('option', { value: '720p', text: '720p' }),
   el('option', { value: 'best', text: 'Best Available' }),
   el('option', { value: 'audio', text: 'Audio Only (MP3)' })
  );
  qSel.value = ch.quality_override || '';
  const cSel = el('select', {},
   el('option', { value: '', text: `Global Default (${g.container_format || 'mkv'})` }),
   el('option', { value: 'mkv', text: 'MKV' }),
   el('option', { value: 'mp4', text: 'MP4' }),
   el('option', { value: 'webm', text: 'WEBM' })
  );
  cSel.value = ch.container_override || '';
  const shortsSel = el('select', {},
   el('option', { value: '', text: `Global Default (${g.skip_shorts_default !== false ? 'Skip Shorts' : 'Include Shorts'})` }),
   el('option', { value: 'true', text: 'Skip Shorts' }),
   el('option', { value: 'false', text: 'Include Shorts' })
  );
  shortsSel.value = ch.skip_shorts == null ? '' : String(ch.skip_shorts);
  const minDur = el('input', { type: 'number', min: '0', value: ch.min_duration_secs != null ? String(ch.min_duration_secs) : '', placeholder: `Default (${g.min_duration_secs_default ?? 'none'}s)` });
  const maxDur = el('input', { type: 'number', min: '0', value: ch.max_duration_secs != null ? String(ch.max_duration_secs) : '', placeholder: 'No max limit' });
  const incRe = el('input', { type: 'text', value: ch.title_include_regex || '', placeholder: 'e.g. (?i)(deep dive|benchmark)' });
  const excRe = el('input', { type: 'text', value: ch.title_exclude_regex || '', placeholder: 'e.g. (?i)(livestream|trailer)' });
  const incHint = el('div', { class: 'yt-field-hint', text: 'Optional Rust/JS regex — only matching titles auto-queue.' });
  const excHint = el('div', { class: 'yt-field-hint', text: 'Optional regex — matching titles are skipped.' });
  const validateRegex = (inp, hint, baseText) => {
   const v = inp.value.trim();
   if (!v) { hint.textContent = baseText; hint.className = 'yt-field-hint'; return true; }
   try {
    new RegExp(v);
    hint.textContent = 'Valid regex pattern';
    hint.className = 'yt-field-hint';
    return true;
   } catch (err) {
    hint.textContent = 'Invalid regex: ' + err.message;
    hint.className = 'yt-field-hint invalid';
    return false;
   }
  };
  incRe.oninput = () => validateRegex(incRe, incHint, 'Optional regex — only matching titles auto-queue.');
  excRe.oninput = () => validateRegex(excRe, excHint, 'Optional regex — matching titles are skipped.');

  const retDays = el('input', { type: 'number', min: '0', value: ch.retention_days != null ? String(ch.retention_days) : '', placeholder: 'Global default (0 = keep forever)' });
  const maxKeep = el('input', { type: 'number', min: '1', value: ch.max_videos_keep != null ? String(ch.max_videos_keep) : '', placeholder: 'Unlimited' });
  const cutoffDate = el('input', { type: 'date', value: ch.download_after ? String(ch.download_after).slice(0, 10) : '' });
  let clearCutoffRequested = false;
  const clearCutoffBtn = el('button', {
   class: 'btn sm',
   type: 'button',
   onclick: () => { cutoffDate.value = ''; clearCutoffRequested = true; toast('Cutoff cleared — click Save Rules to apply', 'info'); },
  }, 'Clear Cutoff');

  const saveBtn = el('button', {
   class: 'btn primary',
   type: 'button',
   disabled: Boolean(state.mutationsLocked),
   onclick: async () => {
    if (!validateRegex(incRe, incHint, '') || !validateRegex(excRe, excHint, '')) {
     toast('Fix invalid regex before saving', 'bad');
     return;
    }
    const patch = {
     quality_override: qSel.value ? qSel.value : null,
     container_override: cSel.value ? cSel.value : null,
     skip_shorts: shortsSel.value === '' ? null : shortsSel.value === 'true',
     min_duration_secs: minDur.value.trim() === '' ? null : Number(minDur.value),
     max_duration_secs: maxDur.value.trim() === '' ? null : Number(maxDur.value),
     title_include_regex: incRe.value.trim() === '' ? null : incRe.value.trim(),
     title_exclude_regex: excRe.value.trim() === '' ? null : excRe.value.trim(),
     retention_days: retDays.value.trim() === '' ? null : Number(retDays.value),
     max_videos_keep: maxKeep.value.trim() === '' ? null : Number(maxKeep.value),
    };
    if (cutoffDate.value) {
     patch.download_after = cutoffDate.value + 'T00:00:00Z';
    } else if (clearCutoffRequested || !ch.download_after) {
     patch.download_after = null;
    }
    await withBusyButton(saveBtn, 'Saving...', async () => {
     await apiJson(`/api/v1/youtube/channels/${encodeURIComponent(ch.channel_id)}`, {
      method: 'PATCH',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(patch),
     });
     toast('Channel rules saved', 'ok');
     await loadYoutube();
    });
   },
  }, 'Save Rules');

  body.replaceChildren(
   el('div', { class: 'yt-rules-grid' },
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Quality Profile' }), qSel),
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Container Format' }), cSel),
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'YouTube Shorts' }), shortsSel),
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Min Duration (sec)' }), minDur),
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Max Duration (sec)' }), maxDur),
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Retention Days (0 = forever)' }), retDays),
    el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Max Videos Kept' }), maxKeep),
    el('div', { class: 'view-stack', style: 'gap:4px;' },
     el('label', { class: 'small soft', text: 'Only Auto-Download After Date' }),
     el('div', { class: 'flex', style: 'gap:6px;' }, cutoffDate, clearCutoffBtn)
    )
   ),
   el('div', { class: 'view-stack', style: 'gap:4px;' },
    el('label', { class: 'small soft', text: 'Title Include Regex' }),
    incRe,
    incHint
   ),
   el('div', { class: 'view-stack', style: 'gap:4px;' },
    el('label', { class: 'small soft', text: 'Title Exclude Regex' }),
    excRe,
    excHint
   ),
   el('div', { class: 'flex', style: 'justify-content:flex-end;gap:8px;padding-top:6px;' }, saveBtn)
  );
 }

 window.toggleYoutubeOAuthPanel = () => {
  state.youtube.oauthOpen = !state.youtube.oauthOpen;
  renderYoutubePanelsVisibility();
 };
 window.toggleYoutubeGrabPanel = () => {
  state.youtube.grabOpen = !state.youtube.grabOpen;
  renderYoutubePanelsVisibility();
  if (state.youtube.grabOpen) {
   setTimeout(() => document.getElementById('yt-grab-url')?.focus(), 20);
  }
 };
 window.focusYoutubeAddChannel = () => {
  window.setYoutubeSubtab('channels');
  setTimeout(() => document.getElementById('yt-add-channel-input')?.focus(), 20);
 };
 window.setYoutubeChannelView = (view) => {
  const next = view === 'table' ? 'table' : 'cards';
  state.youtube.channelView = next;
  try { localStorage.setItem('monarr_yt_view', next); } catch (_) {}
  syncYoutubeViewButtons();
  renderYoutubeChannels();
 };
 window.enableMediaFeedsModule = async () => {
  try {
   await apiJson('/api/v1/modules/media-feeds/toggle', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ enabled: true }),
   });
   toast('Background YouTube polling enabled', 'ok');
   loadYoutube();
  } catch (e) {
   toast('Enable failed: ' + (e && e.message ? e.message : e), 'bad');
  }
 };
 window.saveYoutubeOAuthConfig = async () => {
  const clientId = (document.getElementById('yt-client-id')?.value || '').trim();
  const clientSecret = (document.getElementById('yt-client-secret')?.value || '').trim();
  const redirectUri = (document.getElementById('yt-redirect-uri')?.value || '').trim();
  if (!clientId) { toast('Enter a Google OAuth Client ID first', 'warn'); return; }
  await withBusyButton('yt-save-oauth-btn', 'Saving...', async () => {
   try {
    await apiJson('/api/v1/youtube/oauth/config', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({
      client_id: clientId,
      client_secret: (clientSecret && clientSecret !== '[REDACTED]') ? clientSecret : null,
      redirect_uri: redirectUri || null,
     }),
    });
    toast('OAuth credentials saved', 'ok');
    loadYoutube();
   } catch (e) {
    toast('Save failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.cancelYoutubeDeviceAuth = () => {
  clearYoutubeDeviceTimers();
  document.getElementById('yt-device-box')?.classList.add('hidden');
 };
 window.startYoutubeDeviceAuth = async () => {
  clearYoutubeDeviceTimers();
  await withBusyButton('yt-device-auth-btn', 'Starting...', async () => {
   try {
    const res = await apiJson('/api/v1/youtube/oauth/device/start', { method: 'POST' });
    const box = document.getElementById('yt-device-box');
    const codeEl = document.getElementById('yt-device-code');
    const linkEl = document.getElementById('yt-device-link');
    const statusEl = document.getElementById('yt-device-status');
    const cdEl = document.getElementById('yt-device-countdown');
    state.youtube.deviceCode = res.user_code || '';
    state.youtube.devicePollDelayMs = Math.max(5000, Number(res.interval || 5) * 1000);
    state.youtube.deviceExpiresAt = Date.now() + Math.max(60, Number(res.expires_in || 1800)) * 1000;
    if (codeEl) codeEl.textContent = res.user_code || '----';
    if (linkEl && res.verification_url) linkEl.href = res.verification_url;
    if (statusEl) statusEl.textContent = 'Waiting for Google authorization...';
    if (box) box.classList.remove('hidden');

    const updateCountdown = () => {
     if (!cdEl) return;
     const rem = Math.max(0, Math.floor((state.youtube.deviceExpiresAt - Date.now()) / 1000));
     const mm = String(Math.floor(rem / 60)).padStart(2, '0');
     const ss = String(rem % 60).padStart(2, '0');
     cdEl.textContent = rem > 0 ? `Expires in ${mm}:${ss}` : 'Code expired';
    };
    updateCountdown();
    state.youtube.deviceCountdownTimer = setInterval(updateCountdown, 1000);

    const scheduleNextPoll = () => {
     state.youtube.devicePollTimer = setTimeout(async () => {
      try {
       const poll = await apiJson('/api/v1/youtube/oauth/device/poll', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ device_code: res.device_code }),
       });
       if (poll.status === 'connected') {
        clearYoutubeDeviceTimers();
        if (box) box.classList.add('hidden');
        state.youtube.oauthOpen = false;
        toast('YouTube connected! Syncing your subscriptions...', 'ok');
        await window.syncYoutubeSubscriptions();
        return;
       }
       if (poll.status === 'expired' || poll.status === 'denied') {
        clearYoutubeDeviceTimers();
        if (statusEl) statusEl.textContent = poll.error || poll.status;
        return;
       }
       if (poll.slow_down) {
        state.youtube.devicePollDelayMs = Math.min(state.youtube.devicePollDelayMs + 5000, 30000);
       }
      } catch (_) {}
      scheduleNextPoll();
     }, state.youtube.devicePollDelayMs);
    };
    scheduleNextPoll();
   } catch (e) {
    toast('Device sign-in failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.copyYoutubeDeviceCode = async () => {
  const code = state.youtube.deviceCode || '';
  if (!code) return;
  try {
   await navigator.clipboard.writeText(code);
   toast('Device code copied', 'ok');
  } catch (_) {}
 };
 window.startYoutubeWebAuth = async () => {
  await withBusyButton('yt-web-auth-btn', 'Opening...', async () => {
   try {
    const redirectUri = (document.getElementById('yt-redirect-uri')?.value || '').trim();
    const res = await apiJson('/api/v1/youtube/oauth/start', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ redirect_uri: redirectUri || null }),
    });
    if (res.auth_url) {
     window.open(res.auth_url, '_blank', 'noopener');
     toast('Complete Google sign-in in the opened tab, then click Sync Subs', 'info');
    }
   } catch (e) {
    toast('Web OAuth start failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.disconnectYoutubeOAuth = () => {
  const acct = getYoutubeConnectedAccount(state.youtube.status);
  openYoutubeConfirmModal({
   title: 'Disconnect YouTube Account?',
   message: 'Revokes stored OAuth tokens from Monarr. Your channel selections and downloaded files stay intact.',
   detail: acct ? acct.account_label : null,
   confirmLabel: 'Disconnect Account',
   danger: true,
   onConfirm: async () => {
    clearYoutubeDeviceTimers();
    await apiJson('/api/v1/youtube/oauth/disconnect', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
    toast('YouTube account disconnected', 'ok');
    state.youtube.oauthOpen = true;
    await loadYoutube();
   },
  });
 };
 window.syncYoutubeSubscriptions = async () => {
  await withBusyButton('yt-sync-subs-btn', 'Syncing...', async () => {
   try {
    const res = await apiJson('/api/v1/youtube/subscriptions/sync', { method: 'POST' });
    const s = res.summary || {};
    toast(`Synced ${s.total_fetched || 0} subscriptions (${s.added || 0} new)`, 'ok');
    await loadYoutube();
   } catch (e) {
    toast('Sync failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.pollYoutubeChannels = async () => {
  await withBusyButton('yt-poll-enabled-btn', 'Polling...', async () => {
   try {
    const res = await apiJson('/api/v1/youtube/poll', { method: 'POST' });
    toast(`Polled ${res.channels_polled || 0} enabled channels (${res.videos_queued || 0} queued)`, 'ok');
    await loadYoutube();
    refreshBadges();
   } catch (e) {
    toast('Poll failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.runYoutubeQueue = async () => {
  await withBusyButton('yt-run-queue-btn', 'Running...', async () => {
   try {
    const res = await apiJson('/api/v1/youtube/queue/run', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
    toast(`Queue run: ${res.succeeded || 0} downloaded, ${res.failed || 0} failed`, res.failed ? 'warn' : 'ok');
    await loadYoutube();
    refreshBadges();
   } catch (e) {
    toast('Queue run failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.onYoutubeGrabKeydown = (ev) => {
  if (ev.key === 'Enter') { ev.preventDefault(); window.grabYoutubeUrl(); }
 };
 window.grabYoutubeUrl = async () => {
  const inp = document.getElementById('yt-grab-url');
  const qSel = document.getElementById('yt-grab-quality');
  const url = (inp?.value || '').trim();
  if (!url) { toast('Paste a URL to download', 'warn'); return; }
  await withBusyButton('yt-grab-submit-btn', 'Queueing...', async () => {
   try {
    await apiJson('/api/v1/youtube/grab', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ url, quality: qSel?.value || null }),
    });
    if (inp) inp.value = '';
    toast('Added to yt-dlp download queue', 'ok');
    window.setYoutubeSubtab('videos', true);
    refreshBadges();
   } catch (e) {
    toast('Grab failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.setYoutubeSubtab = (sub, forceRefresh = false) => {
  state.youtube.subtab = sub === 'videos' ? 'videos' : 'channels';
  const chBtn = document.getElementById('yt-subtab-channels');
  const vidBtn = document.getElementById('yt-subtab-videos');
  chBtn?.classList.toggle('active', state.youtube.subtab === 'channels');
  vidBtn?.classList.toggle('active', state.youtube.subtab === 'videos');
  chBtn?.setAttribute('aria-selected', state.youtube.subtab === 'channels' ? 'true' : 'false');
  vidBtn?.setAttribute('aria-selected', state.youtube.subtab === 'videos' ? 'true' : 'false');
  document.getElementById('yt-view-channels')?.classList.toggle('hidden', state.youtube.subtab !== 'channels');
  document.getElementById('yt-view-videos')?.classList.toggle('hidden', state.youtube.subtab !== 'videos');
  if (forceRefresh || !state.youtube.loaded) {
   loadYoutube();
  } else {
   syncYoutubeViewButtons();
   syncYoutubeBulkBar();
   if (state.youtube.subtab === 'channels') renderYoutubeChannels();
   else renderYoutubeVideos();
  }
 };
 window.onYoutubeChannelFilterChange = () => debounce('yt-ch-filter', () => {
  state.youtube.q = document.getElementById('yt-ch-search')?.value || '';
  renderYoutubeChannels();
 }, 120);
 window.selectAllVisibleYoutubeChannels = () => {
  for (const ch of filteredYoutubeChannels()) state.youtube.selected.add(ch.channel_id);
  syncYoutubeBulkBar();
  renderYoutubeChannels();
 };
 window.clearYoutubeChannelSelection = () => {
  state.youtube.selected.clear();
  state.youtube.lastCheckedIdx = null;
  syncYoutubeBulkBar();
  renderYoutubeChannels();
 };
 window.bulkSelectYoutubeChannels = async (enabled) => {
  const ids = Array.from(state.youtube.selected);
  if (ids.length === 0) { toast('Select at least one channel first', 'warn'); return; }
  await withBusyButton(enabled ? 'yt-bulk-enable-btn' : 'yt-bulk-disable-btn', 'Updating...', async () => {
   try {
    const res = await apiJson('/api/v1/youtube/channels/bulk-select', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ channel_ids: ids, download_enabled: enabled, set_cutoff_if_empty: true }),
    });
    toast(`${enabled ? 'Enabled' : 'Disabled'} ${res.updated || 0} channels`, 'ok');
    await loadYoutube();
   } catch (e) {
    toast('Bulk select failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.onYoutubeAddChannelKeydown = (ev) => {
  if (ev.key === 'Enter') { ev.preventDefault(); window.addYoutubeChannel(); }
 };
 window.addYoutubeChannel = async () => {
  const inp = document.getElementById('yt-add-channel-input');
  const raw = (inp?.value || '').trim();
  if (!raw) { toast('Enter a @handle, URL, or UC... channel ID', 'warn'); return; }
  await withBusyButton('yt-add-channel-btn', 'Adding...', async () => {
   try {
    await apiJson('/api/v1/youtube/channels', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ input: raw, download_enabled: true }),
    });
    if (inp) inp.value = '';
    toast('Channel added & enabled', 'ok');
    await loadYoutube();
   } catch (e) {
    toast('Add channel failed: ' + (e && e.message ? e.message : e), 'bad');
   }
  });
 };
 window.onYoutubeVideoFilterChange = () => debounce('yt-vid-filter', () => {
  state.youtube.vq = document.getElementById('yt-vid-search')?.value || '';
  state.youtube.vchannel = document.getElementById('yt-vid-channel')?.value || '';
  loadYoutube();
 }, 200);
 window.addEventListener('message', (ev) => {
  if (ev.origin === window.location.origin && ev.data && ev.data.type === 'monarr-youtube-oauth' && ev.data.ok) {
   state.youtube.oauthOpen = false;
   toast('YouTube OAuth connected!', 'ok');
   if (state.activeTab === 'youtube') loadYoutube();
  }
 });
 async function loadCalendar(force = false) {
  syncCalendarControls();
  const cal = state.calendar;
  const win = computeCalendarWindow(cal.view, cal.anchorDate, cal.weekStart);
  const covered = !force
   && cal.loadedRange
   && cal.loadedRange.includeUnmonitored === cal.includeUnmonitored
   && cal.loadedRange.horizonMode === cal.horizonMode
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
     + `&include_unmonitored=${cal.includeUnmonitored ? 'true' : 'false'}`
     + `&horizon_overlay=${encodeURIComponent(cal.horizonMode)}`;
    const d = await apiJson(url, { abortKey: 'view:transfers' });
    cal.items = d.items || [];
    cal.horizonStats = d.horizon_stats || null;
    cal.loadedRange = {
     start: fetchStart,
     end: fetchEnd,
     includeUnmonitored: cal.includeUnmonitored,
     horizonMode: cal.horizonMode,
    };
    const badge = document.getElementById('nav-badge-calendar');
    if (badge) {
     badge.textContent = String(cal.items.length);
     badge.classList.remove('hidden');
    }
    const radarBadge = document.getElementById('cal-radar-ops-badge');
    if (radarBadge && cal.horizonStats) {
     const openConf = cal.horizonStats.open_conflicts || 0;
     radarBadge.textContent = String(openConf);
     radarBadge.classList.toggle('hidden', openConf <= 0);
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
   if (cal.hideRealityTalk && meta.isNoiseShowType) continue;
   if (cal.hotOnly && meta.heatScore < 55) continue;
   if (meta.isOverlay) {
    if (cal.horizonMode === 'off') continue;
    if (meta.kind === 'movie' && !cal.showHorizonMovies) continue;
    if (meta.kind === 'tv') {
     if (meta.isNewSeries && !cal.showNewSeries) continue;
     if (meta.isSeasonPremiere && !cal.showSeasonPremieres) continue;
     if (!meta.isNewSeries && !meta.isSeasonPremiere && cal.horizonMode === 'premieres') continue;
    }
   }
   if (qNeedle) {
    const hay = `${meta.primaryTitle} ${meta.secondaryTitle} ${meta.metaText} ${meta.badgeText} ${meta.flags.join(' ')}`.toLowerCase();
    if (!hay.includes(qNeedle)) continue;
   }
   inWindow.push({ raw, meta });
  }
  const counts = { all: inWindow.length, missing: 0, today: 0, upcoming: 0, downloaded: 0, radar: 0 };
  for (const entry of inWindow) {
   if (entry.meta.stateKey === 'missing') counts.missing++;
   else if (entry.meta.stateKey === 'today') counts.today++;
   else if (entry.meta.stateKey === 'upcoming') counts.upcoming++;
   else if (entry.meta.stateKey === 'downloaded') counts.downloaded++;
   else if (entry.meta.stateKey === 'radar') counts.radar++;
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
  if (counts.radar > 0 || state.calendar.statusFilter === 'radar') {
   defs.push({ id: 'radar', label: 'Horizon Radar', dot: 'radar', count: counts.radar });
  }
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
 function renderCalendarFlags(meta, maxFlags = 3) {
  const badges = [];
  const fset = new Set(meta.flags || []);
  if (meta.isBingeDrop) badges.push(el('span', { class: 'cal-flag cal-flag-binge', text: 'Binge Drop' }));
  if (meta.isNewSeries) badges.push(el('span', { class: 'cal-flag cal-flag-new', text: 'New Series' }));
  else if (meta.isSeasonPremiere) {
   const sLbl = meta.shortBadge && meta.shortBadge.startsWith('S') ? `${meta.shortBadge.slice(0, 3)} Premiere` : 'Premiere';
   badges.push(el('span', { class: 'cal-flag cal-flag-premiere', text: sLbl }));
  }
  if (fset.has('finale')) badges.push(el('span', { class: 'cal-flag cal-flag-finale', text: 'Finale' }));
  if (fset.has('limited')) badges.push(el('span', { class: 'cal-flag cal-flag-limited', text: 'Limited' }));
  if (fset.has('special')) badges.push(el('span', { class: 'cal-flag cal-flag-limited', text: 'Special' }));
  if (meta.langCode) badges.push(el('span', { class: 'cal-flag cal-flag-lang', text: meta.langCode }));
  if (fset.has('streaming')) badges.push(el('span', { class: 'cal-flag cal-flag-stream', text: 'Streaming' }));
  const shown = badges.slice(0, maxFlags);
  return shown.length > 0 ? el('div', { class: 'cal-flags-row' }, ...shown) : null;
 }
 function renderCalendarCard(entry, opts = {}) {
  const { raw, meta } = entry;
  const catId = raw.catalog_item_id || (raw.source !== 'horizon' ? raw.id : null);
  const showDatePill = Boolean(opts.showDate);
  const todayKey = opts.todayKey || localTodayKey();
  const heatEl = renderHeatMeter(meta.heatScore, meta.heatSignals, meta.rating, { compact: false });
  const breakdown = opts.showBreakdown ? formatHeatBreakdown(meta.heatScore, meta.heatSignals, meta.rating) : '';

  const actionBtns = [];
  if (catId) {
   actionBtns.push(el('button', {
    class: 'btn sm',
    type: 'button',
    onclick: (ev) => {
     ev.stopPropagation();
     window.openInteractiveSearch(catId, raw.node_id ? { node_id: raw.node_id } : {});
    },
   }, 'Search'));
  } else if (meta.isOverlay && raw.title_id) {
   actionBtns.push(el('button', {
    class: 'btn sm primary',
    type: 'button',
    onclick: (ev) => {
     ev.stopPropagation();
     window.trackHorizonTitle(raw.title_id);
    },
   }, '+ Track'));
   if (raw.imdb_id && /^tt\d+$/.test(raw.imdb_id)) {
    actionBtns.push(el('a', {
     class: 'btn sm',
     href: `https://www.imdb.com/title/${encodeURIComponent(raw.imdb_id)}/`,
     target: '_blank',
     rel: 'noopener noreferrer',
     onclick: (ev) => ev.stopPropagation(),
     text: 'IMDb',
    }));
   }
   actionBtns.push(el('button', {
    class: 'btn sm',
    type: 'button',
    onclick: (ev) => {
     ev.stopPropagation();
     window.hideHorizonTitle(raw.title_id);
    },
   }, 'Hide'));
  }

  let bingeDetails = null;
  if (meta.isBingeDrop && Array.isArray(meta.bingeEpisodes)) {
   bingeDetails = el('details', {
    class: 'cal-binge-details',
    onclick: (ev) => ev.stopPropagation(),
   },
    el('summary', { text: `View ${meta.bingeEpisodes.length} episodes` }),
    el('div', { class: 'cal-binge-ep-list' },
     ...meta.bingeEpisodes.map(ep => el('div', { class: 'cal-binge-ep-row' },
      el('span', { class: 'mono small', text: `${ep.meta.shortBadge} ${ep.meta.secondaryTitle || ''}`.trim() }),
      pill(ep.meta.label, ep.meta.tone)
     ))
    )
   );
  }

  return makeKeyboardActivatable(el('article', {
   class: `cal-card ${meta.rail}`,
   onclick: () => catId && openItemDrawer(meta.kind, catId),
  },
   el('div', { class: 'cal-card-top' },
    el('div', { style: 'min-width:0;display:flex;flex-direction:column;gap:4px;' },
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      pill(meta.shortBadge, meta.kind === 'tv' ? 'info' : 'violet'),
      heatEl,
      meta.rating ? pill(`\u2605 ${meta.rating.toFixed(1)}`, 'muted') : null,
      showDatePill ? pill(`${meta.dateKey} (${formatRelativeDay(meta.dateKey, todayKey)})`, 'muted') : null
     ),
     el('div', { class: 'cal-card-title', text: meta.primaryTitle }),
     meta.secondaryTitle ? el('div', { class: 'cal-card-sub', text: meta.secondaryTitle }) : null,
     renderCalendarFlags(meta, 3),
     opts.showOverview && raw.overview ? el('div', { class: 'small muted', text: cleanMarkupText(raw.overview) }) : null,
     breakdown ? el('div', { class: 'cal-heat-breakdown', text: breakdown }) : null
    ),
    pill(meta.label, meta.tone)
   ),
   bingeDetails,
   el('div', { class: 'cal-card-meta' },
    el('span', { class: 'small muted trunc', text: meta.metaText || (meta.kind === 'tv' ? 'TV Series' : 'Movie') }),
    actionBtns.length > 0 ? el('div', { class: 'flex', style: 'gap:6px;' }, ...actionBtns) : null
   )
  ), () => catId && openItemDrawer(meta.kind, catId));
 }
 function renderCalendar() {
  syncCalendarControls();
  const cal = state.calendar;
  const { win, todayKey, counts, visible } = getFilteredCalendarItems();
  const collapsed = collapseBingeDrops(visible);
  const titleEl = document.getElementById('cal-period-title');
  if (titleEl) titleEl.textContent = formatCalendarPeriodTitle(cal.view, cal.anchorDate, win);
  const summaryEl = document.getElementById('cal-summary');
  if (summaryEl) {
   summaryEl.textContent = `${visible.length} of ${counts.all} event(s) · ${win.start} to ${win.end}`;
  }
  renderCalendarStatusChips(counts);
  const stage = document.getElementById('cal-stage');
  if (!stage) return;
  if (cal.view === 'month') renderCalendarMonth(stage, win, todayKey, collapsed);
  else if (cal.view === 'week') renderCalendarWeek(stage, win, todayKey, collapsed);
  else if (cal.view === 'agenda') renderCalendarAgenda(stage, todayKey, collapsed);
  else renderCalendarForecast(stage, todayKey, collapsed);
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
   if (dayEntries.some(e => e.meta.stateKey === 'radar')) dotStates.push('radar');
   if (dayEntries.some(e => e.meta.stateKey === 'downloaded')) dotStates.push('downloaded');
   const maxShown = 3;
   const shown = dayEntries.slice(0, maxShown);
   const overflow = dayEntries.length - shown.length;
   cells.push(makeKeyboardActivatable(el('div', {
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
      ...dotStates.slice(0, 4).map(st => el('span', { class: 'cal-dot ' + st })),
      dayEntries.length > 0 ? el('span', { class: 'cal-micro-count', text: dayEntries.length }) : null
     )
    ),
    el('div', { class: 'cal-cell-events' },
     ...shown.map(({ raw, meta }) => {
      const catId = raw.catalog_item_id || (raw.source !== 'horizon' ? raw.id : null);
      const compactHeat = meta.heatScore > 0
       ? renderHeatMeter(meta.heatScore, meta.heatSignals, meta.rating, { compact: true })
       : null;
      return el('button', {
       class: `cal-cell-ev ${meta.rail}`,
       type: 'button',
       title: `${meta.primaryTitle}${meta.secondaryTitle ? ' — ' + meta.secondaryTitle : ''} (${meta.label}${meta.heatScore > 0 ? ' · Heat ' + meta.heatScore : ''})`,
       onclick: (ev) => {
        ev.stopPropagation();
        state.calendar.selectedDate = ymd;
        if (catId) openItemDrawer(meta.kind, catId);
        else renderCalendar();
       },
      },
       el('span', { class: 'cal-cell-tag', text: meta.shortBadge }),
       el('span', { class: 'cal-cell-title', text: meta.primaryTitle }),
       compactHeat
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
   ), () => window.selectCalendarDay(ymd)));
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
     : selectedEntries.map(entry => renderCalendarCard(entry, { todayKey, showBreakdown: true, showOverview: true })))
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
       const heatCompact = meta.heatScore > 0
        ? renderHeatMeter(meta.heatScore, meta.heatSignals, meta.rating, { compact: true })
        : null;
       let footAction = null;
       if (catId) {
        footAction = el('button', {
         class: 'btn sm',
         type: 'button',
         onclick: (ev) => {
          ev.stopPropagation();
          window.openInteractiveSearch(catId, raw.node_id ? { node_id: raw.node_id } : {});
         },
        }, 'Search');
       } else if (meta.isOverlay && raw.title_id) {
        footAction = el('button', {
         class: 'btn sm primary',
         type: 'button',
         onclick: (ev) => {
          ev.stopPropagation();
          window.trackHorizonTitle(raw.title_id);
         },
        }, '+ Track');
       }
       return makeKeyboardActivatable(el('article', {
        class: `cal-week-card ${meta.rail}`,
        onclick: () => catId && openItemDrawer(meta.kind, catId),
       },
        el('div', { class: 'row', style: 'gap:4px;flex-wrap:wrap;' },
         el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;' },
          pill(meta.shortBadge, meta.kind === 'tv' ? 'info' : 'violet'),
          heatCompact
         ),
         pill(meta.label, meta.tone)
        ),
        el('div', { class: 'cal-week-card-title', text: meta.primaryTitle }),
        meta.secondaryTitle ? el('div', { class: 'small muted trunc', text: meta.secondaryTitle }) : null,
        renderCalendarFlags(meta, 2),
        el('div', { class: 'row', style: 'margin-top:auto;padding-top:4px;' },
         el('span', { class: 'small muted trunc', text: meta.airTimeLocal || meta.metaText || '' }),
         footAction
        )
       ), () => catId && openItemDrawer(meta.kind, catId));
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
  const radarCount = rows.filter(r => r.meta.stateKey === 'radar').length;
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
     radarCount > 0 ? pill(`${radarCount} on radar`, 'info') : null,
     dlCount > 0 ? pill(`${dlCount} downloaded`, 'ok') : null
    )
   ),
   el('div', { class: 'cal-cards-grid' }, ...rows.map(r => renderCalendarCard(r, { todayKey, showBreakdown: true })))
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
  const radar = [];
  const next7 = [];
  const later = [];
  const acquired = [];
  for (const entry of visible) {
   const { dateKey, stateKey } = entry.meta;
   // Hard invariant: untracked Horizon overlay items NEVER enter Needs Attention (missing).
   if (stateKey === 'missing') missing.push(entry);
   else if (stateKey === 'radar') radar.push(entry);
   else if (stateKey === 'downloaded') acquired.push(entry);
   else if (dateKey === todayKey) todayItems.push(entry);
   else if (dateKey > todayKey && dateKey <= weekHorizon) next7.push(entry);
   else if (dateKey > weekHorizon) later.push(entry);
   else acquired.push(entry);
  }
  // Newest missing releases first for immediate triage; hottest radar premieres first
  missing.sort((a, b) => b.meta.dateKey.localeCompare(a.meta.dateKey));
  radar.sort((a, b) => ((b.meta.heatScore || 0) - (a.meta.heatScore || 0)) || a.meta.dateKey.localeCompare(b.meta.dateKey));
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
    el('div', { class: 'cal-cards-grid' }, ...entries.map(e => renderCalendarCard(e, { showDate: true, todayKey, showBreakdown: true })))
   );
  };
  const sections = [
   makeSection('Needs Attention — Aired & Missing', 'bad', missing, 'is-urgent'),
   makeSection('Dropping Today', 'warn', todayItems, 'is-today'),
   makeSection('Hot Premieres & Returning Ahead', 'info', radar, 'is-radar'),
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
      el('div', { class: 'cal-cards-grid' }, ...acquired.map(e => renderCalendarCard(e, { showDate: true, todayKey, showBreakdown: true })))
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
  return makeKeyboardActivatable(el('div', {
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
  ), () => id && openItemDrawer(meta.kind, id));
 }
 // ---- HORIZON RADAR OPS DRAWER ----
 function syncHorizonDrawerTabs() {
  const sub = state.horizon.sub || 'recent';
  document.querySelectorAll('#horizon-drawer-tabs .chip').forEach(b => {
   b.classList.toggle('active', b.dataset.hsub === sub);
  });
 }
 window.openHorizonDrawer = (sub) => {
  if (sub && ['recent', 'conflicts', 'sources'].includes(sub)) {
   state.horizon.sub = sub;
  }
  state.horizon.open = true;
  document.getElementById('horizon-drawer')?.classList.remove('hidden');
  pushModal('horizon-drawer', window.closeHorizonDrawer);
  syncHorizonDrawerTabs();
  loadHorizonDrawer();
 };
 window.closeHorizonDrawer = () => {
  popModal('horizon-drawer');
  state.horizon.open = false;
  document.getElementById('horizon-drawer')?.classList.add('hidden');
 };
 window.setHorizonDrawerSub = (sub) => {
  if (!['recent', 'conflicts', 'sources'].includes(sub)) return;
  state.horizon.sub = sub;
  syncHorizonDrawerTabs();
  loadHorizonDrawer();
 };
 window.onHorizonDrawerFilterChange = () => {
  debounce('horizon-drawer', loadHorizonDrawer, 180);
 };
 async function refreshHorizonSurface() {
  refreshBadges();
  if (state.activeTab === 'calendar' || state.calendar.loadedRange) {
   await loadCalendar(true);
  }
  const drawer = document.getElementById('horizon-drawer');
  if (drawer && !drawer.classList.contains('hidden')) {
   await loadHorizonDrawer();
  }
 }
 window.trackHorizonTitle = async (titleId) => {
  try {
   await apiJson(`/api/v1/horizon/titles/${encodeURIComponent(titleId)}/track`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: '{}',
   });
   toast('Added title to Monarr tracking', 'ok');
   await refreshHorizonSurface();
  } catch (_) {}
 };
 window.hideHorizonTitle = async (titleId) => {
  try {
   await apiJson(`/api/v1/horizon/titles/${encodeURIComponent(titleId)}/state`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ curation_state: 'ignored' }),
   });
   toast('Hidden from Horizon radar', 'ok');
   await refreshHorizonSurface();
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
 function safePosterUrl(url) {
  if (typeof url !== 'string') return null;
  if (url.startsWith('https://')) return url;
  if (url.startsWith('/api/v1/artwork/') && !url.includes('..') && !url.startsWith('//')) return url;
  return null;
 }
 function makeBackdropFallback(card) {
  return el('div', {
   class: 'horizon-backdrop-fallback',
   style: `background:${bannerGradient(card.title || card.title_id || 'horizon')};`,
   text: cleanMarkupText(card.network || card.studio || card.distributor) || (card.kind === 'movie' ? 'Movie' : 'TV Series'),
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
  const langCode = shortLanguageCode(card.language);
  if (langCode) leftBadges.appendChild(pill(langCode, 'muted'));
  const rightBadges = el('div', { class: 'flex', style: 'gap:4px;flex-wrap:wrap;align-items:center;' });
  if (Number(card.heat_score || 0) > 0) {
   rightBadges.appendChild(renderHeatMeter(card.heat_score, card.heat_signals, card.rating, { compact: false }));
  }
  if (card.rating != null && Number(card.rating) > 0) {
   rightBadges.appendChild(pill(`\u2605 ${Number(card.rating).toFixed(1)}`, 'muted'));
  }
  if (card.popularity_users != null && card.popularity_users > 0) {
   rightBadges.appendChild(pill(`${Number(card.popularity_users).toLocaleString()} users`, 'warn'));
  }
  backdropEl.appendChild(el('div', { class: 'horizon-badges-top' }, leftBadges, rightBadges));
  const titleLine = formatTitleWithYear(card.title || 'Untitled', card.year);
  const subLine = cleanMarkupText([card.network || card.studio || card.distributor, card.genre, card.show_type].filter(Boolean).join(' // '));
  backdropEl.appendChild(
   el('div', { class: 'horizon-backdrop-overlay' },
    el('strong', { style: 'color:#fff;font-size:14.5px;line-height:1.25;', text: titleLine }),
    subLine ? el('span', { class: 'small', style: 'color:rgba(255,255,255,.78);', text: subLine }) : null
   )
  );
  const epTag = card.kind === 'tv' && card.season != null && card.episode != null
   ? `S${String(card.season).padStart(2, '0')}E${String(card.episode).padStart(2, '0')}`
   : null;
  const schedText = cleanMarkupText(card.air_schedule
   || (card.release_time_utc
    ? `${fmtDate(card.release_time_utc)}${epTag ? ' \u2022 ' + epTag : ''}${card.episode_title ? ' \u2014 ' + card.episode_title : ''}`
    : 'Schedule TBA'));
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
  const cleanOverview = cleanMarkupText(card.overview || '');
  const synEl = cleanOverview
   ? el('div', {
     class: 'horizon-syn',
     text: cleanOverview,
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
 function makeSelectWithOptions(id, values, currentVal, allLabel, onchange) {
  const opts = [el('option', { value: '', text: allLabel })];
  const seen = new Set();
  for (const val of (values || [])) {
   if (!val || seen.has(val)) continue;
   seen.add(val);
   opts.push(el('option', { value: val, text: val, selected: val === currentVal }));
  }
  if (currentVal && !seen.has(currentVal)) {
   opts.push(el('option', { value: currentVal, text: currentVal, selected: true }));
  }
  const sel = el('select', { id, onchange: (ev) => onchange(ev.target.value) }, ...opts);
  sel.value = currentVal || '';
  return sel;
 }
 async function loadHorizonDrawer() {
  syncHorizonDrawerTabs();
  const body = document.getElementById('horizon-drawer-body');
  const subtitle = document.getElementById('horizon-drawer-subtitle');
  if (!body) return;
  try {
   if (state.horizon.sub === 'recent') {
    const params = new URLSearchParams();
    if (state.horizon.kind) params.set('kind', state.horizon.kind);
    if (state.horizon.network) params.set('network', state.horizon.network);
    if (state.horizon.genre) params.set('genre', state.horizon.genre);
    if (state.horizon.hideInLibrary) params.set('hide_in_library', 'true');
    params.set('sort', state.horizon.sort === 'popularity' ? 'popularity' : 'recent');
    if (state.horizon.q) params.set('q', state.horizon.q);
    params.set('limit', '60');
    const d = await apiJson('/api/v1/horizon/recent?' + params.toString());
    const items = d.items || [];
    if (subtitle) {
     subtitle.textContent = `${d.total ?? items.length} recently added TV & Movie titles on radar`;
    }
    const kindSel = el('select', {
     id: 'hdrawer-kind',
     onchange: (ev) => { state.horizon.kind = ev.target.value; window.onHorizonDrawerFilterChange(); },
    },
     el('option', { value: '', text: 'All Media', selected: !state.horizon.kind }),
     el('option', { value: 'tv', text: 'TV Series', selected: state.horizon.kind === 'tv' }),
     el('option', { value: 'movie', text: 'Movies', selected: state.horizon.kind === 'movie' })
    );
    kindSel.value = state.horizon.kind || '';
    const sortSel = el('select', {
     id: 'hdrawer-sort',
     onchange: (ev) => { state.horizon.sort = ev.target.value || 'popularity'; window.onHorizonDrawerFilterChange(); },
    },
     el('option', { value: 'popularity', text: 'Sort: Popularity', selected: state.horizon.sort !== 'recent' }),
     el('option', { value: 'recent', text: 'Sort: Recent', selected: state.horizon.sort === 'recent' })
    );
    sortSel.value = state.horizon.sort === 'recent' ? 'recent' : 'popularity';
    const hideCheck = el('input', {
     id: 'hdrawer-hide-lib',
     type: 'checkbox',
     onchange: (ev) => { state.horizon.hideInLibrary = Boolean(ev.target.checked); window.onHorizonDrawerFilterChange(); },
    });
    hideCheck.checked = Boolean(state.horizon.hideInLibrary);
    const searchInp = el('input', {
     id: 'hdrawer-search',
     type: 'text',
     placeholder: 'Filter Horizon...',
     value: state.horizon.q || '',
     oninput: (ev) => { state.horizon.q = ev.target.value; window.onHorizonDrawerFilterChange(); },
     style: 'min-width:150px;flex:1;',
    });
    const filterBar = el('div', { class: 'subbox flex', style: 'gap:8px;flex-wrap:wrap;padding:10px;' },
     kindSel,
     makeSelectWithOptions('hdrawer-network', d.available_networks, state.horizon.network, 'All Networks', (v) => {
      state.horizon.network = v;
      window.onHorizonDrawerFilterChange();
     }),
     makeSelectWithOptions('hdrawer-genre', d.available_genres, state.horizon.genre, 'All Genres', (v) => {
      state.horizon.genre = v;
      window.onHorizonDrawerFilterChange();
     }),
     sortSel,
     el('label', { class: 'flex small soft', style: 'gap:4px;cursor:pointer;' }, hideCheck, el('span', { text: 'Hide In-Library' })),
     searchInp
    );
    body.replaceChildren(
     filterBar,
     items.length === 0
      ? el('div', { class: 'empty-state', text: 'No recent Horizon additions match these filters. Click "Sync Now" to collect releases.' })
      : el('div', { class: 'horizon-grid' }, ...items.map(renderHorizonCard))
    );
   } else if (state.horizon.sub === 'conflicts') {
    const d = await apiJson('/api/v1/horizon/conflicts?status=open&limit=50');
    const items = d.items || [];
    if (subtitle) subtitle.textContent = `${items.length} open conflict(s) needing review`;
    if (!items.length) {
     body.replaceChildren(el('div', { class: 'empty-state', text: 'No open Horizon conflicts.' }));
     return;
    }
    body.replaceChildren(...items.map(c =>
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
         el('span', { text: formatTitleWithYear(cand.title, cand.year) }),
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
    if (subtitle) {
     subtitle.textContent = `Titles: ${st.stats?.titles_total ?? 0} | Curator: ${st.curator_backend} (${st.curator_enabled ? 'enabled' : 'disabled'})`;
    }
    body.replaceChildren(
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
   await refreshHorizonSurface();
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
   await refreshHorizonSurface();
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
   await refreshHorizonSurface();
  } catch (_) {}
 };
 // ---- WANTED & ACTIVITY ----
 window.setWantedSub = (sub) => {
  if (!WANTED_SUB_TITLES[sub]) sub = 'missing';
  state.wanted.sub = sub;
  state.wanted.stage = '';
  state.wanted.offset = 0;
  document.querySelectorAll('#wanted-subtabs .seg-btn').forEach(b => b.classList.toggle('active', b.dataset.wsub === sub));
  document.getElementById('wanted-filter-bar').classList.toggle('hidden', sub !== 'missing' && sub !== 'unreleased' && sub !== 'cutoff');
  const chipsBox = document.getElementById('wanted-stage-chips');
  if (chipsBox) chipsBox.classList.toggle('hidden', sub !== 'unreleased');
  const heading = document.getElementById('wanted-heading');
  if (heading) heading.textContent = WANTED_SUB_TITLES[sub] || 'Wanted & Activity';
  const summaryEl = document.getElementById('wanted-summary');
  if (summaryEl) summaryEl.textContent = 'Loading...';
  if (state.activeTab === 'wanted') {
   document.getElementById('topbar-title').textContent = WANTED_SUB_TITLES[sub] || 'Wanted & Activity';
   if (!state._inPopstate && window.history && window.history.replaceState) {
    const targetHash = ['queue', 'history', 'blocklist'].includes(sub) ? `#activity/${sub}` : `#wanted/${sub}`;
    if (window.location.hash !== targetHash) {
     try {
      window.history.replaceState({ tab: 'wanted', sub }, '', targetHash);
     } catch (_) {}
    }
   }
  }
  syncNavTree();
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
  const summaryEl = document.getElementById('wanted-summary');
  const sub = state.wanted.sub;
  pager.replaceChildren();
  if (chipsBox && sub !== 'unreleased') chipsBox.replaceChildren();
  try {
   if (sub === 'missing' || sub === 'unreleased' || sub === 'cutoff') {
    const url = `/api/v1/wanted/${sub}?offset=${state.wanted.offset}&limit=${state.wanted.limit}` +
     (state.wanted.kind ? '&kind=' + encodeURIComponent(state.wanted.kind) : '') +
     (sub === 'unreleased' && state.wanted.stage ? '&stage=' + encodeURIComponent(state.wanted.stage) : '') +
     (state.wanted.q ? '&q=' + encodeURIComponent(state.wanted.q) : '');
    const d = await apiJson(url, { abortKey: 'view:wanted' });
    const items = d.items || [];
    state.wanted.total = d.total ?? d.count ?? items.length;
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
     const hasFilter = Boolean(state.wanted.q || state.wanted.kind || state.wanted.stage);
     box.replaceChildren(
      el('div', { class: 'empty-state view-stack', style: 'gap:10px;align-items:center;' },
       el('div', { text: hasFilter ? `No ${sub} items match current filter.` : `No ${sub} items right now.` }),
       hasFilter ? el('button', {
        type: 'button',
        class: 'btn sm primary',
        text: 'Clear Filters',
        onclick: () => {
         state.wanted.q = ''; state.wanted.kind = ''; state.wanted.stage = ''; state.wanted.offset = 0;
         const ws = document.getElementById('wanted-search'); if (ws) ws.value = '';
         const wk = document.getElementById('wanted-kind'); if (wk) wk.value = '';
         loadWanted();
        },
       }) : null
      )
     );
    } else if (sub === 'unreleased') {
     box.replaceChildren(el('div', { class: 'table-wrap' },
      el('table', {},
       el('thead', {}, el('tr', {},
        el('th', { text: 'Kind' }), el('th', { text: 'Title' }), el('th', { text: 'Stage' }), el('th', { text: 'Expected Release' }), el('th', { text: 'Actions' })
       )),
       el('tbody', {}, ...items.map(it => {
        const ttl = it.kind === 'tv'
         ? `${cleanTitleDisplay(it.series_title || '-')} · S${String(it.season ?? 0).padStart(2, '0')}E${String(it.episode ?? 0).padStart(2, '0')} — ${cleanMarkupText(it.episode_title || it.title || '')}`
         : formatTitleWithYear(it.title || '-', it.year);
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
         ? `${cleanTitleDisplay(it.series_title || '-')} · S${String(it.season ?? 0).padStart(2, '0')}E${String(it.episode ?? 0).padStart(2, '0')} — ${cleanMarkupText(it.episode_title || it.title || '')}`
         : formatTitleWithYear(it.title || '-', it.year);
        const rawIso = it.air_date || it.air_date_utc || it.release_date;
        const airVal = fmtDate(rawIso);
        const relAge = airVal !== '-' ? `${fmtRelative(rawIso)} · ${airVal}` : (it.status || '-');
        const statusCell = sub === 'cutoff'
         ? el('td', {},
           el('div', { class: 'flex' },
            it.current_quality
             ? pill(it.current_quality, 'warn')
             : pill('Cutoff unmet (No file)', 'muted'),
            airVal !== '-' ? el('span', { class: 'mono small muted', text: airVal }) : null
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
    const d = await apiJson('/api/v1/activity/queue', { abortKey: 'view:wanted' });
    const items = d.items || [];
    if (summaryEl) {
     summaryEl.textContent = `${Number(d.total ?? items.length).toLocaleString()} active item(s) in download queue`;
    }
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
    const rows = await apiJson('/api/v1/activity/history?limit=100', { abortKey: 'view:wanted' });
    if (summaryEl) {
     summaryEl.textContent = `${Number((rows || []).length).toLocaleString()} recent grab & import event(s)`;
    }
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
   const rows = await apiJson('/api/v1/activity/blocklist', { abortKey: 'view:wanted' });
   if (summaryEl) {
    summaryEl.textContent = `${Number((rows || []).length).toLocaleString()} blocklisted release(s)`;
   }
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
 window.toggleBtPanel = (forceOpen) => {
  const panel = document.getElementById('bt-panel');
  if (!panel) return;
  const next = typeof forceOpen === 'boolean' ? forceOpen : panel.classList.contains('hidden');
  state.transfers.btPanelOpen = next;
  panel.classList.toggle('hidden', !next);
  const btn = document.getElementById('bt-panel-toggle-btn');
  if (btn) btn.classList.toggle('active', next);
  if (next) loadBtPanel();
 };
 window.setBtPanelTab = (tab) => {
  state.transfers.btPanelTab = tab === 'dials' ? 'dials' : 'telemetry';
  document.querySelectorAll('#bt-panel-tabs .seg-btn').forEach(b => {
   b.classList.toggle('active', b.dataset.btview === state.transfers.btPanelTab);
  });
  renderBtPanel();
 };
 async function loadBtPanel() {
  const body = document.getElementById('bt-panel-body');
  if (!body) return;
  body.replaceChildren(el('div', { class: 'small muted', text: 'Loading Native BT telemetry and tuning dials...' }));
  const [telRes, dialsRes] = await Promise.allSettled([
   apiJson('/api/v1/transfers/bt-telemetry'),
   apiJson('/api/v1/transfers/bt-dials'),
  ]);
  state.transfers.btTelemetry = telRes.status === 'fulfilled' ? telRes.value : { error: telRes.reason?.message || 'Native BT telemetry unavailable' };
  state.transfers.btDials = dialsRes.status === 'fulfilled' ? dialsRes.value : { error: dialsRes.reason?.message || 'Native BT dials unavailable' };
  renderBtPanel();
 }
 window.loadBtPanel = loadBtPanel;
 function renderBtPanel() {
  const body = document.getElementById('bt-panel-body');
  const strictPill = document.getElementById('bt-strict-pill');
  if (!body) return;
  const tel = state.transfers.btTelemetry;
  const dialsData = state.transfers.btDials;
  if (strictPill && tel && !tel.error) {
   const strictOn = Boolean(tel.strict_private_mode_active);
   strictPill.className = 'pill ' + (strictOn ? 'ok' : 'warn');
   strictPill.textContent = strictOn ? 'Strict Private Mode: ON' : 'Strict Private Mode: OFF';
  } else if (strictPill) {
   strictPill.className = 'pill muted';
   strictPill.textContent = 'Native BT Offline';
  }
  if (state.transfers.btPanelTab === 'dials') {
   if (!dialsData || dialsData.error) {
    body.replaceChildren(el('div', { class: 'empty-state', text: dialsData?.error || 'Native BT dials unavailable (enable bt-native module).' }));
    return;
   }
   const specs = Array.isArray(dialsData.specs) ? dialsData.specs : [];
   const currentDials = dialsData.dials || {};
   const canary = dialsData.canary || null;
   const inputs = {};
   const dialsGrid = specs.length > 0
    ? el('div', { class: 'cards-grid' }, ...specs.map(spec => {
       const curVal = currentDials[spec.key] ?? spec.default_value ?? 0;
       const inp = el('input', {
        type: 'number',
        min: spec.min != null ? String(spec.min) : '0',
        max: spec.max != null ? String(spec.max) : '',
        value: String(curVal),
        disabled: state.mutationsLocked,
        style: 'width:110px;padding:4px 8px;',
       });
       inputs[spec.key] = { inp, orig: Number(curVal) };
       return el('div', { class: 'subbox view-stack', style: 'gap:4px;' },
        el('div', { class: 'row' },
         el('strong', { class: 'small mono', text: spec.key }),
         pill(spec.unit || 'val', 'muted')
        ),
        spec.description ? el('div', { class: 'small muted', text: spec.description }) : null,
        el('div', { class: 'row' },
         el('span', { class: 'small mono muted', text: `Range ${spec.min ?? 0}–${spec.max ?? '∞'}` }),
         inp
        )
       );
      }))
    : el('div', { class: 'small muted', text: 'No dial specifications returned.' });
   body.replaceChildren(
    el('div', { class: 'subbox row', style: 'flex-wrap:wrap;gap:8px;' },
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      pill(`Epoch: ${dialsData.tuning_epoch ?? 0}`, 'info'),
      pill(dialsData.auto_tune_enabled ? 'RL Auto-Tune: ON' : 'RL Auto-Tune: OFF', dialsData.auto_tune_enabled ? 'ok' : 'muted'),
      dialsData.reward_ema != null ? pill(`Reward EMA: ${fmtFloat(dialsData.reward_ema, 3)}`, 'info') : null,
      canary ? pill('Canary Trial Active', 'warn') : null
     ),
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      el('button', {
       type: 'button',
       class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
       disabled: state.mutationsLocked,
       text: 'Apply Canary Patch',
       onclick: async (ev) => {
        const patch = {};
        for (const [k, obj] of Object.entries(inputs)) {
         const v = Number(obj.inp.value);
         if (Number.isFinite(v) && v !== obj.orig) patch[k] = Math.round(v);
        }
        if (Object.keys(patch).length === 0) {
         toast('Adjust at least one dial value before patching', 'warn');
         return;
        }
        await withBusyButton(ev.currentTarget, 'Patching...', async () => {
         await apiJson('/api/v1/transfers/bt-dials', {
          method: 'PATCH',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ patch, canary_ttl_secs: 120, reason: 'UI manual tune' }),
         });
         toast(`Applied canary dial patch (${Object.keys(patch).length} dial(s))`, 'ok');
         loadBtPanel();
        });
       },
      }),
      el('button', {
       type: 'button',
       class: 'btn sm ok' + (state.mutationsLocked ? ' btn-locked' : ''),
       disabled: state.mutationsLocked || !canary,
       text: 'Commit Canary',
       onclick: async (ev) => withBusyButton(ev.currentTarget, 'Committing...', async () => {
        await apiJson('/api/v1/transfers/bt-dials/commit', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
        toast('Committed Native BT canary dials', 'ok');
        loadBtPanel();
       }),
      }),
      el('button', {
       type: 'button',
       class: 'btn sm bad' + (state.mutationsLocked ? ' btn-locked' : ''),
       disabled: state.mutationsLocked || !canary,
       text: 'Rollback Canary',
       onclick: async (ev) => withBusyButton(ev.currentTarget, 'Rolling back...', async () => {
        await apiJson('/api/v1/transfers/bt-dials/rollback', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
        toast('Rolled back Native BT canary dials', 'warn');
        loadBtPanel();
       }),
      })
     )
    ),
    state.mutationsLocked ? el('div', { class: 'hint-box', style: 'margin-top:0;', text: 'Shadow Read-Only lock is active — dial mutations, commits, and rollbacks are blocked until unlocked.' }) : null,
    dialsGrid
   );
   return;
  }
  if (!tel || tel.error) {
   body.replaceChildren(el('div', { class: 'empty-state', text: tel?.error || 'Native BT telemetry unavailable (enable bt-native module).' }));
   return;
  }
  const strictOn = Boolean(tel.strict_private_mode_active);
  const c = tel.counters || {};
  const dc = tel.disk_cache || {};
  body.replaceChildren(
   el('div', { class: 'subbox row', style: 'flex-wrap:wrap;gap:8px;' },
    el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
     pill(tel.listener_running ? `Port ${tel.listen_port} Listening` : 'Listener Stopped', tel.listener_running ? 'ok' : 'bad'),
     pill(`Torrents: ${fmtCount(tel.active_torrents)} (${fmtCount(tel.downloading_torrents)} DL / ${fmtCount(tel.seeding_torrents)} Seed)`, 'info'),
     pill(`Peers: ${fmtCount(tel.connected_peers_total)}`, 'ok'),
     pill(`Banned IPs: ${fmtCount(tel.banned_ips_count)}`, (tel.banned_ips_count || 0) > 0 ? 'warn' : 'muted'),
     tel.process_rss_bytes ? pill(`RSS: ${fmtBytes(tel.process_rss_bytes)}`, 'muted') : null
    ),
    el('button', {
     type: 'button',
     class: 'btn sm' + (strictOn && state.mutationsLocked ? ' btn-locked' : ''),
     disabled: strictOn && state.mutationsLocked,
     text: strictOn ? 'Disable Strict Private Mode' : 'Enable Strict Private Mode',
     onclick: async (ev) => withBusyButton(ev.currentTarget, 'Updating...', async () => {
      await apiJson('/api/v1/transfers/bt-strict-mode', {
       method: 'POST',
       headers: { 'Content-Type': 'application/json' },
       body: JSON.stringify({ enabled: !strictOn }),
      });
      toast(`Strict Private Mode ${!strictOn ? 'enabled' : 'disabled'}`, 'ok');
      loadBtPanel();
     }),
    })
   ),
   el('div', { class: 'two-col' },
    el('div', { class: 'subbox view-stack', style: 'gap:4px;' },
     el('strong', { class: 'small', text: 'Engine & Compliance' }),
     el('div', { class: 'small mono muted', text: `Peer ID: ${tel.peer_id_prefix || '-'} · UA: ${tel.user_agent || '-'}` }),
     el('div', { class: 'small mono muted', text: `Private Mode: ${tel.private_tracker_mode || '-'} · DHT Socket: ${tel.dht_socket_running ? 'Running' : 'Disabled'}` }),
     el('div', { class: 'small mono muted', text: `Uptime: ${fmtCount(tel.uptime_secs)}s · Epoch: ${tel.tuning_epoch ?? 0}` })
    ),
    el('div', { class: 'subbox view-stack', style: 'gap:4px;' },
     el('strong', { class: 'small', text: 'Disk Cache & Counters' }),
     el('div', { class: 'small mono muted', text: `Cache Hit/Miss: ${fmtCount(dc.hits)} / ${fmtCount(dc.misses)} · Used: ${fmtBytes(dc.used_bytes)}` }),
     el('div', { class: 'small mono muted', text: `Timeouts: ${fmtCount(c.dial_connect_timeouts)} · Half-Open Sat: ${fmtCount(c.half_open_saturated_count)}` })
    )
   )
  );
 }
 window.openTransferInspector = async (infoHash) => {
  if (!infoHash) return;
  state.drawer = { kind: 'transfer', itemId: infoHash, sub: 'main', data: null };
  document.getElementById('detail-drawer').classList.remove('hidden');
  pushModal('detail-drawer', window.closeDrawer);
  document.getElementById('drawer-title').textContent = 'Transfer Inspector';
  document.getElementById('drawer-subtitle').textContent = infoHash;
  document.getElementById('drawer-actions').replaceChildren();
  document.getElementById('drawer-tabs').replaceChildren();
  document.getElementById('drawer-body').replaceChildren(el('div', { class: 'muted', text: 'Inspecting transfer details...' }));
  try {
   const detail = await apiJson(`/api/v1/transfers/${encodeURIComponent(infoHash)}`);
   state.drawer.data = detail;
   const info = detail.info || {};
   document.getElementById('drawer-title').textContent = info.name || infoHash;
   document.getElementById('drawer-subtitle').textContent = `${info.backend || 'bt'} · ${info.tracker_domain || 'no tracker'} · ${infoHash}`;
   const tabs = [
    { id: 'main', label: 'Overview & Controls' },
    { id: 'trackers', label: `Trackers & Peers (${(detail.trackers || []).length}/${(detail.peers || []).length})` },
    { id: 'files', label: `Files (${(info.files || detail.files || []).length})` },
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
   await renderTransferInspectorBody(document.getElementById('drawer-body'), detail);
  } catch (e) {
   document.getElementById('drawer-body').replaceChildren(el('div', { class: 'alert-err', text: `Failed to inspect transfer: ${e?.message || 'error'}` }));
  }
 };
 async function renderTransferInspectorBody(body, detail) {
  if (!body || !detail) return;
  const info = detail.info || {};
  const hash = info.info_hash || state.drawer.itemId;
  const sub = state.drawer.sub || 'main';
  const locked = Boolean(state.mutationsLocked);
  const runCtrl = async (action, deletePolicy = undefined, btn = null) => {
   await withBusyButton(btn, action + '...', async () => {
    const payload = { action };
    if (deletePolicy) payload.delete_policy = deletePolicy;
    await apiJson(`/api/v1/transfers/${encodeURIComponent(hash)}/control`, {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify(payload),
    });
    toast(`Transfer ${action} succeeded`, 'ok');
    if (action === 'remove') {
     window.closeDrawer();
     loadTransfers();
    } else {
     await window.openTransferInspector(hash);
     loadTransfers();
    }
   });
  };
  if (sub === 'trackers') {
   const trackers = Array.isArray(detail.trackers) ? detail.trackers : [];
   const peers = Array.isArray(detail.peers) ? detail.peers : [];
   body.replaceChildren(
    el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
     el('strong', { class: 'small', text: `Trackers (${trackers.length})` }),
     trackers.length === 0
      ? el('div', { class: 'small muted', text: 'No trackers reported.' })
      : el('div', { class: 'table-wrap' },
         el('table', {},
          el('thead', {}, el('tr', {}, el('th', { text: 'Tier' }), el('th', { text: 'Status' }), el('th', { text: 'URL' }), el('th', { text: 'Message' }))),
          el('tbody', {}, ...trackers.map(tr => el('tr', {},
           el('td', { class: 'mono', text: tr.tier ?? '-' }),
           el('td', {}, pill(tr.status || 'unknown', tr.status === 'working' ? 'ok' : (tr.status === 'error' ? 'bad' : 'muted'))),
           el('td', { class: 'mono small', text: tr.url || '-' }),
           el('td', { class: 'small muted', text: tr.msg || '-' })
          )))
         )
        )
    ),
    el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
     el('div', { class: 'row' },
      el('strong', { class: 'small', text: `Connected Peers Summary (${peers.length})` }),
      el('span', { class: 'small muted', text: `↓ ${fmtBytes(info.download_rate_bps || 0)}/s · ↑ ${fmtBytes(info.upload_rate_bps || 0)}/s` })
     ),
     peers.length === 0
      ? el('div', { class: 'small muted', text: 'No active peers connected.' })
      : el('div', { class: 'table-wrap' },
         el('table', {},
          el('thead', {}, el('tr', {}, el('th', { text: 'Client' }), el('th', { text: 'Progress' }), el('th', { text: 'Down' }), el('th', { text: 'Up' }), el('th', { text: 'Flags' }))),
          el('tbody', {}, ...peers.slice(0, 60).map(p => el('tr', {},
           el('td', { class: 'small', text: p.client || p.peer_id || 'Peer' }),
           el('td', { class: 'mono small', text: `${Math.round((p.progress || 0) * 100)}%` }),
           el('td', { class: 'mono small', text: `${fmtBytes(p.dl_rate_bps || 0)}/s` }),
           el('td', { class: 'mono small', text: `${fmtBytes(p.ul_rate_bps || 0)}/s` }),
           el('td', { class: 'mono small muted', text: p.flags || '-' })
          )))
         )
        )
    )
   );
   return;
  }
  if (sub === 'files') {
   const files = Array.isArray(info.files) ? info.files : (Array.isArray(detail.files) ? detail.files : []);
   body.replaceChildren(
    locked ? el('div', { class: 'hint-box', style: 'margin-top:0;', text: 'Runtime mutations are locked (Shadow Read-Only) — file priority changes are disabled until unlocked.' }) : null,
    files.length === 0
     ? el('div', { class: 'empty-state', text: 'No file list available for this transfer.' })
     : el('div', { class: 'table-wrap' },
        el('table', {},
         el('thead', {}, el('tr', {}, el('th', { text: 'File Path' }), el('th', { text: 'Size' }), el('th', { text: 'Progress' }), el('th', { text: 'Priority' }))),
         el('tbody', {}, ...files.map((f, idx) => {
          const fid = f.id ?? f.index ?? idx;
          const prioSel = el('select', { disabled: locked, style: 'padding:3px 6px;' },
           el('option', { value: '0', selected: f.priority === 0, text: 'Skip (0)' }),
           el('option', { value: '1', selected: f.priority == null || f.priority === 1, text: 'Normal (1)' }),
           el('option', { value: '6', selected: f.priority === 6, text: 'High (6)' }),
           el('option', { value: '7', selected: f.priority === 7, text: 'Maximal (7)' })
          );
          prioSel.addEventListener('change', async () => {
           try {
            await apiJson(`/api/v1/transfers/${encodeURIComponent(hash)}/file-priority`, {
             method: 'POST',
             headers: { 'Content-Type': 'application/json' },
             body: JSON.stringify({ file_ids: [fid], priority: Number(prioSel.value) }),
            });
            toast(`Updated file priority for #${fid}`, 'ok');
           } catch (_) {}
          });
          return el('tr', {},
           el('td', { class: 'mono small', style: 'max-width:340px;word-break:break-word;', text: f.path || f.name || '-' }),
           el('td', { class: 'mono small', text: fmtBytes(f.size_bytes) }),
           el('td', { class: 'mono small', text: `${Math.round((f.progress || 0) * 100)}%` }),
           el('td', {}, prioSel)
          );
         }))
        )
       )
   );
   return;
  }
  const pct = Math.round((info.progress || 0) * 100);
  const seedHrs = ((info.seed_time_secs || 0) / 3600).toFixed(1) + 'h';
  const polSel = el('select', { disabled: locked, style: 'padding:4px 8px;' },
   el('option', { value: 'safe_hardlink', text: 'Safe Hardlink (keep shared files)' }),
   el('option', { value: 'torrent_only', text: 'Torrent Entry Only (keep files)' }),
   el('option', { value: 'force_delete', text: 'Force Delete Files' })
  );
  let deleteArmed = false;
  const delBtn = el('button', {
   type: 'button',
   class: 'btn sm bad' + (locked ? ' btn-locked' : ''),
   disabled: locked,
   text: 'Delete Transfer',
   onclick: async () => {
    if (!deleteArmed) {
     deleteArmed = true;
     delBtn.textContent = 'Confirm Delete';
     return;
    }
    await runCtrl('remove', polSel.value, delBtn);
   },
  });
  body.replaceChildren(
   el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
    el('div', { class: 'row', style: 'flex-wrap:wrap;gap:8px;' },
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      pill(info.state || '-', info.state === 'seeding' ? 'ok' : (info.state === 'error' ? 'bad' : 'info')),
      pill(info.backend || 'bt', 'muted'),
      info.category ? pill(info.category, 'violet') : null,
      info.is_private ? pill('Private Tracker', 'info') : null
     ),
     el('span', { class: 'mono small', text: `${pct}% · ${fmtBytes(info.total_bytes)}` })
    ),
    el('div', { class: 'progress-track' }, el('div', { class: 'progress-fill ' + (pct === 100 ? '' : 'info'), style: `width:${pct}%;` })),
    el('div', { class: 'small mono muted', text: `Save Path: ${info.save_path || '-'}` }),
    el('div', { class: 'small mono muted', text: `Ratio: ${Number(info.ratio || 0).toFixed(2)} · Seed Time: ${seedHrs} · Uploaded: ${fmtBytes(info.uploaded_bytes)}` })
   ),
   el('div', { class: 'subbox view-stack', style: 'gap:10px;' },
    el('strong', { class: 'small', text: 'Transfer Controls' }),
    locked ? el('div', { class: 'hint-box', style: 'margin-top:0;', text: 'Runtime mutations are locked by Shadow Read-Only policy (`runtime_mutations_locked`). Pause, Resume, Recheck, Delete, and file priority changes require unlocking mutations in monarr.toml.' }) : null,
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
     el('button', { type: 'button', class: 'btn sm' + (locked ? ' btn-locked' : ''), disabled: locked, text: 'Pause', onclick: (ev) => runCtrl('pause', undefined, ev.currentTarget) }),
     el('button', { type: 'button', class: 'btn sm primary' + (locked ? ' btn-locked' : ''), disabled: locked, text: 'Resume', onclick: (ev) => runCtrl('resume', undefined, ev.currentTarget) }),
     el('button', { type: 'button', class: 'btn sm' + (locked ? ' btn-locked' : ''), disabled: locked, text: 'Recheck', onclick: (ev) => runCtrl('recheck', undefined, ev.currentTarget) })
    ),
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;padding-top:6px;border-top:1px solid var(--border);' },
     polSel,
     delBtn
    )
   )
  );
 }
 async function loadTransfers() {
  try {
   let url = `/api/v1/transfers?offset=${state.transfers.offset}&limit=${state.transfers.limit}`;
   if (state.transfers.q) url += '&q=' + encodeURIComponent(state.transfers.q);
   if (state.transfers.state) url += '&state=' + encodeURIComponent(state.transfers.state);
   const d = await apiJson(url, { abortKey: 'view:transfers' });
   const rows = d.transfers || [];
   state.transfers.total = d.total ?? rows.length;
   document.getElementById('transfers-summary').textContent = `${fmtCount(state.transfers.total)} transfers synced · Click any row to inspect & control`;
   const tb = document.getElementById('transfers-body');
   if (rows.length === 0) {
    const hasFilter = Boolean(state.transfers.q || state.transfers.state);
    tb.replaceChildren(el('tr', {}, el('td', { colspan: '6' },
     el('div', { class: 'empty-state view-stack', style: 'gap:10px;align-items:center;' },
      el('div', { text: hasFilter ? 'No transfers match current filter.' : 'No active transfers in queue.' }),
      hasFilter ? el('button', {
       type: 'button',
       class: 'btn sm primary',
       text: 'Clear Filters',
       onclick: () => {
        state.transfers.q = ''; state.transfers.state = ''; state.transfers.offset = 0;
        const ts = document.getElementById('transfer-search'); if (ts) ts.value = '';
        const tf = document.getElementById('transfer-state-filter'); if (tf) tf.value = '';
        loadTransfers();
       },
      }) : null
     )
    )));
   } else {
    tb.replaceChildren(...rows.map(t => {
     const pct = Math.round((t.progress || 0) * 100);
     const seedHrs = ((t.seed_time_secs || 0) / 3600).toFixed(1) + 'h';
     const stTone = t.state === 'seeding' ? 'ok' : (t.state === 'downloading' ? 'info' : (t.state === 'error' ? 'bad' : 'muted'));
     return makeKeyboardActivatable(el('tr', {
      class: 'clickable',
      onclick: () => t.info_hash && window.openTransferInspector(t.info_hash),
     },
      el('td', { class: 'name-col' },
       el('div', { class: 'trunc', style: 'font-weight:500;', text: t.name || t.info_hash }),
       el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
        el('span', { class: 'small muted trunc', text: `${t.tracker_domain || t.backend || '-'} · ${(t.info_hash || '').slice(0, 12)}` }),
        t.info_hash ? el('button', {
         class: 'btn sm',
         type: 'button',
         style: 'padding:1px 7px;font-size:11px;',
         title: 'Open this torrent on the Swarm Globe',
         onclick: (ev) => { ev.stopPropagation(); window.openTorrentOnGlobe(t.info_hash); },
        }, 'Globe') : null
       )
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
     ), () => t.info_hash && window.openTransferInspector(t.info_hash));
    }));
   }
   renderPager(document.getElementById('transfers-pager'), state.transfers.offset, state.transfers.limit, state.transfers.total, (off) => {
    state.transfers.offset = off;
    loadTransfers();
   });
   if (state.transfers.btPanelOpen) loadBtPanel();
  } catch (_) {}
 }
 // ---- INDEXERS & SCORER LAB ----
 const idxModalState = {
  presetsData: null,
  selectedPreset: null,
  fieldInputs: [],
 };

 function renderLegacyIndexerBanner(list) {
  const banner = document.getElementById('idx-legacy-banner');
  if (!banner) return;
  const nativeList = list.filter(ix => (ix.source_app || '') === 'native');
  const prowlarrList = list.filter(ix => (ix.source_app || '').toLowerCase().includes('prowlarr'));
  if (!prowlarrList.length) {
   banner.classList.add('hidden');
   banner.replaceChildren();
   return;
  }
  const nativeNames = new Set(nativeList.map(ix => String(ix.name || '').trim().toLowerCase()));
  const dupes = prowlarrList.filter(ix => nativeNames.has(String(ix.name || '').trim().toLowerCase()));
  if (!nativeList.length && !dupes.length) {
   banner.classList.add('hidden');
   banner.replaceChildren();
   return;
  }
  banner.classList.remove('hidden');
  banner.replaceChildren(
   el('strong', { text: dupes.length ? `Duplicate Prowlarr indexers detected (${dupes.length}): ` : 'Legacy Prowlarr indexers active alongside native APIs: ' }),
   el('span', {
    text: dupes.length
     ? `${dupes.map(d => d.name || d.id).join(', ')} are configured in both Native and Prowlarr. Native tracker APIs use Vault credentials and central rate limits; remove or disable Prowlarr duplicates to avoid double-querying.`
     : `${prowlarrList.length} Prowlarr-synced indexer(s) coexist with ${nativeList.length} native indexer(s). You can migrate remaining trackers via Add Indexer.`,
   })
  );
 }

 async function loadIndexers() {
  try {
   const d = await apiJson('/api/v1/indexers');
   const list = d.indexers || [];
   onbState.indexersList = list;
   document.getElementById('idx-summary').textContent = `${list.length} configured indexers`;
   renderLegacyIndexerBanner(list);
   const grid = document.getElementById('indexers-cards');
   grid.replaceChildren(...list.map(ix => {
    const st = ix.stats || {};
    const isNative = ix.source_app === 'native';
    const feedbackHost = el('div');
    const renderCardFeedback = (ok, rawMsg) => {
     const cleanMsg = formatIndexerTestMessage(rawMsg || (ok ? 'Healthy' : 'Test failed'));
     const recovery = ok ? null : findIndexerRecoveryAction(ix, cleanMsg);
     feedbackHost.replaceChildren(
      el('div', { class: `onb-idx-feedback ${ok ? 'ok' : 'bad'}` },
       el('div', { class: 'onb-idx-feedback-msg', text: cleanMsg }),
       recovery
        ? el('div', { class: 'onb-idx-feedback-actions' },
           el('button', {
            class: 'btn sm',
            type: 'button',
            text: recovery.label,
            onclick: () => recovery.run(),
           })
          )
        : null
      )
     );
    };
    return el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
     el('div', { class: 'row' },
      el('strong', { text: ix.name || ix.id }),
      pill(ix.circuit_open_until ? 'Circuit Open' : (ix.enabled ? 'Enabled' : 'Disabled'), ix.circuit_open_until ? 'bad' : (ix.enabled ? 'ok' : 'muted'))
     ),
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      ix.kind ? pill(ix.kind, 'accent') : null,
      pill(ix.source_app || 'manual', isNative ? 'ok' : 'info'),
      pill(ix.privacy || 'private', ix.privacy === 'private' ? 'violet' : 'muted'),
      pill('prio ' + (ix.priority ?? 25), 'muted')
     ),
     el('div', { class: 'mono small soft', text: `Queries: ${st.queries ?? 0} · Grabs: ${st.grabs ?? 0} · Failed: ${st.failedQueries ?? 0}` }),
     el('div', { class: 'row', style: 'gap:8px;' },
      el('span', { class: 'mono small muted trunc', text: ix.redacted_url || '-' }),
      el('div', { class: 'flex', style: 'gap:6px;flex-shrink:0;' },
       el('button', {
        class: 'btn sm',
        type: 'button',
        onclick: (ev) => withBusyButton(ev.currentTarget, 'Testing...', async () => {
         try {
          const rep = await apiJson(`/api/v1/indexers/${encodeURIComponent(ix.id)}/test`, { method: 'POST', silent: true });
          const ok = rep.ok !== false;
          const msg = formatIndexerTestMessage(ok ? (rep.message || 'Healthy') : (rep.error || rep.message || 'Test failed'));
          renderCardFeedback(ok, msg);
          toast(ok ? `${ix.name}: OK` : `${ix.name}: Test failed (see card)`, ok ? 'ok' : 'bad');
         } catch (e) {
          const msg = formatIndexerTestMessage(e.message || 'Connection failed');
          renderCardFeedback(false, msg);
          toast(`${ix.name}: Test failed (see card)`, 'bad');
         }
        }),
       }, 'Test'),
       isNative ? el('button', {
        class: 'btn sm',
        type: 'button',
        onclick: (ev) => window.deleteNativeIndexer(ix.id, ev.currentTarget),
       }, 'Delete') : null
      )
     ),
     feedbackHost
    );
   }));
  } catch (_) {}
 }
 window.loadIndexers = loadIndexers;

 async function fetchIndexerPresets(force = false) {
  if (!force && idxModalState.presetsData) return idxModalState.presetsData;
  const data = await apiJson('/api/v1/indexers/presets');
  idxModalState.presetsData = data || { presets: [], groups: [] };
  return idxModalState.presetsData;
 }

 function fallbackFieldsForPreset(preset) {
  const kind = String(preset?.kind || preset?.id || '').toLowerCase();
  if (kind === 'ptp') {
   return [
    { key: 'api_user', label: 'ApiUser', secret: true, required: true, placeholder: 'PTP ApiUser (sealed in Vault)' },
    { key: 'api_key', label: 'ApiKey', secret: true, required: true, placeholder: 'PTP ApiKey (sealed in Vault)' },
   ];
  }
  if (kind === 'hdbits' || kind === 'filelist') {
   return [
    { key: 'username', label: 'Username', secret: true, required: true, placeholder: 'Tracker username (sealed in Vault)' },
    { key: 'passkey', label: 'Passkey', secret: true, required: true, placeholder: 'Tracker passkey (sealed in Vault)' },
   ];
  }
  if (kind === 'rss') {
   return [
    { key: 'passkey', label: 'Feed Passkey / Token (Optional)', secret: true, required: false, placeholder: 'Optional RSS auth token (sealed in Vault)' },
   ];
  }
  return [
   { key: 'api_key', label: 'API Key', secret: true, required: true, placeholder: 'Paste API key (sealed in Vault)' },
  ];
 }

 function renderIndexerPresetPicker() {
  const box = document.getElementById('idx-preset-list');
  if (!box) return;
  const data = idxModalState.presetsData || { presets: [], groups: [] };
  const presets = Array.isArray(data.presets) ? data.presets : [];
  const groups = Array.isArray(data.groups) ? data.groups : [];
  const q = (document.getElementById('idx-preset-search')?.value || '').trim().toLowerCase();
  const filtered = presets.filter((p) => {
   if (!q) return true;
   const hay = [p.id, p.name, p.kind, p.group, p.hint, p.description].filter(Boolean).join(' ').toLowerCase();
   return hay.includes(q);
  });
  if (!filtered.length) {
   box.replaceChildren(el('div', { class: 'empty-state', text: presets.length ? 'No presets match your search.' : 'No indexer presets available.' }));
   return;
  }
  const byGroup = new Map();
  for (const p of filtered) {
   const gKey = p.group || 'other';
   if (!byGroup.has(gKey)) byGroup.set(gKey, []);
   byGroup.get(gKey).push(p);
  }
  const orderedKeys = [];
  for (const g of groups) {
   const k = typeof g === 'string' ? g : (g.id || g.key);
   if (k && byGroup.has(k) && !orderedKeys.includes(k)) orderedKeys.push(k);
  }
  for (const k of byGroup.keys()) {
   if (!orderedKeys.includes(k)) orderedKeys.push(k);
  }
  const sections = orderedKeys.map((gKey) => {
   const gMeta = groups.find(g => (typeof g === 'string' ? g : (g.id || g.key)) === gKey);
   const gLabel = (typeof gMeta === 'object' && gMeta) ? (gMeta.label || gMeta.title || gKey) : gKey;
   const gItems = byGroup.get(gKey) || [];
   return el('div', { class: 'view-stack', style: 'gap:8px;' },
    el('div', { class: 'small soft', style: 'font-weight:700;text-transform:uppercase;letter-spacing:0.04em;', text: gLabel }),
    el('div', { class: 'preset-grid' }, ...gItems.map((p) =>
     el('button', {
      type: 'button',
      class: 'preset-card' + (idxModalState.selectedPreset?.id === p.id ? ' active' : ''),
      onclick: () => selectIndexerPreset(p),
     },
      el('div', { class: 'flex', style: 'justify-content:space-between;gap:6px;width:100%;' },
       el('strong', { text: p.name || p.id }),
       pill(p.privacy || 'private', (p.privacy || 'private') === 'private' ? 'violet' : 'muted')
      ),
      el('div', { class: 'small muted', text: p.hint || p.description || p.default_url || p.kind || '' }),
      el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;margin-top:2px;' },
       p.kind ? pill(p.kind, 'info') : null,
       (p.default_rpm || p.requests_per_minute) ? pill(`${p.default_rpm || p.requests_per_minute} rpm`, 'muted') : null
      )
     )
    ))
   );
  });
  box.replaceChildren(...sections);
 }

 function selectIndexerPreset(preset) {
  idxModalState.selectedPreset = preset;
  document.getElementById('idx-preset-picker')?.classList.add('hidden');
  document.getElementById('idx-form-wrap')?.classList.remove('hidden');
  const titleEl = document.getElementById('idx-form-title');
  if (titleEl) titleEl.textContent = `Configure ${preset.name || preset.id}`;
  const hintEl = document.getElementById('idx-form-hint');
  const hintTxt = preset.hint || preset.description || '';
  if (hintEl) {
   hintEl.textContent = hintTxt;
   hintEl.classList.toggle('hidden', !hintTxt);
  }
  const nameEl = document.getElementById('idx-f-name');
  const urlEl = document.getElementById('idx-f-url');
  const prioEl = document.getElementById('idx-f-priority');
  const rpmEl = document.getElementById('idx-f-rpm');
  const catsEl = document.getElementById('idx-f-cats');
  const enEl = document.getElementById('idx-f-enabled');
  const huntEl = document.getElementById('idx-f-hunt');
  if (nameEl) nameEl.value = preset.name || preset.id || '';
  if (urlEl) urlEl.value = preset.default_url || preset.url || '';
  if (prioEl) prioEl.value = String(preset.default_priority ?? preset.priority ?? 25);
  if (rpmEl) rpmEl.value = String(preset.default_rpm ?? preset.requests_per_minute ?? 10);
  const rawCats = preset.default_categories ?? preset.categories ?? [];
  if (catsEl) catsEl.value = Array.isArray(rawCats) ? rawCats.join(', ') : String(rawCats || '');
  if (enEl) enEl.checked = true;
  if (huntEl) huntEl.checked = preset.default_hunt_enabled !== false;
  const resEl = document.getElementById('idx-form-result');
  if (resEl) resEl.textContent = '';

  const fields = Array.isArray(preset.fields) && preset.fields.length
   ? preset.fields
   : (Array.isArray(preset.credential_fields) && preset.credential_fields.length ? preset.credential_fields : fallbackFieldsForPreset(preset));
  idxModalState.fieldInputs = [];
  const fieldsBox = document.getElementById('idx-form-fields');
  if (fieldsBox) {
   fieldsBox.replaceChildren(...fields.map((f) => {
    const isExtra = Boolean(f.is_extra_param || f.extra_param);
    const isSecret = f.secret !== undefined ? Boolean(f.secret) : (!isExtra && f.type !== 'text');
    const inp = el('input', {
     type: isSecret ? 'password' : (f.type || 'text'),
     autocomplete: isSecret ? 'new-password' : 'off',
     value: isSecret ? '' : (f.default_value ?? ''),
     placeholder: isSecret
      ? (f.configured ? 'Saved in Vault (leave blank to keep, or enter new value)' : (f.placeholder || 'Paste secret (write-only, sealed in Vault)'))
      : (f.placeholder || ''),
    });
    idxModalState.fieldInputs.push({ key: f.key, label: f.label || f.key, el: inp, secret: isSecret, isExtra, required: Boolean(f.required) });
    return el('div', { class: 'view-stack', style: 'gap:4px;' },
     el('label', { class: 'small soft', text: `${f.label || f.key}${f.required ? ' *' : ''}${isSecret ? ' (Vault write-only)' : ''}` }),
     inp
    );
   }));
  }
 }

 window.showIndexerPresetPicker = () => {
  document.getElementById('idx-form-wrap')?.classList.add('hidden');
  document.getElementById('idx-preset-picker')?.classList.remove('hidden');
  renderIndexerPresetPicker();
 };
 window.filterIndexerPresets = () => renderIndexerPresetPicker();
 window.openAddIndexerModal = async (presetId) => {
  const modal = document.getElementById('indexer-add-modal');
  if (!modal) return;
  modal.classList.remove('hidden');
  pushModal('indexer-add-modal', window.closeAddIndexerModal);
  const searchEl = document.getElementById('idx-preset-search');
  if (searchEl) searchEl.value = '';
  const resEl = document.getElementById('idx-form-result');
  if (resEl) resEl.textContent = '';
  window.showIndexerPresetPicker();
  try {
   const data = await fetchIndexerPresets();
   renderIndexerPresetPicker();
   if (presetId) {
    const p = (data.presets || []).find(item => item.id === presetId || item.kind === presetId);
    if (p) selectIndexerPreset(p);
   }
  } catch (e) {
   const box = document.getElementById('idx-preset-list');
   if (box) box.replaceChildren(el('div', { class: 'alert-err', text: `Failed to load indexer presets: ${e.message}` }));
  }
 };
 window.closeAddIndexerModal = () => {
  popModal('indexer-add-modal');
  for (const f of idxModalState.fieldInputs) {
   if (f.el && f.secret) f.el.value = '';
  }
  idxModalState.fieldInputs = [];
  document.getElementById('indexer-add-modal')?.classList.add('hidden');
 };
 window.submitNativeIndexer = async (verify, btnEl = null) => {
  const preset = idxModalState.selectedPreset;
  if (!preset) return;
  const name = (document.getElementById('idx-f-name')?.value || '').trim();
  const url = (document.getElementById('idx-f-url')?.value || '').trim();
  const priority = parseInt(document.getElementById('idx-f-priority')?.value || '25', 10);
  const rpm = parseInt(document.getElementById('idx-f-rpm')?.value || '10', 10);
  const catsRaw = (document.getElementById('idx-f-cats')?.value || '').trim();
  const categories = catsRaw
   ? catsRaw.split(',').map(s => parseInt(s.trim(), 10)).filter(n => Number.isFinite(n) && n > 0)
   : [];
  const enabled = Boolean(document.getElementById('idx-f-enabled')?.checked);
  const hunt_enabled = Boolean(document.getElementById('idx-f-hunt')?.checked);
  const credentials = {};
  const extra_params = {};
  for (const f of idxModalState.fieldInputs) {
   const val = (f.el?.value || '').trim();
   if (f.secret && f.el) f.el.value = '';
   if (!val) continue;
   if (f.isExtra) extra_params[f.key] = val;
   else credentials[f.key] = val;
  }
  if (!name || !url) {
   toast('Name and URL are required', 'warn');
   return;
  }
  const out = document.getElementById('idx-form-result');
  const setIdxFormResult = (tone, message) => {
   if (!out) return;
   out.replaceChildren(el('div', {
    class: `vault-card-test-result ${tone}`,
    text: formatIndexerTestMessage(message),
   }));
  };
  setIdxFormResult('info', verify ? 'Saving & verifying live...' : 'Saving...');
  await withBusyButton(btnEl, verify ? 'Testing...' : 'Saving...', async () => {
   try {
    const res = await apiJson('/api/v1/indexers', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({
      preset_id: preset.id,
      name,
      kind: preset.kind || preset.id,
      url,
      priority: Number.isFinite(priority) ? priority : 25,
      requests_per_minute: Number.isFinite(rpm) ? rpm : 10,
      categories,
      enabled,
      hunt_enabled,
      privacy: preset.privacy || 'private',
      credentials,
      extra_params,
      verify: Boolean(verify),
     }),
    });
    clearIndexerTestsForTracker(preset.id || preset.kind);
    const vr = res.verify_result;
    if (vr && !vr.ok) {
     setIdxFormResult('bad', `Saved, but live verify failed: ${vr.error || vr.message || 'unknown error'}`);
     toast('Indexer saved; live test failed (see note)', 'warn');
    } else if (vr && vr.ok) {
     setIdxFormResult('ok', `Saved & verified: ${vr.message || 'OK'}`);
     toast(`${name} saved and verified`, 'ok');
     window.closeAddIndexerModal();
    } else {
     toast(`${name} saved with Vault credentials`, 'ok');
     window.closeAddIndexerModal();
    }
    await loadIndexers();
    if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
     await fetchOnboardingStatus(true).catch(() => {});
     renderOnboardingWizard();
    }
   } catch (e) {
    setIdxFormResult('bad', e.message || 'Save failed');
   }
  });
 };
 window.deleteNativeIndexer = async (id, btnEl = null) => {
  if (!id) return;
  await withBusyButton(btnEl, 'Removing...', async () => {
   try {
    await apiJson(`/api/v1/indexers/${encodeURIComponent(id)}`, { method: 'DELETE' });
    toast(`Removed native indexer ${id}`, 'ok');
    await loadIndexers();
    if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
     await fetchOnboardingStatus(true).catch(() => {});
     renderOnboardingWizard();
    }
   } catch (_) {}
  });
 };
 window.syncIndexers = async (btnEl = null) => {
  await withBusyButton(btnEl, 'Syncing...', async () => {
   try {
    const d = await apiJson('/api/v1/indexers/sync', { method: 'POST' });
    toast(`Synced indexers (${d.synced ?? d.total ?? 'ok'})`, 'ok');
    loadIndexers();
   } catch (_) {}
  });
 };
 window.loadScorerSample = () => {
  const inp = document.getElementById('lab-title');
  if (inp) {
   inp.value = 'Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR';
   window.runScorerLab();
  }
 };
 window.runScorerLab = async () => {
  const title = document.getElementById('lab-title').value.trim();
  const prof = document.getElementById('lab-profile').value;
  const out = document.getElementById('lab-output');
  if (!title) {
   if (out) {
    out.replaceChildren(
     el('div', { class: 'subbox flex', style: 'gap:10px;align-items:center;justify-content:space-between;flex-wrap:wrap;' },
      el('span', { class: 'small soft', text: 'Enter a release title above, or load the sample release to inspect parsing and Custom Format scoring.' }),
      el('button', { type: 'button', class: 'btn sm primary', text: 'Load & Evaluate Sample', onclick: () => window.loadScorerSample() })
     )
    );
   }
   return;
  }
  try {
   const d = await apiJson(`/api/v1/scoring/explain?title=${encodeURIComponent(title)}&profile=${encodeURIComponent(prof)}`);
   out.replaceChildren(
    renderScoreExplanationCard(d),
    el('details', { style: 'margin-top:8px;' },
     el('summary', { class: 'small muted', style: 'cursor:pointer;', text: 'Raw Decision Payload' }),
     el('pre', { class: 'code-out', style: 'margin-top:6px;', text: JSON.stringify(d, null, 2) })
    )
   );
  } catch (_) {}
 };
 // ---- HNR GUARDIAN ----
 const GUARDIAN_CLASS_LABELS = {
  all: 'All',
  protected_hn_r: 'Protected: HnR',
  protected_hnr: 'Protected: HnR',
  protected_hardlink: 'Protected: Hardlink',
  hardlink_protected: 'Protected: Hardlink',
  protected_bonus: 'Protected: Bonus',
  protected_tag: 'Protected: Tag',
  pending_reannounce: 'Pending Reannounce',
  active_downloading: 'Active Downloading',
  eligible_for_prune: 'Eligible Prune',
  eligible_prune: 'Eligible Prune',
  unregistered: 'Unregistered / Trumped',
 };
 function formatGuardianClassLabel(cls) {
  const raw = String(cls || '').trim();
  if (!raw) return '-';
  if (GUARDIAN_CLASS_LABELS[raw]) return GUARDIAN_CLASS_LABELS[raw];
  return raw.replace(/_/g, ' ').replace(/\b\w/g, ch => ch.toUpperCase());
 }
 function isGuardianProposal(e) {
  return e && (e.classification === 'unregistered' || e.classification === 'eligible_for_prune');
 }
 function getGuardianPolicy() {
  const sel = document.getElementById('guardian-delete-policy');
  return sel?.value || 'safe_hardlink';
 }
 function explainGuardianCandidate(e, policy = 'safe_hardlink') {
  const why = e?.classification === 'unregistered'
   ? 'Tracker no longer recognizes or has trumped this torrent, so it earns 0 bonus points and cannot seed.'
   : 'Seeding time and ratio obligations are satisfied, and no bonus-point permaseed, tag, or hardlink protection blocks removal.';
  const links = Number(e?.shared_hardlinks || 0);
  const effect = policy === 'torrent_only'
   ? 'With torrent_only, approving removes only the client entry and leaves files on disk untouched.'
   : (links > 0
    ? `With safe_hardlink, approving removes the client entry and download link while preserving ${links} shared library hardlink(s).`
    : 'With safe_hardlink, approving removes the client entry and its unshared download file(s).');
  return `${why} ${effect}`;
 }
 function getGuardianLiveLockReason(readiness) {
  if (!readiness) return '';
  if (readiness.lock_runtime_mutations) {
   return 'Live prune approval is blocked while general.lock_runtime_mutations = true.';
  }
  if (readiness.guardian?.lock_dry_run) {
   return 'Live prune approval is blocked while guardian.lock_dry_run = true.';
  }
  if (readiness.qbittorrent?.read_only) {
   return 'Live prune approval is blocked while clients.qbittorrent.read_only = true.';
  }
  return '';
 }
 function updateGuardianBadge(d) {
  const badge = document.getElementById('nav-badge-guardian');
  if (!badge) return;
  const pending = Number(d?.unregistered_count || 0) + Number(d?.eligible_prune_count || 0);
  badge.textContent = String(pending);
  badge.classList.remove('hidden');
 }
 async function loadOverviewGuardianBanner() {
  const banner = document.getElementById('overview-guardian-banner');
  if (!banner) return;
  try {
   const d = await apiGetDeduped('/api/v1/guardian/audit');
   updateGuardianBadge(d);
   const unreg = Number(d?.unregistered_count || 0);
   const elig = Number(d?.eligible_prune_count || 0);
   const pending = unreg + elig;
   if (pending <= 0) {
    banner.classList.add('hidden');
    return;
   }
   const parts = [];
   if (unreg > 0) parts.push(`${unreg} unregistered/trumped`);
   if (elig > 0) parts.push(`${elig} seeding-complete`);
   const autoPrune = Boolean(d?.auto_prune_enabled);
   banner.classList.remove('hidden');
   banner.replaceChildren(
    el('div', { style: 'min-width:220px;flex:1;' },
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      pill(`${pending} Prune Proposal${pending === 1 ? '' : 's'}`, 'warn'),
      el('strong', { text: 'Torrents Awaiting Manual Prune Review' })
     ),
     el('div', {
      class: 'small muted',
      style: 'margin-top:3px;',
      text: autoPrune
       ? `${parts.join(' · ')}. Scheduled auto-prune is opted in (dry_run = false, auto_prune = true); you can still review explanations or approve/keep items now in HnR Guardian.`
       : `${parts.join(' · ')}. Automatic background pruning is disabled — review explanations and approve or keep in HnR Guardian.`,
     })
    ),
    el('div', { class: 'flex', style: 'gap:8px;flex-shrink:0;' },
     el('button', {
      class: 'btn sm primary',
      type: 'button',
      text: 'Review & Approve in Guardian',
      onclick: () => window.showTab('guardian'),
     })
    )
   );
  } catch (_) {
   banner.classList.add('hidden');
  }
 }
 function renderGuardianPolicyBanner(d, readiness) {
  const banner = document.getElementById('guardian-policy-banner');
  if (!banner) return;
  const lockReason = getGuardianLiveLockReason(readiness);
  const autoPrune = Boolean(d?.auto_prune_enabled);
  const pending = Number(d?.unregistered_count || 0) + Number(d?.eligible_prune_count || 0);
  banner.replaceChildren(
   el('div', { style: 'min-width:220px;flex:1;' },
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
     pill(autoPrune ? 'Auto-Prune Enabled' : 'Manual-Approval Pruning Only', autoPrune ? 'warn' : 'ok'),
     el('strong', { text: 'All pruning is surfaced and explained before execution' }),
     pending > 0 ? pill(`${pending} pending review`, 'warn') : pill('0 pending', 'muted')
    ),
    el('div', {
     class: 'small muted',
     style: 'margin-top:4px;',
     text: autoPrune
      ? (lockReason
       ? `Scheduled auto-prune is opted in, but ${lockReason}`
       : 'Scheduled auto-prune is explicitly opted in ([guardian] auto_prune = true, dry_run = false). Candidates and explanations remain visible here for manual review too.')
      : (lockReason
       ? `Automatic background pruning is disabled. ${lockReason}`
       : 'Automatic background pruning is disabled (manual approval only). To opt into scheduled auto-pruning later, set [guardian] auto_prune = true with dry_run = false.'),
    })
   )
  );
 }
 function renderGuardianProposals() {
  const proposals = (state.guardian.entries || []).filter(isGuardianProposal);
  const validHashes = new Set(proposals.map(p => p.info_hash));
  state.guardian.selected = (state.guardian.selected || []).filter(h => validHashes.has(h));
  const selectedSet = new Set(state.guardian.selected);

  const policy = getGuardianPolicy();
  const lockReason = getGuardianLiveLockReason(state.guardian.readiness);
  const lockBox = document.getElementById('guardian-lock-hint');
  if (lockBox) {
   if (lockReason && proposals.length > 0) {
    lockBox.classList.remove('hidden');
    lockBox.textContent = lockReason;
   } else {
    lockBox.classList.add('hidden');
   }
  }

  const bulkBtn = document.getElementById('btn-guardian-approve-selected');
  if (bulkBtn) {
   bulkBtn.textContent = `Approve Selected (${selectedSet.size})`;
   bulkBtn.disabled = selectedSet.size === 0 || Boolean(lockReason);
  }

  const selectAllEl = document.getElementById('guard-select-all');
  if (selectAllEl) {
   selectAllEl.checked = proposals.length > 0 && selectedSet.size === proposals.length;
   selectAllEl.indeterminate = selectedSet.size > 0 && selectedSet.size < proposals.length;
  }

  const emptyEl = document.getElementById('guardian-proposals-empty');
  const wrapEl = document.getElementById('guardian-proposals-wrap');
  const bodyEl = document.getElementById('guardian-proposals-body');
  if (!bodyEl) return;

  if (proposals.length === 0) {
   if (emptyEl) emptyEl.classList.remove('hidden');
   if (wrapEl) wrapEl.classList.add('hidden');
   bodyEl.replaceChildren();
   return;
  }

  if (emptyEl) emptyEl.classList.add('hidden');
  if (wrapEl) wrapEl.classList.remove('hidden');

  bodyEl.replaceChildren(...proposals.map(e => {
   const isUnreg = e.classification === 'unregistered';
   const checked = selectedSet.has(e.info_hash);
   const approveBtn = el('button', {
    type: 'button',
    class: 'btn sm primary',
    text: 'Approve & Prune',
    disabled: Boolean(lockReason),
    onclick: () => approveGuardianPrune([e.info_hash], approveBtn),
   });
   return el('tr', {},
    el('td', {},
     el('input', {
      type: 'checkbox',
      'data-hash': e.info_hash,
      checked,
      'aria-label': `Select ${e.name || e.info_hash}`,
      onchange: (ev) => toggleGuardianRow(e.info_hash, ev.target.checked),
     })
    ),
    el('td', { style: 'max-width:260px;' },
     el('div', { class: 'trunc', text: e.name || e.info_hash }),
     el('div', { style: 'margin-top:4px;display:flex;gap:6px;align-items:center;flex-wrap:wrap;' },
      pill(formatGuardianClassLabel(e.classification), isUnreg ? 'bad' : 'warn'),
      el('span', { class: 'mono small muted', text: String(e.info_hash || '').slice(0, 10) })
     )
    ),
    el('td', { class: 'small soft', text: e.tracker_domain || '-' }),
    el('td', { style: 'max-width:420px;' },
     el('div', { class: 'small', text: e.reason || '-' }),
     el('div', { class: 'small muted', style: 'margin-top:4px;', text: explainGuardianCandidate(e, policy) })
    ),
    el('td', { class: 'mono small' },
     el('div', { text: `${Number(e.seed_time_hours || 0).toFixed(1)}h · r:${Number(e.ratio || 0).toFixed(2)}` }),
     el('div', { class: 'muted', text: `nlink:${e.shared_hardlinks ?? '?'}` })
    ),
    el('td', {}, approveBtn)
   );
  }));
 }
 function renderGuardianHistory() {
  const rows = state.guardian.history || [];
  const emptyEl = document.getElementById('guardian-history-empty');
  const wrapEl = document.getElementById('guardian-history-wrap');
  const bodyEl = document.getElementById('guardian-history-body');
  if (!bodyEl) return;

  if (rows.length === 0) {
   if (emptyEl) emptyEl.classList.remove('hidden');
   if (wrapEl) wrapEl.classList.add('hidden');
   bodyEl.replaceChildren();
   return;
  }

  if (emptyEl) emptyEl.classList.add('hidden');
  if (wrapEl) wrapEl.classList.remove('hidden');

  const nameByHash = new Map();
  for (const e of (state.guardian.entries || [])) {
   if (e.info_hash) nameByHash.set(String(e.info_hash).toLowerCase(), e.name || e.info_hash);
  }

  bodyEl.replaceChildren(...rows.map(r => {
   const isPruned = !r.dry_run && r.action === 'pruned';
   const hashKey = String(r.info_hash || '').toLowerCase();
   const releaseName = nameByHash.get(hashKey);
   const clsKey = String(r.classification || '')
    .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
    .toLowerCase();
   return el('tr', {},
    el('td', { class: 'mono small muted', text: fmtIrcTime(r.created_at) }),
    el('td', {}, pill(isPruned ? 'Approved & Pruned' : 'Proposed (Dry-Run)', isPruned ? 'warn' : 'info')),
    el('td', {}, pill(formatGuardianClassLabel(clsKey), clsKey === 'unregistered' ? 'bad' : 'muted')),
    el('td', { style: 'max-width:260px;' },
     el('div', { class: 'trunc', text: releaseName || String(r.info_hash || '').slice(0, 12) }),
     releaseName ? el('div', { class: 'mono small muted', text: String(r.info_hash || '').slice(0, 10) }) : null
    ),
    el('td', { class: 'small soft', text: r.reason || '-' })
   );
  }));
 }
 window.onGuardianPolicyChange = () => {
  renderGuardianProposals();
 };
 window.toggleGuardianSelectAll = (checked) => {
  const proposals = (state.guardian.entries || []).filter(isGuardianProposal);
  state.guardian.selected = checked ? proposals.map(p => p.info_hash) : [];
  renderGuardianProposals();
 };
 window.toggleGuardianRow = (hash, checked) => {
  const cur = new Set(state.guardian.selected || []);
  if (checked) cur.add(hash);
  else cur.delete(hash);
  state.guardian.selected = Array.from(cur);
  renderGuardianProposals();
 };
 async function approveGuardianPrune(hashes, btnEl = null) {
  const list = Array.isArray(hashes) ? hashes.filter(Boolean) : [];
  if (list.length === 0) return;
  const policy = getGuardianPolicy();
  const byHash = new Map((state.guardian.entries || []).map(e => [e.info_hash, e]));
  const sampleName = list.length === 1 ? (byHash.get(list[0])?.name || list[0]) : `${list.length} selected torrent(s)`;
  const policyDesc = policy === 'torrent_only'
   ? 'torrent_only (removes client entry only, keeps disk files)'
   : 'safe_hardlink (preserves shared library hardlinks)';
  if (!window.confirm(`Approve live prune for ${sampleName} using ${policyDesc}?`)) {
   return;
  }
  await withBusyButton(btnEl, 'Pruning...', async () => {
   try {
    const res = await apiJson('/api/v1/guardian/prune', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({
      dry_run: false,
      delete_policy: policy,
      info_hashes: list,
     }),
    });
    const prunedCount = Array.isArray(res.pruned) ? res.pruned.length : Number(res.pruned || 0);
    toast(`Approved & pruned ${prunedCount} torrent(s) (${res.policy_used || policy})`, prunedCount > 0 ? 'ok' : 'info');
    state.guardian.selected = (state.guardian.selected || []).filter(h => !list.includes(h));
    await loadGuardian();
    loadOverviewGuardianBanner();
   } catch (e) {
    toast(`Prune approval failed: ${e.message || e}`, 'err');
   }
  });
 }
 window.approveGuardianPrune = approveGuardianPrune;
 window.approveSelectedGuardianPrunes = (btnEl = null) => {
  return approveGuardianPrune(state.guardian.selected || [], btnEl);
 };
 async function loadGuardian() {
  try {
   const [d, stRep, histRep, readiness] = await Promise.all([
    apiJson('/api/v1/guardian/audit'),
    apiJson('/api/v1/storage/stats').catch(() => null),
    apiJson('/api/v1/guardian/history?limit=50').catch(() => null),
    apiJson('/api/v1/system/cutover-readiness').catch(() => null),
   ]);
   state.guardian.summary = d;
   state.guardian.entries = d.entries || [];
   state.guardian.history = Array.isArray(histRep?.entries) ? histRep.entries : [];
   state.guardian.readiness = readiness;
   state.guardian.offset = 0;
   const byCls = {};
   for (const e of state.guardian.entries) {
    byCls[e.classification] = (byCls[e.classification] || 0) + 1;
   }
   updateGuardianBadge(d);
   renderGuardianPolicyBanner(d, readiness);
   const st = stRep?.stats || {};
   const hardlinkCount = byCls.protected_hardlink ?? byCls.hardlink_protected ?? 0;
   const hardlinkCls = byCls.protected_hardlink != null ? 'protected_hardlink' : 'hardlink_protected';
   const unregCount = Number(d.unregistered_count ?? (byCls.unregistered || 0));
   const eligCount = Number(d.eligible_prune_count ?? (byCls.eligible_for_prune || 0));
   const pendingCount = unregCount + eligCount;
   const hardlinkSub = st.total_files > 0
    ? `${fmtCount(st.total_files)} files indexed · ${fmtCount(st.shared_hardlink_files || 0)} hardlinked · ${fmtBytes(st.saved_bytes)} saved`
    : 'Shared library inodes';
   const kpis = [
    { label: 'Pending Review', val: fmtCount(pendingCount), sub: 'Manual approval only — click proposals above', cls: unregCount > 0 ? 'unregistered' : 'eligible_for_prune' },
    { label: 'Unregistered / Trumped', val: fmtCount(unregCount), sub: '0 BP earned — safe to review', cls: 'unregistered' },
    { label: 'Bonus-Point Protected', val: fmtCount(d.protected_bonus_count ?? (byCls.protected_bonus || 0)), sub: 'Permaseed rules active', cls: 'protected_bonus' },
    { label: 'Tag Protected', val: fmtCount(byCls.protected_tag || 0), sub: 'keep / cross-seed rules', cls: 'protected_tag' },
    { label: 'Hardlink Protected', val: fmtCount(hardlinkCount), sub: hardlinkSub, cls: hardlinkCls },
   ];
   if (st.total_files !== undefined) {
    kpis.push({
     label: 'Disk Inodes Indexed',
     val: fmtCount(st.total_files),
     sub: `${fmtCount(st.unique_inodes || 0)} unique · ${fmtBytes(st.unique_bytes)} on disk`,
     cls: 'all',
    });
   }
   document.getElementById('guardian-kpis').replaceChildren(...kpis.map(k =>
    makeKeyboardActivatable(
     el('div', { class: 'kpi-card', onclick: () => { state.guardian.filter = k.cls; state.guardian.offset = 0; renderGuardianTable(); } },
      el('div', { class: 'kpi-label', text: k.label }),
      el('div', { class: 'kpi-val', text: k.val }),
      el('div', { class: 'kpi-sub', text: k.sub })
     ),
     () => { state.guardian.filter = k.cls; state.guardian.offset = 0; renderGuardianTable(); }
    )
   ));
   const chips = ['all', ...Object.keys(byCls).sort()];
   document.getElementById('guardian-chips').replaceChildren(...chips.map(c =>
    el('button', {
     class: 'chip' + (state.guardian.filter === c ? ' active' : ''),
     'data-gcls': c,
     text: c === 'all' ? `All (${state.guardian.entries.length})` : `${formatGuardianClassLabel(c)} (${byCls[c]})`,
     onclick: () => { state.guardian.filter = c; state.guardian.offset = 0; renderGuardianTable(); },
    })
   ));
   renderGuardianProposals();
   renderGuardianTable();
   renderGuardianHistory();
  } catch (_) {}
 }
 window.loadGuardian = loadGuardian;
 window.renderGuardianTable = () => {
  const q = (document.getElementById('guard-search')?.value || '').trim().toLowerCase();
  document.querySelectorAll('#guardian-chips .chip').forEach(c => {
   c.classList.toggle('active', c.dataset.gcls === state.guardian.filter);
  });
  const filtered = state.guardian.entries.filter(e =>
   (state.guardian.filter === 'all' || e.classification === state.guardian.filter) &&
   (!q || (e.name || '').toLowerCase().includes(q) || (e.tracker_domain || '').toLowerCase().includes(q))
  );
  const slice = filtered.slice(state.guardian.offset, state.guardian.offset + state.guardian.limit);
  const gBody = document.getElementById('guardian-body');
  if (slice.length === 0) {
   const hasFilter = Boolean(q || state.guardian.filter !== 'all');
   gBody.replaceChildren(
    el('tr', {}, el('td', { colspan: '6' },
     el('div', { class: 'empty-state view-stack', style: 'gap:10px;align-items:center;' },
      el('div', { text: hasFilter ? 'No guardian entries match current filter.' : 'No transfers audited yet.' }),
      hasFilter ? el('button', {
       type: 'button',
       class: 'btn sm primary',
       text: 'Reset Filter',
       onclick: () => {
        state.guardian.filter = 'all'; state.guardian.offset = 0;
        const gs = document.getElementById('guard-search'); if (gs) gs.value = '';
        renderGuardianTable();
       },
      }) : null
     )
    ))
   );
  } else {
   gBody.replaceChildren(...slice.map(e => {
    const clsTone = e.classification === 'unregistered'
     ? 'bad'
     : (e.classification === 'eligible_for_prune' || e.classification === 'eligible_prune'
      ? 'warn'
      : (e.classification?.includes('protected') ? 'ok' : 'info'));
    return el('tr', {},
     el('td', { style: 'max-width:340px;' }, el('div', { class: 'trunc', text: e.name || e.info_hash })),
     el('td', { class: 'small soft', text: e.tracker_domain || '-' }),
     el('td', {}, pill(formatGuardianClassLabel(e.classification), clsTone)),
     el('td', { class: 'mono small', text: `${Number(e.seed_time_hours || 0).toFixed(1)}h · r:${Number(e.ratio || 0).toFixed(2)}` }),
     el('td', { class: 'mono', text: `nlink:${e.shared_hardlinks ?? '?'}` }),
     el('td', { class: 'small soft', text: `${e.recommended_action || '-'} — ${e.reason || '-'}` })
    );
   }));
  }
  renderPager(document.getElementById('guardian-pager'), state.guardian.offset, state.guardian.limit, filtered.length, (off) => {
   state.guardian.offset = off;
   renderGuardianTable();
  });
 };
 window.scanDiskInodes = async (btnEl = null) => {
  await withBusyButton(btnEl, 'Scanning...', async () => {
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
  });
 };
 window.runGuardianDryPrune = async (btnEl = null) => {
  await withBusyButton(btnEl, 'Auditing...', async () => {
   try {
    const policy = getGuardianPolicy();
    const res = await apiJson('/api/v1/guardian/prune', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ dry_run: true, delete_policy: policy }),
    });
    const prunedCount = Array.isArray(res.pruned) ? res.pruned.length : Number(res.pruned || 0);
    const items = Array.isArray(res.items) ? res.items : [];
    const box = document.getElementById('guardian-prune-box');
    box.classList.remove('hidden');
    const bodyNode = items.length > 0
     ? el('div', { class: 'view-stack', style: 'gap:8px;' }, ...items.map(it =>
      el('div', { class: 'subbox', style: 'padding:8px 10px;' },
       el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
        pill(formatGuardianClassLabel(it.classification), it.classification === 'unregistered' ? 'bad' : 'warn'),
        el('strong', { text: it.name || it.info_hash }),
        el('span', { class: 'mono small muted', text: `${it.tracker_domain || '-'} · nlink:${it.shared_hardlinks ?? 0} · ${Number(it.seed_time_hours || 0).toFixed(1)}h` })
       ),
       el('div', { class: 'small', style: 'margin-top:4px;', text: it.reason || '-' }),
       el('div', { class: 'small muted', style: 'margin-top:2px;', text: it.explanation || explainGuardianCandidate(it, policy) })
      )
     ))
     : el('div', { class: 'small muted', text: 'No candidates would be pruned under current rules. All audited torrents are protected.' });
    box.replaceChildren(
     el('div', { class: 'row', style: 'margin-bottom:8px;justify-content:space-between;align-items:center;' },
      el('strong', { text: `Dry-Run Prune Preview · Evaluated ${res.evaluated ?? 0}, Would Prune ${prunedCount} (Policy: ${res.policy_used || policy})` }),
      el('button', { class: 'btn sm', type: 'button', onclick: () => box.classList.add('hidden') }, 'Dismiss')
     ),
     bodyNode
    );
    await loadGuardian();
   } catch (_) {}
  });
 };
 // ---- AUTOMATION & OPS ----
 const ircMonitorState = {
  data: null,
  filters: [],
  activeChannelKey: '',
  timer: null,
 };

 function fmtIrcTime(iso) {
  if (!iso) return '--:--:--';
  try {
   return new Date(iso).toLocaleTimeString([], { hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit' });
  } catch (_) {
   return String(iso).slice(11, 19) || '--:--:--';
  }
 }

 function renderIrcMonitor() {
  const pillsEl = document.getElementById('irc-monitor-pills');
  const bodyEl = document.getElementById('irc-monitor-body');
  if (!bodyEl) return;
  const d = ircMonitorState.data;
  if (!d) {
   if (pillsEl) pillsEl.replaceChildren();
   bodyEl.replaceChildren(el('div', { class: 'small muted', text: 'IRC racer status unavailable.' }));
   return;
  }

  const nets = Array.isArray(d.networks) ? d.networks : [];
  const connected = nets.some(n => n.connected);
  const ks = Boolean(d.kill_switched);
  const outCount = Number(d.outbound_messages_sent || 0);
  const listenOnly = d.listen_only !== false;
  if (pillsEl) {
   pillsEl.replaceChildren(
    pill(connected ? 'Connected (TLS)' : 'Disconnected', connected ? 'ok' : 'warn'),
    pill(listenOnly ? 'IRC Mode: Listen-Only' : 'IRC Grab: LIVE (Early Swarm)', listenOnly ? 'muted' : 'ok'),
    pill(ks ? 'KILL-SWITCH TRIPPED' : 'Kill-Switch Armed', ks ? 'bad' : 'ok'),
    pill(`Outbound Sent: ${outCount}`, 'info')
   );
  }

  const guardBanner = el('div', { class: 'irc-guard-banner' + (ks ? ' tripped' : '') },
   el('div', { class: 'small' },
    el('strong', { text: ks ? 'Emergency Disconnect Active: ' : 'Email-Only Speech Guard Active: ' }),
    el('span', {
     text: ks
      ? (d.kill_switch_reason || 'Unauthorized outbound speech detected — disconnected immediately.')
      : 'Outbound IRC messages require an authenticated DKIM/SPF email reply with valid thread ID & UID. Self-speech without proof triggers instant QUIT.',
    })
   ),
   el('span', { class: 'small muted mono', text: nets.map(n => `${n.nick || 'nick'}@${n.server || 'irc'}:${n.port || 6697}`).join(' · ') || 'No networks' })
  );

  const transcripts = d.channel_transcripts || {};
  const keys = Object.keys(transcripts);
  for (const n of nets) {
   for (const ch of (n.joined_channels || n.configured_channels || [])) {
    const k = `${String(n.tracker_preset || 'btn').toLowerCase()}:${String(ch).toLowerCase()}`;
    if (!keys.includes(k)) keys.push(k);
   }
  }
  keys.sort((a, b) => {
   if (a.endsWith('#btn-announce') && !b.endsWith('#btn-announce')) return -1;
   if (!a.endsWith('#btn-announce') && b.endsWith('#btn-announce')) return 1;
   return a.localeCompare(b);
  });
  if (!ircMonitorState.activeChannelKey || !keys.includes(ircMonitorState.activeChannelKey)) {
   ircMonitorState.activeChannelKey = keys[0] || '';
  }

  const chanTabs = el('div', { class: 'irc-chan-tabs' },
   ...(keys.length
    ? keys.map(k => {
       const chLabel = k.includes(':') ? k.split(':').slice(1).join(':') : k;
       const linesCount = (transcripts[k] || []).length;
       return el('button', {
        class: 'irc-chan-tab' + (ircMonitorState.activeChannelKey === k ? ' active' : ''),
        type: 'button',
        text: `${chLabel} (${linesCount})`,
        onclick: () => { ircMonitorState.activeChannelKey = k; renderIrcMonitor(); },
       });
      })
    : [el('span', { class: 'small muted', text: 'No IRC channels configured yet — use Setup Guide to connect.' })])
  );

  const activeLines = transcripts[ircMonitorState.activeChannelKey] || [];
  const term = el('div', { class: 'irc-monitor-term' },
   ...(activeLines.length
    ? activeLines.map(ln => {
       const kind = ln.kind || 'privmsg';
       const ts = `[${fmtIrcTime(ln.at)}]`;
       const sender = String(ln.sender || '');
       const txt = String(ln.text || '');
       let nickCls = 'peer';
       let nickLabel = `<${sender}>`;
       if (kind === 'topic') { nickCls = 'topic'; nickLabel = '* TOPIC'; }
       else if (kind === 'join') { nickCls = 'join'; nickLabel = '-->'; }
       else if (kind === 'kill_switch') { nickCls = 'ks'; nickLabel = '! KILL'; }
       else if (ln.is_self) { nickCls = 'self'; }
       else if (sender.toLowerCase() === 'barney') { nickCls = 'bot'; }

       return el('div', { class: `irc-line ${kind === 'topic' ? 'topic' : (kind === 'kill_switch' ? 'ks' : '')}` },
        el('span', { class: 'irc-ts', text: ts }),
        el('span', { class: `irc-nick ${nickCls}`, text: nickLabel }),
        el('span', { class: 'irc-msg' },
         el('span', { text: kind === 'join' ? (txt ? `${sender}: ${txt}` : sender) : txt }),
         ln.authorized_email_uid ? pill(`EMAIL UID #${ln.authorized_email_uid}`, 'info') : null
        )
       );
      })
    : [el('div', { class: 'small muted', text: 'Connected cleanly — waiting for channel lines (last 50 lines captured live).' })])
  );

  const recentAnn = Array.isArray(d.recent_announces) ? d.recent_announces : [];
  const auditList = Array.isArray(d.outbound_audit) ? d.outbound_audit : [];

  const bottomGrid = el('div', { class: 'two-col' },
   el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
    el('div', { class: 'row' }, el('strong', { text: `Recent Barney Announces (${recentAnn.length})` }), el('span', { class: 'small muted', text: 'Listen-only' })),
    ...(recentAnn.length
     ? recentAnn.slice(0, 6).map(a => el('div', { class: 'row', style: 'padding:5px 0;border-bottom:1px solid var(--border-subtle);' },
        el('div', { style: 'min-width:0;flex:1;' },
         el('div', { class: 'small', style: 'font-weight:600;word-break:break-word;', text: a.title || '' }),
         el('div', { class: 'small muted mono', text: `${a.is_freeleech ? 'FREELEECH · ' : ''}${fmtBytes(a.size_bytes || 0)} · ${fmtIrcTime(a.at)}` })
        ),
        pill(a.tracker || 'btn', 'info')
       ))
     : [el('div', { class: 'small muted', text: 'No announces buffered since last restart.' })])
   ),
   el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
    el('div', { class: 'row' }, el('strong', { text: `Outbound Email-Bridge Audit (${auditList.length})` }), pill(outCount === 0 ? 'Silent (0 sent)' : `${outCount} verified`, outCount === 0 ? 'ok' : 'info')),
    ...(auditList.length
     ? auditList.slice(0, 6).map(e => el('div', { class: 'small', style: 'padding:5px 0;border-bottom:1px solid var(--border-subtle);' },
        el('div', { class: 'mono', text: `[${fmtIrcTime(e.at)}] ${e.target} · UID #${e.email_uid} · ${e.sender_email}` }),
        el('div', { class: 'muted', text: e.preview || '' })
       ))
     : [el('div', { class: 'small muted', text: 'Zero outbound IRC messages transmitted — read-only listener active.' })])
   )
  );

  function openRacerFilterModal() {
   openAddModalCard('Add IRC Release Filter', false);
   const body = document.getElementById('add-modal-body');
   const nameIn = el('input', { type: 'text', placeholder: 'Filter name (e.g. BTN FastTorrent 2160p)', style: 'width:100%;' });
   const trackerIn = el('input', { type: 'text', placeholder: 'Tracker (optional, e.g. btn or ptp)', style: 'width:100%;' });
   const titleReIn = el('input', { type: 'text', placeholder: 'Include Title Regex (optional)', style: 'width:100%;' });
   const catsIn = el('input', { type: 'text', placeholder: 'Categories (comma-separated, e.g. Episode,FLAC)', style: 'width:100%;' });
   const delayIn = el('input', { type: 'number', min: '0', value: '0', placeholder: 'Delay secs', style: 'width:110px;' });
   const flCb = el('input', { type: 'checkbox', checked: false });
   const ftCb = el('input', { type: 'checkbox', checked: false });
   body.replaceChildren(
    nameIn,
    trackerIn,
    titleReIn,
    catsIn,
    el('div', { class: 'flex', style: 'gap:12px;flex-wrap:wrap;align-items:center;' },
     el('label', { class: 'small flex', style: 'gap:5px;align-items:center;' }, flCb, el('span', { text: 'Freeleech only' })),
     el('label', { class: 'small flex', style: 'gap:5px;align-items:center;' }, ftCb, el('span', { text: 'FastTorrent only' })),
     el('label', { class: 'small flex', style: 'gap:5px;align-items:center;' }, el('span', { class: 'muted', text: 'Delay (s):' }), delayIn)
    ),
    el('div', { class: 'row', style: 'justify-content:flex-end;' },
     el('button', {
      type: 'button',
      class: 'btn sm primary',
      onclick: async () => {
       const name = nameIn.value.trim();
       if (!name) { toast('Filter name required', 'warn'); return; }
       const categories = catsIn.value.split(',').map(s => s.trim()).filter(Boolean);
       await apiJson('/api/v1/racer/filters', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         name,
         enabled: true,
         tracker: trackerIn.value.trim() || null,
         title_regex: titleReIn.value.trim() || null,
         categories,
         freeleech_only: flCb.checked,
         fasttorrent_only: ftCb.checked,
         delay_secs: Math.max(0, Number(delayIn.value) || 0),
        }),
       });
       window.closeAddModal();
       toast(`Saved IRC filter "${name}"`, 'ok');
       loadIrcMonitor();
      },
     }, 'Save Filter')
    )
   );
   setTimeout(() => nameIn.focus(), 20);
  }
  const filtersList = Array.isArray(ircMonitorState.filters) ? ircMonitorState.filters : [];
  const filtersBox = el('div', { class: 'subbox view-stack', style: 'gap:6px;margin-top:8px;' },
   el('div', { class: 'row' },
    el('strong', { text: `IRC Release Filters (${filtersList.length})` }),
    el('button', { type: 'button', class: 'btn sm primary', onclick: openRacerFilterModal }, '+ Add Filter')
   ),
   ...(filtersList.length === 0
    ? [el('div', { class: 'small muted', text: 'No persisted IRC filters configured yet.' })]
    : filtersList.map(row => {
       const f = row.filter_json || {};
       const metaParts = [
        f.tracker || 'all trackers',
        f.freeleech_only ? 'FL' : null,
        f.fasttorrent_only ? 'FastTorrent' : null,
        Array.isArray(f.categories) && f.categories.length ? `cats: ${f.categories.join('/')}` : null,
        f.delay_secs ? `delay ${f.delay_secs}s` : null,
       ].filter(Boolean).join(' · ');
       return el('div', { class: 'row', style: 'padding:5px 8px;border:1px solid var(--border);border-radius:6px;' },
        el('div', {},
         el('strong', { class: 'small', text: row.name || '-' }),
         el('div', { class: 'small muted mono', text: metaParts })
        ),
        el('div', { class: 'flex', style: 'gap:6px;' },
         pill(row.enabled ? 'Enabled' : 'Disabled', row.enabled ? 'ok' : 'muted'),
         el('button', {
          type: 'button',
          class: 'btn sm',
          onclick: async () => {
           await apiJson(`/api/v1/racer/filters/${encodeURIComponent(row.id)}`, { method: 'DELETE' });
           toast(`Deleted filter "${row.name}"`, 'ok');
           loadIrcMonitor();
          },
         }, 'Delete')
        )
       );
      }))
  );

  bodyEl.replaceChildren(guardBanner, chanTabs, term, bottomGrid, filtersBox);
 }

 async function loadIrcMonitor() {
  try {
   const [statusData, filtersData] = await Promise.all([
    apiJson('/api/v1/racer/status'),
    apiJson('/api/v1/racer/filters').catch(() => ({ filters: [] })),
   ]);
   ircMonitorState.data = statusData;
   ircMonitorState.filters = Array.isArray(filtersData?.filters) ? filtersData.filters : [];
  } catch (e) {
   ircMonitorState.data = null;
   ircMonitorState.filters = [];
  }
  renderIrcMonitor();
 }
 window.loadIrcMonitor = loadIrcMonitor;

 async function loadAutomationOps() {
  loadIrcMonitor();
  loadPolicyBundles();
  loadOpsTab();
  if (!ircMonitorState.timer) {
   ircMonitorState.timer = setInterval(() => {
    if (state.activeTab === 'automation') {
     loadIrcMonitor();
    } else {
     clearInterval(ircMonitorState.timer);
     ircMonitorState.timer = null;
    }
   }, 10000);
  }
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
 window.runAutoAction = async (path, body, title, btnEl = null) => {
  await withBusyButton(btnEl, 'Running...', async () => {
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
  });
 };
 async function loadPolicyBundles() {
  try {
   const bundles = await apiJson('/api/v1/policy/bundles');
   document.getElementById('policy-bundles-list').replaceChildren(...(bundles || []).map(b => {
    const id = b.spec?.id;
    return el('div', { class: 'subbox row' },
     el('div', {},
      el('strong', { text: b.spec?.name || id || 'Bundle' }),
      el('div', { class: 'small muted', text: `${b.spec?.description || ''} · target: ${b.spec?.profile_name || '-'}${b.synced_revision ? ' · rev ' + b.synced_revision : ''}` })
     ),
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      b.drift_detected ? pill('Drift', 'warn') : (b.synced_revision ? pill('In Sync', 'ok') : null),
      el('button', {
       type: 'button',
       class: 'btn sm',
       onclick: () => openPolicySyncModal(id, b.spec?.name || id, true),
      }, 'Preview Sync'),
      el('button', {
       type: 'button',
       class: 'btn sm primary',
       onclick: () => openPolicySyncModal(id, b.spec?.name || id, false),
      }, 'Apply Sync')
     )
    );
   }));
  } catch (_) {}
 }
 window.loadPolicyBundles = loadPolicyBundles;
 async function openPolicySyncModal(bundleId, bundleTitle, defaultDry) {
  openAddModalCard(`Policy Sync · ${bundleTitle || bundleId}`, true);
  const body = document.getElementById('add-modal-body');
  const out = el('div', { class: 'view-stack', style: 'gap:8px;' }, el('div', { class: 'small muted', text: 'Evaluating bundle drift...' }));
  const runBtn = el('button', { type: 'button', class: 'btn sm primary', text: defaultDry ? 'Re-Run Preview' : 'Apply Bundle Now' });
  body.replaceChildren(
   el('div', { class: 'row' },
    el('span', { class: 'small muted', text: `Bundle ID: ${bundleId}` }),
    el('div', { class: 'flex', style: 'gap:6px;' },
     el('button', { type: 'button', class: 'btn sm', onclick: () => runSync(true) }, 'Preview Diff'),
     runBtn
    )
   ),
   out
  );
  async function runSync(dry) {
   try {
    const res = await apiJson('/api/v1/policy/sync', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ bundle_id: bundleId, dry_run: dry }),
    });
    const badges = el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
     pill(res.dry_run ? 'Dry-Run' : (res.applied ? 'Applied Live' : 'No Changes'), res.applied ? 'ok' : 'info'),
     pill(`Profile: ${res.profile_name || '-'}`, 'muted'),
     pill(`CFs: ${res.custom_format_count ?? 0}`, 'ok'),
     res.previous_revision ? pill(`Prev: ${res.previous_revision}`, 'muted') : null,
     res.target_revision ? pill(`Target: ${res.target_revision}`, 'info') : null
    );
    out.replaceChildren(
     badges,
     el('div', { class: 'subbox small', text: res.drift_summary || 'Sync complete.' }),
     el('pre', { class: 'code-out', style: 'max-height:260px;', text: JSON.stringify(res, null, 2) })
    );
    if (!dry && res.applied) {
     toast(`Applied policy bundle ${res.profile_name || bundleId}`, 'ok');
     loadPolicyBundles();
    }
   } catch (_) {}
  }
  runBtn.onclick = () => runSync(defaultDry);
  runSync(defaultDry);
 }
 async function loadOpsTab() {
  try {
   const [reqs, tel, notif, ch, retRules] = await Promise.all([
    apiJson('/api/v1/requests').catch(() => []),
    apiJson('/api/v1/telemetry').catch(() => ({})),
    apiJson('/api/v1/notifications').catch(() => []),
    apiJson('/api/v1/livetv/channels').catch(() => []),
    apiJson('/api/v1/retention/rules').catch(() => []),
   ]);
   const reqList = document.getElementById('requests-list');
   reqList.replaceChildren(...((reqs || []).length === 0
    ? [el('div', { class: 'small muted', text: 'No media requests yet.' })]
    : reqs.slice(0, 20).map(r => {
     const tone = r.status === 'available' ? 'ok' : (r.status === 'approved' ? 'info' : (r.status === 'declined' ? 'bad' : 'warn'));
     return el('div', { class: 'subbox row', style: 'padding:8px 10px;gap:8px;flex-wrap:wrap;' },
      el('div', { style: 'flex:1;min-width:160px;' },
       el('strong', { class: 'small', text: `[${r.kind}] ${r.title}` }),
       el('div', { class: 'small muted', text: `by ${r.requested_by || 'admin'}${r.external_id ? ' · ' + r.external_id : ''}` })
      ),
      el('div', { class: 'flex', style: 'gap:6px;align-items:center;' },
       pill(r.status || 'pending', tone),
       r.status === 'pending' ? el('button', {
        type: 'button',
        class: 'btn sm ok',
        onclick: async () => {
         await apiJson(`/api/v1/requests/${encodeURIComponent(r.id)}/approve`, { method: 'POST' });
         toast(`Approved request: ${r.title}`, 'ok');
         loadOpsTab();
        },
       }, 'Approve') : null,
       r.status === 'pending' ? el('button', {
        type: 'button',
        class: 'btn sm',
        onclick: async () => {
         await apiJson(`/api/v1/requests/${encodeURIComponent(r.id)}/decline`, { method: 'POST' });
         toast(`Declined request: ${r.title}`, 'warn');
         loadOpsTab();
        },
       }, 'Decline') : null,
       (r.status === 'pending' || r.status === 'declined') ? el('button', {
        type: 'button',
        class: 'btn sm',
        onclick: async () => {
         await apiJson(`/api/v1/requests/${encodeURIComponent(r.id)}`, { method: 'DELETE' });
         toast(`Cancelled request: ${r.title}`, 'ok');
         loadOpsTab();
        },
       }, 'Cancel') : null
      )
     );
    })
   ));
   const recent = Array.isArray(tel.recent_events) ? tel.recent_events : [];
   const rulesArr = Array.isArray(retRules) ? retRules : [];
   document.getElementById('ops-summary-box').replaceChildren(
    el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
     pill(`Plays: ${fmtCount(tel.total_events ?? 0)}`, 'info'),
     pill(`Completed: ${fmtCount(tel.completed_plays ?? 0)}`, 'ok'),
     pill(`Unique Items: ${fmtCount(tel.unique_items_watched ?? 0)}`, 'muted'),
     pill(`Retention Rules: ${fmtCount(rulesArr.length)}`, 'info'),
     pill(`Notifications: ${fmtCount((notif || []).length)}`, 'muted'),
     pill(`Live TV Channels: ${fmtCount((ch || []).length)}`, 'violet')
    ),
    rulesArr.length > 0
     ? el('div', { class: 'view-stack', style: 'gap:6px;margin-top:4px;' },
        el('strong', { class: 'small', text: `Retention Rules (${rulesArr.length})` }),
        ...rulesArr.map(rule => el('div', { class: 'subbox row', style: 'padding:6px 10px;gap:8px;flex-wrap:wrap;' },
         el('div', { style: 'min-width:0;flex:1;' },
          el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
           el('strong', { class: 'small', text: rule.name || rule.id }),
           pill(rule.media_kind || 'movie', 'info'),
           pill(rule.dry_run !== false ? 'Dry-Run' : 'Live', rule.dry_run !== false ? 'warn' : 'ok'),
           pill(rule.enabled !== false ? 'Enabled' : 'Disabled', rule.enabled !== false ? 'ok' : 'muted')
          ),
          el('div', { class: 'small muted mono', text: `>${rule.min_unwatched_days ?? 180}d unwatched · grace ${rule.grace_days ?? 7}d · HnR lock: ${rule.respect_hnr_lock !== false} · hardlinks: ${rule.respect_hardlinks !== false}` })
         ),
         el('button', {
          type: 'button',
          class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
          disabled: state.mutationsLocked,
          text: 'Delete',
          onclick: async (ev) => withBusyButton(ev.currentTarget, 'Deleting...', async () => {
           await apiJson(`/api/v1/retention/rules/${encodeURIComponent(rule.id)}`, { method: 'DELETE' });
           toast(`Deleted retention rule "${rule.name || rule.id}"`, 'ok');
           loadOpsTab();
          }),
         })
        ))
       )
     : el('div', { class: 'small muted', text: 'No retention rules configured yet. Click + Retention Rule above to create one.' }),
    recent.length === 0
     ? el('div', { class: 'small muted', text: 'No watch telemetry events recorded yet.' })
     : el('div', { class: 'view-stack', style: 'gap:4px;' },
      ...recent.slice(0, 5).map(ev => el('div', { class: 'subbox row', style: 'padding:6px 8px;' },
       el('span', { class: 'small trunc', text: `${ev.catalog_item_id || '-'} · ${ev.profile_name || 'user'}` }),
       pill(ev.completed ? 'Watched' : `${Math.round(ev.position_secs || 0)}s`, ev.completed ? 'ok' : 'muted')
      ))
     )
   );
  } catch (_) {}
 }
 window.loadOpsTab = loadOpsTab;
 window.openRetentionRuleModal = () => {
  openAddModalCard('Create Retention Rule', false);
  const body = document.getElementById('add-modal-body');
  if (!body) return;
  const nameIn = el('input', { type: 'text', placeholder: 'e.g. Prune Stale Unwatched Movies', style: 'width:100%;' });
  const kindSel = el('select', { style: 'width:100%;' },
   el('option', { value: 'movie', text: 'Movies' }),
   el('option', { value: 'tv', text: 'TV Series' })
  );
  const daysIn = el('input', { type: 'number', min: '1', value: '180', style: 'width:100px;' });
  const graceIn = el('input', { type: 'number', min: '0', value: '7', style: 'width:100px;' });
  const hnrCb = el('input', { type: 'checkbox', checked: true });
  const hlCb = el('input', { type: 'checkbox', checked: true });
  const dryCb = el('input', { type: 'checkbox', checked: true });
  const enCb = el('input', { type: 'checkbox', checked: true });
  body.replaceChildren(
   el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Rule Name' }), nameIn),
   el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Media Kind' }), kindSel),
   el('div', { class: 'flex', style: 'gap:12px;flex-wrap:wrap;' },
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, el('span', { text: 'Min Unwatched Days' }), daysIn),
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, el('span', { text: 'Grace Days' }), graceIn)
   ),
   el('div', { class: 'flex', style: 'gap:12px;flex-wrap:wrap;' },
    el('label', { class: 'check-label' }, hnrCb, el('span', { text: 'Respect HnR Lock' })),
    el('label', { class: 'check-label' }, hlCb, el('span', { text: 'Respect Hardlinks' })),
    el('label', { class: 'check-label' }, dryCb, el('span', { text: 'Dry-Run Only' })),
    el('label', { class: 'check-label' }, enCb, el('span', { text: 'Enabled' }))
   ),
   el('div', { class: 'row', style: 'justify-content:flex-end;' },
    el('button', {
     type: 'button',
     class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
     disabled: state.mutationsLocked,
     text: 'Save Retention Rule',
     onclick: async (ev) => {
      const name = nameIn.value.trim();
      if (!name) { toast('Rule name is required', 'warn'); return; }
      await withBusyButton(ev.currentTarget, 'Saving...', async () => {
       await apiJson('/api/v1/retention/rules', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         name,
         media_kind: kindSel.value,
         min_unwatched_days: Math.max(1, Number(daysIn.value) || 180),
         grace_days: Math.max(0, Number(graceIn.value) || 7),
         respect_hnr_lock: hnrCb.checked,
         respect_hardlinks: hlCb.checked,
         dry_run: dryCb.checked,
         enabled: enCb.checked,
        }),
       });
       window.closeAddModal();
       toast(`Saved retention rule "${name}"`, 'ok');
       loadOpsTab();
      });
     },
    })
   )
  );
  setTimeout(() => nameIn.focus(), 20);
 };
 window.testNotificationFromUi = async (btnEl = null) => {
  await withBusyButton(btnEl, 'Testing...', async () => {
   try {
    const res = await apiJson('/api/v1/notifications/test', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({
      channel: 'default',
      title: 'Monarr Test Notification',
      message: 'Test event triggered from Automation & Ops dashboard',
      dry_run: true,
     }),
    });
    toast(`Test notification dispatched (${res.status || res.channel || 'ok'})`, 'ok');
    loadOpsTab();
   } catch (_) {}
  });
 };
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
   const cands = res.candidates || [];
   openAddModalCard(`Retention Evaluation (${res.dry_run ? 'Dry-Run' : 'Live'} · >${res.threshold_days ?? 0}d unwatched)`, true);
   document.getElementById('add-modal-body').replaceChildren(
    el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
     pill(`Evaluated: ${res.total_evaluated ?? 0}`, 'info'),
     pill(`Eligible: ${res.eligible_count ?? 0}`, (res.eligible_count || 0) > 0 ? 'warn' : 'ok'),
     pill(`Protected (HnR/Hardlink): ${res.blocked_by_safety_count ?? 0}`, 'ok')
    ),
    cands.length === 0
     ? el('div', { class: 'empty-state', text: 'No retention candidates met threshold.' })
     : el('div', { class: 'table-wrap' },
      el('table', {},
       el('thead', {}, el('tr', {},
        el('th', { text: 'Item' }), el('th', { text: 'Unwatched Days' }),
        el('th', { text: 'Safety Verdict' }), el('th', { text: 'Reason' })
       )),
       el('tbody', {}, ...cands.slice(0, 50).map(c => el('tr', {},
        el('td', { text: c.title || c.catalog_item_id || '-' }),
        el('td', { class: 'mono', text: c.unwatched_days ?? '-' }),
        el('td', {}, pill(c.safe_to_delete ? 'Eligible' : 'Protected', c.safe_to_delete ? 'warn' : 'ok')),
        el('td', { class: 'small muted', text: c.reason || c.blocked_reason || '-' })
       )))
      )
     )
   );
   toast(`Retention evaluated (${cands.length} candidates, ${res.blocked_by_safety_count ?? 0} protected)`, 'ok');
  } catch (_) {}
 };
 // ---- RULES & NAMING ----
 window.setRulesKind = (k) => {
  state.rules.kind = k;
  document.getElementById('rules-kind-tv').classList.toggle('active', k === 'tv');
  document.getElementById('rules-kind-movie').classList.toggle('active', k === 'movie');
  loadRulesTab();
 };
 function formatDelayOrReleaseProfileDetails(x) {
  const pj = x?.profile_json || {};
  const parts = [];
  if (pj.preferredProtocol || pj.preferred_protocol) {
   parts.push(`Preferred: ${pj.preferredProtocol || pj.preferred_protocol}`);
  }
  if (pj.usenetDelay != null || pj.usenet_delay != null) {
   parts.push(`Usenet Delay: ${pj.usenetDelay ?? pj.usenet_delay}m`);
  }
  if (pj.torrentDelay != null || pj.torrent_delay != null) {
   parts.push(`Torrent Delay: ${pj.torrentDelay ?? pj.torrent_delay}m`);
  }
  if (pj.bypassIfHighestQuality != null) {
   parts.push(`Bypass Highest: ${pj.bypassIfHighestQuality ? 'Yes' : 'No'}`);
  }
  if (pj.bypassIfAboveCustomFormatScore != null) {
   parts.push(`Bypass CF >= ${pj.minimumCustomFormatScore ?? 0}: ${pj.bypassIfAboveCustomFormatScore ? 'Yes' : 'No'}`);
  }
  if (Array.isArray(pj.required) && pj.required.length) parts.push(`Must Contain: ${pj.required.join(', ')}`);
  if (Array.isArray(pj.ignored) && pj.ignored.length) parts.push(`Must Not Contain: ${pj.ignored.join(', ')}`);
  if (Array.isArray(pj.tags) && pj.tags.length) parts.push(`Tags: ${pj.tags.join(', ')}`);
  if (parts.length > 0) return parts;
  return Object.entries(pj).slice(0, 6).map(([key, val]) => `${key}: ${typeof val === 'object' ? JSON.stringify(val) : String(val)}`);
 }
 function formatProfileOrderBadge(orderIdx) {
  const n = Number(orderIdx ?? 0);
  if (!Number.isFinite(n) || n >= 2147483647) return 'Default (Lowest Priority)';
  return `Order ${n}`;
 }
 window.openQualityProfileModal = (existing = null) => {
  const k = state.rules.kind;
  const pj = existing?.profile_json || {};
  openAddModalCard(existing ? `Edit Quality Profile · ${existing.name}` : `Add Quality Profile (${k.toUpperCase()})`, false);
  const body = document.getElementById('add-modal-body');
  if (!body) return;
  const nameIn = el('input', { type: 'text', value: existing?.name || '', placeholder: 'e.g. UHD Bluray + WEB', style: 'width:100%;' });
  const cutoffIn = el('input', { type: 'text', value: String(pj.cutoff ?? pj.cutoff_quality ?? 'WEB-DL-1080p'), placeholder: 'e.g. Bluray-2160p or 7', style: 'width:100%;' });
  const minCfIn = el('input', { type: 'number', value: String(pj.min_format_score ?? pj.minFormatScore ?? 0), style: 'width:110px;' });
  const cutCfIn = el('input', { type: 'number', value: String(pj.cutoff_format_score ?? pj.cutoffFormatScore ?? 10000), style: 'width:110px;' });
  const upgCb = el('input', { type: 'checkbox', checked: (pj.upgrade_allowed ?? pj.upgradeAllowed) !== false });
  body.replaceChildren(
   el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Profile Name' }), nameIn),
   el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Cutoff Quality / ID' }), cutoffIn),
   el('div', { class: 'flex', style: 'gap:12px;flex-wrap:wrap;' },
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, el('span', { text: 'Min CF Score' }), minCfIn),
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, el('span', { text: 'Cutoff CF Score' }), cutCfIn)
   ),
   el('label', { class: 'check-label' }, upgCb, el('span', { text: 'Upgrades Allowed' })),
   el('div', { class: 'row', style: 'justify-content:flex-end;' },
    el('button', {
     type: 'button',
     class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
     disabled: state.mutationsLocked,
     text: existing ? 'Save Profile' : 'Create Profile',
     onclick: async (ev) => {
      const name = nameIn.value.trim();
      if (!name) { toast('Profile name is required', 'warn'); return; }
      const rawCut = cutoffIn.value.trim();
      const parsedCut = /^\d+$/.test(rawCut) ? Number(rawCut) : rawCut;
      const nextJson = Object.assign({}, pj, {
       name,
       cutoff: parsedCut,
       min_format_score: Number(minCfIn.value) || 0,
       minFormatScore: Number(minCfIn.value) || 0,
       cutoff_format_score: Number(cutCfIn.value) || 0,
       cutoffFormatScore: Number(cutCfIn.value) || 0,
       upgrade_allowed: upgCb.checked,
       upgradeAllowed: upgCb.checked,
      });
      await withBusyButton(ev.currentTarget, 'Saving...', async () => {
       await apiJson('/api/v1/profiles/quality', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         id: existing?.id || undefined,
         kind: k,
         name,
         source_app: existing?.source_app || 'monarr',
         profile_json: nextJson,
        }),
       });
       window.closeAddModal();
       toast(`Saved quality profile "${name}"`, 'ok');
       loadRulesTab();
      });
     },
    })
   )
  );
  setTimeout(() => nameIn.focus(), 20);
 };
 window.openCustomFormatModal = (existing = null) => {
  const k = state.rules.kind;
  openAddModalCard(existing ? `Edit Custom Format · ${existing.name}` : `Add Custom Format (${k.toUpperCase()})`, true);
  const body = document.getElementById('add-modal-body');
  if (!body) return;
  const nameIn = el('input', { type: 'text', value: existing?.name || '', placeholder: 'e.g. HDR10Plus / x265 HD', style: 'width:100%;' });
  const renCb = el('input', { type: 'checkbox', checked: Boolean(existing?.include_when_renaming) });
  const defaultSpecs = Array.isArray(existing?.specs_json)
   ? existing.specs_json
   : [{ name: 'ReleaseTitleMatch', implementation: 'ReleaseTitleSpecification', negate: false, required: true, fields: { value: '\\b(HDR10\\+|DV)\\b' } }];
  const specsTa = el('textarea', { rows: '9', class: 'mono', style: 'width:100%;font-size:12px;' }, JSON.stringify(defaultSpecs, null, 2));
  body.replaceChildren(
   el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Custom Format Name' }), nameIn),
   el('label', { class: 'check-label' }, renCb, el('span', { text: 'Include Custom Format when Organizer renames files' })),
   el('div', { class: 'view-stack', style: 'gap:4px;' },
    el('label', { class: 'small soft', text: 'Specifications JSON (TRaSH / Sonarr v4 / Radarr v5 format)' }),
    specsTa
   ),
   el('div', { class: 'row', style: 'justify-content:flex-end;' },
    el('button', {
     type: 'button',
     class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
     disabled: state.mutationsLocked,
     text: existing ? 'Save Custom Format' : 'Create Custom Format',
     onclick: async (ev) => {
      const name = nameIn.value.trim();
      if (!name) { toast('Custom Format name is required', 'warn'); return; }
      let parsedSpecs;
      try { parsedSpecs = JSON.parse(specsTa.value); }
      catch (err) { toast('Invalid Specifications JSON: ' + err.message, 'bad'); return; }
      await withBusyButton(ev.currentTarget, 'Saving...', async () => {
       await apiJson('/api/v1/profiles/custom-formats', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         id: existing?.id || undefined,
         kind: k,
         name,
         include_when_renaming: renCb.checked,
         specs_json: parsedSpecs,
        }),
       });
       window.closeAddModal();
       toast(`Saved custom format "${name}"`, 'ok');
       loadRulesTab();
      });
     },
    })
   )
  );
  setTimeout(() => nameIn.focus(), 20);
 };
 async function loadRulesTab() {
  const k = state.rules.kind;
  try {
   const [qps, cfs, dps, rps, nm, qdefs] = await Promise.all([
    apiJson('/api/v1/profiles/quality?kind=' + k),
    apiJson('/api/v1/profiles/custom-formats?kind=' + k),
    apiJson('/api/v1/profiles/delay?kind=' + k),
    apiJson('/api/v1/profiles/release?kind=' + k),
    apiJson('/api/v1/naming/' + k),
    apiJson('/api/v1/profiles/quality-definitions?kind=' + k).catch(() => []),
   ]);
   state.rules.cfs = cfs || [];
   document.getElementById('rules-summary').replaceChildren(
    pill(`Quality Profiles: ${fmtCount(qps.length)}`, 'info'),
    pill(`Custom Formats: ${fmtCount(cfs.length)}`, 'ok'),
    pill(`Delay Profiles: ${fmtCount(dps.length)}`, 'warn'),
    pill(`Release Profiles: ${fmtCount(rps.length)}`, 'violet'),
    pill(`Quality Defs: ${fmtCount((qdefs || []).length)}`, 'muted')
   );
   document.getElementById('qp-count').textContent = `${fmtCount(qps.length)} profile(s)`;
   document.getElementById('rules-qp-cards').replaceChildren(...(qps.length === 0
    ? [el('div', { class: 'small muted', text: 'Built-in presets active.' })]
    : qps.map(p => {
     const pj = p.profile_json || {};
     return el('div', { class: 'subbox', style: 'background:var(--panel);padding:9px 12px;' },
      el('div', { class: 'row' },
       el('strong', { text: p.name }),
       el('div', { class: 'flex', style: 'gap:6px;' },
        pill(p.source_app || 'monarr', 'info'),
        el('button', { type: 'button', class: 'btn sm', text: 'Edit', onclick: () => window.openQualityProfileModal(p) })
       )
      ),
      el('div', { class: 'mono small muted', text: `cutoff: ${pj.cutoff ?? '-'} · minCF: ${pj.min_format_score ?? pj.minFormatScore ?? 0} · upgrade: ${pj.upgrade_allowed ?? pj.upgradeAllowed ?? true}` })
     );
    })
   ));
   renderRulesCfList();
   document.getElementById('rules-dr-cards').replaceChildren(...[...dps, ...rps].map(x => {
    const fields = formatDelayOrReleaseProfileDetails(x);
    return el('div', { class: 'subbox view-stack', style: 'background:var(--panel);padding:9px 12px;gap:6px;' },
     el('div', { class: 'row' },
      el('strong', { class: 'small', text: x.name }),
      pill(formatProfileOrderBadge(x.order_index), 'muted')
     ),
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' }, ...fields.map(f => pill(f, 'muted')))
    );
   }));
   document.getElementById('naming-editor').value = JSON.stringify(nm || {}, null, 2);
   renderQualityDefinitionsTable(qdefs || [], k);
  } catch (_) {}
 }
 function renderQualityDefinitionsTable(qdefs, k) {
  const countEl = document.getElementById('qdefs-count');
  const box = document.getElementById('rules-qdefs-body');
  if (!box) return;
  if (countEl) countEl.textContent = `${qdefs.length} definitions`;
  if (qdefs.length === 0) {
   box.replaceChildren(el('div', { class: 'small muted', text: 'No quality definitions available.' }));
   return;
  }
  const refMins = k === 'movie' ? 120 : 45;
  const fmtEst = (mbMin, zeroLabel = '∞') => {
   const v = Number(mbMin || 0);
   if (v <= 0) return zeroLabel;
   const gb = (v * refMins) / 1024;
   return gb >= 1 ? `${gb.toFixed(1)} GiB` : `${Math.round(v * refMins)} MiB`;
  };
  box.replaceChildren(el('table', {},
   el('thead', {}, el('tr', {},
    el('th', { text: 'Quality' }),
    el('th', { text: 'Display Title' }),
    el('th', { text: 'Min (MB/m)' }),
    el('th', { text: 'Pref (MB/m)' }),
    el('th', { text: 'Max (MB/m)' }),
    el('th', { text: `${refMins}m Est.` }),
    el('th', { text: 'Save' })
   )),
   el('tbody', {}, ...qdefs.map(row => {
    const titleIn = el('input', { type: 'text', value: row.title || row.quality?.name || '', style: 'width:150px;padding:3px 6px;' });
    const minIn = el('input', { type: 'number', step: '0.1', min: '0', value: fmtFloat(row.minSize ?? 0), style: 'width:76px;padding:3px 6px;' });
    const prefIn = el('input', { type: 'number', step: '0.1', min: '0', value: fmtFloat(row.preferredSize ?? 95), style: 'width:76px;padding:3px 6px;' });
    const maxIn = el('input', { type: 'number', step: '0.1', min: '0', value: fmtFloat(row.maxSize ?? 0), style: 'width:76px;padding:3px 6px;' });
    const estEl = el('span', { class: 'mono small muted' });
    const refreshEst = () => {
     estEl.textContent = `${fmtEst(minIn.value, '0 B')} – ${fmtEst(maxIn.value, '∞')}`;
    };
    refreshEst();
    minIn.addEventListener('input', refreshEst);
    prefIn.addEventListener('input', refreshEst);
    maxIn.addEventListener('input', refreshEst);
    const saveBtn = el('button', {
     type: 'button',
     class: 'btn sm',
     onclick: async () => {
      const minSize = Number(minIn.value);
      const preferredSize = Number(prefIn.value);
      const maxSize = Number(maxIn.value);
      if (!Number.isFinite(minSize) || minSize < 0 || !Number.isFinite(preferredSize) || !Number.isFinite(maxSize) || minSize > preferredSize || (maxSize > 0 && preferredSize > maxSize)) {
       toast('Invalid size bounds: require 0 <= Min <= Preferred <= Max (or Max=0)', 'warn');
       return;
      }
      await apiJson('/api/v1/profiles/quality-definitions', {
       method: 'PUT',
       headers: { 'Content-Type': 'application/json' },
       body: JSON.stringify({
        kind: k,
        id: row.id,
        quality: row.quality,
        title: titleIn.value.trim() || row.quality?.name || 'Quality',
        minSize,
        preferredSize,
        maxSize,
       }),
      });
      toast(`Saved ${row.quality?.name || row.title} definition`, 'ok');
     },
    }, 'Save');
    return el('tr', {},
     el('td', {}, el('strong', { class: 'small', text: row.quality?.name || '-' }), row.quality?.resolution ? el('span', { class: 'small muted', text: ` (${row.quality.resolution}p)` }) : null),
     el('td', {}, titleIn),
     el('td', {}, minIn),
     el('td', {}, prefIn),
     el('td', {}, maxIn),
     el('td', {}, estEl),
     el('td', {}, saveBtn)
    );
   }))
  ));
 }
 window.loadRulesTab = loadRulesTab;
 window.renderRulesCfList = () => {
  const q = (document.getElementById('cf-filter')?.value || '').trim().toLowerCase();
  const list = state.rules.cfs.filter(c => !q || (c.name || '').toLowerCase().includes(q));
  document.getElementById('rules-cf-cards').replaceChildren(...list.map(c =>
   el('div', { class: 'row', style: 'padding:6px 9px;border-radius:6px;background:var(--panel);border:1px solid var(--border);' },
    el('span', { class: 'small', text: c.name }),
    el('div', { class: 'flex', style: 'gap:6px;' },
     c.include_when_renaming ? pill('Rename', 'info') : null,
     pill(`${Array.isArray(c.specs_json) ? c.specs_json.length : 0} specs`, 'muted'),
     el('button', { type: 'button', class: 'btn sm', text: 'Edit', onclick: () => window.openCustomFormatModal(c) })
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
   state.modules.list = extractModuleList(mods);
   syncStatusPillTooltip(state.modules.list);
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
  await withBusyButton('arr-port-btn', 'Porting...', async () => {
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
  });
 };
 // ---- CONFIG & SECRETS VAULT ----
 let activeVaultKey = null;
 let activeVaultBundle = null;
 let vaultPlexPinTimer = null;
 const vaultEntryByKey = new Map();
 const vaultHiddenSlots = new Set();
 const vaultShownSlots = new Set();
 const DEFAULT_OPT_IN_VAULT_IDS = new Set([
  'btn',
  'ptp',
  'hdbits',
  'bhd',
  'filelist',
  'prowlarr.api_key',
  'irc.nickserv_password',
 ]);
 const vaultTestResults = new Map();
 const vaultHiddenTrayGroups = new Set();

 const VAULT_SECRET_BUNDLES = [
  {
   id: 'btn',
   group: 'Trackers',
   title: 'BTN (BroadcasTheNet)',
   description: 'Native JSON-RPC v1 search (`150/hr`), Guardian H&R sync, and isolated tracker passkey.',
   verifyKey: 'btn.api_key',
   where: 'BTN -> User Settings -> API & Announce',
   links: [
    { label: 'Open BTN User Settings', url: 'https://broadcasthe.net/user.php?action=edit', primary: true },
   ],
   steps: [
    'Sign in to BroadcastheNet from your static home IP and open User Settings -> API.',
    'Copy your JSON-RPC v1 API Key (never paste your announce passkey into the API Key field).',
    'Optionally add your Tracker Passkey via the Zero-Exposure Passkey Extractor or paste the 32-char passkey below.',
   ],
   action: { label: 'Open Zero-Exposure Passkey Extractor', run: () => { window.closeVaultModal(); window.openSecretsVault(true); } },
   warning: 'Always keep VPN/proxy OFF for BTN API traffic (Monarr automatically enforces .no_proxy() and the strict 150 queries/hour limit).',
   wires: 'Hot-wires native BroadcastheNet JSON-RPC search, H&R Guardian snatch sync, Horizon Radar, and CrossSeed pre-2023 lookup.',
   fields: [
    { key: 'btn.api_key', shortLabel: 'JSON-RPC API Key', required: true, inputType: 'password', placeholder: '32-char BTN JSON-RPC API Key' },
    { key: 'btn.passkey', shortLabel: 'Tracker Passkey (Optional)', required: false, inputType: 'password', placeholder: '32-char announce passkey (isolated from API key)' },
   ],
  },
  {
   id: 'ptp',
   group: 'Trackers',
   title: 'PassThePopcorn (PTP)',
   description: 'Native PTP JSON search (Golden Popcorn, Checked, Freeleech) via paired ApiUser + ApiKey headers.',
   verifyKey: 'ptp.api_key',
   where: 'PassThePopcorn -> Edit Profile -> Security -> API Keys',
   links: [
    { label: 'Open PTP Site', url: 'https://passthepopcorn.me', primary: true },
   ],
   steps: [
    'Sign in to PassThePopcorn and open User Profile -> Edit Profile -> Security.',
    'Generate API credentials if not already active and copy both `ApiUser` and `ApiKey` (distinct from your torrent announce passkey).',
    'Paste both values below and click "Save & Test Live" to verify against PTP in one step.',
   ],
   wires: 'Immediately hot-wires `ptp-native` in Indexer Hub, suppresses duplicate Prowlarr/Radarr PTP cards, and verifies live IMDb searches.',
   fields: [
    { key: 'ptp.api_user', shortLabel: 'ApiUser', required: true, inputType: 'password', placeholder: 'PTP ApiUser header token' },
    { key: 'ptp.api_key', shortLabel: 'ApiKey', required: true, inputType: 'password', placeholder: 'PTP ApiKey secret' },
   ],
  },
  {
   id: 'hdbits',
   group: 'Trackers',
   title: 'HDBits',
   description: 'Native HDBits `/api/torrents` JSON API search with Internal and Freeleech tags.',
   verifyKey: 'hdbits.passkey',
   where: 'HDBits -> Account Username & Profile -> Security -> Passkey',
   steps: [
    'Enter your exact HDBits login username (case-sensitive).',
    'Sign in to HDBits and open Profile -> Security to copy your Passkey.',
    'Paste both below and click "Save & Test Live" to verify against `/api/torrents`.',
   ],
   warning: 'Static home IP required on HDBits API; Monarr enforces `.no_proxy()` on private trackers automatically.',
   wires: 'Hot-wires native HDBits JSON API search (internal & freeleech tags) and verifies live.',
   fields: [
    { key: 'hdbits.username', shortLabel: 'Username', required: true, inputType: 'text', placeholder: 'Exact HDBits username' },
    { key: 'hdbits.passkey', shortLabel: 'Passkey', required: true, inputType: 'password', placeholder: 'HDBits passkey (32-40 hex chars)' },
   ],
  },
  {
   id: 'bhd',
   group: 'Trackers',
   title: 'BeyondHD (BHD)',
   description: 'Native BeyondHD `/api/torrents/{api_key}` JSON API search and optional direct RSS download key.',
   verifyKey: 'bhd.api_key',
   where: 'BeyondHD -> My Security -> API Key & RSS Key',
   steps: [
    'Sign in to BeyondHD and navigate to User Menu -> My Security.',
    'Copy your API Key (required for JSON search) and optionally your RSS Key (for authenticated `.torrent` downloads).',
    'Click "Save & Test Live" to verify your API Key immediately.',
   ],
   wires: 'Hot-wires native BeyondHD JSON API search (Freeleech, Limited, Refund, Internal flags) and authenticated `.torrent` grabs.',
   fields: [
    { key: 'bhd.api_key', shortLabel: 'API Key', required: true, inputType: 'password', placeholder: 'BeyondHD API Key' },
    { key: 'bhd.rss_key', shortLabel: 'RSS Key (Optional)', required: false, inputType: 'password', placeholder: 'BeyondHD RSS Key (optional)' },
   ],
  },
  {
   id: 'filelist',
   group: 'Trackers',
   title: 'FileList.io',
   description: 'Native FileList `api.php` IMDb & title search with FreeLeech, DoubleUp, and Internal metadata.',
   verifyKey: 'filelist.passkey',
   where: 'FileList.io -> Account Username & Profile -> Passkey',
   steps: [
    'Enter your exact FileList.io login username.',
    'Sign in to FileList.io and open User Profile -> Passkey.',
    'Paste both below and click "Save & Test Live" to verify against `api.php`.',
   ],
   wires: 'Hot-wires native FileList `api.php` JSON search and verifies live.',
   fields: [
    { key: 'filelist.username', shortLabel: 'Username', required: true, inputType: 'text', placeholder: 'FileList.io username' },
    { key: 'filelist.passkey', shortLabel: 'Passkey', required: true, inputType: 'password', placeholder: 'FileList.io passkey' },
   ],
  },
 ];

 function getVaultBundleById(id) {
  return VAULT_SECRET_BUNDLES.find(b => b.id === id) || null;
 }

 function getVaultBundleForKey(key) {
  return VAULT_SECRET_BUNDLES.find(b => b.fields.some(f => f.key === key)) || null;
 }

 function syncHiddenSlotsFromResponse(data) {
  if (!data) return;
  if (Array.isArray(data.hidden_slots)) {
   vaultHiddenSlots.clear();
   for (const s of data.hidden_slots) {
    if (typeof s === 'string' && s.trim()) vaultHiddenSlots.add(s.trim());
   }
  }
  if (Array.isArray(data.shown_slots)) {
   vaultShownSlots.clear();
   for (const s of data.shown_slots) {
    if (typeof s === 'string' && s.trim()) vaultShownSlots.add(s.trim());
   }
  }
 }

 function isVaultCardHidden(card) {
  if (!card) return false;
  if (vaultHiddenSlots.has(card.id)) return true;
  if (DEFAULT_OPT_IN_VAULT_IDS.has(card.id)) {
   return !(card.configuredAny || vaultShownSlots.has(card.id));
  }
  return false;
 }

 const SECRET_WALKTHROUGHS = {
  'media.tmdb_api_key': {
   where: 'TMDB Account -> Settings -> API',
   links: [
    { label: 'Open TMDB API Settings', url: 'https://www.themoviedb.org/settings/api', primary: true },
    { label: 'Create Free TMDB Account', url: 'https://www.themoviedb.org/signup' },
   ],
   steps: [
    'Sign in to The Movie Database (free for personal use, instant approval, no card).',
    'Click Create -> Developer -> Accept Terms and select Personal / Non-commercial use.',
    'Fill the form using the 1-click Copy values below, then copy either your v3 API Key (32 hex chars) or v4 Read Access Token (eyJ...).',
   ],
   copyValues: [
    { label: 'Application Name', value: 'Monarr' },
    { label: 'Application URL', value: 'http://localhost' },
    { label: 'Application Summary', value: 'Personal self-hosted home media library metadata and artwork catalog.' },
   ],
   formatHelp: 'Accepts either TMDB 32-char v3 API Key or v4 Read Access Token (eyJ...).',
   wires: 'Hot-wires native TMDB metadata lookup, release dates, collections, and missing poster/fanart backfill without touching existing disk sidecars.',
  },
  'media.tvdb_api_key': {
   where: 'TheTVDB Account -> Dashboard -> API Keys',
   links: [
    { label: 'Open TVDB API Keys', url: 'https://thetvdb.com/dashboard/account/apikeys', primary: true },
   ],
   steps: [
    'Sign in at thetvdb.com and open Account -> API Keys -> Generate New Project Key.',
    'Enter "Monarr" as the project name and select personal non-commercial usage.',
    'Copy the Project API Key (optional: TVMaze + TMDB already work out of the box without TVDB).',
   ],
   copyValues: [
    { label: 'Project Name', value: 'Monarr' },
   ],
   formatHelp: 'Project UUID / API key string (minimum 16 characters).',
   wires: 'Hot-wires optional TVDB verification inside Horizon Radar and episode schedule disambiguation.',
  },
  'btn.api_key': {
   where: 'BTN -> User Settings -> API',
   links: [
    { label: 'Open BTN User Settings', url: 'https://broadcasthe.net/user.php?action=edit', primary: true },
   ],
   steps: [
    'Sign in to BroadcastheNet from your static home IP and open User Settings -> API.',
    'Generate (or view) your JSON-RPC v1 API Key and ensure your current WAN IP is approved.',
    'Do NOT paste your announce passkey here — JSON-RPC search uses this API Key exclusively.',
   ],
   warning: 'Always keep VPN/proxy OFF for BTN API traffic (Monarr automatically ignores HTTP_PROXY via .no_proxy() and enforces the strict 150 queries/hour limit).',
   formatHelp: 'BTN JSON-RPC v1 key (typically 32 hexadecimal characters).',
   wires: 'Hot-wires direct native BroadcastheNet (JSON-RPC) search (replaces Prowlarr BTN), H&R Guardian live snatch sync, Horizon Radar, and CrossSeed pre-2023 lookup.',
   pairedWith: 'btn.passkey',
  },
  'btn.passkey': {
   where: 'BTN Announce URL or Any BTN .torrent File (Local Extraction Recommended)',
   steps: [
    'Recommended: Use Monarr Zero-Exposure Passkey Extractor below on any existing BTN .torrent file — the passkey never touches clipboard or chat.',
    'Alternatively, copy ONLY the 32-char passkey segment from BTN User Settings (never paste an entire announce URL into chat).',
   ],
   action: { label: 'Open Zero-Exposure Passkey Extractor', run: () => { window.closeVaultModal(); window.openSecretsVault(true); } },
   formatHelp: '32-character hexadecimal tracker passkey (must not start with http://).',
   wires: 'Seals your BTN tracker announce/download passkey in SQLite strictly isolated from `btn.api_key` and logs.',
   pairedWith: 'btn.api_key',
  },
  'ptp.api_user': {
   where: 'PassThePopcorn -> Edit Profile -> Security -> ApiUser',
   links: [
    { label: 'Open PTP Site', url: 'https://passthepopcorn.me', primary: true },
   ],
   steps: [
    'Sign in to PassThePopcorn and go to User Profile -> Edit Profile -> Security.',
    'Generate API credentials if not already active and copy the `ApiUser` header value.',
    'After saving `ptp.api_user`, click "Next: Configure ptp.api_key" to save the paired `ApiKey` and verify live.',
   ],
   formatHelp: 'Non-empty PTP ApiUser token/identifier (no whitespace or masked asterisks).',
   wires: 'Pairs with `ptp.api_key` to activate native PassThePopcorn JSON search (with Golden Popcorn, Checked, and Freeleech) and hide duplicate Prowlarr PTP cards.',
   pairedWith: 'ptp.api_key',
  },
  'ptp.api_key': {
   where: 'PassThePopcorn -> Edit Profile -> Security -> ApiKey',
   links: [
    { label: 'Open PTP Site', url: 'https://passthepopcorn.me', primary: true },
   ],
   steps: [
    'Open User Profile -> Edit Profile -> Security on PassThePopcorn.',
    'Copy the `ApiKey` secret (this is distinct from your torrent announce passkey).',
    'Make sure `ptp.api_user` is also set so "Save & Test Live" can run a real JSON API check against PTP.',
   ],
   formatHelp: 'PTP ApiKey secret string (non-empty, >= 16 characters, no whitespace).',
   wires: 'Immediately hot-wires `ptp-native` in Indexer Hub, suppresses duplicate Prowlarr/Radarr PTP cards, and runs live IMDb movie searches natively.',
   pairedWith: 'ptp.api_user',
  },
  'hdbits.username': {
   where: 'HDBits Account Username',
   steps: [
    'Enter your exact HDBits login username (case-sensitive).',
    'Pair with `hdbits.passkey` on the next step to enable live `/api/torrents` verification.',
   ],
   formatHelp: 'HDBits account username (no spaces).',
   wires: 'Pairs with `hdbits.passkey` for native HDBits JSON API queries.',
   pairedWith: 'hdbits.passkey',
  },
  'hdbits.passkey': {
   where: 'HDBits -> Profile / Security -> Passkey',
   steps: [
    'Sign in to HDBits and open Profile -> Security (or copy your passkey segment).',
    'Ensure `hdbits.username` is also saved in the Vault, then click "Save & Test Live".',
   ],
   warning: 'Static home IP required on HDBits API; Monarr enforces `.no_proxy()` on private trackers automatically.',
   formatHelp: 'HDBits passkey (typically 32–40 hexadecimal characters).',
   wires: 'Hot-wires native HDBits JSON API search (internal & freeleech tags) and verifies live against `/api/torrents`.',
   pairedWith: 'hdbits.username',
  },
  'bhd.api_key': {
   where: 'BeyondHD -> My Security -> API Key',
   steps: [
    'Sign in to BeyondHD and navigate to User Menu -> My Security -> API Key.',
    'Generate or copy your API key (32+ chars) and click "Save & Test Live".',
    'Optionally pair `bhd.rss_key` afterwards for direct `.torrent` RSS/download fetches.',
   ],
   formatHelp: 'BeyondHD API Key string (>= 20 chars, no whitespace).',
   wires: 'Hot-wires native BeyondHD JSON API search (Freeleech, Limited, Refund, Internal flags) and verifies live.',
   pairedWith: 'bhd.rss_key',
  },
  'bhd.rss_key': {
   where: 'BeyondHD -> My Security -> RSS Key',
   steps: [
    'Sign in to BeyondHD and navigate to User Menu -> My Security -> RSS Key.',
    'Copy your RSS key so BeyondHD API search results include working authenticated download links.',
   ],
   formatHelp: 'BeyondHD RSS Key string (>= 20 chars, no whitespace).',
   wires: 'Enables direct `.torrent` fetches on native BeyondHD search & RSS grabs.',
   pairedWith: 'bhd.api_key',
  },
  'filelist.username': {
   where: 'FileList.io Account Username',
   steps: [
    'Enter your exact FileList.io login username.',
    'Pair with `filelist.passkey` on the next step for live `api.php` verification.',
   ],
   formatHelp: 'FileList account username (no spaces).',
   wires: 'Pairs with `filelist.passkey` to enable native FileList IMDb & title searches.',
   pairedWith: 'filelist.passkey',
  },
  'filelist.passkey': {
   where: 'FileList.io -> Profile -> Passkey',
   steps: [
    'Sign in to FileList.io and open your User Profile -> Passkey.',
    'Ensure `filelist.username` is also configured in the Vault, then click "Save & Test Live".',
   ],
   formatHelp: 'FileList passkey string (minimum 16 characters, no URLs).',
   wires: 'Hot-wires native FileList `api.php` JSON search (FreeLeech, DoubleUp, Internal metadata) and verifies live.',
   pairedWith: 'filelist.username',
  },
  'plex.token': {
   where: 'Recommended: Inline Plex.tv PIN OAuth (No Manual XML Hunting)',
   steps: [
    'Easiest path: Click "Sign in with Plex (PIN OAuth)" below to open plex.tv, approve the 4-character PIN, pick your server, and seal the token automatically.',
    'Manual fallback: Open any library item in Plex Web -> Get Info -> View XML, and paste ONLY the token after `X-Plex-Token=` below.',
   ],
   action: { label: 'Sign in with Plex (PIN OAuth)', run: () => window.startVaultPlexPinOAuth(false) },
   warning: 'Do not paste the entire XML URL — paste only the token string after `X-Plex-Token=`.',
   formatHelp: 'Alphanumeric Plex token (~20 chars); must not include `http://` or `X-Plex-Token=`.',
   wires: 'Hot-wires Plex Media Server health monitoring, drift detection, signed artwork proxy, and active-stream maintenance deferral.',
  },
  'qbit.password': {
   where: 'qBittorrent WebUI -> Tools -> Options -> Web UI -> Authentication',
   steps: [
    'Open your whitelisted external qBittorrent WebUI settings (`Options -> Web UI`).',
    'Enter the WebUI password stored in `monarr.toml` (via `${secret:qbit.password}` or matching `clients.qbittorrent`).',
   ],
   formatHelp: 'Non-empty password for the external qBittorrent WebUI user.',
   wires: 'Secures qBittorrent authentication inside Monarr SQLite Vault instead of keeping plaintext passwords in `monarr.toml`.',
  },
  'prowlarr.api_key': {
   where: 'Optional Legacy: Prowlarr -> Settings -> General -> Security -> API Key',
   steps: [
    'Note: Prowlarr is OPTIONAL once native trackers (BTN, PTP, HDBits, BeyondHD, FileList, UNIT3D, Newznab) are configured directly in Monarr.',
    'If keeping Prowlarr for Cardigann-only sites, copy Settings -> General -> Security -> API Key from Prowlarr.',
   ],
   formatHelp: '32-char hexadecimal Prowlarr API Key.',
   wires: 'Authenticates legacy Prowlarr Torznab indexer sync (can be deleted once all needed trackers are native in Indexer Hub).',
  },
  'irc.nickserv_password': {
   where: 'BTN IRC NickServ Registration (`/msg NickServ SET PASSWORD`)',
   steps: [
    'Enter ONLY your IRC NickServ password used by Monarr\'s listen-only `#BTN-Announce` observer nick.',
    'Leave blank/unchanged unless rotating your NickServ registration.',
   ],
   warning: 'CRITICAL: NEVER paste `CableGuy IDENTIFY <user> <key>` or your BTN `IRCKey` here! Use Setup Guide -> Step 5 (Alerts & IRC -> Tracker IRC) if setting up CableGuy.',
   formatHelp: 'NickServ password only (actively blocks accidental `CableGuy` / `IDENTIFY` pastes).',
   wires: 'Identifies your read-only IRC observer nick on `irc.broadcasthe.net` automatically.',
  },
  'web.auth_token': {
   where: 'Self-Generated High-Entropy Bearer Token (Required for Non-LAN Bindings)',
   steps: [
    'Click "Generate 256-Bit Token" below (or paste your own high-entropy secret >= 24 chars).',
    'Save your generated token to a password manager right away — Monarr will never display it again.',
   ],
   generatable: true,
   formatHelp: 'High-entropy secret string (recommended >= 24 characters, e.g. 64 hex chars).',
   wires: 'Protects non-loopback Web UI, REST API, and compatibility endpoints (`Authorization: Bearer <token>`).',
  },
  'mcp.auth_token': {
   where: 'Self-Generated Dedicated Bearer Token for `/mcp` Endpoint',
   steps: [
    'Click "Generate 256-Bit Token" below to mint a dedicated `/mcp` token isolated from `web.auth_token`.',
    'Copy the token into your MCP client config (`Authorization: Bearer <token>`) before saving.',
   ],
   copyValues: [
    { label: 'MCP Endpoint Path', value: '/mcp' },
    { label: 'Header Format', value: 'Authorization: Bearer <your-token>' },
   ],
   generatable: true,
   formatHelp: 'Dedicated high-entropy bearer token (>= 24 chars), kept separate from `web.auth_token`.',
   wires: 'Locks down the HTTP `/mcp` JSON-RPC endpoint for external AI/agent clients.',
  },
 };

 function getSecretWalkthrough(key, entry) {
  if (SECRET_WALKTHROUGHS[key]) return SECRET_WALKTHROUGHS[key];
  if (String(key || '').startsWith('indexer.')) {
   const parts = String(key).split('.');
   const idxId = parts[1] || 'custom';
   const slotType = parts.slice(2).join('.') || 'credential';
   return {
    where: `Native Indexer \`${idxId}\` (${slotType})`,
    steps: [
     `Open your tracker or Usenet indexer account settings for \`${idxId}\` and generate/copy the \`${slotType}\` credential.`,
     'Paste the credential below to seal it in SQLite AES-256-GCM without touching `monarr.toml`.',
    ],
    formatHelp: 'Non-empty credential (do not include surrounding quotes or URLs unless configuring a custom URL).',
    wires: `Hot-reloads native indexer \`${idxId}\` cleanly in Indexer Hub with zero daemon restart.`,
   };
  }
  return {
   where: (entry && entry.setup_hint) || 'Provider or Service Account Settings',
   steps: [
    `Obtain the credential required for \`${key}\` from the target service.`,
    'Paste below to encrypt it at rest with AES-256-GCM.',
   ],
   formatHelp: 'Non-empty credential string without masked placeholder asterisks.',
   wires: `Referenced via \`\${secret:${key}}\` or direct Monarr runtime lookup.`,
  };
 }

 function classifySecretCredential(key, raw) {
  const s = String(raw || '').trim();
  if (!s) return null;
  if (/^\*{3,}|redacted|\[redacted\]$/i.test(s)) {
   return { ok: false, tone: 'bad', label: 'Looks like a masked placeholder (`***` / REDACTED) — paste the real secret' };
  }
  if (key === 'media.tmdb_api_key') {
   if (/^https?:\/\//i.test(s)) {
    return { ok: false, tone: 'warn', label: 'Looks like a URL — paste the API Key or Read Access Token instead' };
   }
   if (/^[a-f0-9]{32}$/i.test(s)) {
    return { ok: true, tone: 'ok', label: 'Detected TMDB v3 API Key (32-char hex)' };
   }
   if (s.startsWith('eyJ') && s.split('.').length === 3 && s.length > 40) {
    return { ok: true, tone: 'ok', label: 'Detected TMDB v4 Read Access Token (JWT) — supported!' };
   }
   return { ok: false, tone: 'warn', label: 'Expected 32-char v3 API Key or v4 Read Access Token (JWT)' };
  }
  if (key === 'irc.nickserv_password') {
   if (/cableguy|irckey|\bidentify\b/i.test(s)) {
    return { ok: false, tone: 'bad', label: 'STOP: Looks like a CableGuy / IRCKey string — NEVER store IRCKey here!' };
   }
   return s.length >= 6
    ? { ok: true, tone: 'ok', label: `NickServ password format OK (${s.length} chars)` }
    : { ok: false, tone: 'warn', label: 'NickServ password looks unusually short' };
  }
  if (key === 'plex.token') {
   if (/https?:\/\/|x-plex-token=/i.test(s)) {
    return { ok: false, tone: 'warn', label: 'Paste ONLY the token string after `X-Plex-Token=`, not the full URL' };
   }
   return s.length >= 12
    ? { ok: true, tone: 'ok', label: `Plex token format OK (${s.length} chars)` }
    : { ok: false, tone: 'warn', label: 'Plex token is usually ~20 characters' };
  }
  if (key === 'btn.api_key' || key === 'btn.passkey' || key === 'prowlarr.api_key') {
   if (/^https?:\/\//i.test(s) || /\s/.test(s)) {
    return { ok: false, tone: 'warn', label: 'Paste ONLY the key token (no URLs or whitespace)' };
   }
   return /^[a-f0-9]{32}$/i.test(s)
    ? { ok: true, tone: 'ok', label: '32-char hex format OK' }
    : (s.length >= 24 ? { ok: true, tone: 'info', label: `Key format accepted (${s.length} chars)` } : { ok: false, tone: 'warn', label: 'Expected 32-char hex key (verify no truncation)' });
  }
  if (key === 'web.auth_token' || key === 'mcp.auth_token') {
   return s.length >= 24
    ? { ok: true, tone: 'ok', label: `Strong bearer token (${s.length} chars)` }
    : { ok: false, tone: 'warn', label: `Recommended >= 24 chars (${s.length} entered)` };
  }
  if (key === 'hdbits.username' || key === 'filelist.username') {
   if (/^https?:\/\//i.test(s) || /\s/.test(s)) {
    return { ok: false, tone: 'warn', label: 'Username should not contain URLs or whitespace' };
   }
   return s.length >= 2
    ? { ok: true, tone: 'ok', label: `Username format OK (${s.length} chars)` }
    : { ok: false, tone: 'warn', label: 'Username looks too short' };
  }
  if (['ptp.api_key', 'ptp.api_user', 'hdbits.passkey', 'bhd.api_key', 'bhd.rss_key', 'filelist.passkey'].includes(key)) {
   if (/^https?:\/\//i.test(s) || /\s/.test(s)) {
    return { ok: false, tone: 'warn', label: 'Credential should not contain URLs or whitespace' };
   }
   return s.length >= 8
    ? { ok: true, tone: 'ok', label: `Credential format OK (${s.length} chars)` }
    : { ok: false, tone: 'warn', label: 'Credential looks shorter than usual' };
  }
  return s.length >= 4
   ? { ok: true, tone: 'info', label: `Ready to encrypt (${s.length} chars)` }
   : { ok: false, tone: 'warn', label: 'Value looks very short' };
 }

 function generateSecureVaultToken() {
  const bytes = new Uint8Array(32);
  if (window.crypto && window.crypto.getRandomValues) {
   window.crypto.getRandomValues(bytes);
  } else {
   for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
  }
  return Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
 }

 function isVaultKeyTestable(entry) {
  if (!entry) return false;
  return Boolean(entry.verifies_live || entry.key === 'qbit.password' || entry.key === 'plex.token' || entry.key === 'prowlarr.api_key');
 }

 function buildWalkthroughStage1And2(guide, statusBadgeNode) {
  const stage1 = el('div', { class: 'tmdb-stage' + (guide.done ? ' done' : '') },
   el('div', { class: 'tmdb-stage-head' },
    el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
     el('span', { class: 'tmdb-stage-badge', text: guide.done ? '✓' : '1' }),
     el('strong', { class: 'small', text: `Where to Get It: ${stripInlineCodeTicks(guide.where)}` })
    ),
    statusBadgeNode
   ),
   el('ol', { class: 'tmdb-steps-list' }, ...(guide.steps || []).map(st => el('li', { text: stripInlineCodeTicks(st) }))),
   (guide.links && guide.links.length) || guide.action
    ? el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
       ...(guide.links || []).map(lnk => el('a', {
        class: 'btn sm' + (lnk.primary ? ' primary' : ''),
        href: lnk.url,
        target: '_blank',
        rel: 'noopener noreferrer',
        text: lnk.label,
       })),
       guide.action ? el('button', {
        class: 'btn sm primary',
        type: 'button',
        text: guide.action.label,
        onclick: () => guide.action.run(),
       }) : null
      )
    : null,
   guide.warning ? el('div', { class: 'tmdb-warn-box', text: stripInlineCodeTicks(guide.warning) }) : null
  );

  const stage2 = (guide.copyValues && guide.copyValues.length)
   ? el('div', { class: 'tmdb-stage' + (guide.done ? ' done' : '') },
      el('div', { class: 'tmdb-stage-head' },
       el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
        el('span', { class: 'tmdb-stage-badge', text: guide.done ? '✓' : '2' }),
        el('strong', { class: 'small', text: '1-Click Copy Setup Values' })
       ),
       pill('Copy-Ready', 'info')
      ),
      el('div', { class: 'tmdb-copy-grid' }, ...guide.copyValues.map(item =>
       el('div', { class: 'tmdb-copy-row' },
        el('div', { style: 'min-width:0;flex:1;' },
         el('span', { class: 'small soft', style: 'font-weight:700;margin-right:8px;', text: `${item.label}:` }),
         el('span', { class: 'small mono', text: item.value })
        ),
        el('button', {
         class: 'btn sm',
         type: 'button',
         text: 'Copy',
         onclick: () => copyWalkthroughText(item.value, item.label),
        })
       )
      ))
     )
   : null;

  return stage2 ? [stage1, stage2] : [stage1];
 }

 function renderVaultModalWalkthrough(entry) {
  const guide = getSecretWalkthrough(entry.key, entry);
  const wtBox = document.getElementById('vault-modal-walkthrough');
  const nextBox = document.getElementById('vault-modal-next');
  const genBtn = document.getElementById('vault-generate-btn');
  const fmtEl = document.getElementById('vault-modal-format');
  const configured = Boolean(entry.configured);

  if (genBtn) {
   if (guide.generatable) genBtn.classList.remove('hidden');
   else genBtn.classList.add('hidden');
  }
  if (fmtEl) {
   fmtEl.className = 'small muted';
   fmtEl.textContent = stripInlineCodeTicks(guide.formatHelp || '');
  }

  if (wtBox) {
   const statusBadge = configured ? pill(`Currently Set ${entry.hint || ''}`, 'ok') : pill('Not Set', 'warn');
   wtBox.replaceChildren(...buildWalkthroughStage1And2({ ...guide, done: configured }, statusBadge));
  }

  if (nextBox) {
   const companionKey = guide.pairedWith;
   const companionEntry = companionKey ? (vaultEntryByKey.get(companionKey) || { key: companionKey, label: companionKey, configured: false, verifies_live: companionKey.endsWith('api_key') || companionKey.endsWith('passkey') }) : null;
   nextBox.replaceChildren(
    el('div', { class: 'tmdb-stage' },
     el('div', { class: 'tmdb-stage-head' },
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
       el('span', { class: 'tmdb-stage-badge', text: '4' }),
       el('strong', { class: 'small', text: 'What Hot-Wires Automatically After Saving' })
      ),
      companionEntry
       ? pill(`Companion ${companionKey}: ${companionEntry.configured ? 'Configured' : 'Needed'}`, companionEntry.configured ? 'ok' : 'warn')
       : pill('Zero-Restart Hot-Wire', 'ok')
     ),
     el('div', { class: 'small muted', text: stripInlineCodeTicks(guide.wires || '') }),
     companionEntry
      ? el('div', { class: 'flex', style: 'gap:8px;align-items:center;flex-wrap:wrap;' },
         el('button', {
          class: 'btn sm' + (companionEntry.configured ? '' : ' primary'),
          type: 'button',
          text: `${companionEntry.configured ? 'Rotate Companion' : 'Switch to Companion'}: ${companionKey}`,
          onclick: () => window.openVaultModal(companionEntry),
         })
        )
      : null
    )
   );
  }
 }

 function renderVaultBundleModalWalkthrough(bundle) {
  const wtBox = document.getElementById('vault-modal-walkthrough');
  const nextBox = document.getElementById('vault-modal-next');
  const genBtn = document.getElementById('vault-generate-btn');
  if (genBtn) genBtn.classList.add('hidden');

  const fieldEntries = bundle.fields.map(f => ({
   field: f,
   entry: vaultEntryByKey.get(f.key) || { key: f.key, label: f.shortLabel, configured: false, verifies_live: f.key === bundle.verifyKey },
  }));
  const reqFields = fieldEntries.filter(x => x.field.required);
  const reqDone = reqFields.filter(x => x.entry.configured).length;
  const anyDone = fieldEntries.some(x => x.entry.configured);
  const allReqDone = reqDone === reqFields.length;

  if (wtBox) {
   const badge = allReqDone
    ? pill('All Required Credentials Set', 'ok')
    : (anyDone ? pill(`${reqDone}/${reqFields.length} Required Set`, 'warn') : pill('Not Set', 'warn'));
   wtBox.replaceChildren(...buildWalkthroughStage1And2({ ...bundle, done: allReqDone }, badge));
  }
  if (nextBox) {
   nextBox.replaceChildren(
    el('div', { class: 'tmdb-stage' },
     el('div', { class: 'tmdb-stage-head' },
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
       el('span', { class: 'tmdb-stage-badge', text: '4' }),
       el('strong', { class: 'small', text: 'What Hot-Wires Automatically After Saving' })
      ),
      pill('Zero-Restart Hot-Wire', 'ok')
     ),
     el('div', { class: 'small muted', text: stripInlineCodeTicks(bundle.wires || '') })
    )
   );
  }
 }

 function clearVaultPlexPinTimer() {
  if (vaultPlexPinTimer) {
   clearInterval(vaultPlexPinTimer);
   vaultPlexPinTimer = null;
  }
 }

 window.generateSecretIntoModal = async () => {
  const valEl = document.getElementById('vault-modal-value');
  if (!valEl) return;
  const tok = generateSecureVaultToken();
  valEl.value = tok;
  if (typeof valEl.oninput === 'function') valEl.oninput();
  await copyWalkthroughText(tok, activeVaultKey || 'Generated Token');
  toast('Generated 256-bit token (copied to clipboard — store safely before saving!)', 'info');
 };

 window.openVaultBundleModal = (bundle, focusKey = null) => {
  if (!bundle) return;
  clearVaultPlexPinTimer();
  activeVaultBundle = bundle;
  activeVaultKey = bundle.verifyKey || bundle.fields[0]?.key || null;

  const fieldEntries = bundle.fields.map(f => ({
   field: f,
   entry: vaultEntryByKey.get(f.key) || { key: f.key, label: f.shortLabel, configured: false, verifies_live: f.key === bundle.verifyKey },
  }));
  const reqFields = fieldEntries.filter(x => x.field.required);
  const allReqDone = reqFields.every(x => x.entry.configured);

  document.getElementById('vault-modal-title').textContent = (allReqDone ? 'Rotate: ' : 'Guided Setup: ') + bundle.title;
  document.getElementById('vault-modal-key').textContent = bundle.fields.map(f => f.key).join(' + ');
  document.getElementById('vault-modal-hint').textContent = stripInlineCodeTicks(bundle.description || '');
  document.getElementById('vault-modal-result').textContent = '';

  const oauthBox = document.getElementById('vault-modal-oauth-box');
  if (oauthBox) { oauthBox.classList.add('hidden'); oauthBox.replaceChildren(); }
  const singleWrap = document.getElementById('vault-modal-single-wrap');
  if (singleWrap) singleWrap.classList.add('hidden');
  const bundleBox = document.getElementById('vault-modal-bundle-fields');
  if (bundleBox) {
   bundleBox.classList.remove('hidden');
   bundleBox.replaceChildren(...fieldEntries.map(({ field, entry }) => {
    const inp = el('input', {
     id: `vault-bundle-input-${field.key}`,
     type: field.inputType || 'password',
     autocomplete: 'new-password',
     placeholder: entry.configured
      ? `Set (${entry.hint || '••••'}) — leave blank to keep current value`
      : (field.placeholder || `Enter ${field.shortLabel}`),
    });
    const fmt = el('div', {
     id: `vault-bundle-fmt-${field.key}`,
     class: 'small muted',
     text: entry.configured ? `Currently stored (${entry.hint || '••••'}). Enter a new value only to rotate.` : (field.required ? 'Required credential' : 'Optional credential'),
    });
    inp.addEventListener('input', () => {
     const cls = classifySecretCredential(field.key, inp.value);
     if (!cls) {
      fmt.className = 'small muted';
      fmt.textContent = entry.configured ? `Currently stored (${entry.hint || '••••'}). Enter a new value only to rotate.` : (field.required ? 'Required credential' : 'Optional credential');
     } else {
      fmt.className = `pill ${cls.tone}`;
      fmt.textContent = cls.label;
     }
    });
    return el('div', { class: 'vault-bundle-field' },
     el('div', { class: 'flex', style: 'justify-content:space-between;gap:8px;flex-wrap:wrap;align-items:center;' },
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;flex-wrap:wrap;' },
       el('label', { for: `vault-bundle-input-${field.key}`, class: 'small', style: 'font-weight:700;margin:0;', text: field.shortLabel }),
       el('span', { class: 'small mono muted', text: field.key })
      ),
      entry.configured
       ? pill(`Set ${entry.hint || ''}`, 'ok')
       : pill(field.required ? 'Required' : 'Optional', field.required ? 'warn' : 'muted')
     ),
     inp,
     fmt
    );
   }));
  }

  renderVaultBundleModalWalkthrough(bundle);

  const testBtn = document.getElementById('vault-save-test-btn');
  if (testBtn) testBtn.classList.remove('hidden');
  const testStoredBtn = document.getElementById('vault-test-stored-btn');
  const anySet = fieldEntries.some(x => x.entry.configured);
  if (testStoredBtn) {
   if (anySet) testStoredBtn.classList.remove('hidden');
   else testStoredBtn.classList.add('hidden');
  }

  document.getElementById('vault-secret-modal').classList.remove('hidden');
  pushModal('vault-secret-modal', window.closeVaultModal);
  const targetField = (focusKey && bundle.fields.find(f => f.key === focusKey))
   || (fieldEntries.find(x => x.field.required && !x.entry.configured)?.field)
   || bundle.fields[0];
  if (targetField) {
   document.getElementById(`vault-bundle-input-${targetField.key}`)?.focus();
  }
 };

 window.openVaultModal = (entry) => {
  if (!entry || !entry.key) return;
  vaultEntryByKey.set(entry.key, entry);
  const bundle = getVaultBundleForKey(entry.key);
  if (bundle) {
   window.openVaultBundleModal(bundle, entry.key);
   return;
  }
  clearVaultPlexPinTimer();
  activeVaultBundle = null;
  activeVaultKey = entry.key;

  const oauthBox = document.getElementById('vault-modal-oauth-box');
  if (oauthBox) { oauthBox.classList.add('hidden'); oauthBox.replaceChildren(); }
  const bundleBox = document.getElementById('vault-modal-bundle-fields');
  if (bundleBox) { bundleBox.classList.add('hidden'); bundleBox.replaceChildren(); }
  const singleWrap = document.getElementById('vault-modal-single-wrap');
  if (singleWrap) singleWrap.classList.remove('hidden');

  document.getElementById('vault-modal-title').textContent = (entry.configured ? 'Rotate: ' : 'Guided Setup: ') + (entry.label || entry.key);
  document.getElementById('vault-modal-key').textContent = entry.key;
  document.getElementById('vault-modal-hint').textContent = stripInlineCodeTicks(entry.setup_hint || '');
  const valEl = document.getElementById('vault-modal-value');
  valEl.value = '';
  document.getElementById('vault-modal-label').value = entry.label || '';
  document.getElementById('vault-modal-result').textContent = '';
  renderVaultModalWalkthrough(entry);

  valEl.oninput = () => {
   const fmtEl = document.getElementById('vault-modal-format');
   if (!fmtEl) return;
   const guide = getSecretWalkthrough(activeVaultKey, entry);
   const cls = classifySecretCredential(activeVaultKey, valEl.value);
   if (!cls) {
    fmtEl.className = 'small muted';
    fmtEl.textContent = guide.formatHelp || '';
   } else {
    fmtEl.className = `pill ${cls.tone}`;
    fmtEl.textContent = cls.label;
   }
  };

  const testable = isVaultKeyTestable(entry);
  const testBtn = document.getElementById('vault-save-test-btn');
  if (testBtn) {
   if (testable) testBtn.classList.remove('hidden');
   else testBtn.classList.add('hidden');
  }
  const testStoredBtn = document.getElementById('vault-test-stored-btn');
  if (testStoredBtn) {
   if (testable && (entry.configured || entry.key === 'qbit.password')) testStoredBtn.classList.remove('hidden');
   else testStoredBtn.classList.add('hidden');
  }
  document.getElementById('vault-secret-modal').classList.remove('hidden');
  pushModal('vault-secret-modal', window.closeVaultModal);
  valEl.focus();
 };

 window.closeVaultModal = () => {
  popModal('vault-secret-modal');
  clearVaultPlexPinTimer();
  activeVaultKey = null;
  activeVaultBundle = null;
  const valEl = document.getElementById('vault-modal-value');
  if (valEl) valEl.value = '';
  const bundleBox = document.getElementById('vault-modal-bundle-fields');
  if (bundleBox) bundleBox.replaceChildren();
  const oauthBox = document.getElementById('vault-modal-oauth-box');
  if (oauthBox) { oauthBox.classList.add('hidden'); oauthBox.replaceChildren(); }
  document.getElementById('vault-secret-modal').classList.add('hidden');
 };

 async function refreshVaultViews() {
  await loadConfig();
  if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
   await fetchOnboardingStatus().catch(() => {});
   renderOnboardingWizard();
  }
 }

 window.testVaultCard = async (cardId, verifyKey) => {
  if (!verifyKey) return;
  vaultTestResults.set(cardId, { pending: true, text: 'Testing live connection...' });
  renderVaultSecretsFromCache();
  if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
   renderOnboardingWizard();
  }
  try {
   const res = await apiJson(`/api/v1/secrets/${encodeURIComponent(verifyKey)}/test`, { method: 'POST' });
   const ok = Boolean(res && res.ok);
   const text = ok
    ? (res.message || 'Verified live')
    : (res?.error || res?.verify_result?.error || 'Live verification failed');
   vaultTestResults.set(cardId, { pending: false, ok, text });
   toast(ok ? `${verifyKey}: ${text}` : `${verifyKey}: ${text}`, ok ? 'ok' : 'warn');
  } catch (e) {
   const msg = (e && e.message) ? e.message : 'Test request failed';
   vaultTestResults.set(cardId, { pending: false, ok: false, text: msg });
   toast(`Test failed: ${msg}`, 'warn');
  }
  renderVaultSecretsFromCache();
  if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
   renderOnboardingWizard();
  }
 };

 window.testStoredVaultSecret = async (btnEl = null) => {
  const key = activeVaultBundle ? activeVaultBundle.verifyKey : activeVaultKey;
  const cardId = activeVaultBundle ? activeVaultBundle.id : activeVaultKey;
  if (!key) return;
  const out = document.getElementById('vault-modal-result');
  if (out) {
   out.replaceChildren(el('div', { class: 'vault-card-test-result info', text: `Testing stored \`${key}\` live...` }));
  }
  await withBusyButton(btnEl || 'vault-test-stored-btn', 'Testing...', async () => {
   try {
    const res = await apiJson(`/api/v1/secrets/${encodeURIComponent(key)}/test`, { method: 'POST' });
    const ok = Boolean(res && res.ok);
    const text = ok
     ? (res.message || 'Verified live')
     : (res?.error || res?.verify_result?.error || 'Live verification failed');
    if (cardId) vaultTestResults.set(cardId, { pending: false, ok, text });
    if (out) {
     out.replaceChildren(el('div', { class: `vault-card-test-result ${ok ? 'ok' : 'bad'}`, text }));
    }
    toast(ok ? `Verified: ${text}` : `Verify failed: ${text}`, ok ? 'ok' : 'warn');
    renderVaultSecretsFromCache();
    if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
     renderOnboardingWizard();
    }
   } catch (e) {
    const msg = (e && e.message) ? e.message : 'Test failed';
    if (cardId) vaultTestResults.set(cardId, { pending: false, ok: false, text: msg });
    if (out) out.replaceChildren(el('div', { class: 'vault-card-test-result bad', text: msg }));
    toast(`Verify failed: ${msg}`, 'warn');
   }
  });
 };

 window.submitVaultSecret = async (verify, btnEl = null) => {
  const busyTarget = btnEl || (verify ? 'vault-save-test-btn' : null);
  await withBusyButton(busyTarget, verify ? 'Verifying...' : 'Saving...', async () => {
   if (activeVaultBundle) {
   const bundle = activeVaultBundle;
   const out = document.getElementById('vault-modal-result');
   const entered = [];
   for (const f of bundle.fields) {
    const inp = document.getElementById(`vault-bundle-input-${f.key}`);
    const val = inp ? inp.value.trim() : '';
    if (val) entered.push({ field: f, value: val, inp });
   }
   const anyStored = bundle.fields.some(f => Boolean(vaultEntryByKey.get(f.key)?.configured));
   if (!entered.length) {
    if (verify && anyStored) {
     await window.testStoredVaultSecret();
     return;
    }
    toast('Enter at least one credential value first', 'warn');
    return;
   }

   // Save non-verify fields first, and save verifyKey last if entered.
   const ordered = [
    ...entered.filter(x => x.field.key !== bundle.verifyKey),
    ...entered.filter(x => x.field.key === bundle.verifyKey),
   ];
   const verifyOnLastSave = Boolean(verify && ordered[ordered.length - 1].field.key === bundle.verifyKey);

   try {
    let lastVerifyResult = null;
    const savedHints = [];
    for (let i = 0; i < ordered.length; i++) {
     const item = ordered[i];
     const isLast = i === ordered.length - 1;
     const res = await apiJson(`/api/v1/secrets/${encodeURIComponent(item.field.key)}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
       value: item.value,
       label: null,
       verify: Boolean(verifyOnLastSave && isLast),
      }),
     });
     if (item.inp) {
      item.inp.value = '';
      item.inp.dispatchEvent(new Event('input'));
     }
     const prev = vaultEntryByKey.get(item.field.key) || { key: item.field.key, label: item.field.shortLabel };
     vaultEntryByKey.set(item.field.key, { ...prev, configured: true, hint: res.hint || prev.hint });
     savedHints.push(`${item.field.shortLabel}: ${res.hint}`);
     if (res.verify_result) lastVerifyResult = res.verify_result;
    }

    if (verify && !verifyOnLastSave && bundle.verifyKey) {
     const testRes = await apiJson(`/api/v1/secrets/${encodeURIComponent(bundle.verifyKey)}/test`, { method: 'POST' });
     lastVerifyResult = testRes.verify_result || { ok: testRes.ok, message: testRes.message, error: testRes.error };
    }

    await refreshVaultViews();
    clearIndexerTestsForTracker(bundle.id);
    const testStoredBtn = document.getElementById('vault-test-stored-btn');
    if (testStoredBtn) testStoredBtn.classList.remove('hidden');
    renderVaultBundleModalWalkthrough(bundle);

    if (lastVerifyResult && !lastVerifyResult.ok) {
     const errMsg = lastVerifyResult.error || 'unknown error';
     vaultTestResults.set(bundle.id, { pending: false, ok: false, text: errMsg });
     if (out) {
      out.replaceChildren(el('div', { class: 'vault-card-test-result bad', text: `Saved (${savedHints.join(', ')}). Verify failed: ${errMsg}` }));
     }
     toast('Credentials saved; live verify failed (see note)', 'warn');
     renderVaultSecretsFromCache();
     if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) renderOnboardingWizard();
    } else if (lastVerifyResult && lastVerifyResult.ok) {
     const okMsg = lastVerifyResult.message || 'Verified live';
     vaultTestResults.set(bundle.id, { pending: false, ok: true, text: okMsg });
     if (out) {
      out.replaceChildren(el('div', { class: 'vault-card-test-result ok', text: `Saved (${savedHints.join(', ')}) & verified: ${okMsg}` }));
     }
     toast(`${bundle.title} saved and verified live`, 'ok');
     window.closeVaultModal();
     renderVaultSecretsFromCache();
     if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) renderOnboardingWizard();
    } else {
     const missingReq = bundle.fields.filter(f => f.required && !vaultEntryByKey.get(f.key)?.configured);
     if (missingReq.length) {
      if (out) {
       out.replaceChildren(el('div', {
        class: 'vault-card-test-result info',
        text: `Saved (${savedHints.join(', ')}). Still needed: ${missingReq.map(f => f.shortLabel).join(', ')}.`,
       }));
      }
      toast(`Saved ${savedHints.join(', ')} — enter ${missingReq.map(f => f.shortLabel).join(', ')} to complete`, 'ok');
     } else {
      toast(`Stored ${bundle.title} credentials (${savedHints.join(', ')})`, 'ok');
      window.closeVaultModal();
     }
    }
   } catch (_) {}
   return;
  }

  if (!activeVaultKey) return;
  const savedKey = activeVaultKey;
  const valEl = document.getElementById('vault-modal-value');
  const raw = valEl.value.trim();
  const label = document.getElementById('vault-modal-label').value.trim();
  if (!raw) {
   const prev = vaultEntryByKey.get(savedKey);
   if (verify && prev && (prev.configured || savedKey === 'qbit.password')) {
    await window.testStoredVaultSecret();
    return;
   }
   toast('Enter a secret value first', 'warn');
   return;
  }
  valEl.value = '';
  if (typeof valEl.oninput === 'function') valEl.oninput();
  try {
   const res = await apiJson(`/api/v1/secrets/${encodeURIComponent(savedKey)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ value: raw, label: label || null, verify: !!verify }),
   });
   const prev = vaultEntryByKey.get(savedKey) || { key: savedKey, label: label || savedKey };
   vaultEntryByKey.set(savedKey, { ...prev, configured: true, hint: res.hint || prev.hint });
   await refreshVaultViews();
   const out = document.getElementById('vault-modal-result');
   const guide = getSecretWalkthrough(savedKey, prev);
   const companionKey = guide.pairedWith;
   const companion = companionKey ? vaultEntryByKey.get(companionKey) : null;
   const needsCompanion = Boolean(companionKey && (!companion || !companion.configured));

   if (res.verify_result && !res.verify_result.ok) {
    const errMsg = res.verify_result.error || 'unknown error';
    vaultTestResults.set(savedKey, { pending: false, ok: false, text: errMsg });
    if (out) out.replaceChildren(el('div', { class: 'vault-card-test-result bad', text: `Saved (${res.hint}). Verify failed: ${errMsg}` }));
    toast('Secret saved; live verify failed (see note)', 'warn');
    renderVaultModalWalkthrough(vaultEntryByKey.get(savedKey));
    renderVaultSecretsFromCache();
    if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) renderOnboardingWizard();
   } else if (needsCompanion) {
    const companionObj = companion || {
     key: companionKey,
     label: companionKey,
     configured: false,
     verifies_live: companionKey.endsWith('api_key') || companionKey.endsWith('passkey'),
    };
    if (out) {
     out.replaceChildren(
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;flex-wrap:wrap;' },
       pill(`Saved (${res.hint})`, 'ok'),
       el('span', { class: 'small', text: `Paired key \`${companionKey}\` is not set yet.` }),
       el('button', {
        class: 'btn sm primary',
        type: 'button',
        text: `Next: Configure ${companionKey} ->`,
        onclick: () => window.openVaultModal(companionObj),
       })
      )
     );
    }
    toast(`Stored ${savedKey} — continue with ${companionKey}`, 'ok');
    renderVaultModalWalkthrough(vaultEntryByKey.get(savedKey));
   } else if (res.verify_result && res.verify_result.ok) {
    const okMsg = res.verify_result.message || 'Verified live';
    vaultTestResults.set(savedKey, { pending: false, ok: true, text: okMsg });
    if (out) out.replaceChildren(el('div', { class: 'vault-card-test-result ok', text: `Saved (${res.hint}) & verified: ${okMsg}` }));
    toast('Secret saved and verified live', 'ok');
    window.closeVaultModal();
    renderVaultSecretsFromCache();
    if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) renderOnboardingWizard();
   } else {
    toast(`Stored encrypted secret (${res.hint})`, 'ok');
    window.closeVaultModal();
   }
  } catch (_) {}
  });
 };

 window.startVaultPlexPinOAuth = async (openModalFirst = true) => {
  const modalEl = document.getElementById('vault-secret-modal');
  if (openModalFirst || (modalEl && modalEl.classList.contains('hidden'))) {
   const plexEntry = vaultEntryByKey.get('plex.token') || {
    key: 'plex.token',
    label: 'Plex X-Plex-Token',
    setup_hint: 'Sign in with Plex.tv PIN OAuth or paste your X-Plex-Token.',
    verifies_live: true,
    configured: false,
   };
   window.openVaultModal(plexEntry);
  }
  clearVaultPlexPinTimer();
  const box = document.getElementById('vault-modal-oauth-box');
  if (!box) return;
  box.classList.remove('hidden');
  box.replaceChildren(
   el('div', { class: 'tmdb-stage' },
    el('div', { class: 'small muted', text: 'Requesting Plex.tv PIN...' })
   )
  );
  try {
   const pin = await apiJson('/api/v1/plex/auth/pin', { method: 'POST' });
   const safeAuth = safeHttpsUrl(pin.auth_url);
   box.replaceChildren(
    el('div', { class: 'tmdb-stage' },
     el('div', { class: 'tmdb-stage-head' },
      el('strong', { class: 'small', text: `Plex PIN Code: ${pin.code}` }),
      pill('Waiting for Plex.tv sign-in...', 'info')
     ),
     el('div', { class: 'small muted', text: 'Approve access in the Plex.tv window that opens, then pick your Plex Media Server below.' }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      safeAuth ? el('a', { class: 'btn sm primary', href: safeAuth, target: '_blank', rel: 'noopener noreferrer', text: 'Open Plex Sign-In Page' }) : null,
      el('button', {
       class: 'btn sm',
       type: 'button',
       text: 'Cancel OAuth',
       onclick: () => { clearVaultPlexPinTimer(); box.classList.add('hidden'); box.replaceChildren(); },
      })
     )
    )
   );
   if (safeAuth) window.open(safeAuth, '_blank', 'noopener,noreferrer');

   vaultPlexPinTimer = setInterval(async () => {
    try {
     const res = await apiJson(`/api/v1/plex/auth/pin/${encodeURIComponent(pin.id)}`);
     if (!res || !res.authenticated) return;
     clearVaultPlexPinTimer();
     const servers = res.servers || [];
     const sel = servers.length > 0
      ? el('select', { id: 'vault-plex-server-sel', style: 'flex:1;min-width:200px;' },
         ...servers.map(srv => el('option', {
          value: srv.recommended_url || '',
          text: `${srv.name} (${srv.recommended_url || 'no URL'})`,
         }))
        )
      : null;
     box.replaceChildren(
      el('div', { class: 'tmdb-stage done' },
       el('div', { class: 'tmdb-stage-head' },
        el('strong', { class: 'small', text: servers.length > 0 ? `Authenticated! Select Plex Server (${servers.length} found)` : 'Authenticated with Plex.tv' }),
        pill('Token Ready', 'ok')
       ),
       el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
        sel,
        el('button', {
         class: 'btn sm primary',
         type: 'button',
         text: 'Connect & Seal Token',
         onclick: async () => {
          const url = sel ? sel.value : '';
          try {
           const q = new URLSearchParams({ apply: 'true', server_url: url || '' });
           const applied = await apiJson(`/api/v1/plex/auth/pin/${encodeURIComponent(pin.id)}?${q.toString()}`);
           if (applied && applied.applied) {
            vaultTestResults.set('plex.token', {
             pending: false,
             ok: true,
             text: `Connected via Plex PIN OAuth${applied.applied_url ? ` (${applied.applied_url})` : ''}`,
            });
            toast('Plex connected & token sealed in Vault', 'ok');
            window.closeVaultModal();
            await refreshVaultViews();
           } else {
            toast('Plex authentication succeeded, but token could not be applied', 'warn');
           }
          } catch (e) {
           toast(`Plex connect failed: ${(e && e.message) || 'error'}`, 'warn');
          }
         },
        }),
        el('button', {
         class: 'btn sm',
         type: 'button',
         text: 'Cancel',
         onclick: () => { box.classList.add('hidden'); box.replaceChildren(); },
        })
       )
      )
     );
    } catch (_) {}
   }, 2500);
  } catch (e) {
   box.replaceChildren(el('div', { class: 'vault-card-test-result bad', text: `Plex PIN OAuth error: ${(e && e.message) || 'failed'}` }));
  }
 };

 window.hideVaultCard = async (cardId, title) => {
  if (!cardId) return;
  try {
   const res = await apiJson('/api/v1/secrets/visibility', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action: 'hide', id: cardId }),
   });
   syncHiddenSlotsFromResponse(res);
   toast(`Hid ${title || cardId} — restore anytime via "+ Add / Hidden"`, 'info');
   await refreshVaultViews();
  } catch (_) {}
 };

 window.restoreVaultCard = async (cardId, title) => {
  if (!cardId) return;
  try {
   const res = await apiJson('/api/v1/secrets/visibility', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action: 'show', id: cardId }),
   });
   syncHiddenSlotsFromResponse(res);
   toast(`Restored ${title || cardId}`, 'ok');
   await refreshVaultViews();
  } catch (_) {}
 };

 window.restoreGroupVaultCards = async (cardIds) => {
  if (!Array.isArray(cardIds) || !cardIds.length) return;
  const nextHidden = Array.from(vaultHiddenSlots).filter(id => !cardIds.includes(id));
  const nextShownSet = new Set(vaultShownSlots);
  for (const id of cardIds) nextShownSet.add(id);
  try {
   const res = await apiJson('/api/v1/secrets/visibility', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ hidden: nextHidden, shown: Array.from(nextShownSet) }),
   });
   syncHiddenSlotsFromResponse(res);
   toast(`Added ${cardIds.length} tracker/service card(s)`, 'ok');
   await refreshVaultViews();
  } catch (_) {}
 };

 window.deleteVaultSecret = async (key) => {
  if (!key) return;
  try {
   await apiJson(`/api/v1/secrets/${encodeURIComponent(key)}`, { method: 'DELETE' });
   const bundle = getVaultBundleForKey(key);
   vaultTestResults.delete(bundle ? bundle.id : key);
   toast(`Removed secret ${key}`, 'ok');
   await refreshVaultViews();
  } catch (_) {}
 };
 window.openSecretsVault = (scrollToPasskey = false) => {
  if (!document.getElementById('onboarding-modal')?.classList.contains('hidden')) {
   window.closeOnboardingWizard();
  }
  window.showTab('config', { systemSub: 'vault', hash: '#vault' });
  setTimeout(() => {
   const target = scrollToPasskey
    ? (document.getElementById('passkey-tracker-filter') || document.getElementById('vault-card'))
    : document.getElementById('vault-card');
   if (target && typeof target.scrollIntoView === 'function') {
    target.scrollIntoView({ behavior: 'smooth', block: 'start' });
   }
  }, 60);
 };
 function bytesToBase64(bytes) {
  const chunk = 8192;
  let binary = '';
  for (let i = 0; i < bytes.length; i += chunk) {
   binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
 }
 function renderPasskeyExtractResult(rep) {
  const box = document.getElementById('passkey-extract-result');
  if (!box) return;
  const rows = (rep && rep.results) || [];
  if (!rows.length) {
   box.textContent = 'No private tracker passkeys extracted.';
   return;
  }
  box.replaceChildren(
   el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;margin-bottom:6px;' },
    pill(`Extracted: ${rep.extracted_count || rows.length}`, 'info'),
    pill(`Stored: ${rep.stored_count || 0}`, 'ok'),
    pill(`Updated: ${rep.updated_count || 0}`, 'info'),
    pill(`Unchanged: ${rep.unchanged_count || 0}`, 'ok'),
    rep.skipped_count ? pill(`Skipped: ${rep.skipped_count}`, 'warn') : null
   ),
   ...rows.map((r) => el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;margin-top:3px;' },
    pill(r.status || 'ok', r.status === 'skipped_existing' ? 'warn' : 'ok'),
    el('strong', { class: 'mono', text: r.key }),
    el('span', { class: 'muted', text: `${r.tracker_domain} · ${r.hint} (${r.location})` })
   ))
  );
 }
 window.extractPasskeyFromTransfers = async () => {
  const btn = document.getElementById('passkey-harvest-btn');
  const tracker = (document.getElementById('passkey-tracker-filter')?.value || '').trim();
  const key = (document.getElementById('passkey-key-override')?.value || '').trim();
  const overwrite = !!document.getElementById('passkey-overwrite')?.checked;
  if (btn) { btn.disabled = true; btn.textContent = 'Extracting...'; }
  try {
   const rep = await apiJson('/api/v1/secrets/extract-passkey', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ from_transfers: true, tracker: tracker || null, key: key || null, overwrite }),
   });
   renderPasskeyExtractResult(rep);
   toast(`Extracted & sealed ${rep.extracted_count || 0} passkey(s)`, 'ok');
   await loadConfig();
  } catch (e) {
   const box = document.getElementById('passkey-extract-result');
   if (box) box.textContent = `Extraction failed: ${e?.message || 'see logs'}`;
  }
  if (btn) { btn.disabled = false; btn.textContent = 'Harvest from Active Transfers'; }
 };
 window.extractPasskeyFromTorrentFile = async () => {
  const fileEl = document.getElementById('passkey-torrent-file');
  const btn = document.getElementById('passkey-torrent-btn');
  const key = (document.getElementById('passkey-key-override')?.value || '').trim();
  const overwrite = !!document.getElementById('passkey-overwrite')?.checked;
  const file = fileEl?.files?.[0];
  if (!file) {
   toast('Select a .torrent file first', 'warn');
   return;
  }
  if (file.size > 8 * 1024 * 1024) {
   if (fileEl) fileEl.value = '';
   toast('.torrent file exceeds 8 MiB limit', 'warn');
   return;
  }
  if (btn) { btn.disabled = true; btn.textContent = 'Sealing...'; }
  try {
   const buf = new Uint8Array(await file.arrayBuffer());
   const b64 = bytesToBase64(buf);
   buf.fill(0);
   if (fileEl) fileEl.value = '';
   const rep = await apiJson('/api/v1/secrets/extract-passkey', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ torrent_base64: b64, key: key || null, overwrite: overwrite || true }),
   });
   renderPasskeyExtractResult(rep);
   toast(`Extracted & sealed ${rep.extracted_count || 0} passkey(s) from .torrent`, 'ok');
   await loadConfig();
  } catch (e) {
   if (fileEl) fileEl.value = '';
   const box = document.getElementById('passkey-extract-result');
   if (box) box.textContent = `Torrent extraction failed: ${e?.message || 'invalid .torrent'}`;
  }
  if (btn) { btn.disabled = false; btn.textContent = 'Extract & Seal .torrent'; }
 };
 window.extractPasskeyFromUrl = async () => {
  const urlEl = document.getElementById('passkey-announce-url');
  const btn = document.getElementById('passkey-url-btn');
  const raw = (urlEl?.value || '').trim();
  const key = (document.getElementById('passkey-key-override')?.value || '').trim();
  const overwrite = !!document.getElementById('passkey-overwrite')?.checked;
  if (!raw) {
   toast('Paste a tracker announce URL first', 'warn');
   return;
  }
  if (urlEl) urlEl.value = '';
  if (btn) { btn.disabled = true; btn.textContent = 'Sealing...'; }
  try {
   const rep = await apiJson('/api/v1/secrets/extract-passkey', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ announce_url: raw, key: key || null, overwrite: overwrite || true }),
   });
   renderPasskeyExtractResult(rep);
   toast(`Extracted & sealed passkey (${(rep.results && rep.results[0]?.hint) || 'masked'})`, 'ok');
   await loadConfig();
  } catch (e) {
   const box = document.getElementById('passkey-extract-result');
   if (box) box.textContent = `URL extraction failed: ${e?.message || 'no passkey detected'}`;
  }
  if (btn) { btn.disabled = false; btn.textContent = 'Extract & Seal URL'; }
 };
 window.syncBtnAccountNow = async () => {
  const btn = document.getElementById('btn-sync-now-btn');
  if (btn) { btn.disabled = true; btn.textContent = 'Syncing...'; }
  try {
   const rep = await apiJson('/api/v1/guardian/btn-sync', { method: 'POST', body: '{}' });
   renderBtnAccount(rep, true);
   toast(`BTN synced (${rep.synced_snatches ?? 0} snatches)`, 'ok');
  } catch (_) {}
  if (btn) { btn.disabled = false; btn.textContent = 'Sync Account Now'; }
 };
 window.syncHorizonBtnNow = async () => {
  const btn = document.getElementById('btn-horizon-sync-btn');
  if (btn) { btn.disabled = true; btn.textContent = 'Syncing BTN...'; }
  try {
   const rep = await apiJson('/api/v1/horizon/sync', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ sources: ['btn'] }),
   });
   const src = (rep.sources || []).find((s) => s.source === 'btn');
   toast(`Horizon BTN sync: ${src ? src.status : 'done'} (${src ? src.items : 0} series)`, src && src.status === 'error' ? 'warn' : 'ok');
  } catch (_) {}
  if (btn) { btn.disabled = false; btn.textContent = 'Sync Horizon BTN'; }
 };
 window.loadBtnIntelNow = async () => {
  const btn = document.getElementById('btn-intel-btn');
  const box = document.getElementById('btn-intel-body');
  const pillEl = document.getElementById('btn-intel-pill');
  if (btn) { btn.disabled = true; btn.textContent = 'Loading...'; }
  try {
   const d = await apiJson('/api/v1/guardian/btn-intel');
   const unread = d.inbox ? (d.inbox.unread_count || 0) : 0;
   if (pillEl) {
    pillEl.className = 'pill ' + (unread > 0 ? 'warn' : 'ok');
    pillEl.textContent = unread > 0 ? `${unread} Unread Notice(s)` : 'Inbox Clear (Read-Only)';
   }
   const nodes = [];
   if (d.user_stats && d.user_stats.length) {
    nodes.push(el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;margin-bottom:8px;' },
     ...d.user_stats.slice(0, 8).map((st) => pill(`${st.class}: ${Number(st.count || 0).toLocaleString()}`, 'info'))
    ));
   }
   if (d.inbox && d.inbox.conversations && d.inbox.conversations.length) {
    nodes.push(el('div', { class: 'subbox', style: 'margin-bottom:8px;' },
     el('strong', { text: `Inbox Headers (${unread} unread, read-only):` }),
     ...d.inbox.conversations.slice(0, 5).map((c) => el('div', { class: 'small', style: 'margin-top:2px;' },
      c.unread ? pill('Unread', 'warn') : pill('Read', 'ok'),
      el('span', { style: 'margin-left:6px;', text: c.subject || '(no subject)' })
     ))
    ));
   }
   for (const [label, list] of [['News', d.news], ['TV News', d.tv_news], ['Blog', d.blog]]) {
    if (list && list.length) {
     nodes.push(el('div', { class: 'subbox', style: 'margin-bottom:6px;' },
      el('strong', { text: `${label}:` }),
      ...list.slice(0, 3).map((p) => el('div', { class: 'small', style: 'margin-top:3px;' },
       el('strong', { text: p.title || 'Untitled' }),
       el('span', { class: 'muted', text: p.excerpt ? ` — ${p.excerpt}` : '' })
      ))
     ));
    }
   }
   if (box) box.replaceChildren(...(nodes.length ? nodes : [el('div', { class: 'small muted', text: 'No BTN intel posts returned.' })]));
  } catch (e) {
   if (box) box.textContent = 'BTN Intel unavailable until btn.api_key is configured.';
  }
  if (btn) { btn.disabled = false; btn.textContent = 'Load / Refresh Intel'; }
 };
 window.scanBtnCrossSeedHashes = async () => {
  const btn = document.getElementById('btn-xseed-scan-btn');
  const box = document.getElementById('btn-xseed-results');
  const pillEl = document.getElementById('btn-xseed-pill');
  const tracker = (document.getElementById('btn-xseed-tracker')?.value || '').trim();
  const rawHashes = (document.getElementById('btn-xseed-hashes')?.value || '').trim();
  const hashes = rawHashes ? rawHashes.split(/[\s,]+/).filter(Boolean) : [];
  if (btn) { btn.disabled = true; btn.textContent = 'Scanning...'; }
  try {
   const rep = await apiJson('/api/v1/crossseed/btn-hashes', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ hashes, tracker: tracker || null, limit: 50 }),
   });
   if (pillEl) {
    pillEl.className = 'pill ' + ((rep.collision_blocked || 0) > 0 ? 'warn' : 'ok');
    pillEl.textContent = `${rep.matched_on_btn || 0} Match(es) / ${rep.queried_hashes || 0} Queried`;
   }
   const hits = rep.hits || [];
   const summary = el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;margin-bottom:8px;' },
    pill(`Queried: ${rep.queried_hashes || 0}`, 'info'),
    pill(`Safe Candidates: ${rep.safe_candidates || 0}`, 'ok'),
    pill(`Already Snatched: ${rep.already_snatched || 0}`, 'info'),
    pill(`Collisions Blocked: ${rep.collision_blocked || 0}`, (rep.collision_blocked || 0) > 0 ? 'bad' : 'ok')
   );
   const rows = hits.slice(0, 25).map((h) => {
    const tone = h.disposition === 'safe_cross_seed_candidate' ? 'ok' : (h.disposition === 'infohash_collision_requires_separate_client' ? 'bad' : 'info');
    return el('div', { class: 'subbox', style: 'margin-bottom:4px;' },
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      pill(h.disposition, tone),
      el('strong', { text: h.release_name || h.series || h.info_hash }),
      el('span', { class: 'small mono muted', text: h.info_hash })
     ),
     el('div', { class: 'small muted', style: 'margin-top:2px;', text: h.note || '' })
    );
   });
   if (box) box.replaceChildren(summary, ...(rows.length ? rows : [el('div', { class: 'small muted', text: 'No matching BTN infohashes found for this batch.' })]));
  } catch (_) {
   if (box) box.textContent = 'Pre-2023 BTN scan unavailable until btn.api_key is configured.';
  }
  if (btn) { btn.disabled = false; btn.textContent = 'Scan Transfers'; }
 };
 let lastVaultSecretsData = null;

 function renderVaultSecretsFromCache() {
  if (lastVaultSecretsData) renderVaultSecrets(lastVaultSecretsData);
 }

 function groupVaultEntriesIntoCards(entries) {
  const entryMap = new Map();
  for (const e of (entries || [])) {
   if (e && e.key) entryMap.set(e.key, e);
  }
  const consumed = new Set();
  const cards = [];
  for (const entry of (entries || [])) {
   if (!entry || !entry.key || consumed.has(entry.key)) continue;
   const bundle = getVaultBundleForKey(entry.key);
   if (bundle) {
    bundle.fields.forEach(f => consumed.add(f.key));
    const fieldEntries = bundle.fields.map(f => ({
     field: f,
     entry: entryMap.get(f.key) || vaultEntryByKey.get(f.key) || {
      key: f.key,
      label: f.shortLabel,
      configured: false,
      verifies_live: f.key === bundle.verifyKey,
     },
    }));
    const reqFields = fieldEntries.filter(x => x.field.required);
    const reqDone = reqFields.filter(x => x.entry.configured).length;
    const anyDone = fieldEntries.some(x => x.entry.configured);
    const ready = reqDone === reqFields.length;
    let statusTone = 'warn';
    let statusText = 'Not set';
    if (ready) {
     statusTone = 'ok';
     const doneCnt = fieldEntries.filter(x => x.entry.configured).length;
     statusText = fieldEntries.length > reqFields.length ? `${doneCnt}/${fieldEntries.length} Set · Ready` : 'Ready';
    } else if (anyDone) {
     statusTone = 'warn';
     statusText = `${reqDone}/${reqFields.length} Required Set`;
    }
    cards.push({
     kind: 'bundle',
     id: bundle.id,
     group: bundle.group,
     title: bundle.title,
     description: stripInlineCodeTicks(bundle.description || ''),
     bundle,
     fieldEntries,
     configuredAny: anyDone,
     ready,
     verifyKey: bundle.verifyKey,
     testable: Boolean(bundle.verifyKey),
     statusTone,
     statusText,
    });
   } else {
    consumed.add(entry.key);
    const testable = isVaultKeyTestable(entry);
    const plexSt = state.plex.status || onbState?.status?.plex || onbState?.plexStatus || null;
    const plexReady = entry.key === 'plex.token' && Boolean(plexSt?.configured || plexSt?.signed_in || plexSt?.connected);
    const isConfigured = Boolean(entry.configured) || plexReady;
    const rawDesc = entry.description || entry.setup_hint || '';
    cards.push({
     kind: 'single',
     id: entry.key,
     group: vaultGroupForKey(entry.key),
     title: entry.label || entry.key,
     description: stripInlineCodeTicks(rawDesc),
     setupHint: stripInlineCodeTicks(entry.setup_hint || ''),
     entry,
     configuredAny: isConfigured,
     ready: isConfigured,
     verifyKey: testable ? entry.key : null,
     testable,
     statusTone: (() => {
      if (entry.key === 'plex.token' && plexReady) {
       if (plexSt?.health?.state === 'auth_failed') return 'bad';
       return 'ok';
      }
      return entry.configured ? 'ok' : 'warn';
     })(),
     statusText: (() => {
      if (entry.key === 'plex.token' && plexReady) {
       if (plexSt?.health?.state === 'auth_failed') return 'Auth Failed — Re-sign in';
       if (plexSt?.health?.state === 'connected' || plexSt?.signed_in || plexSt?.connected) {
        return `Signed In ${entry.hint || ''}`.trim();
       }
      }
      return isConfigured ? (`Set ${entry.hint || ''}`).trim() : 'Not set';
     })(),
    });
   }
  }
  return cards;
 }

 function renderVaultCard(card) {
  const testRes = vaultTestResults.get(card.id) || null;
  const topChildren = [
   el('div', { class: 'flex', style: 'justify-content:space-between;gap:6px;flex-wrap:wrap;align-items:center;' },
    el('strong', { class: 'small', text: card.title }),
    pill(card.statusText, card.statusTone)
   ),
  ];

  if (card.kind === 'bundle') {
   topChildren.push(
    el('div', { class: 'vault-pair-list' }, ...card.fieldEntries.map(({ field, entry }) =>
     el('div', { class: 'vault-pair-row' },
      el('div', { class: 'flex', style: 'gap:6px;align-items:center;min-width:0;flex-wrap:wrap;' },
       el('span', { class: 'small', style: 'font-weight:600;', text: field.shortLabel }),
       el('span', { class: 'small mono muted', text: entry.key })
      ),
      el('div', { class: 'flex', style: 'gap:5px;align-items:center;' },
       entry.configured
        ? pill(`Set ${entry.hint || ''}`.trim(), 'ok')
        : pill(field.required ? 'Required' : 'Optional', field.required ? 'warn' : 'muted'),
       entry.configured
        ? el('button', {
           class: 'vault-pair-clear',
           type: 'button',
           title: `Delete ${entry.key}`,
           text: '×',
           onclick: () => window.deleteVaultSecret(entry.key),
          })
        : null
      )
     )
    ))
   );
  } else {
   topChildren.push(el('div', { class: 'small mono muted', text: card.entry.key }));
  }

  if (card.description) {
   topChildren.push(el('div', { class: 'small muted', text: stripInlineCodeTicks(card.description) }));
  }

  if (testRes) {
   topChildren.push(el('div', {
    class: `vault-card-test-result ${testRes.pending ? 'info' : (testRes.ok ? 'ok' : 'bad')}`,
    text: testRes.text,
   }));
  }

  const actions = [];
  if (card.id === 'plex.token') {
   actions.push(
    el('button', {
     class: 'btn sm primary',
     type: 'button',
     text: 'Sign in with Plex',
     onclick: () => window.startVaultPlexPinOAuth(true),
    }),
    el('button', {
     class: 'btn sm',
     type: 'button',
     text: card.entry.configured ? 'Manual / Rotate' : 'Manual Token',
     onclick: () => window.openVaultModal(card.entry),
    })
   );
  } else if (card.kind === 'bundle') {
   actions.push(
    el('button', {
     class: 'btn sm primary',
     type: 'button',
     text: card.ready ? 'Rotate / Guide' : (card.configuredAny ? 'Complete Setup' : 'Guided Setup'),
     onclick: () => window.openVaultBundleModal(card.bundle),
    })
   );
   if (card.bundle.id === 'btn' && !card.fieldEntries.find(x => x.field.key === 'btn.passkey')?.entry?.configured) {
    actions.push(
     el('button', {
      class: 'btn sm',
      type: 'button',
      text: 'Extract Passkey',
      onclick: () => window.openSecretsVault(true),
     })
    );
   }
  } else {
   actions.push(
    el('button', {
     class: 'btn sm primary',
     type: 'button',
     text: card.entry.configured ? 'Rotate / Guide' : 'Guided Setup',
     onclick: () => window.openVaultModal(card.entry),
    })
   );
  }

  if (card.testable && (card.configuredAny || card.id === 'qbit.password')) {
   actions.push(
    el('button', {
     class: 'btn sm',
     type: 'button',
     disabled: Boolean(testRes && testRes.pending),
     text: (testRes && testRes.pending) ? 'Testing...' : 'Test',
     onclick: () => window.testVaultCard(card.id, card.verifyKey),
    })
   );
  }

  if (card.kind === 'single' && card.entry.configured) {
   actions.push(
    el('button', {
     class: 'btn sm',
     type: 'button',
     text: 'Delete',
     onclick: () => window.deleteVaultSecret(card.entry.key),
    })
   );
  }

  actions.push(
   el('button', {
    class: 'btn sm',
    type: 'button',
    style: 'margin-left:auto;',
    title: 'Hide from Vault view (persisted in SQLite; restore anytime)',
    text: 'Hide',
    onclick: () => window.hideVaultCard(card.id, card.title),
   })
  );

  return el('div', { class: 'subbox view-stack', style: 'gap:8px;justify-content:space-between;' },
   el('div', { class: 'view-stack', style: 'gap:6px;' }, ...topChildren),
   el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;align-items:center;' }, ...actions)
  );
 }

 function renderVaultGroupSection(groupName, allCards, onRefreshUI) {
  const visibleCards = allCards.filter(c => !isVaultCardHidden(c));
  const hiddenCards = allCards.filter(c => isVaultCardHidden(c));
  const isTrackers = groupName === 'Trackers';
  const trayOpen = vaultHiddenTrayGroups.has(groupName) || (isTrackers && visibleCards.length === 0 && hiddenCards.length > 0);
  const readyCnt = visibleCards.filter(c => c.ready).length;

  const headerRight = [
   pill(`${readyCnt}/${visibleCards.length} Ready`, readyCnt > 0 ? 'ok' : 'muted'),
  ];
  if (hiddenCards.length > 0) {
   const toggleLabel = isTrackers
    ? (trayOpen ? `Close Tracker Picker (${hiddenCards.length})` : `+ Add Tracker (${hiddenCards.length})`)
    : (trayOpen ? `Close Hidden (${hiddenCards.length})` : `+ Add / Hidden (${hiddenCards.length})`);
   headerRight.push(
    el('button', {
     class: 'btn sm',
     type: 'button',
     text: toggleLabel,
     onclick: () => {
      if (vaultHiddenTrayGroups.has(groupName)) vaultHiddenTrayGroups.delete(groupName);
      else vaultHiddenTrayGroups.add(groupName);
      if (typeof onRefreshUI === 'function') onRefreshUI();
     },
    })
   );
  }

  const children = [
   el('div', { class: 'flex', style: 'justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap;' },
    el('strong', { class: 'small', style: 'text-transform:uppercase;letter-spacing:0.04em;', text: groupName }),
    el('div', { class: 'flex', style: 'gap:6px;align-items:center;flex-wrap:wrap;' }, ...headerRight)
   ),
  ];

  if (trayOpen && hiddenCards.length > 0) {
   children.push(
    el('div', { class: 'vault-hidden-tray' },
     el('span', { class: 'small muted', text: isTrackers ? 'Available trackers:' : 'Hidden:' }),
     ...hiddenCards.map(hc =>
      el('span', { class: 'vault-hidden-chip' },
       el('span', { text: hc.title }),
       el('button', {
        class: 'btn sm',
        type: 'button',
        text: DEFAULT_OPT_IN_VAULT_IDS.has(hc.id) && !vaultHiddenSlots.has(hc.id) ? '+ Add' : '+ Restore',
        onclick: () => window.restoreVaultCard(hc.id, hc.title),
       })
      )
     ),
     el('button', {
      class: 'btn sm',
      type: 'button',
      style: 'margin-left:auto;',
      text: 'Show All',
      onclick: () => window.restoreGroupVaultCards(hiddenCards.map(c => c.id)),
     })
    )
   );
  }

  if (visibleCards.length > 0) {
   children.push(el('div', { class: 'onb-vault-grid' }, ...visibleCards.map(renderVaultCard)));
  } else {
   children.push(el('div', {
    class: 'small muted',
    text: isTrackers
     ? 'No trackers added yet — pick the private trackers or Prowlarr instance you use above.'
     : `All ${groupName} items are hidden. Click "+ Add / Hidden (${hiddenCards.length})" above to restore.`,
   }));
  }

  return el('div', { class: 'onb-card' }, ...children);
 }

 function renderVaultSecrets(data) {
  lastVaultSecretsData = data;
  syncHiddenSlotsFromResponse(data);
  const box = document.getElementById('vault-secrets-list');
  const rows = (data && data.secrets) || [];
  for (const entry of rows) {
   if (entry && entry.key) vaultEntryByKey.set(entry.key, entry);
  }
  if (!box) return;
  if (!rows.length) {
   box.replaceChildren(el('div', { class: 'small muted', text: 'No vault slots registered.' }));
   return;
  }
  const cards = groupVaultEntriesIntoCards(rows);
  const groupsOrder = ['Metadata', 'Trackers', 'Media Server', 'Security'];
  const grouped = new Map(groupsOrder.map(g => [g, []]));
  for (const c of cards) {
   if (!grouped.has(c.group)) grouped.set(c.group, []);
   grouped.get(c.group).push(c);
  }
  const sections = [];
  for (const gName of grouped.keys()) {
   const groupCards = grouped.get(gName) || [];
   if (!groupCards.length) continue;
   sections.push(renderVaultGroupSection(gName, groupCards, renderVaultSecretsFromCache));
  }
  box.replaceChildren(...sections);
 }
 function renderBtnAccount(data, isLiveReport = false) {
  const box = document.getElementById('btn-account-summary');
  const pillEl = document.getElementById('btn-sync-pill');
  if (!box || !pillEl) return;
  const acct = isLiveReport ? data : (data && data.account);
  const configured = isLiveReport ? true : !!(data && data.configured);
  pillEl.className = 'pill ' + (configured ? 'ok' : 'warn');
  pillEl.textContent = configured ? 'BTN RPC Ready' : 'Set btn.api_key First';
  if (!acct) {
   box.textContent = configured
    ? 'BTN JSON-RPC client is wired. Click "Sync Now" to fetch class, H&Rs, Bonus Points, Lumens, and recent snatchlist.'
    : 'Store btn.api_key in the Secrets Vault above to enable live BTN account & H&R sync.';
   return;
  }
  const alerts = (acct.active_alerts || []);
  box.replaceChildren(
   el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;margin-bottom:6px;' },
    pill(`Class: ${acct.user_class || 'Member'}`, 'info'),
    pill(`H&Rs: ${acct.hnr_count ?? 0}`, (acct.hnr_count || 0) > 0 ? 'bad' : 'ok'),
    pill(`BP: ${Math.round(acct.bonus_points || 0).toLocaleString()}`, 'info'),
    pill(`Lumens: ${Math.round(acct.lumens || 0).toLocaleString()}`, 'info'),
    acct.synced_snatches != null ? pill(`Snatches: ${acct.synced_snatches}`, 'ok') : null,
    acct.synced_at ? el('span', { class: 'small muted', text: 'Synced: ' + acct.synced_at }) : null
   ),
   alerts.length
    ? el('div', { class: 'small', style: 'color:var(--warn);', text: alerts.join(' | ') })
    : el('div', { class: 'small muted', text: 'No active BTN H&R, heartbeat, or inactivity warnings.' })
  );
 }
 let arrCompatDraft = null;
 function renderArrCompatConfig(cfg, secrets) {
  const box = document.getElementById('arr-compat-config-body');
  const lockPill = document.getElementById('cfg-lock-pill');
  const saveBtn = document.getElementById('arr-compat-save-btn');
  if (!box) return;
  const g = cfg.general || {};
  const w = cfg.web || {};
  const m = cfg.media || {};
  const locked = Boolean(g.lock_runtime_mutations);
  arrCompatDraft = {
   web: {
    enable_sonarr_compat: Boolean(w.enable_sonarr_compat),
    enable_radarr_compat: Boolean(w.enable_radarr_compat),
   },
   media: {
    tv_automation_enabled: Boolean(m.tv_automation_enabled),
    tv_automation_dry_run: Boolean(m.tv_automation_dry_run),
    tv_download_category: m.tv_download_category || 'tv-sonarr',
    movie_automation_enabled: Boolean(m.movie_automation_enabled),
    movie_automation_dry_run: Boolean(m.movie_automation_dry_run),
    movie_download_category: m.movie_download_category || 'radarr',
    auto_import_on_complete: Boolean(m.auto_import_on_complete),
   },
  };
  if (lockPill) {
   lockPill.className = 'pill ' + (locked ? 'warn' : 'ok');
   lockPill.textContent = locked
    ? `Shadow Lock ON (TV: ${g.allow_tv_mutations_in_shadow ? 'Open' : 'Locked'} · Movies: ${g.allow_movie_mutations_in_shadow ? 'Open' : 'Locked'})`
    : 'Mutable Runtime';
  }
  if (saveBtn) saveBtn.disabled = locked;
  const chk = (label, checked, onChange) => {
   const cb = el('input', { type: 'checkbox', checked, disabled: locked });
   cb.addEventListener('change', () => onChange(cb.checked));
   return el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, cb, el('span', { text: label }));
  };
  const txt = (label, value, onInput) => {
   const inp = el('input', { type: 'text', value, disabled: locked, style: 'min-width:210px;width:220px;flex:1;padding:4px 8px;' });
   inp.addEventListener('input', () => onInput(inp.value));
   return el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, el('span', { class: 'muted', text: label }), inp);
  };
  const secEntries = Array.isArray(secrets) ? secrets : [];
  const vaultBtn = (vaultKey, label) => {
   const entry = secEntries.find(e => e.key === vaultKey) || { key: vaultKey, label, configured: false };
   return el('button', {
    type: 'button',
    class: 'btn sm',
    onclick: () => window.openVaultModal(entry),
   }, `${label}: ${entry.configured ? 'Configured' : 'Set Key'}`);
  };
  box.replaceChildren(
   el('div', { class: 'two-col' },
    el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
     el('strong', { class: 'small', text: 'Sonarr Compat (/sonarr/api/v3) & TV Automation' }),
     chk('Enable /sonarr/api/v3 shim', arrCompatDraft.web.enable_sonarr_compat, v => { arrCompatDraft.web.enable_sonarr_compat = v; }),
     chk('TV Automation Enabled', arrCompatDraft.media.tv_automation_enabled, v => { arrCompatDraft.media.tv_automation_enabled = v; }),
     chk('TV Dry-Run Only', arrCompatDraft.media.tv_automation_dry_run, v => { arrCompatDraft.media.tv_automation_dry_run = v; }),
     txt('TV qBit Category', arrCompatDraft.media.tv_download_category, v => { arrCompatDraft.media.tv_download_category = v; }),
     el('div', { class: 'flex', style: 'gap:6px;' }, vaultBtn('web.sonarr_compat_api_key', 'Sonarr Compat Key'))
    ),
    el('div', { class: 'subbox view-stack', style: 'gap:8px;' },
     el('strong', { class: 'small', text: 'Radarr Compat (/radarr/api/v3) & Movie Automation' }),
     chk('Enable /radarr/api/v3 shim', arrCompatDraft.web.enable_radarr_compat, v => { arrCompatDraft.web.enable_radarr_compat = v; }),
     chk('Movie Automation Enabled', arrCompatDraft.media.movie_automation_enabled, v => { arrCompatDraft.media.movie_automation_enabled = v; }),
     chk('Movie Dry-Run Only', arrCompatDraft.media.movie_automation_dry_run, v => { arrCompatDraft.media.movie_automation_dry_run = v; }),
     txt('Movie qBit Category', arrCompatDraft.media.movie_download_category, v => { arrCompatDraft.media.movie_download_category = v; }),
     chk('Auto-Import Completed Downloads', arrCompatDraft.media.auto_import_on_complete, v => { arrCompatDraft.media.auto_import_on_complete = v; }),
     el('div', { class: 'flex', style: 'gap:6px;' }, vaultBtn('web.radarr_compat_api_key', 'Radarr Compat Key'))
    )
   )
  );
 }
 window.saveArrCompatConfig = async () => {
  if (!arrCompatDraft) return;
  await withBusyButton('arr-compat-save-btn', 'Saving...', async () => {
   try {
    await apiJson('/api/v1/config', {
     method: 'PATCH',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify(arrCompatDraft),
    });
    toast('Saved *arr compat & automation settings', 'ok');
    await loadConfig();
   } catch (_) {}
  });
 };
 async function loadConfig() {
  document.getElementById('mcp-url-label').textContent = location.origin + '/mcp';
  const isVault = state.systemSub === 'vault';
  const banner = document.getElementById('config-view-banner');
  const vaultCard = document.getElementById('vault-card');
  const compatCard = document.getElementById('arr-compat-config-card');
  if (banner) {
   banner.classList.remove('hidden');
   banner.textContent = isVault
    ? 'Secrets Vault (AES-256-GCM): Seal API keys, passkeys, and tokens write-only below.'
    : 'Config & MCP: Manage *arr v3 compatibility, domain automation, and inspect redacted runtime configuration.';
  }
  if (vaultCard) vaultCard.classList.toggle('section-focus-ring', isVault);
  if (compatCard) compatCard.classList.toggle('section-focus-ring', !isVault);
  const [cfgRes, secRes, btnRes, plexRes] = await Promise.allSettled([
   apiJson('/api/v1/config'),
   apiJson('/api/v1/secrets'),
   apiJson('/api/v1/guardian/btn-account'),
   state.plex.status ? Promise.resolve(state.plex.status) : apiGetDeduped('/api/v1/plex/status'),
  ]);
  if (plexRes.status === 'fulfilled' && plexRes.value) {
   state.plex.status = plexRes.value;
  }
  if (cfgRes.status === 'fulfilled') {
   document.getElementById('config-out').textContent = JSON.stringify(
    cfgRes.value,
    (k, v) => (typeof v === 'number' && !Number.isInteger(v) ? Number(v.toFixed(4)) : v),
    2
   );
   renderArrCompatConfig(cfgRes.value, secRes.status === 'fulfilled' ? secRes.value : []);
  }
  if (secRes.status === 'fulfilled') renderVaultSecrets(secRes.value);
  if (btnRes.status === 'fulfilled') renderBtnAccount(btnRes.value, false);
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
  pushModal('interactive-search-modal', window.closeInteractiveSearch);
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
  popModal('interactive-search-modal');
  document.getElementById('interactive-search-modal').classList.add('hidden');
 };
 // ---- ADD MODALS & COMMAND PALETTE ----
 function openAddModalCard(title, wide = false) {
  document.getElementById('add-modal-title').textContent = title;
  const card = document.querySelector('#add-modal .modal-card');
  if (card) card.classList.toggle('narrow', !wide);
  document.getElementById('add-modal').classList.remove('hidden');
  pushModal('add-modal', window.closeAddModal);
 }
 window.closeAddModal = () => {
  popModal('add-modal');
  const modal = document.getElementById('add-modal');
  modal.classList.add('hidden');
  const card = modal.querySelector('.modal-card');
  if (card) card.classList.add('narrow');
 };
 window.openDomainRssSyncModal = (kind) => {
  const isTv = kind === 'tv';
  openAddModalCard(`${isTv ? 'TV Series' : 'Movies'} RSS Sync`, true);
  const body = document.getElementById('add-modal-body');
  let dryRun = true;
  const dryCb = el('input', { type: 'checkbox', checked: true });
  dryCb.addEventListener('change', () => { dryRun = dryCb.checked; });
  const out = el('div', { class: 'view-stack', style: 'gap:8px;' },
   el('div', { class: 'small muted', text: 'Fetches RSS feeds, scores releases against Quality Profiles & Custom Formats, and optionally grabs matches.' })
  );
  const runBtn = el('button', {
   type: 'button',
   class: 'btn sm primary',
   onclick: async () => {
    runBtn.disabled = true;
    out.replaceChildren(el('div', { class: 'small muted', text: 'Querying enabled RSS feeds...' }));
    try {
     const path = isTv ? '/api/v1/tv/rss-sync' : '/api/v1/movies/rss-sync';
     const res = await apiJson(`${path}?dry_run=${dryRun ? 'true' : 'false'}`, { method: 'POST' });
     out.replaceChildren(
      el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
       pill(dryRun ? 'Dry-Run' : 'Live Sync', dryRun ? 'info' : 'ok'),
       res.feeds_polled != null ? pill(`Feeds: ${res.feeds_polled}`, 'muted') : null,
       res.items_evaluated != null ? pill(`Evaluated: ${res.items_evaluated}`, 'muted') : null,
       res.grabbed_count != null ? pill(`Grabbed: ${res.grabbed_count}`, res.grabbed_count > 0 ? 'ok' : 'muted') : null
      ),
      el('pre', { class: 'code-out', style: 'max-height:280px;', text: JSON.stringify(res, null, 2) })
     );
     toast(`${isTv ? 'TV' : 'Movie'} RSS sync complete`, 'ok');
    } catch (_) {
     out.replaceChildren(el('div', { class: 'small muted', text: 'RSS sync request failed or was rejected by policy.' }));
    } finally {
     runBtn.disabled = false;
    }
   },
  }, 'Run RSS Sync');
  body.replaceChildren(
   el('div', { class: 'row', style: 'flex-wrap:wrap;gap:8px;' },
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' }, dryCb, el('span', { text: 'Dry-Run Simulation (preview decisions without downloading)' })),
    runBtn
   ),
   out
  );
 };
 window.openManualImportModal = (defaultKind = '', defaultFolder = '') => {
  openAddModalCard('Manual File Import', true);
  const body = document.getElementById('add-modal-body');
  const folderIn = el('input', { type: 'text', value: defaultFolder || '', placeholder: '/path/to/completed/downloads', style: 'flex:1;min-width:220px;' });
  const kindSel = el('select', {},
   el('option', { value: '', text: 'Auto-Detect (TV + Movie)' }),
   el('option', { value: 'movie', text: 'Movies Only' }),
   el('option', { value: 'tv', text: 'TV Series Only' })
  );
  if (defaultKind) kindSel.value = defaultKind;
  const listBox = el('div', { class: 'view-stack', style: 'gap:8px;' },
   el('div', { class: 'small muted', text: 'Enter a folder path and click Scan Folder to match video files to catalog entries.' })
  );
  let scanRows = [];
  let rowSelections = [];
  async function scanFolder() {
   const folder = folderIn.value.trim();
   if (!folder) { toast('Enter a folder path to scan', 'warn'); return; }
   listBox.replaceChildren(el('div', { class: 'small muted', text: 'Scanning folder & resolving catalog matches...' }));
   try {
    const qKind = kindSel.value ? '&kind=' + encodeURIComponent(kindSel.value) : '';
    const [records, libMovies, libTv] = await Promise.all([
     apiJson(`/api/v1/manual-import?folder=${encodeURIComponent(folder)}${qKind}`),
     kindSel.value !== 'tv' ? apiJson('/api/v1/library?kind=movie&limit=250').catch(() => ({ items: [] })) : Promise.resolve({ items: [] }),
     kindSel.value !== 'movie' ? apiJson('/api/v1/library?kind=tv&limit=250').catch(() => ({ items: [] })) : Promise.resolve({ items: [] }),
    ]);
    scanRows = Array.isArray(records) ? records : [];
    const catalogChoices = [...(libMovies.items || []), ...(libTv.items || [])];
    if (scanRows.length === 0) {
     listBox.replaceChildren(el('div', { class: 'empty-state', text: 'No importable media files found in that folder.' }));
     return;
    }
    rowSelections = scanRows.map(r => ({
     checked: Boolean(r.catalogItemId),
     path: r.path,
     catalogItemId: r.catalogItemId || '',
     nodeIds: Array.isArray(r.nodeIds) ? r.nodeIds : [],
     releaseTitle: r.name || r.relativePath || null,
    }));
    const importBtn = el('button', {
     type: 'button',
     class: 'btn sm primary',
     onclick: async () => {
      const chosen = rowSelections.filter(s => s.checked && s.catalogItemId);
      if (chosen.length === 0) {
       toast('Select at least one matched item to import', 'warn');
       return;
      }
      importBtn.disabled = true;
      try {
       const res = await apiJson('/api/v1/manual-import', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         items: chosen.map(s => ({
          path: s.path,
          catalog_item_id: s.catalogItemId,
          node_ids: s.nodeIds,
          release_title: s.releaseTitle,
         })),
        }),
       });
       const okCount = Array.isArray(res.imported) ? res.imported.length : chosen.length;
       toast(`Imported ${okCount} file(s)`, 'ok');
       window.closeAddModal();
       window.refreshActiveTab(true);
      } finally {
       importBtn.disabled = false;
      }
     },
    }, 'Import Selected');
    const tableWrap = el('div', { class: 'table-wrap', style: 'max-height:360px;overflow-y:auto;' },
     el('table', {},
      el('thead', {}, el('tr', {},
       el('th', { text: '' }),
       el('th', { text: 'File' }),
       el('th', { text: 'Size' }),
       el('th', { text: 'Quality' }),
       el('th', { text: 'Matched Catalog Item' })
      )),
      el('tbody', {}, ...scanRows.map((r, idx) => {
       const sel = rowSelections[idx];
       const cb = el('input', { type: 'checkbox', checked: sel.checked });
       cb.addEventListener('change', () => { sel.checked = cb.checked; });
       const catSel = el('select', { style: 'max-width:240px;padding:3px 6px;' },
        el('option', { value: '', text: '-- Unassigned --' }),
        ...catalogChoices.map(it => el('option', { value: it.id, text: `[${it.kind}] ${it.title}${it.year ? ' (' + it.year + ')' : ''}` }))
       );
       if (sel.catalogItemId) catSel.value = sel.catalogItemId;
       catSel.addEventListener('change', () => {
        sel.catalogItemId = catSel.value;
        if (sel.catalogItemId && !cb.checked) {
         cb.checked = true;
         sel.checked = true;
        }
       });
       return el('tr', {},
        el('td', {}, cb),
        el('td', {},
         el('div', { class: 'mono small', text: r.relativePath || r.path }),
         Array.isArray(r.rejections) && r.rejections.length > 0
          ? el('div', { class: 'small muted', text: r.rejections.join(', ') })
          : null
        ),
        el('td', { class: 'mono small', text: fmtBytes(r.size) }),
        el('td', {}, pill(r.quality?.quality?.name || '-', 'info')),
        el('td', {}, catSel)
       );
      }))
     )
    );
    listBox.replaceChildren(
     tableWrap,
     el('div', { class: 'row' },
      el('span', { class: 'small muted', text: `${scanRows.length} file(s) scanned` }),
      importBtn
     )
    );
   } catch (_) {
    listBox.replaceChildren(el('div', { class: 'small muted', text: 'Failed to scan folder.' }));
   }
  }
  const scanBtn = el('button', { type: 'button', class: 'btn sm', onclick: scanFolder }, 'Scan Folder');
  body.replaceChildren(
   el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' }, folderIn, kindSel, scanBtn),
   listBox
  );
  setTimeout(() => folderIn.focus(), 20);
 };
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
 async function loadMetadataCoverageBadge(kind) {
  const elId = kind === 'movie' ? 'movies-meta-coverage' : 'tv-meta-coverage';
  const node = document.getElementById(elId);
  if (!node) return;
  try {
   const st = await apiJson('/api/v1/metadata/status');
   const cov = st.coverage || {};
   const total = cov.total_items || 0;
   const postersOk = Math.max(0, total - (cov.missing_poster || 0));
   const fanartOk = Math.max(0, total - (cov.missing_fanart || 0));
   const keyTag = st.tmdb_configured ? 'TMDB ready' : 'TMDB key unset';
   const scopeLabel = cov.by_kind?.[kind] ? `${kind === 'movie' ? 'Movies' : 'Series'} Artwork` : 'Library-wide Artwork';
   const c = cov.by_kind?.[kind] || cov;
   const cTotal = c.total_items || total;
   const cPosters = Math.max(0, cTotal - (c.missing_poster || 0));
   const cFanart = Math.max(0, cTotal - (c.missing_fanart || 0));
   node.textContent = cTotal > 0
    ? `${scopeLabel}: Posters ${fmtCount(cPosters)}/${fmtCount(cTotal)} · Fanart ${fmtCount(cFanart)}/${fmtCount(cTotal)} · ${keyTag}`
    : keyTag;
  } catch (_) {}
 }
 window.refreshMissingMetadataFromUi = async (kind) => {
  try {
   toast('Refreshing missing metadata & artwork...', 'info');
   const rep = await apiJson('/api/v1/metadata/refresh', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ kind, missing_only: true, limit: 50 }),
   });
   toast(`Metadata refresh: ${rep.updated ?? 0} updated (${rep.processed ?? 0} checked)`, 'ok');
   loadMetadataCoverageBadge(kind);
   if (kind === 'movie') loadMovies(); else loadTv();
  } catch (_) {}
 };
 window.refreshSingleMetadataFromUi = async (itemId) => {
  try {
   const rep = await apiJson('/api/v1/metadata/refresh', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ item_id: itemId, force: true }),
   });
   toast(`Refreshed ${rep.title || itemId}${rep.provider_used ? ' via ' + rep.provider_used : ''}`, rep.error ? 'warn' : 'ok');
   loadDrawerData();
   window.refreshActiveTab();
  } catch (_) {}
 };
 window.openArtworkPickerModal = async (itemId, title) => {
  document.getElementById('add-modal-title').textContent = `Artwork Picker · ${title || itemId}`;
  const body = document.getElementById('add-modal-body');
  let activeKind = 'poster';
  const tabsWrap = el('div', { class: 'flex', style: 'gap:8px;justify-content:space-between;flex-wrap:wrap;' });
  const btnPoster = el('button', { class: 'btn sm primary', type: 'button', onclick: () => { activeKind = 'poster'; renderPicker(); } }, 'Poster');
  const btnFanart = el('button', { class: 'btn sm', type: 'button', onclick: () => { activeKind = 'fanart'; renderPicker(); } }, 'Fanart / Backdrop');
  const resetBtn = el('button', {
   class: 'btn sm' + (state.mutationsLocked ? ' btn-locked' : ''),
   type: 'button',
   onclick: async () => {
    await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/artwork/pin`, {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ kind: activeKind, unpin: true }),
    });
    toast(`Reverted ${activeKind} to automatic selection`, 'ok');
    renderPicker();
    loadDrawerData();
    window.refreshActiveTab();
   },
  }, 'Reset to Auto');
  tabsWrap.replaceChildren(el('div', { class: 'flex', style: 'gap:6px;' }, btnPoster, btnFanart), resetBtn);
  const grid = el('div', { class: 'artwork-picker-grid' }, el('div', { class: 'small muted', text: 'Loading candidates...' }));
  body.replaceChildren(tabsWrap, grid);
  document.getElementById('add-modal').classList.remove('hidden');

  async function renderPicker() {
   btnPoster.className = activeKind === 'poster' ? 'btn sm primary' : 'btn sm';
   btnFanart.className = activeKind === 'fanart' ? 'btn sm primary' : 'btn sm';
   grid.className = 'artwork-picker-grid' + (activeKind === 'fanart' ? ' fanart-mode' : '');
   grid.replaceChildren(el('div', { class: 'small muted', text: 'Loading candidates...' }));
   try {
    const res = await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/artwork/candidates?kind=${encodeURIComponent(activeKind)}`);
    const cands = res.candidates || [];
    if (cands.length === 0) {
     grid.replaceChildren(el('div', { class: 'small muted', text: 'No artwork candidates found for this item yet. Try configuring media.tmdb_api_key or refreshing metadata.' }));
     return;
    }
    grid.replaceChildren(...cands.map(c => {
     const safe = safePosterUrl(c.preview_url);
     return el('div', { class: 'artwork-choice' + (c.pinned ? ' pinned' : '') },
      safe ? el('img', { src: safe, alt: c.source || activeKind, loading: 'lazy' }) : el('div', { class: 'small muted', text: 'Preview unavailable' }),
      el('div', { class: 'row', style: 'gap:4px;align-items:center;' },
       pill(String(c.source || 'auto').toUpperCase(), c.pinned ? 'ok' : 'info'),
       c.pinned ? pill('Pinned', 'ok') : (c.width && c.height ? el('span', { class: 'mono small muted', text: `${c.width}x${c.height}` }) : null)
      ),
      el('button', {
       class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
       type: 'button',
       onclick: async () => {
        await apiJson(`/api/v1/library/${encodeURIComponent(itemId)}/artwork/pin`, {
         method: 'POST',
         headers: { 'Content-Type': 'application/json' },
         body: JSON.stringify({ kind: activeKind, source: c.source, source_ref: c.source_ref }),
        });
        toast(`Pinned ${activeKind} from ${c.source}`, 'ok');
        renderPicker();
        loadDrawerData();
        window.refreshActiveTab();
       },
      }, c.pinned ? 'Pinned' : 'Pin Artwork')
     );
    }));
   } catch (_) {
    grid.replaceChildren(el('div', { class: 'small muted', text: 'Failed to load artwork candidates.' }));
   }
  }
  renderPicker();
 };
 window.openAddLibraryModal = (kind) => {
  document.getElementById('add-modal-title').textContent = kind === 'tv' ? 'Add TV Series' : 'Add Movie';
  const body = document.getElementById('add-modal-body');
  const qInput = el('input', { type: 'text', placeholder: kind === 'tv' ? 'Search TMDB / TVMaze series...' : 'Search TMDB movies...', style: 'width:100%;' });
  const hintBox = el('div', { class: 'small muted hidden' });
  const resultsBox = el('div', { class: 'lookup-results' }, el('div', { class: 'small muted', text: 'Type at least 2 characters to search...' }));
  const confirmPanel = el('div', { class: 'subbox view-stack hidden', style: 'gap:8px;margin-top:8px;' });
  const profileInp = el('input', { type: 'text', placeholder: 'Quality profile (default)', value: 'default', style: 'flex:1;' });
  const monitoredChk = el('input', { type: 'checkbox', checked: true });
  let selectedCandidate = null;
  let searchTimer = null;

  function selectCandidate(c) {
   selectedCandidate = c;
   confirmPanel.classList.remove('hidden');
   const addBtn = el('button', {
    class: 'btn primary' + (state.mutationsLocked ? ' btn-locked' : ''),
    type: 'button',
    onclick: async () => {
     await apiJson('/api/v1/library', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
       kind,
       title: c.title,
       year: c.year ?? null,
       tmdb_id: c.tmdb_id ?? null,
       tvdb_id: c.tvdb_id ?? null,
       tvmaze_id: c.tvmaze_id ?? null,
       imdb_id: c.imdb_id ?? null,
       poster_url: c.poster_url ?? null,
       fanart_url: c.fanart_url ?? null,
       overview: c.overview ?? null,
       quality_profile: profileInp.value.trim() || 'default',
       monitored: monitoredChk.checked,
      }),
     });
     window.closeAddModal();
     toast(`Added ${c.title} & hydrated metadata`, 'ok');
     if (kind === 'tv') loadTv(); else loadMovies();
    },
   }, c.in_library ? 'Already in Library' : 'Add & Hydrate');
   if (c.in_library) addBtn.disabled = true;
   confirmPanel.replaceChildren(
    el('div', { class: 'row' },
     el('strong', { text: formatTitleWithYear(c.title, c.year) }),
     pill(String(c.provider || '').toUpperCase(), 'info')
    ),
    el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
     profileInp,
     el('label', { class: 'flex small', style: 'gap:4px;' }, monitoredChk, 'Monitored'),
     addBtn
    )
   );
  }

  async function runLookup(q) {
   if (q.trim().length < 2) {
    resultsBox.replaceChildren(el('div', { class: 'small muted', text: 'Type at least 2 characters to search...' }));
    return;
   }
   resultsBox.replaceChildren(el('div', { class: 'small muted', text: 'Searching...' }));
   try {
    const res = await apiJson(`/api/v1/metadata/lookup?kind=${encodeURIComponent(kind)}&q=${encodeURIComponent(q.trim())}`, { abortKey: 'view:lookup' });
    if (res.note) {
     hintBox.classList.remove('hidden');
     hintBox.replaceChildren(
      el('span', { text: res.note + ' ' }),
      el('button', {
       class: 'btn sm',
       type: 'button',
       onclick: () => { window.closeAddModal(); window.openSecretsVault(true); },
      }, 'Open Secrets Vault')
     );
    } else {
     hintBox.classList.add('hidden');
    }
    const cands = res.candidates || [];
    if (cands.length === 0) {
     resultsBox.replaceChildren(el('div', { class: 'small muted', text: 'No matches found.' }));
     return;
    }
    resultsBox.replaceChildren(...cands.map(c => {
     const safe = safePosterUrl(c.poster_url);
     return el('button', {
      type: 'button',
      class: 'lookup-card' + (selectedCandidate === c ? ' selected' : ''),
      onclick: () => { selectCandidate(c); },
     },
      safe ? el('img', { class: 'lookup-thumb', src: safe, alt: c.title || '' }) : el('div', { class: 'lookup-thumb' }),
      el('div', { class: 'lookup-meta' },
       el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
        el('strong', { text: cleanTitleDisplay(c.title || '') }),
        (c.year && !/\(\d{4}\)\s*$/.test(cleanTitleDisplay(c.title || ''))) ? el('span', { class: 'small muted', text: `(${c.year})` }) : null,
        c.network_or_studio ? pill(c.network_or_studio, 'muted') : null,
        c.in_library ? pill('In Library', 'ok') : pill(String(c.provider || '').toUpperCase(), 'info')
       ),
       c.overview ? el('div', { class: 'small muted', style: 'display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;', text: c.overview }) : null
      )
     );
    }));
   } catch (err) {
    if (isAbortError(err)) return;
    resultsBox.replaceChildren(el('div', { class: 'small muted', text: 'Lookup failed — use manual entry below.' }));
   }
  }

  qInput.addEventListener('input', () => {
   clearTimeout(searchTimer);
   searchTimer = setTimeout(() => runLookup(qInput.value), 250);
  });

  const mTitle = el('input', { type: 'text', placeholder: 'Title...', style: 'width:100%;' });
  const mYr = el('input', { type: 'text', placeholder: 'Year (optional)', style: 'width:100%;' });
  const mExt = el('input', { type: 'text', placeholder: 'IMDb / TVDb / TMDb ID (optional)', style: 'width:100%;' });
  const manualDetails = el('details', { style: 'margin-top:8px;' },
   el('summary', { class: 'small muted', text: 'Manual Entry (offline / direct ID)' }),
   el('div', { class: 'view-stack', style: 'gap:6px;margin-top:6px;' },
    mTitle, mYr, mExt,
    el('div', { class: 'row', style: 'justify-content:flex-end;' },
     el('button', {
      class: 'btn sm primary' + (state.mutationsLocked ? ' btn-locked' : ''),
      type: 'button',
      onclick: async () => {
       await apiJson('/api/v1/library', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
         kind,
         title: mTitle.value.trim(),
         year: mYr.value ? Number(mYr.value) : null,
         external_id: mExt.value.trim() || null,
         monitored: true,
        }),
       });
       window.closeAddModal();
       toast('Added to library', 'ok');
       if (kind === 'tv') loadTv(); else loadMovies();
      },
     }, 'Add Manually')
    )
   )
  );

  body.replaceChildren(qInput, hintBox, resultsBox, confirmPanel, manualDetails);
  document.getElementById('add-modal').classList.remove('hidden');
  pushModal('add-modal', window.closeAddModal);
  setTimeout(() => qInput.focus(), 20);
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
  pushModal('cmd-palette', window.closeCmdPalette);
  const inp = document.getElementById('cmd-input');
  inp.value = '';
  updateCmdResults('');
  setTimeout(() => inp.focus(), 20);
 };
 window.closeCmdPalette = () => {
  popModal('cmd-palette');
  document.getElementById('cmd-palette').classList.add('hidden');
 };
 async function updateCmdResults(q) {
  const qLow = q.toLowerCase();
  const baseViews = Object.entries(TAB_TITLES)
   .filter(([id]) => id !== 'wanted')
   .map(([id, label]) => ({ badge: 'View', label, run: () => window.showTab(id) }));
  const wantedSubViews = Object.entries(WANTED_SUB_TITLES)
   .map(([sub, label]) => ({ badge: 'View', label, run: () => window.showWantedSub(sub) }));
  const extraViews = [
   { badge: 'View', label: 'Horizon Radar Ops', run: () => { window.showTab('calendar'); window.openHorizonDrawer('recent'); } },
   { badge: 'Wizard', label: 'Setup Guide / Onboarding Wizard', run: () => window.openOnboardingWizard() },
   { badge: 'Vault', label: 'Secrets & Credentials Vault (AES-256-GCM)', run: () => window.openSecretsVault() },
   { badge: 'Metadata', label: 'TMDB API Setup Walkthrough (Metadata & Artwork)', run: () => window.openOnboardingWizard(1) },
   { badge: 'Indexer', label: 'Add Native Indexer (PTP, BTN, HDBits, BeyondHD, UNIT3D, Newznab...)', run: () => { window.showTab('indexers'); window.openAddIndexerModal(); } },
  ];
  const viewHits = [...baseViews, ...wantedSubViews, ...extraViews]
   .filter(v => !q || v.label.toLowerCase().includes(qLow));
  let mediaHits = [];
  if (q.trim().length >= 2) {
   try {
    const [d, ytD] = await Promise.all([
     apiJson(`/api/v1/library?q=${encodeURIComponent(q.trim())}&limit=8`, { abortKey: 'view:cmd' }),
     apiJson(`/api/v1/youtube/channels?q=${encodeURIComponent(q.trim())}&limit=5`, { abortKey: 'view:cmd-yt' }).catch(() => null),
    ]);
    mediaHits = (d.items || []).map(it => ({
     badge: it.kind === 'tv' ? 'TV' : 'Movie',
     label: formatTitleWithYear(it.title, it.year),
     run: () => openItemDrawer(it.kind === 'tv' ? 'tv' : 'movie', it.id),
    }));
    const ytHits = (ytD?.items || []).map(ch => ({
     badge: ch.download_enabled ? 'YT ON' : 'YouTube',
     label: `${ch.title || ch.channel_id}${ch.handle ? ' (' + ch.handle + ')' : ''}`,
     run: () => {
      window.showTab('youtube');
      setTimeout(() => openYoutubeChannelDrawer(ch.channel_id, 'videos'), 80);
     },
    }));
    mediaHits = [...mediaHits, ...ytHits];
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
 // ---- CONTEXTUAL ? HELP BUBBLES, AGY ASSISTANT & TV NAG ----
 const HELP_CATALOG = {
  'Upcoming Airs & Releases': {
   what: 'Shows upcoming TV episodes and movies in your active calendar window synced from Sonarr, Radarr, and Horizon.',
   why: 'Spots same-day premieres and missing monitored airings without leaving System Status.',
   tips: 'Click Open Calendar for Month, Week, Agenda, and Forecast triage views.',
  },
  'Quick Release Scorer & Parser': {
   what: 'Dry-run tester for Monarr release title parsing and Custom Format scoring (GET /api/v1/scoring/explain).',
   why: 'Lets you see whether a torrent or NZB title would be ACCEPTED or REJECTED before grabbing anything.',
   tips: 'Paste any release name like Show.S02E01.2160p.WEB-DL.DV-NTb and press Enter or Explain.',
  },
  'Active Stack & Live Events': {
   what: 'Real-time health strip of Monarr modules plus streaming WebSocket/SQLite daemon events (imports, grabs, guardian prunes).',
   why: 'Shows every background decision cleanly with expandable JSON details.',
   tips: 'Click the ? button on any yellow/red event row to diagnose that exact warning or error with AGY.',
  },
  'kpi:tv': {
   what: 'Total TV Series tracked in Monarr SQLite catalog hydrated via native TVMaze/TMDB metadata, Plex, and local disk discovery.',
   why: 'Click the KPI card to open the TV Series wall.',
   tips: 'Use Discover FS on the Series tab if disk files are missing, or Refresh Artwork to backfill posters.',
  },
  'kpi:movies': {
   what: 'Total Movies tracked in Monarr SQLite catalog hydrated via native TMDB metadata, Plex, and local disk discovery.',
   why: 'Click the KPI card to browse posters, monitored status, and collections.',
   tips: 'Missing cutoff or unreleased movies also appear under Wanted and Calendar.',
  },
  'kpi:transfers': {
   what: 'Live torrent/NZB transfer count across connected clients (such as qBittorrent) with HnR protection state.',
   why: 'Click to inspect seeding ratios, ETA, and client transfer states.',
   tips: 'Read-only shadow mode never mutates external download clients unless enabled.',
  },
  'kpi:wanted': {
   what: 'Released missing episodes and movies monitored in your library that still have no qualifying file on disk.',
   why: 'Excludes TBA and unreleased future items (as well as untracked Horizon Radar entries).',
   tips: 'Click to launch Interactive Search on missing items.',
  },
  'kpi:guardian': {
   what: 'Disk inode inventory scanned across your media roots, tracking unique vs hardlinked files.',
   why: 'Prevents breaking seeding hardlinks during renames, upgrades, or HnR Guardian prunes.',
   tips: 'Review dry-run Guardian prune candidates under Settings -> HnR Guardian.',
  },
  'kpi:indexers': {
   what: 'Configured Torznab/Newznab indexers and circuit-breaker health status.',
   why: 'If an indexer repeatedly times out or rate-limits, Monarr opens its circuit temporarily.',
   tips: 'Click to test indexers or inspect Custom Format rules.',
  },
  'kpi:calendar': {
   what: 'Total scheduled library releases and enabled Horizon Radar items in the current calendar window.',
   why: 'Shows premieres, heat scores, binge drops, and download status across Month/Week/Agenda/Forecast.',
   tips: 'Use keys 1-4 inside Calendar to jump between views instantly.',
  },
  horizon_bar: {
   what: 'Horizon Radar Overlay adds un-tracked TV Premieres, Returning Seasons, and Movies onto your Calendar without touching Missing/Wanted counts.',
   why: 'Heat Meter (0-100) blends TVMaze, PogDesign users, TMDb trending/rating, and Reddit chatter (r/television + r/movies).',
   tips: 'Click Radar Ops to review source sync health, conflicts queue, or trigger an immediate multi-source sync.',
  },
  'event:live': {
   what: 'Individual daemon event emitted by Monarr (guardian prune, post-op, grab, import, or warning).',
   why: 'Expand the row for full JSON context, or ask AGY below to diagnose why it triggered.',
   tips: 'Warning and error events pre-fill AGY with the raw event payload automatically.',
  },
  'kpi:yt-selected': {
   what: 'Channels toggled ON for automatic RSS polling and yt-dlp mirroring.',
   why: 'Syncing Google OAuth subscriptions imports channels OFF by default so only chosen channels consume storage.',
   tips: 'Click any channel card to open its drawer, browse videos, cherry-pick one-offs, or tune filters.',
  },
  'kpi:yt-queue': {
   what: 'Queued and currently executing yt-dlp downloads.',
   why: 'Downloads are bounded by max_concurrent_downloads (default 1) with polite pacing between jobs.',
   tips: 'Use Quick Grab in the toolbar for ad-hoc URLs without subscribing to a channel.',
  },
  'kpi:yt-saved': {
   what: 'Videos downloaded, organized into Season YYYY folders with .nfo metadata, and registered in Monarr MediaServer.',
   why: 'Works out-of-the-box with Plex, Jellyfin, and Monarr’s built-in /media server.',
   tips: 'Deleting a video file uses a two-step confirmation modal and updates MediaServer immediately.',
  },
  'kpi:yt-attention': {
   what: 'Failed yt-dlp jobs or missing runtime binary warnings.',
   why: 'Surfaces actionable errors (such as missing yt-dlp/ffmpeg or age-gated cookie needs) in one click.',
   tips: 'Click the card to inspect failed videos or open OAuth & Engine settings.',
  },
  'YouTube OAuth Account Sync': {
   what: 'Connects your YouTube account read-only (youtube.readonly) to mirror your subscription list.',
   why: 'Device Sign-In works on headless NAS LAN IPs where Google blocks raw-IP redirect URIs.',
   tips: 'Re-syncing updates channel metadata and marks unsubscribed channels without overwriting your ON/OFF toggles.',
  },
 };
 function lookupHelpMeta(id, label, errorText = '') {
  const hit = HELP_CATALOG[id] || HELP_CATALOG[label];
  if (hit) {
   return { id, label, what: hit.what, why: hit.why, tips: hit.tips, errorText };
  }
  return {
   id: id || 'ui:section',
   label: label || 'Monarr Section',
   what: `Section "${label || id}" in Monarr view "${TAB_TITLES[state.activeTab] || state.activeTab}".`,
   why: 'Click Diagnose with AI for source-backed guidance or Propose Code Fix if something looks broken.',
   tips: 'Any code fix created on the assistant sidecar opens a GitHub PR and surfaces an action banner until resolved.',
   errorText,
  };
 }
 function makeHelpBtn(id, label, errorText = '', tone = '') {
  const cls = 'help-q-btn' + (tone === 'bad' ? ' bad' : tone === 'warn' ? ' warn' : '');
  return el('button', {
   type: 'button',
   class: cls,
   title: `Explain or repair: ${label}`,
   'aria-label': `Help for ${label}`,
   text: '?',
   onclick: (ev) => {
    ev.stopPropagation();
    window.openHelpAssistant(lookupHelpMeta(id, label, errorText));
   },
  });
 }
 function attachHelpBubbles() {
  document.querySelectorAll('.card-head').forEach(head => {
   if (head.dataset.helpBound === '1') return;
   head.dataset.helpBound = '1';
   const titleEl = head.querySelector('h2, h3, strong');
   const label = (titleEl && titleEl.textContent ? titleEl.textContent.trim() : 'Panel');
   head.appendChild(makeHelpBtn('panel:' + label.toLowerCase().replace(/[^a-z0-9]+/g, '_'), label));
  });
  const hbar = document.getElementById('cal-horizon-bar');
  if (hbar && hbar.dataset.helpBound !== '1') {
   hbar.dataset.helpBound = '1';
   hbar.appendChild(makeHelpBtn('horizon_bar', 'Horizon Radar & Heat Meter'));
  }
 }
 const TV_BANNER_DISMISS_KEY = 'monarr_tv_banner_dismissed';
 window.dismissTvBannerSession = () => {
  try { sessionStorage.setItem(TV_BANNER_DISMISS_KEY, '1'); } catch (_) {}
  document.getElementById('tv-nag-banner')?.classList.add('hidden');
  syncLayoutMetrics();
 };
 async function refreshTvNagBanner() {
  try {
   const d = await apiJson('/api/v1/tv-alerts');
   const alerts = Array.isArray(d.alerts) ? d.alerts : [];
   state.assistant.tvAlerts = alerts;
   const banner = document.getElementById('tv-nag-banner');
   const titleEl = document.getElementById('tv-nag-title');
   const msgEl = document.getElementById('tv-nag-message');
   const prLink = document.getElementById('tv-nag-pr-link');
   const clearBtn = document.getElementById('help-tv-clear-btn');
   if (clearBtn) clearBtn.classList.toggle('hidden', alerts.length === 0);
   if (!banner) return;
   let dismissed = false;
   try { dismissed = sessionStorage.getItem(TV_BANNER_DISMISS_KEY) === '1'; } catch (_) {}
   if (alerts.length === 0 || dismissed) {
    banner.classList.add('hidden');
    syncLayoutMetrics();
    return;
   }
   const head = alerts[0];
   if (titleEl) {
    titleEl.textContent = alerts.length > 1
     ? `${head.title || 'Action needed'} (+${alerts.length - 1} more)`
     : (head.title || 'Action needed');
   }
   if (msgEl) msgEl.textContent = head.message || '';
   if (prLink) {
    const validPr = typeof head.action_url === 'string' && head.action_url.startsWith('https://');
    prLink.classList.toggle('hidden', !validPr);
    if (validPr) prLink.href = head.action_url;
   }
   banner.classList.remove('hidden');
   syncLayoutMetrics();
  } catch (_) {}
 }
 function renderHelpStatic(meta) {
  const box = document.getElementById('help-static-box');
  if (!box) return;
  const rows = [
   el('div', {}, el('strong', { text: 'What this is: ' }), el('span', { class: 'soft', text: meta.what })),
   el('div', {}, el('strong', { text: 'Why it exists: ' }), el('span', { class: 'soft', text: meta.why })),
   el('div', {}, el('strong', { text: 'Tip: ' }), el('span', { class: 'muted', text: meta.tips })),
  ];
  if (meta.errorText) {
   rows.push(
    el('pre', { class: 'code-out', style: 'margin-top:6px;max-height:150px;', text: String(meta.errorText).slice(0, 2000) })
   );
  }
  box.replaceChildren(...rows);
 }
 async function refreshAssistantSidecarStatus() {
  const statusEl = document.getElementById('help-sidecar-status');
  if (!statusEl) return;
  try {
   const d = await apiJson('/api/v1/assistant/status');
   state.assistant.status = d;
   const a = d.assistant || {};
   const tv = d.tv_alerts || {};
   const tvAlerts = Array.isArray(tv.alerts) ? tv.alerts : [];
   const clearBtn = document.getElementById('help-tv-clear-btn');
   if (clearBtn) clearBtn.classList.toggle('hidden', tvAlerts.length === 0);
   if (a.agy_installed) {
    const ghState = a.gh_authenticated ? 'GH PRs ready' : 'GH login needed for PRs';
    const repoState = a.repo_ready ? `repo @ ${a.repo_head || 'main'}` : 'repo syncing on demand';
    statusEl.textContent = `AI Assistant ${a.agy_version || ''} ready (${a.diagnose_model || 'default'} / ${a.repair_model || 'default'}) · ${ghState} · ${repoState} · Alerts: ${tv.count ?? 0}`;
   } else {
    statusEl.textContent = `Assistant sidecar status: ${a.error || 'offline (Layer-1 instant help still works)'} · Alerts: ${tv.count ?? 0}`;
   }
  } catch (_) {
   statusEl.textContent = 'Assistant sidecar unreachable — Layer-1 instant help is still active.';
  }
 }
 window.openHelpAssistant = (meta) => {
  const resolved = meta || lookupHelpMeta('overview', 'System Status');
  state.assistant.ctx = resolved;
  const modal = document.getElementById('help-assistant-modal');
  if (!modal) return;
  document.getElementById('help-modal-title').textContent = resolved.label || 'Help & AGY Assistant';
  document.getElementById('help-modal-sub').textContent = `View: ${TAB_TITLES[state.activeTab] || state.activeTab} · ID: ${resolved.id}`;
  document.getElementById('help-ai-output').replaceChildren();
  const noteEl = document.getElementById('help-repair-note');
  if (noteEl) noteEl.value = '';
  renderHelpStatic(resolved);
  modal.classList.remove('hidden');
  pushModal('help-assistant-modal', window.closeHelpAssistant);
  refreshAssistantSidecarStatus();
  refreshTvNagBanner();
 };
 window.closeHelpAssistant = () => {
  popModal('help-assistant-modal');
  document.getElementById('help-assistant-modal')?.classList.add('hidden');
 };
 window.runHelpDiagnose = async () => {
  if (state.assistant.busy || !state.assistant.ctx) return;
  const ctx = state.assistant.ctx;
  const out = document.getElementById('help-ai-output');
  const btn = document.getElementById('help-diagnose-btn');
  state.assistant.busy = true;
  if (btn) btn.disabled = true;
  out.replaceChildren(el('div', { class: 'subbox small muted', text: 'Running AI Assistant diagnosis on sidecar...' }));
  try {
   const d = await apiJson('/api/v1/assistant/diagnose', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
     element_id: ctx.id,
     label: ctx.label,
     page: state.activeTab,
     what: ctx.what,
     error_text: ctx.errorText || '',
    }),
   });
   const tone = d.ok ? 'ok' : (d.auth_required ? 'warn' : 'bad');
   out.replaceChildren(
    el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
     el('div', { class: 'flex', style: 'gap:8px;' },
      pill(d.ok ? 'AI Diagnosis' : (d.auth_required ? 'OAuth Sign-In Needed' : 'Diagnosis Failed'), tone),
      d.model ? pill(d.model, 'muted') : null
     ),
     el('div', { class: 'small', style: 'white-space:pre-wrap;line-height:1.45;', text: d.answer || d.error || 'No response received.' })
    )
   );
  } catch (err) {
   out.replaceChildren(el('div', { class: 'alert-err', text: String(err?.message || err || 'Diagnosis request failed') }));
  } finally {
   state.assistant.busy = false;
   if (btn) btn.disabled = false;
  }
 };
 window.runHelpRepair = async () => {
  if (state.assistant.busy || !state.assistant.ctx) return;
  const ctx = state.assistant.ctx;
  const note = document.getElementById('help-repair-note')?.value.trim() || '';
  const out = document.getElementById('help-ai-output');
  const btn = document.getElementById('help-repair-btn');
  state.assistant.busy = true;
  if (btn) btn.disabled = true;
  out.replaceChildren(el('div', { class: 'subbox small muted', text: 'Running AI worktree repair + queuing TV alert...' }));
  try {
   const d = await apiJson('/api/v1/assistant/repair', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
     element_id: ctx.id,
     label: ctx.label,
     page: state.activeTab,
     note,
     error_text: ctx.errorText || '',
    }),
   });
   const tone = d.ok ? (d.changed ? 'ok' : 'info') : (d.auth_required ? 'warn' : 'bad');
   const nodes = [
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
     pill(d.ok ? (d.changed ? 'Fix Ready & TV Alert Sent' : 'No Code Change Needed') : 'Repair Failed', tone),
     d.model ? pill(d.model, 'muted') : null,
     d.branch ? pill(d.branch, 'info') : null,
     d.pr_url ? el('a', { class: 'btn sm primary', href: d.pr_url, target: '_blank', rel: 'noopener noreferrer', text: 'Open GitHub PR' }) : null
    ),
    d.pr_note ? el('div', { class: 'small soft', text: d.pr_note }) : null,
    d.diff_stat ? el('pre', { class: 'code-out', text: d.diff_stat }) : null,
    el('div', { class: 'small', style: 'white-space:pre-wrap;line-height:1.45;', text: d.summary || d.error || '' }),
   ].filter(Boolean);
   out.replaceChildren(el('div', { class: 'subbox view-stack', style: 'gap:8px;' }, ...nodes));
   refreshTvNagBanner();
   refreshAssistantSidecarStatus();
  } catch (err) {
   out.replaceChildren(el('div', { class: 'alert-err', text: String(err?.message || err || 'Repair request failed') }));
  } finally {
   state.assistant.busy = false;
   if (btn) btn.disabled = false;
  }
 };
 window.sendTvNagFromAssistant = async () => {
  const ctx = state.assistant.ctx || { label: 'Monarr Check' };
  const note = document.getElementById('help-repair-note')?.value.trim() || '';
  try {
   try { sessionStorage.removeItem(TV_BANNER_DISMISS_KEY); } catch (_) {}
   await apiJson('/api/v1/tv-alerts', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
     title: `Monarr: ${ctx.label || 'Action Needed'}`,
     message: note || 'Check Monarr — click Mark Done to clear this alert.',
     severity: 'action_required',
    }),
   });
   toast('TV alert queued!', 'ok');
   refreshTvNagBanner();
   refreshAssistantSidecarStatus();
  } catch (_) {}
 };
 window.clearAllTvAlerts = async () => {
  try {
   try { sessionStorage.removeItem(TV_BANNER_DISMISS_KEY); } catch (_) {}
   await apiJson('/api/v1/tv-alerts/clear-all', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: '{}',
   });
   toast('Cleared TV alert banner', 'ok');
   refreshTvNagBanner();
   refreshAssistantSidecarStatus();
  } catch (_) {}
 };
 // ---- 7-STEP FULL-STACK HUMAN-FACTORS ONBOARDING WIZARD ----
 const ONBOARDING_DISMISS_KEY = 'monarr_onboarding_banner_dismissed';
 const onbState = {
  step: 0,
  alertSubtab: 'email',
  status: null,
  vaultSecrets: null,
  metaStatus: null,
  indexersList: null,
  plexStatus: null,
  trackerPreset: 'btn',
  ircNick: '',
  ircChannels: '#BTN-Announce, #BTN',
  ircIdleBtn: true,
  cableGuyRaw: '',
  summaryTestResult: null,
  inlineNotice: null,
  aiCfg: null,
  selectedAiBackend: '',
  aiModel: '',
  aiRepairModel: '',
  ollamaUrl: 'http://127.0.0.1:11434',
  ollamaPullModel: 'llama3.2',
  aiApiKeyDraft: '',
  oauthCodeDraft: '',
  tmdbDraft: '',
  emailDraft: {},
  bridgeDraft: {},
  installPollTimer: null,
  backfillingMeta: false,
  tmdbSaving: false,
  tmdbShowRotate: false,
  tmdbVerifyStatus: null,
  refreshing: false,
  backfill: {
   running: false,
   stopRequested: false,
   forceMode: false,
   batchesRun: 0,
   totalUpdated: 0,
   totalProcessed: 0,
   lastError: null,
   needsForceRetry: false,
  },
  indexerTests: {},
  testingAllIndexers: false,
  confirmDeleteIndexerId: null,
  plexSyncing: false,
  plexPinId: null,
  plexPinCode: '',
  plexPinAuthUrl: '',
  plexPinTimer: null,
  plexPinServers: [],
  plexPinSelectedUrl: '',
  plexPinBusy: false,
  ircReloadBusy: false,
  ircStatusNote: '',
  busyAction: null,
 };

 function stopOnbPlexPinPoll() {
  if (onbState.plexPinTimer) {
   clearInterval(onbState.plexPinTimer);
   onbState.plexPinTimer = null;
  }
 }

 function stopInstallPoll() {
  if (onbState.installPollTimer) {
   clearInterval(onbState.installPollTimer);
   onbState.installPollTimer = null;
  }
 }

 async function fetchAssistantConfig(syncInputs = false) {
  try {
   const cfg = await apiJson('/api/v1/assistant/config');
   onbState.aiCfg = cfg;
   const aHealth = (onbState.status && onbState.status.assistant_health) || {};
   if (!onbState.selectedAiBackend || syncInputs) {
    onbState.selectedAiBackend = cfg.active_backend || aHealth.active_backend || 'agy';
   }
   const activeB = cfg.active_backend || aHealth.active_backend || '';
   const diagModel = cfg.diagnose_model || cfg.active_model || aHealth.diagnose_model || aHealth.active_model || '';
   const remModel = cfg.remediate_model || cfg.repair_model || aHealth.remediate_model || aHealth.repair_model || '';
   const b = (cfg.backends && cfg.backends[onbState.selectedAiBackend]) || {};
   if (!onbState.aiModel || syncInputs) {
    onbState.aiModel = (onbState.selectedAiBackend === activeB ? diagModel : '') || (b.models && b.models[0]) || '';
   }
   if (!onbState.aiRepairModel || syncInputs) {
    onbState.aiRepairModel = (onbState.selectedAiBackend === activeB ? remModel : '') || '';
   }
   if (cfg.ollama_url && (!onbState.ollamaUrl || syncInputs)) {
    onbState.ollamaUrl = cfg.ollama_url;
   }
   if (cfg.install_job && cfg.install_job.status === 'running') {
    startInstallPoll();
   } else {
    stopInstallPoll();
   }
   return cfg;
  } catch (_) {
   return null;
  }
 }

 function startInstallPoll() {
  if (onbState.installPollTimer) return;
  onbState.installPollTimer = setInterval(async () => {
   try {
    const job = await apiJson('/api/v1/assistant/install/status');
    if (!onbState.aiCfg) onbState.aiCfg = {};
    onbState.aiCfg.install_job = job;
    if (job.status !== 'running') {
     stopInstallPoll();
     await fetchAssistantConfig(false);
     await fetchOnboardingStatus().catch(() => {});
     if (job.status === 'succeeded') {
      onbState.inlineNotice = { kind: 'ok', text: `${job.backend} setup step completed cleanly.` };
     } else if (job.status === 'failed') {
      onbState.inlineNotice = { kind: 'err', text: job.error || `${job.backend} installer failed.` };
     }
    }
    const logEl = document.getElementById('onb-ai-install-log');
    if (logEl && job.status === 'running') {
     logEl.textContent = (job.logs || []).join('\n') || 'Working...';
    } else {
     renderOnboardingWizard();
    }
   } catch (_) {
    stopInstallPoll();
   }
  }, 1500);
 }

 function copyTextWithToast(text, label) {
  if (navigator.clipboard && navigator.clipboard.writeText) {
   navigator.clipboard.writeText(text).then(() => toast(`Copied ${label || 'text'}`, 'ok')).catch(() => {});
  } else {
   toast('Copy not available in this browser context', 'warn');
  }
 }

 async function fetchOnboardingStatus(force = false) {
  const st = await apiGetDeduped('/api/v1/onboarding/status', { force: Boolean(force) });
  onbState.status = st;
  if (st && st.vault) syncHiddenSlotsFromResponse(st.vault);
  const needVault = !(st && st.vault && Array.isArray(st.vault.secrets));
  const needMeta = !(st && st.metadata);
  const needIdx = !(st && st.indexers);
  const needPlex = !(st && st.plex);
  if (needVault || needMeta || needIdx || needPlex) {
   const [vRes, mRes, iRes, pRes] = await Promise.allSettled([
    needVault ? apiJson('/api/v1/secrets') : Promise.resolve(null),
    needMeta ? apiJson('/api/v1/metadata/status') : Promise.resolve(null),
    needIdx ? apiJson('/api/v1/indexers') : Promise.resolve(null),
    needPlex ? apiJson('/api/v1/plex/status') : Promise.resolve(null),
   ]);
   if (vRes.status === 'fulfilled' && vRes.value) {
    onbState.vaultSecrets = vRes.value.secrets || [];
    syncHiddenSlotsFromResponse(vRes.value);
   }
   if (mRes.status === 'fulfilled' && mRes.value) onbState.metaStatus = mRes.value;
   if (iRes.status === 'fulfilled' && iRes.value) onbState.indexersList = iRes.value.indexers || [];
   if (pRes.status === 'fulfilled' && pRes.value) onbState.plexStatus = pRes.value;
  }
  return onbState.status;
 }

 function vaultGroupForKey(key) {
  const k = String(key || '').toLowerCase();
  if (k.startsWith('media.')) return 'Metadata';
  if (k.startsWith('plex.') || k.startsWith('qbit.')) return 'Media Server';
  if (k.startsWith('web.') || k.startsWith('mcp.')) return 'Security';
  return 'Trackers';
 }

 function computeOnbReadiness(st) {
  const ready = (st && st.readiness) || {};
  const vaultSec = (st && st.vault && st.vault.secrets) || onbState.vaultSecrets || [];
  const meta = (st && st.metadata) || onbState.metaStatus || {};
  const idxInfo = (st && st.indexers) || {};
  const idxList = idxInfo.items || idxInfo.indexers || onbState.indexersList || [];
  const plex = (st && st.plex) || onbState.plexStatus || {};
  const aHealth = (st && st.assistant && st.assistant.health) || {};

  const vaultConfiguredCount = st?.vault?.configured_count ?? vaultSec.filter(s => s.configured).length;
  const vaultReady = ready.vault_ready !== undefined ? Boolean(ready.vault_ready) : vaultConfiguredCount > 0;
  const metaReady = ready.metadata_ready !== undefined ? Boolean(ready.metadata_ready) : Boolean(meta.tmdb_configured);
  const idxReady = ready.indexers_ready !== undefined ? Boolean(ready.indexers_ready) : idxList.some(ix => ix.enabled !== false);
  const plexReady = ready.plex_ready !== undefined ? Boolean(ready.plex_ready) : Boolean(plex.connected);
  const emailReady = Boolean(ready.email_ready);
  const ircReady = Boolean(ready.irc_ready);
  const bridgeReady = Boolean(ready.irc_bridge_ready);
  const aiReady = Boolean((onbState.aiCfg && onbState.aiCfg.active_ready) || (aHealth && aHealth.active_ready) || ready.assistant_ready);

  const hasCoreCounts = typeof ready.core_done_count === 'number' && typeof ready.core_total_count === 'number';
  const coreDoneCount = hasCoreCounts
   ? ready.core_done_count
   : [vaultReady, metaReady, idxReady, plexReady, emailReady].filter(Boolean).length;
  const coreTotalCount = hasCoreCounts ? ready.core_total_count : 5;
  const legacyDoneCount = [emailReady, ircReady, bridgeReady, aiReady].filter(Boolean).length;
  const allReady = ready.all_ready !== undefined
   ? Boolean(ready.all_ready)
   : Boolean(vaultReady && metaReady && idxReady && plexReady && emailReady);
  return {
   hasCoreCounts,
   coreDoneCount,
   coreTotalCount,
   legacyDoneCount,
   vaultReady,
   metaReady,
   idxReady,
   plexReady,
   emailReady,
   ircReady,
   bridgeReady,
   aiReady,
   allReady,
  };
 }

 async function loadOverviewOnboardingBanner() {
  const banner = document.getElementById('overview-onboarding-banner');
  if (!banner) return;
  try {
   const st = await fetchOnboardingStatus();
   const ready = st.readiness || {};
   const r = computeOnbReadiness(st);
   const openBtn = document.getElementById('onboarding-open-btn');
   if (openBtn) {
    if (r.hasCoreCounts) {
     openBtn.textContent = r.allReady
      ? `Setup Guide (${r.coreTotalCount}/${r.coreTotalCount})`
      : `Setup Guide (${r.coreDoneCount}/${r.coreTotalCount})`;
    } else {
     openBtn.textContent = ready.all_ready ? 'Setup Guide (4/4)' : `Setup Guide (${r.legacyDoneCount}/4)`;
    }
   }
   let dismissed = false;
   try { dismissed = localStorage.getItem(ONBOARDING_DISMISS_KEY) === '1'; } catch (_) {}
   if (r.allReady || dismissed) {
    banner.classList.add('hidden');
    return;
   }
   const missing = [];
   if (r.hasCoreCounts) {
    if (!r.vaultReady) missing.push('Secrets Vault');
    if (!r.metaReady) missing.push('TMDB Metadata');
    if (!r.idxReady) missing.push('Native Indexers');
    if (!r.plexReady) missing.push('Plex Server');
    if (!r.emailReady) missing.push('Email Alerts');
   } else {
    if (!ready.email_ready) missing.push('Email Alerts');
    if (!ready.irc_ready) missing.push('Tracker IRC');
    if (!ready.irc_bridge_ready) missing.push('Two-Way IRC Email');
    if (!ready.assistant_ready) missing.push('AGY Summaries');
   }
   banner.classList.remove('hidden');
   banner.replaceChildren(
    el('div', { style: 'min-width:220px;flex:1;' },
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      pill('Setup Incomplete', 'info'),
      el('strong', { text: `Finish configuring: ${missing.join(' · ')}` })
     ),
     el('div', { class: 'small muted', style: 'margin-top:3px;', text: 'Guided 7-step full-stack walkthrough for Vault, Metadata, Indexers, Plex, Alerts & Safety Locks.' })
    ),
    el('div', { class: 'flex', style: 'gap:8px;flex-shrink:0;' },
     el('button', { class: 'btn sm primary', type: 'button', text: 'Open Setup Guide', onclick: () => window.openOnboardingWizard() }),
     el('button', {
      class: 'btn sm',
      type: 'button',
      text: 'Dismiss',
      onclick: () => {
       try { localStorage.setItem(ONBOARDING_DISMISS_KEY, '1'); } catch (_) {}
       banner.classList.add('hidden');
      },
     })
    )
   );
  } catch (_) {}
 }

 function renderOnbInlineNotice() {
  if (!onbState.inlineNotice) return null;
  const n = onbState.inlineNotice;
  const cls = n.kind === 'err' ? 'alert-err' : (n.kind === 'ok' ? 'onb-card' : 'hint-box');
  return el('div', { class: cls, style: n.kind === 'ok' ? 'border-color:rgba(39,174,96,0.55);background:var(--ok-soft);' : '' },
   el('div', { class: 'small', text: n.text })
  );
 }

 function parseCableGuyPaste(raw) {
  const txt = String(raw || '').trim();
  const m = txt.match(/CableGuy\s+IDENTIFY\s+(\S+)\s+([A-Za-z0-9]+)/i);
  if (!m) return null;
  return { username: m[1], keyMasked: `${m[2].slice(0, 4)}...${m[2].slice(-4)}` };
 }

 function classifyTmdbCredential(raw) {
  return classifySecretCredential('media.tmdb_api_key', raw);
 }

 async function copyWalkthroughText(text, label) {
  try {
   if (navigator.clipboard && navigator.clipboard.writeText) {
    await navigator.clipboard.writeText(text);
    toast(`Copied ${label}`, 'ok');
    return;
   }
  } catch (_) {}
  try {
   const ta = document.createElement('textarea');
   ta.value = text;
   ta.setAttribute('readonly', '');
   ta.style.position = 'fixed';
   ta.style.opacity = '0';
   document.body.appendChild(ta);
   ta.select();
   document.execCommand('copy');
   ta.remove();
   toast(`Copied ${label}`, 'ok');
  } catch (_) {
   toast(`Copy ${label}: ${text}`, 'info');
  }
 }

 function scrollOnbBodyTop() {
  const b = document.getElementById('onb-body');
  if (b) b.scrollTop = 0;
 }

 function goToOnbStep(idx) {
  onbState.inlineNotice = null;
  onbState.confirmDeleteIndexerId = null;
  onbState.step = Math.max(0, Math.min(6, idx));
  renderOnboardingWizard();
  scrollOnbBodyTop();
 }

 window.refreshOnboardingStatus = async () => {
  if (onbState.refreshing) return;
  onbState.refreshing = true;
  const btn = document.getElementById('onb-refresh-btn');
  if (btn) { btn.disabled = true; btn.textContent = 'Refreshing…'; }
  try {
   await Promise.all([fetchOnboardingStatus(true), fetchAssistantConfig(false)]);
   onbState.inlineNotice = null;
  } catch (e) {
   onbState.inlineNotice = { kind: 'err', text: `Refresh failed: ${e.message}` };
  } finally {
   onbState.refreshing = false;
   if (btn) { btn.disabled = false; btn.textContent = 'Refresh'; }
  }
  renderOnboardingWizard();
 };

 function formatIndexerProtocol(kind) {
  const k = String(kind || '').toLowerCase();
  const map = {
   btn_json_rpc: 'BTN JSON-RPC',
   ptp: 'PTP Native API',
   hdbits: 'HDBits JSON API',
   beyondhd: 'BeyondHD API',
   bhd: 'BeyondHD API',
   filelist: 'FileList API',
   unit3d: 'UNIT3D API',
   avistaz: 'AvistaZ API',
   torznab: 'Torznab',
   newznab: 'Newznab',
   rss: 'RSS Feed',
  };
  return map[k] || (kind ? String(kind).toUpperCase() : 'Indexer');
 }

 function formatIndexerSource(src) {
  const s = String(src || '').toLowerCase();
  if (s === 'vault') return 'Vault Sealed';
  if (s === 'native') return 'Native';
  if (s === 'config') return 'Config';
  if (s === 'prowlarr') return 'Prowlarr';
  return src || 'Manual';
 }

 function isNativeIndexerSource(src) {
  return ['native', 'vault', 'config'].includes(String(src || '').toLowerCase());
 }

 function formatIndexerTestMessage(raw) {
  let msg = stripInlineCodeTicks(raw == null ? '' : String(raw)).trim();
  msg = msg.replace(/^(?:configuration error|indexer error\s*\([^)]*\)|network error|parse error|internal error)\s*:\s*/i, '');
  msg = msg.replace(/\s*->\s*/g, ' → ');
  return msg;
 }

 function detectIndexerTrackerKey(ix) {
  if (!ix) return null;
  const hay = [ix.kind, ix.id, ix.name].filter(Boolean).join(' ').toLowerCase();
  if (hay.includes('ptp') || hay.includes('passthepopcorn')) return 'ptp';
  if (hay.includes('btn') || hay.includes('broadcasthenet')) return 'btn';
  if (hay.includes('hdbits')) return 'hdbits';
  if (hay.includes('beyondhd') || hay.includes('bhd')) return 'bhd';
  if (hay.includes('filelist')) return 'filelist';
  return null;
 }

 function findIndexerRecoveryAction(ix, errorText) {
  const trackerKey = detectIndexerTrackerKey(ix);
  const bundle = trackerKey ? getVaultBundleById(trackerKey) : null;
  if (bundle) {
   return {
    label: 'Fix in Vault',
    run: () => window.openVaultBundleModal(bundle),
   };
  }
  if (/vault/i.test(errorText || '')) {
   return {
    label: 'Open Secrets Vault',
    run: () => goToOnbStep(0),
   };
  }
  if (ix && isNativeIndexerSource(ix.source_app)) {
   return {
    label: 'Edit Indexer',
    run: () => window.openAddIndexerModal(ix.kind || ix.id),
   };
  }
  return null;
 }

 function clearIndexerTestsForTracker(trackerOrPresetId) {
  if (!trackerOrPresetId) {
   onbState.indexerTests = {};
   return;
  }
  const key = String(trackerOrPresetId).toLowerCase();
  const known = new Set(['ptp', 'btn', 'hdbits', 'bhd', 'filelist']);
  if (!known.has(key)) {
   delete onbState.indexerTests[trackerOrPresetId];
   return;
  }
  const items = Array.isArray(onbState.indexersList) ? onbState.indexersList : [];
  for (const id of Object.keys(onbState.indexerTests || {})) {
   const ix = items.find(item => item && item.id === id);
   if (detectIndexerTrackerKey(ix || { id }) === key) {
    delete onbState.indexerTests[id];
   }
  }
 }

 async function testSingleOnboardingIndexer(ix) {
  if (!ix || !ix.id) return;
  const started = performance.now();
  onbState.indexerTests[ix.id] = { status: 'testing', message: 'Testing…', ms: null };
  renderOnboardingWizard();
  try {
   const rep = await apiJson(`/api/v1/indexers/${encodeURIComponent(ix.id)}/test`, { method: 'POST', silent: true });
   const ms = Math.round(performance.now() - started);
   const rawMsg = rep.ok === false ? (rep.error || rep.message || 'Test failed') : (rep.message || 'Healthy');
   onbState.indexerTests[ix.id] = {
    status: rep.ok === false ? 'err' : 'ok',
    message: formatIndexerTestMessage(rawMsg),
    ms,
   };
  } catch (e) {
   const ms = Math.round(performance.now() - started);
   onbState.indexerTests[ix.id] = {
    status: 'err',
    message: formatIndexerTestMessage(e.message || 'Connection failed'),
    ms,
   };
  }
  renderOnboardingWizard();
 }

 async function testAllOnboardingIndexers(items) {
  if (onbState.testingAllIndexers || !Array.isArray(items) || !items.length) return;
  onbState.testingAllIndexers = true;
  for (const ix of items) {
   if (ix && ix.id) {
    onbState.indexerTests[ix.id] = { status: 'testing', message: 'Queued…', ms: null };
   }
  }
  renderOnboardingWizard();
  try {
   for (const ix of items) {
    if (!ix || !ix.id) continue;
    await testSingleOnboardingIndexer(ix);
   }
  } finally {
   onbState.testingAllIndexers = false;
   renderOnboardingWizard();
  }
 }

 async function runAutoArtworkBackfill(forceMode = false) {
  if (onbState.backfill.running) return;
  onbState.backfillingMeta = true;
  onbState.inlineNotice = null;
  onbState.backfill = {
   running: true,
   stopRequested: false,
   forceMode: Boolean(forceMode),
   batchesRun: 0,
   totalUpdated: 0,
   totalProcessed: 0,
   lastError: null,
   needsForceRetry: false,
  };
  renderOnboardingWizard();

  try {
   for (let iter = 0; iter < 20; iter += 1) {
    if (onbState.backfill.stopRequested) break;
    const rep = await apiJson('/api/v1/metadata/refresh', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({ missing_only: true, force: Boolean(forceMode), limit: 200 }),
    });
    onbState.backfill.batchesRun += 1;
    onbState.backfill.totalUpdated += Number(rep.updated ?? 0);
    onbState.backfill.totalProcessed += Number(rep.processed ?? 0);

    const [updatedSt, metaSt] = await Promise.all([
     fetchOnboardingStatus().catch(() => null),
     apiJson('/api/v1/metadata/status').catch(() => null),
    ]);
    if (metaSt) onbState.metaStatus = metaSt;

    const cov = updatedSt?.metadata || metaSt?.coverage || {};
    const remPosters = Number(cov.missing_poster ?? cov.missing_posters ?? 0);
    const remFanart = Number(cov.missing_fanart ?? 0);
    renderOnboardingWizard();

    if (remPosters === 0 && remFanart === 0) break;
    if (Number(rep.processed ?? 0) === 0) {
     if ((remPosters > 0 || remFanart > 0) && !forceMode) {
      onbState.backfill.needsForceRetry = true;
     }
     break;
    }
   }
   await loadConfig().catch(() => {});
  } catch (e) {
   const msg = String(e?.message || e || 'Backfill failed');
   onbState.backfill.lastError = msg.includes('runtime mutations are locked')
    ? `${msg}. Your running server has lock_runtime_mutations enabled for metadata_refresh (cache-only backfill requires an updated server build or temporarily unlocking runtime mutations in monarr.toml).`
    : msg;
  } finally {
   onbState.backfill.running = false;
   onbState.backfillingMeta = false;
   renderOnboardingWizard();
  }
 }

 function renderOnboardingWizard() {
  const st = onbState.status || {};
  const readiness = st.readiness || {};
  const r = computeOnbReadiness(st);
  const vaultSecrets = (st.vault && st.vault.secrets) || onbState.vaultSecrets || [];
  for (const entry of vaultSecrets) {
   if (entry && entry.key) vaultEntryByKey.set(entry.key, entry);
  }
  const meta = st.metadata || onbState.metaStatus || {};
  const idxInfo = st.indexers || {};
  const idxItems = idxInfo.items || idxInfo.indexers || onbState.indexersList || [];
  const plex = st.plex || onbState.plexStatus || {};
  const emailCfg = (st.email && st.email.config) || {};
  const irc = st.irc || {};
  const ircNets = (irc.snapshot && irc.snapshot.networks) || [];
  const bridge = st.irc_bridge || {};
  const bridgeCfg = bridge.config || {};
  const bridgeTel = bridge.telemetry || {};
  const assistant = st.assistant || {};
  const aHealth = assistant.health || {};
  const safety = st.safety || {};

  // Compute shared metrics for truthful rail & header status
  if (st && st.vault) syncHiddenSlotsFromResponse(st.vault);
  const vaultCards = groupVaultEntriesIntoCards(vaultSecrets);
  const visibleVaultCards = vaultCards.filter(c => !isVaultCardHidden(c));
  const readyVaultCards = visibleVaultCards.filter(c => c.ready).length;

  const cov = meta.coverage || {};
  const totalItems = Number(cov.total_items ?? meta.total_items ?? 0);
  const missingPosters = Number(cov.missing_posters ?? cov.missing_poster ?? meta.missing_poster ?? 0);
  const missingFanart = Number(cov.missing_fanart ?? meta.missing_fanart ?? 0);
  const missingExtIds = Number(cov.missing_external_ids ?? meta.missing_external_ids ?? 0);
  const postersDone = Math.max(0, totalItems - missingPosters);
  const fanartDone = Math.max(0, totalItems - missingFanart);
  const posterPct = totalItems > 0 ? Math.round((postersDone / totalItems) * 100) : 0;
  const fanartPct = totalItems > 0 ? Math.round((fanartDone / totalItems) * 100) : 0;
  const tmdbSet = Boolean(meta.tmdb_configured);
  const coverageComplete = totalItems > 0 && missingPosters === 0 && missingFanart === 0;
  const artworkIncomplete = totalItems > 0 && (missingPosters > 0 || missingFanart > 0);
  const missingMax = Math.max(missingPosters, missingFanart);

  const nativeCount = idxInfo.native_count ?? idxItems.filter(ix => isNativeIndexerSource(ix.source_app)).length;
  const enabledCount = idxInfo.enabled_count ?? idxItems.filter(ix => ix.enabled !== false).length;

  const plexConnected = Boolean(plex.connected);
  const plexName = friendlyPlexServerName(plex);
  const sectionsCnt = plex.sections_count ?? (Array.isArray(plex.sections) ? plex.sections.length : 0);
  const syncedItems = plex.items_synced ?? plex.synced_items ?? plex.matched_items ?? plex.indexed_items ?? 0;

  const aiCfgSnap = onbState.aiCfg || {};
  const activeAiId = aiCfgSnap.active_backend || aHealth.active_backend || 'agy';
  const attentionCount = artworkIncomplete ? 1 : 0;

  const overallPill = document.getElementById('onb-overall-pill');
  if (overallPill) {
   if (r.allReady && attentionCount > 0) {
    overallPill.className = 'pill warn';
    overallPill.textContent = `${r.coreTotalCount}/${r.coreTotalCount} Core · ${attentionCount} Attention`;
   } else if (r.allReady) {
    overallPill.className = 'pill ok';
    overallPill.textContent = 'All Systems Ready';
   } else {
    overallPill.className = 'pill info';
    overallPill.textContent = `${r.coreDoneCount}/${r.coreTotalCount} Core Ready`;
   }
  }

  const stepsMeta = [
   {
    title: 'Secrets Vault',
    group: 'CORE SETUP',
    state: r.vaultReady ? 'done' : 'todo',
    metric: visibleVaultCards.length ? `${readyVaultCards}/${visibleVaultCards.length} ready` : 'Write-only store',
   },
   {
    title: 'Metadata & Artwork',
    group: 'CORE SETUP',
    state: !tmdbSet ? 'todo' : (artworkIncomplete ? 'warn' : 'done'),
    metric: !tmdbSet
     ? 'TMDB key needed'
     : (artworkIncomplete ? `${posterPct}% art · ${missingMax} left` : `${postersDone.toLocaleString()} items hydrated`),
   },
   {
    title: 'Native Indexers',
    group: 'CORE SETUP',
    state: r.idxReady ? 'done' : 'todo',
    metric: enabledCount > 0 ? `${enabledCount} active · ${nativeCount} native` : 'None configured',
   },
   {
    title: 'Plex Server',
    group: 'CORE SETUP',
    state: r.plexReady ? 'done' : 'todo',
    metric: plexConnected ? `${plexName} · ${sectionsCnt} libs` : 'Not connected',
   },
   {
    title: 'Alerts & IRC',
    group: 'CORE SETUP',
    state: r.emailReady ? 'done' : 'todo',
    metric: r.emailReady
     ? `Email ready${r.ircReady ? ' · IRC live' : ''}${r.bridgeReady ? ' · Bridge' : ''}`
     : 'Email alerts needed',
   },
   {
    title: 'AI Assistant',
    group: 'AUTOMATION & SAFETY',
    state: r.aiReady ? 'done' : 'opt',
    metric: `${activeAiId} · ${r.aiReady ? 'ready' : 'optional'}`,
   },
   {
    title: 'Safety & Review',
    group: 'AUTOMATION & SAFETY',
    state: r.allReady && attentionCount === 0 ? 'done' : (r.allReady ? 'warn' : 'todo'),
    metric: `${r.coreDoneCount}/${r.coreTotalCount} core ready`,
   },
  ];

  const stepper = document.getElementById('onb-stepper');
  if (stepper) {
   const railNodes = [];
   let lastGroup = '';
   stepsMeta.forEach((s, idx) => {
    if (s.group !== lastGroup) {
     lastGroup = s.group;
     railNodes.push(el('div', { class: 'onb-rail-group', text: s.group }));
    }
    const dotChar = s.state === 'done' ? '✓' : (s.state === 'warn' ? '!' : String(idx + 1));
    railNodes.push(
     el('button', {
      class: 'onb-step-btn' + (onbState.step === idx ? ' active' : ''),
      type: 'button',
      role: 'tab',
      'aria-selected': String(onbState.step === idx),
      onclick: () => goToOnbStep(idx),
     },
      el('span', { class: `onb-step-dot ${s.state}`, text: dotChar }),
      el('span', { class: 'onb-step-copy' },
       el('span', { class: 'onb-step-title', text: s.title }),
       el('span', { class: 'onb-step-meta', text: s.metric })
      )
     )
    );
   });
   stepper.replaceChildren(...railNodes);
  }

  const body = document.getElementById('onb-body');
  if (!body) return;
  const children = [];
  const notice = renderOnbInlineNotice();
  if (notice) children.push(notice);

  if (onbState.step === 0) {
   // STEP 1: SECRETS VAULT
   const groupsOrder = ['Metadata', 'Trackers', 'Media Server', 'Security'];
   const grouped = new Map(groupsOrder.map(g => [g, []]));
   for (const card of vaultCards) {
    if (!grouped.has(card.group)) grouped.set(card.group, []);
    grouped.get(card.group).push(card);
   }
   const hiddenCount = vaultCards.length - visibleVaultCards.length;
   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'Secrets Vault' }),
      el('div', { class: 'onb-step-hero-sub', text: 'AES-256-GCM write-only credential store sealed in SQLite — never echoed back to browser, logs, or MCP.' })
     ),
     el('div', { class: 'flex', style: 'gap:8px;align-items:center;flex-wrap:wrap;' },
      pill(`${readyVaultCards}/${visibleVaultCards.length} Ready`, readyVaultCards > 0 ? 'ok' : 'warn'),
      hiddenCount > 0 ? pill(`${hiddenCount} hidden`, 'muted') : null,
      el('button', {
       class: 'btn sm',
       type: 'button',
       text: 'Passkey Extractor',
       onclick: () => window.openSecretsVault(true),
      })
     )
    )
   );
   for (const gName of grouped.keys()) {
    const groupCards = grouped.get(gName) || [];
    if (!groupCards.length) continue;
    children.push(renderVaultGroupSection(gName, groupCards, renderOnboardingWizard));
   }
  } else if (onbState.step === 1) {
   // STEP 2: METADATA & ARTWORK (Progressive Disclosure + Multi-Batch Auto Backfill)
   const sidecarPolicy = meta.sidecar_policy || 'read_only';
   const sidecarWrite = Boolean(meta.sidecar_write);
   const lockBlocked = Boolean(safety.lock_runtime_mutations && sidecarWrite);
   const tmdbEntry = vaultSecrets.find(s => s.key === 'media.tmdb_api_key') || {
    key: 'media.tmdb_api_key',
    label: 'TMDB v3 API Key',
    setup_hint: 'Create a free personal API Key in your TMDB account settings (Settings -> API).',
    verifies_live: true,
    configured: tmdbSet,
   };

   const copyTemplates = [
    { label: 'Application Name', value: 'Monarr' },
    { label: 'Application URL', value: 'http://localhost' },
    { label: 'Application Summary', value: 'Personal self-hosted home media library metadata and artwork catalog.' },
   ];
   const stageBadge = (num, done) => el('span', { class: 'tmdb-stage-badge', text: done ? '✓' : num });

   const pasteInput = el('input', {
    id: 'onb-tmdb-key-input',
    type: 'password',
    autocomplete: 'new-password',
    value: onbState.tmdbDraft || '',
    placeholder: 'Paste 32-char API Key (v3 auth) or Read Access Token (eyJ...)',
   });
   const formatHintBadge = el('span', { class: 'small muted', text: 'Accepts either v3 API Key or v4 Read Access Token (auto-detected).' });
   const syncTmdbHint = (val) => {
    const cls = classifyTmdbCredential(val);
    if (!cls) {
     formatHintBadge.className = 'small muted';
     formatHintBadge.textContent = 'Accepts either v3 API Key or v4 Read Access Token (auto-detected).';
    } else {
     formatHintBadge.className = cls.ok ? 'pill ok' : 'pill warn';
     formatHintBadge.textContent = cls.label;
    }
   };
   if (onbState.tmdbDraft) syncTmdbHint(onbState.tmdbDraft);
   pasteInput.addEventListener('input', () => {
    onbState.tmdbDraft = pasteInput.value;
    syncTmdbHint(pasteInput.value);
   });

   const submitInlineTmdb = async () => {
    const raw = (pasteInput.value || onbState.tmdbDraft || '').trim();
    pasteInput.value = '';
    onbState.tmdbDraft = '';
    if (!raw) {
     onbState.inlineNotice = { kind: 'err', text: 'Paste your TMDB API Key or Read Access Token first.' };
     renderOnboardingWizard();
     return;
    }
    onbState.tmdbSaving = true;
    renderOnboardingWizard();
    try {
     const res = await apiJson('/api/v1/secrets/media.tmdb_api_key', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ value: raw, label: 'TMDB v3 API Key', verify: true }),
     });
     onbState.tmdbVerifyStatus = res.verify_result || null;
     await fetchOnboardingStatus(true).catch(() => {});
     await loadConfig().catch(() => {});
     if (res.verify_result && res.verify_result.ok) {
      onbState.tmdbShowRotate = false;
      onbState.inlineNotice = { kind: 'ok', text: `TMDB key encrypted in Vault (${res.hint || 'set'}) and verified live: ${res.verify_result.message || 'OK'}` };
     } else if (res.verify_result && !res.verify_result.ok) {
      onbState.inlineNotice = { kind: 'err', text: `Saved to Vault (${res.hint || 'set'}), but TMDB rejected live check: ${res.verify_result.error || 'unknown error'}` };
     } else {
      onbState.tmdbShowRotate = false;
      onbState.inlineNotice = { kind: 'ok', text: `TMDB key saved to encrypted Vault (${res.hint || 'set'}).` };
     }
    } catch (e) {
     onbState.inlineNotice = { kind: 'err', text: `Failed to save TMDB key: ${e.message}` };
    } finally {
     onbState.tmdbSaving = false;
    }
    renderOnboardingWizard();
   };

   const stageBContent = el('div', { class: 'view-stack', style: 'gap:8px;' },
    el('div', { class: 'small muted', text: 'On the TMDB API page click Create -> Developer -> Accept Terms, select Personal/Non-commercial use, and copy these answers:' }),
    el('div', { class: 'tmdb-copy-grid' }, ...copyTemplates.map(item =>
     el('div', { class: 'tmdb-copy-row' },
      el('div', { style: 'min-width:0;flex:1;' },
       el('span', { class: 'small soft', style: 'font-weight:700;margin-right:8px;', text: `${item.label}:` }),
       el('span', { class: 'small mono', text: item.value })
      ),
      el('button', {
       class: 'btn sm',
       type: 'button',
       text: 'Copy',
       onclick: () => copyWalkthroughText(item.value, item.label),
      })
     )
    ))
   );

   const tmdbCompactSummary = el('div', { class: 'onb-compact-ok' },
    el('div', { class: 'flex', style: 'gap:10px;align-items:center;flex-wrap:wrap;' },
     pill('✓ TMDB Connected', 'ok'),
     el('span', { class: 'small', text: `Sealed in Vault${tmdbEntry.hint ? ` (${tmdbEntry.hint})` : ''} · plaintext never echoed.` })
    ),
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
     el('button', {
      class: 'btn sm',
      type: 'button',
      disabled: onbState.busyAction === 'tmdb-verify',
      text: onbState.busyAction === 'tmdb-verify' ? 'Verifying…' : 'Verify Live',
      onclick: async () => {
       onbState.busyAction = 'tmdb-verify';
       renderOnboardingWizard();
       try {
        const res = await apiJson('/api/v1/secrets/media.tmdb_api_key/test', { method: 'POST' });
        onbState.inlineNotice = {
         kind: res.ok ? 'ok' : 'err',
         text: res.ok ? `TMDB key verified live: ${res.message || 'OK'}` : `TMDB verification failed: ${res.error || 'unknown error'}`,
        };
       } catch (e) {
        onbState.inlineNotice = { kind: 'err', text: `TMDB verification failed: ${e.message}` };
       } finally {
        onbState.busyAction = null;
       }
       renderOnboardingWizard();
      },
     }),
     el('button', {
      class: 'btn sm',
      type: 'button',
      text: 'Rotate Key',
      onclick: () => { onbState.tmdbShowRotate = true; renderOnboardingWizard(); },
     })
    )
   );

   const tmdbWalkthroughStages = el('div', { class: 'tmdb-walkthrough' },
    el('div', { class: 'tmdb-stage' + (tmdbSet ? ' done' : '') },
     el('div', { class: 'tmdb-stage-head' },
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
       stageBadge('1', tmdbSet),
       el('strong', { class: 'small', text: 'Sign in or create a free TMDB account' })
      ),
      pill(tmdbSet ? 'Done' : 'Step 1', tmdbSet ? 'ok' : 'info')
     ),
     el('div', { class: 'small muted', text: 'Free for personal home media servers with instant key issuance (no credit card or billing required).' }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      el('a', {
       class: 'btn sm primary',
       href: 'https://www.themoviedb.org/settings/api',
       target: '_blank',
       rel: 'noopener noreferrer',
       text: 'Open TMDB API Settings',
      }),
      el('a', {
       class: 'btn sm',
       href: 'https://www.themoviedb.org/signup',
       target: '_blank',
       rel: 'noopener noreferrer',
       text: 'Create Free TMDB Account',
      })
     )
    ),
    el('div', { class: 'tmdb-stage' + (tmdbSet ? ' done' : '') },
     el('div', { class: 'tmdb-stage-head' },
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
       stageBadge('2', tmdbSet),
       el('strong', { class: 'small', text: 'Request a Developer key (1-click copy answers)' })
      ),
      pill(tmdbSet ? 'Done' : 'Step 2', tmdbSet ? 'ok' : 'info')
     ),
     stageBContent
    ),
    el('div', { class: 'tmdb-stage' + (tmdbSet ? ' done' : '') },
     el('div', { class: 'tmdb-stage-head' },
      el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
       stageBadge('3', tmdbSet),
       el('strong', { class: 'small', text: 'Paste API Key (v3) or Read Access Token (v4) & Verify Live' })
      ),
      tmdbSet ? pill(`Configured ${tmdbEntry.hint || ''}`, 'ok') : pill('Write-Only AES-256-GCM', 'violet')
     ),
     el('div', { class: 'view-stack', style: 'gap:8px;' },
      el('div', { class: 'tmdb-inline-paste' },
       pasteInput,
       el('button', {
        class: 'btn sm primary',
        type: 'button',
        disabled: Boolean(onbState.tmdbSaving),
        text: onbState.tmdbSaving ? 'Verifying…' : 'Save to Vault & Verify Live',
        onclick: () => submitInlineTmdb(),
       }),
       tmdbSet ? el('button', {
        class: 'btn sm',
        type: 'button',
        text: 'Cancel',
        onclick: () => { onbState.tmdbShowRotate = false; renderOnboardingWizard(); },
       }) : null
      ),
      el('div', { class: 'flex', style: 'justify-content:space-between;gap:8px;flex-wrap:wrap;' },
       formatHintBadge,
       el('button', {
        class: 'btn sm',
        type: 'button',
        text: 'Open Vault Modal',
        onclick: () => window.openVaultModal(tmdbEntry),
       })
      )
     )
    )
   );

   const bf = onbState.backfill;
   const backfillLiveStrip = (bf.running || bf.batchesRun > 0 || bf.lastError)
    ? el('div', {
       class: 'onb-backfill-live' + (bf.lastError ? ' warn' : (!bf.running && coverageComplete ? ' done' : '')),
      },
       el('div', { class: 'small', text: bf.lastError
        ? bf.lastError
        : (bf.running
          ? `Running batch ${bf.batchesRun + 1}… ${bf.totalUpdated} updated across ${bf.totalProcessed} checked so far (${missingMax} remaining).`
          : (coverageComplete
            ? `✓ Backfill complete: ${bf.totalUpdated} updated across ${bf.batchesRun} batch(es). All library posters and fanart are hydrated.`
            : `Finished ${bf.batchesRun} batch(es): ${bf.totalUpdated} updated out of ${bf.totalProcessed} checked (${missingMax} still missing).`))
       }),
       bf.needsForceRetry && missingMax > 0 && !bf.running
        ? el('button', {
           class: 'btn sm primary',
           type: 'button',
           text: `Force Retry Skipped (${missingMax})`,
           onclick: () => runAutoArtworkBackfill(true),
          })
        : null
      )
    : null;

   const coverageCard = el('div', { class: 'onb-card' },
    el('div', { class: 'flex', style: 'justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap;' },
     el('div', {},
      el('strong', { text: 'Library Artwork Coverage' }),
      el('div', { class: 'small muted', text: 'Hydrates posters and fanart into Monarr’s internal artwork cache without modifying files on disk.' })
     ),
     coverageComplete
      ? pill('✓ 100% Hydrated', 'ok')
      : pill(`${missingMax.toLocaleString()} missing`, tmdbSet ? 'warn' : 'muted')
    ),
    el('div', { class: 'view-stack', style: 'gap:8px;' },
     el('div', { class: 'view-stack', style: 'gap:4px;' },
      el('div', { class: 'row' },
       el('span', { class: 'small soft', text: `Posters (${postersDone.toLocaleString()} / ${totalItems.toLocaleString()} · ${missingPosters.toLocaleString()} missing)` }),
       el('span', { class: 'small mono muted', text: `${posterPct}%` })
      ),
      el('div', { class: 'coverage-track' },
       el('div', { class: `coverage-fill ${posterPct >= 95 ? 'ok' : (posterPct >= 50 ? '' : 'warn')}`, style: `width:${posterPct}%;` })
      )
     ),
     el('div', { class: 'view-stack', style: 'gap:4px;' },
      el('div', { class: 'row' },
       el('span', { class: 'small soft', text: `Fanart / Backdrops (${fanartDone.toLocaleString()} / ${totalItems.toLocaleString()} · ${missingFanart.toLocaleString()} missing)` }),
       el('span', { class: 'small mono muted', text: `${fanartPct}%` })
      ),
      el('div', { class: 'coverage-track' },
       el('div', { class: `coverage-fill ${fanartPct >= 95 ? 'ok' : (fanartPct >= 50 ? '' : 'warn')}`, style: `width:${fanartPct}%;` })
      )
     ),
     missingExtIds > 0
      ? el('div', { class: 'small muted', text: `${missingExtIds.toLocaleString()} item(s) have unlinked external IDs — backfill will attempt title/year matching.` })
      : null,
     lockBlocked
      ? el('div', { class: 'tmdb-warn-box', text: 'Runtime mutations are locked while sidecar writes are enabled (media.artwork_sidecar_write = true). Set artwork_sidecar_write = false or unlock runtime mutations in monarr.toml to run backfill.' })
      : null,
     backfillLiveStrip,
     bf.needsForceRetry && missingMax > 0 && !bf.running
      ? el('div', { class: 'small muted', text: 'Items not updated by a normal pass may be waiting on the 24-hour retry cooldown from an earlier attempt before TMDB was ready. Use Force Retry Skipped to re-check them immediately.' })
      : null,
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
      bf.running
       ? el('button', {
          class: 'btn sm',
          type: 'button',
          disabled: bf.stopRequested,
          text: bf.stopRequested ? 'Stopping…' : 'Stop Backfill',
          onclick: () => { onbState.backfill.stopRequested = true; renderOnboardingWizard(); },
         })
       : el('button', {
          class: coverageComplete ? 'btn sm' : 'btn sm primary',
          type: 'button',
          disabled: !tmdbSet || lockBlocked,
          text: !tmdbSet
           ? 'Verify TMDB Key First'
           : (coverageComplete ? 'Re-check Missing' : `Backfill All Missing (${missingMax.toLocaleString()})`),
          onclick: () => runAutoArtworkBackfill(false),
         }),
      el('button', {
       class: 'btn sm',
       type: 'button',
       text: 'Browse Movies',
       onclick: () => { window.closeOnboardingWizard(); window.showTab('movies'); },
      }),
      el('button', {
       class: 'btn sm',
       type: 'button',
       text: 'Browse Series',
       onclick: () => { window.closeOnboardingWizard(); window.showTab('tv'); },
      })
     )
    )
   );

   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'Metadata & Artwork' }),
      el('div', { class: 'onb-step-hero-sub', text: 'Native TMDB metadata, release dates, posters, and fanart with zero Sonarr/Radarr dependency.' })
     ),
     el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' },
      pill(sidecarWrite ? 'Sidecars: Write Enabled' : 'Sidecars: Read-Only (Disk Untouched)', sidecarWrite ? 'warn' : 'info')
     )
    )
   );

   if (tmdbSet && !onbState.tmdbShowRotate) {
    children.push(tmdbCompactSummary, coverageCard);
   } else {
    children.push(tmdbWalkthroughStages, coverageCard);
   }
  } else if (onbState.step === 2) {
   // STEP 3: NATIVE INDEXERS
   const hasPreset = (id) => {
    if (id === 'ptp' && idxInfo.ptp_native) return true;
    if (id === 'btn' && idxInfo.btn_native) return true;
    return idxItems.some(ix => {
     const k = String(ix.kind || '').toLowerCase();
     const xid = String(ix.id || '').toLowerCase();
     const nm = String(ix.name || '').toLowerCase();
     if (id === 'btn') return k === 'btn_json_rpc' || xid.includes('btn') || nm.includes('broadcasthenet');
     if (id === 'ptp') return k === 'ptp' || xid.includes('ptp') || nm.includes('passthepopcorn');
     if (id === 'hdbits') return k === 'hdbits' || xid.includes('hdbits') || nm.includes('hdbits');
     if (id === 'bhd') return k === 'beyondhd' || k === 'bhd' || xid.includes('bhd') || nm.includes('beyondhd');
     return false;
    });
   };
   const quickPresets = [
    { id: 'ptp', label: 'PassThePopcorn (PTP)' },
    { id: 'btn', label: 'BroadcasTheNet (BTN)' },
    { id: 'hdbits', label: 'HDBits' },
    { id: 'bhd', label: 'BeyondHD' },
   ];

   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'Native Indexers' }),
      el('div', { class: 'onb-step-hero-sub', text: 'Direct tracker APIs and Torznab/Newznab feeds sealed with Vault credentials.' })
     ),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
      pill(`${enabledCount} Enabled`, enabledCount > 0 ? 'ok' : 'warn'),
      el('button', {
       class: 'btn sm',
       type: 'button',
       disabled: !idxItems.length || onbState.testingAllIndexers,
       text: onbState.testingAllIndexers ? 'Testing All…' : 'Test All',
       onclick: () => testAllOnboardingIndexers(idxItems),
      }),
      el('button', {
       class: 'btn sm primary',
       type: 'button',
       text: '+ Add Indexer',
       onclick: () => window.openAddIndexerModal(),
      })
     )
    ),
    el('div', { class: 'onb-card' },
     el('div', { class: 'flex', style: 'justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap;' },
      el('strong', { class: 'small', text: 'Popular Tracker Presets' }),
      el('span', { class: 'small muted', text: 'Configured trackers are marked ready; click any preset to add or update.' })
     ),
     el('div', { class: 'onb-quick-strip' }, ...quickPresets.map(p => {
      const done = hasPreset(p.id);
      return el('button', {
       type: 'button',
       class: 'onb-quick-chip' + (done ? ' configured' : ''),
       text: done ? `✓ ${p.label}` : `+ Add ${p.label}`,
       onclick: () => window.openAddIndexerModal(p.id),
      });
     }))
    ),
    el('div', { class: 'onb-card' },
     el('div', { class: 'flex', style: 'justify-content:space-between;align-items:center;gap:8px;' },
      el('strong', { text: `Configured Indexers (${idxItems.length})` }),
      nativeCount > 0 ? el('span', { class: 'small muted', text: `${nativeCount} native` }) : null
     ),
     idxItems.length
      ? el('div', { class: 'onb-idx-list' }, ...idxItems.map((ix) => {
         const testSt = onbState.indexerTests[ix.id];
         const enabled = ix.enabled !== false;
         const dotCls = testSt?.status === 'err' ? 'bad' : (!enabled ? 'warn' : 'ok');
         const isConfirming = onbState.confirmDeleteIndexerId === ix.id;
         const removable = isNativeIndexerSource(ix.source_app);
         const cleanMsg = formatIndexerTestMessage(testSt?.message || '');
         const msSuffix = testSt?.ms != null ? ` · ${testSt.ms}ms` : '';

         let statusNode;
         let feedbackNode = null;
         if (testSt?.status === 'testing') {
          statusNode = pill(testSt.message || 'Testing…', 'info');
         } else if (testSt?.status === 'ok') {
          if (cleanMsg.length <= 56) {
           statusNode = pill(`✓ ${cleanMsg || 'Healthy'}${msSuffix}`, 'ok');
           statusNode.title = cleanMsg || 'Healthy';
          } else {
           statusNode = pill(`✓ Healthy${msSuffix}`, 'ok');
           statusNode.title = cleanMsg;
           feedbackNode = el('div', { class: 'onb-idx-feedback ok' },
            el('div', { class: 'onb-idx-feedback-msg', text: cleanMsg })
           );
          }
         } else if (testSt?.status === 'err') {
          statusNode = pill(`✗ Failed${msSuffix}`, 'bad');
          statusNode.title = cleanMsg;
          const recovery = findIndexerRecoveryAction(ix, cleanMsg);
          feedbackNode = el('div', { class: 'onb-idx-feedback bad' },
           el('div', { class: 'onb-idx-feedback-msg', text: cleanMsg || 'Connection test failed.' }),
           recovery
            ? el('div', { class: 'onb-idx-feedback-actions' },
               el('button', {
                class: 'btn sm',
                type: 'button',
                text: recovery.label,
                onclick: () => recovery.run(),
               })
              )
            : null
          );
         } else {
          statusNode = pill(enabled ? 'Enabled' : 'Disabled', enabled ? 'ok' : 'muted');
         }

         return el('div', { class: 'onb-idx-row' + (testSt?.status === 'err' ? ' has-error' : '') },
          el('div', { class: 'onb-idx-head' },
           el('div', { class: 'onb-idx-main' },
            el('span', { class: `onb-status-dot ${dotCls}` }),
            el('div', { style: 'min-width:0;' },
             el('div', { class: 'small', style: 'font-weight:700;', text: ix.name || ix.id }),
             el('div', { class: 'small muted', text: `${formatIndexerProtocol(ix.kind)} · ${formatIndexerSource(ix.source_app)}` })
            )
           ),
           el('div', { class: 'onb-idx-right' },
            el('div', { class: 'onb-idx-status' }, statusNode),
            el('div', { class: 'onb-idx-actions' },
             isConfirming
              ? el('div', { class: 'flex', style: 'gap:6px;' },
                 el('button', {
                  class: 'btn sm danger',
                  type: 'button',
                  text: 'Confirm Remove',
                  onclick: async () => {
                   onbState.confirmDeleteIndexerId = null;
                   await window.deleteNativeIndexer(ix.id);
                  },
                 }),
                 el('button', {
                  class: 'btn sm',
                  type: 'button',
                  text: 'Cancel',
                  onclick: () => { onbState.confirmDeleteIndexerId = null; renderOnboardingWizard(); },
                 })
                )
              : el('div', { class: 'flex', style: 'gap:6px;' },
                 el('button', {
                  class: 'btn sm',
                  type: 'button',
                  disabled: testSt?.status === 'testing' || onbState.testingAllIndexers,
                  text: testSt?.status === 'testing' ? 'Testing…' : 'Test',
                  onclick: () => testSingleOnboardingIndexer(ix),
                 }),
                 removable
                  ? el('button', {
                     class: 'btn sm',
                     type: 'button',
                     text: 'Remove',
                     onclick: () => { onbState.confirmDeleteIndexerId = ix.id; renderOnboardingWizard(); },
                    })
                  : null
                )
            )
           )
          ),
          feedbackNode
         );
        }))
      : el('div', { class: 'small muted', text: 'No indexers configured yet. Click + Add Indexer or choose a tracker preset above.' })
    )
   );
  } else if (onbState.step === 3) {
   // STEP 4: PLEX SERVER
   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'Plex Media Server' }),
      el('div', { class: 'onb-step-hero-sub', text: 'Sign in with Plex PIN OAuth, sync library drift, proxy posters securely, and pause maintenance during streams.' })
     ),
     pill(plexConnected ? `Connected` : 'Not Connected', plexConnected ? 'ok' : 'warn')
    ),
    el('div', { class: 'onb-card' },
     el('div', { class: 'onb-kpi-grid' },
      el('div', { class: 'onb-kpi-tile' },
       el('span', { class: 'onb-kpi-label', text: 'Server' }),
       el('span', { class: 'onb-kpi-val', text: plexName })
      ),
      el('div', { class: 'onb-kpi-tile' },
       el('span', { class: 'onb-kpi-label', text: 'Library Sections' }),
       el('span', { class: 'onb-kpi-val', text: String(sectionsCnt) })
      ),
      el('div', { class: 'onb-kpi-tile' },
       el('span', { class: 'onb-kpi-label', text: 'Synced Items' }),
       el('span', { class: 'onb-kpi-val', text: Number(syncedItems).toLocaleString() })
      )
     ),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      plexConnected
       ? el('button', {
          class: 'btn sm primary',
          type: 'button',
          disabled: Boolean(onbState.plexSyncing),
          text: onbState.plexSyncing ? 'Syncing Plex Library…' : 'Sync Library Now',
          onclick: async () => {
           onbState.plexSyncing = true;
           renderOnboardingWizard();
           try {
            const rep = await apiJson('/api/v1/plex/sync', { method: 'POST' });
            await fetchOnboardingStatus().catch(() => {});
            onbState.inlineNotice = {
             kind: 'ok',
             text: `Plex sync complete: ${rep.items_synced ?? rep.synced ?? rep.matched ?? 'library'} synced.`,
            };
           } catch (e) {
            onbState.inlineNotice = { kind: 'err', text: `Plex sync failed: ${e.message}` };
           } finally {
            onbState.plexSyncing = false;
           }
           renderOnboardingWizard();
          },
         })
       : el('button', {
          class: 'btn sm primary',
          type: 'button',
          disabled: Boolean(onbState.plexPinBusy),
          text: onbState.plexPinBusy ? 'Requesting Plex PIN…' : (onbState.plexPinId ? 'Restart Plex PIN OAuth' : 'Connect Plex (PIN OAuth)'),
          onclick: async () => {
           stopOnbPlexPinPoll();
           onbState.plexPinBusy = true;
           onbState.plexPinServers = [];
           onbState.plexPinSelectedUrl = '';
           renderOnboardingWizard();
           try {
            const pin = await apiJson('/api/v1/plex/auth/pin', { method: 'POST' });
            onbState.plexPinId = pin.id;
            onbState.plexPinCode = pin.code || '';
            onbState.plexPinAuthUrl = pin.auth_url || '';
            onbState.plexPinBusy = false;
            if (pin.auth_url) window.open(pin.auth_url, '_blank', 'noopener');
            onbState.inlineNotice = { kind: 'ok', text: `Enter PIN ${pin.code} on plex.tv/link — waiting for confirmation every 2s…` };
            onbState.plexPinTimer = setInterval(async () => {
             if (!onbState.plexPinId) { stopOnbPlexPinPoll(); return; }
             try {
              const chk = await apiJson(`/api/v1/plex/auth/pin/${onbState.plexPinId}`);
              if (chk && chk.authenticated) {
               stopOnbPlexPinPoll();
               const servers = Array.isArray(chk.servers) ? chk.servers : [];
               onbState.plexPinServers = servers;
               const firstUrl = servers[0] && (servers[0].recommended_url || (servers[0].connections && servers[0].connections[0] && servers[0].connections[0].uri)) || '';
               onbState.plexPinSelectedUrl = firstUrl;
               if (servers.length <= 1) {
                const applyQ = firstUrl ? `?apply=true&server_url=${encodeURIComponent(firstUrl)}` : '?apply=true';
                await apiJson(`/api/v1/plex/auth/pin/${onbState.plexPinId}${applyQ}`);
                onbState.plexPinId = null;
                onbState.plexPinCode = '';
                onbState.plexPinAuthUrl = '';
                onbState.plexPinServers = [];
                await fetchOnboardingStatus(true).catch(() => {});
                onbState.inlineNotice = { kind: 'ok', text: `Plex connected${servers[0] && servers[0].name ? ` (${servers[0].name})` : ''}!` };
                toast('Plex signed in & connected', 'ok');
               } else {
                onbState.inlineNotice = { kind: 'ok', text: 'Plex authorized! Choose your Plex Media Server below and click Apply.' };
               }
               renderOnboardingWizard();
              }
             } catch (_) {}
            }, 2000);
           } catch (e) {
            onbState.plexPinBusy = false;
            onbState.inlineNotice = { kind: 'err', text: `Plex PIN request failed: ${e.message}` };
           }
           renderOnboardingWizard();
          },
         }),
      plexConnected
       ? el('button', {
          class: 'btn sm',
          type: 'button',
          text: 'Open Plex Settings',
          onclick: () => {
           window.closeOnboardingWizard();
           window.showTab('plex');
          },
         })
       : null
     ),
     (onbState.plexPinId && (!Array.isArray(onbState.plexPinServers) || onbState.plexPinServers.length === 0))
      ? el('div', { class: 'subbox', style: 'margin-top:10px;' },
         el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;align-items:center;' },
          el('div', {},
           el('strong', { class: 'mono', text: `Plex PIN: ${onbState.plexPinCode}` }),
           el('div', { class: 'small muted', text: 'Approve access at plex.tv/link in the opened tab. Polling every 2s…' })
          ),
          el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
           pill('Waiting for approval…', 'info'),
           onbState.plexPinAuthUrl ? el('a', { class: 'btn sm', href: onbState.plexPinAuthUrl, target: '_blank', rel: 'noopener', text: 'Open plex.tv/link' }) : null,
           el('button', {
            class: 'btn sm',
            type: 'button',
            text: 'Cancel',
            onclick: () => {
             stopOnbPlexPinPoll();
             onbState.plexPinId = null;
             onbState.plexPinCode = '';
             onbState.plexPinAuthUrl = '';
             renderOnboardingWizard();
            },
           })
          )
         )
        )
      : null,
     (onbState.plexPinId && Array.isArray(onbState.plexPinServers) && onbState.plexPinServers.length > 0)
      ? (() => {
         const formatSrv = (srv) => {
          const url = srv.recommended_url || (srv.connections && srv.connections[0] && srv.connections[0].uri) || '';
          let host = '';
          try { if (url) host = new URL(url).host; } catch (_) {}
          const label = srv.name && !isMachineIdLike(srv.name) ? srv.name : (host || 'Plex Media Server');
          return host && label !== host ? `${label} (${host})` : label;
         };
         const sel = el('select', {
          style: 'flex:1;min-width:220px;',
          onchange: (e) => { onbState.plexPinSelectedUrl = e.target.value; },
         }, ...onbState.plexPinServers.map(srv => {
          const url = srv.recommended_url || (srv.connections && srv.connections[0] && srv.connections[0].uri) || '';
          return el('option', { value: url, selected: url === onbState.plexPinSelectedUrl, text: formatSrv(srv) });
         }));
         return el('div', { class: 'subbox', style: 'margin-top:10px;' },
          el('div', { class: 'small', style: 'font-weight:700;margin-bottom:6px;', text: 'Select Plex Media Server' }),
          el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
           sel,
           el('button', {
            class: 'btn sm primary',
            type: 'button',
            text: 'Apply Server & Connect',
            onclick: async () => {
             const url = sel.value || onbState.plexPinSelectedUrl;
             try {
              const applyQ = url ? `?apply=true&server_url=${encodeURIComponent(url)}` : '?apply=true';
              await apiJson(`/api/v1/plex/auth/pin/${onbState.plexPinId}${applyQ}`);
              onbState.plexPinId = null;
              onbState.plexPinCode = '';
              onbState.plexPinAuthUrl = '';
              onbState.plexPinServers = [];
              await fetchOnboardingStatus(true).catch(() => {});
              onbState.inlineNotice = { kind: 'ok', text: 'Plex server connected and saved.' };
              toast('Plex server connected', 'ok');
             } catch (e) {
              onbState.inlineNotice = { kind: 'err', text: `Failed to apply Plex server: ${e.message}` };
             }
             renderOnboardingWizard();
            },
           })
          )
         );
        })()
      : null
    )
   );
  } else if (onbState.step === 4) {
   // STEP 5: ALERTS & IRC (3 SUBTABS: EMAIL / LISTEN-ONLY IRC / TWO-WAY IRC@)
   const sub = ['email', 'irc', 'bridge'].includes(onbState.alertSubtab) ? onbState.alertSubtab : 'email';
   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'Alerts & Tracker IRC' }),
      el('div', { class: 'onb-step-hero-sub', text: 'Configure system Email Alerts (monarr@), Listen-Only IRC Radar, and Two-Way IRC Email Bridge (irc@).' })
     ),
     pill(r.emailReady ? 'Email Ready' : 'Setup Needed', r.emailReady ? 'ok' : 'warn')
    ),
    el('div', { class: 'onb-subtabs', role: 'tablist' },
     el('button', {
      type: 'button',
      class: 'onb-subtab' + (sub === 'email' ? ' active' : ''),
      onclick: () => { onbState.alertSubtab = 'email'; renderOnboardingWizard(); },
     }, el('span', { text: 'Email Alerts (monarr@)' }), pill(r.emailReady ? 'Ready' : 'Setup', r.emailReady ? 'ok' : 'muted')),
     el('button', {
      type: 'button',
      class: 'onb-subtab' + (sub === 'irc' ? ' active' : ''),
      onclick: () => { onbState.alertSubtab = 'irc'; renderOnboardingWizard(); },
     }, el('span', { text: 'Listen-Only IRC' }), pill(r.ircReady ? 'Live' : 'Optional', r.ircReady ? 'ok' : 'muted')),
     el('button', {
      type: 'button',
      class: 'onb-subtab' + (sub === 'bridge' ? ' active' : ''),
      onclick: () => { onbState.alertSubtab = 'bridge'; renderOnboardingWizard(); },
     }, el('span', { text: 'Two-Way irc@ Bridge' }), pill(r.bridgeReady ? 'Active' : 'Optional', r.bridgeReady ? 'ok' : 'muted'))
    )
   );
   if (sub === 'email') {
    // EMAIL ALERTS SUBTAB
    const ed = onbState.emailDraft || (onbState.emailDraft = {});
    const bindEmailDraft = (node, key) => {
     node.addEventListener('input', () => { ed[key] = node.value; });
     return node;
    };
    const domainInp = bindEmailDraft(el('input', { id: 'onb-em-domain', type: 'text', value: ed.domain ?? (emailCfg.muddlemail_domain || ''), placeholder: 'example.com' }), 'domain');
    const localInp = bindEmailDraft(el('input', { id: 'onb-em-local', type: 'text', value: ed.local ?? (emailCfg.address || 'monarr@example.com').split('@')[0], placeholder: 'monarr' }), 'local');
    const notifyInp = bindEmailDraft(el('input', { id: 'onb-em-notify', type: 'email', value: ed.notify ?? ((emailCfg.notify_to || [])[0] || ''), placeholder: 'you@gmail.com' }), 'notify');
    const tokenInp = bindEmailDraft(el('input', {
     id: 'onb-em-token',
     type: 'password',
     autocomplete: 'new-password',
     value: ed.token ?? '',
     placeholder: emailCfg.has_muddlemail_provision_token ? 'Saved (leave blank to keep existing)' : 'Enter MuddleMail provision token (optional)',
    }), 'token');
    const imapHostInp = bindEmailDraft(el('input', { id: 'onb-em-imaphost', type: 'text', value: ed.imapHost ?? (emailCfg.imap_host || 'mail.muddlemail.com') }), 'imapHost');
    const smtpHostInp = bindEmailDraft(el('input', { id: 'onb-em-smtphost', type: 'text', value: ed.smtpHost ?? (emailCfg.smtp_host || 'mail.muddlemail.com') }), 'smtpHost');
    const addrInp = bindEmailDraft(el('input', { id: 'onb-em-addr', type: 'email', value: ed.addr ?? (emailCfg.address || '') }), 'addr');
    const passInp = bindEmailDraft(el('input', {
     id: 'onb-em-pass',
     type: 'password',
     autocomplete: 'new-password',
     value: ed.password ?? '',
     placeholder: emailCfg.has_password ? 'Saved (leave blank to keep existing)' : 'Enter mailbox password',
    }), 'password');
    const evtNotifyChk = el('input', {
     id: 'onb-em-notify-events',
     type: 'checkbox',
     checked: emailCfg.notify_on_events !== false,
     onchange: async () => {
      const enabled = Boolean(evtNotifyChk.checked);
      evtNotifyChk.disabled = true;
      try {
       await apiJson('/api/v1/email/config', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ notify_on_events: enabled }),
       });
       await fetchOnboardingStatus();
       onbState.inlineNotice = {
        kind: 'ok',
        text: enabled
         ? 'Automatic event alert emails enabled (imports, degraded indexers, blocklists, Guardian).'
         : 'Automatic event alert emails paused. Two-way IRC bridge (irc@) remains controlled separately.',
       };
      } catch (e) {
       evtNotifyChk.checked = !enabled;
       onbState.inlineNotice = { kind: 'err', text: `Failed updating event alert toggle: ${e.message}` };
      } finally {
       evtNotifyChk.disabled = false;
      }
      renderOnboardingWizard();
     },
    });

    children.push(
     el('div', { class: 'onb-card' },
      el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;' },
       el('div', {},
        el('strong', { text: 'System Alert Mailbox (monarr@)' }),
        el('div', { class: 'small muted', text: 'Sends episode imports, degraded indexers, and blocklist alerts straight to your inbox.' })
       ),
       pill(readiness.email_ready ? `Active: ${emailCfg.address}` : 'Not Configured', readiness.email_ready ? 'ok' : 'warn')
      ),
      el('div', { class: 'view-stack', style: 'gap:3px;margin:4px 0;' },
       el('label', { class: 'check-label' },
        evtNotifyChk,
        el('span', { text: 'Send automatic event alert emails (imports, degraded indexers, blocklists, Guardian)' })
       ),
       el('div', { class: 'small muted', text: 'Turning this off stops media import & alert emails from monarr@ without affecting the two-way IRC email bridge (irc@).' })
      ),
      el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
       el('button', {
        class: 'btn sm',
        type: 'button',
        disabled: onbState.busyAction === 'email-test',
        text: onbState.busyAction === 'email-test' ? 'Testing Login…' : 'Test IMAP/SMTP Login',
        onclick: async () => {
         onbState.busyAction = 'email-test';
         renderOnboardingWizard();
         try {
          const res = await apiJson('/api/v1/email/test', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
          onbState.inlineNotice = { kind: 'ok', text: `Mailbox verified (${res.protocol || 'imap'} · ${res.inbox_messages ?? 0} messages in inbox).` };
         } catch (e) {
          onbState.inlineNotice = { kind: 'err', text: `Test failed: ${e.message}` };
         } finally {
          onbState.busyAction = null;
         }
         renderOnboardingWizard();
        },
       }),
       el('button', {
        class: 'btn sm primary',
        type: 'button',
        disabled: onbState.busyAction === 'email-send',
        text: onbState.busyAction === 'email-send' ? 'Sending…' : 'Send Test Email',
        onclick: async () => {
         onbState.busyAction = 'email-send';
         renderOnboardingWizard();
         try {
          const to = notifyInp.value.trim();
          const payload = {
           to: to ? [to] : undefined,
           subject: '[Monarr] Onboarding Test Email',
           body: 'Your Monarr notification email is working cleanly.',
          };
          await apiJson('/api/v1/email/send', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(payload) });
          onbState.inlineNotice = { kind: 'ok', text: `Test email sent cleanly to ${to || 'configured recipient'}.` };
         } catch (e) {
          onbState.inlineNotice = { kind: 'err', text: `Send failed: ${e.message}` };
         } finally {
          onbState.busyAction = null;
         }
         renderOnboardingWizard();
        },
       })
      )
     ),
     el('div', { class: 'onb-card' },
      el('strong', { text: 'Quick Setup via MuddleMail (Recommended)' }),
      el('div', { class: 'yt-oauth-grid' },
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Your Email Domain' }), domainInp),
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Mailbox Localpart' }), localInp),
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Deliver Alerts To (Gmail/etc.)' }), notifyInp),
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'MuddleMail Provision Token' }), tokenInp)
      ),
      el('div', { class: 'flex', style: 'gap:8px;' },
       el('button', {
        class: 'btn sm primary',
        type: 'button',
        disabled: onbState.busyAction === 'email-provision',
        text: onbState.busyAction === 'email-provision' ? 'Provisioning…' : 'Provision Mailbox with MuddleMail',
        onclick: async () => {
         const dom = domainInp.value.trim();
         if (!dom) {
          onbState.inlineNotice = { kind: 'err', text: 'Enter your email domain (e.g. example.com) before provisioning MuddleMail.' };
          renderOnboardingWizard();
          return;
         }
         onbState.busyAction = 'email-provision';
         renderOnboardingWizard();
         try {
          const rawProvTok = tokenInp.value.trim();
          const provPayload = {
           domain: dom,
           address: `${localInp.value.trim() || 'monarr'}@${dom}`,
           notify_to: notifyInp.value.trim() ? [notifyInp.value.trim()] : [],
          };
          if (rawProvTok && rawProvTok !== '[REDACTED]') {
           provPayload.muddlemail_provision_token = rawProvTok;
          }
          await apiJson('/api/v1/email/provision', {
           method: 'POST',
           headers: { 'Content-Type': 'application/json' },
           body: JSON.stringify(provPayload),
          });
          onbState.emailDraft = {};
          await fetchOnboardingStatus(true);
          onbState.inlineNotice = { kind: 'ok', text: 'Provisioned MuddleMail mailbox and saved encrypted settings.' };
         } catch (e) {
          onbState.inlineNotice = { kind: 'err', text: e.message };
         } finally {
          onbState.busyAction = null;
         }
         renderOnboardingWizard();
        },
       })
      ),
      el('details', {},
       el('summary', { class: 'small soft', style: 'cursor:pointer;', text: 'Advanced: Manual IMAP & SMTP Settings' }),
       el('div', { class: 'yt-oauth-grid', style: 'margin-top:10px;' },
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Sender Address' }), addrInp),
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Mailbox Password' }), passInp),
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'IMAP Host' }), imapHostInp),
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'SMTP Host' }), smtpHostInp)
       ),
       el('div', { class: 'flex', style: 'margin-top:10px;' },
        el('button', {
         class: 'btn sm',
         type: 'button',
         disabled: onbState.busyAction === 'email-manual',
         text: onbState.busyAction === 'email-manual' ? 'Saving…' : 'Save Manual Email Config',
         onclick: async () => {
          onbState.busyAction = 'email-manual';
          renderOnboardingWizard();
          try {
           const manualPayload = {
            enabled: true,
            mode: 'imap_pop',
            address: addrInp.value.trim(),
            username: addrInp.value.trim(),
            imap_host: imapHostInp.value.trim(),
            smtp_host: smtpHostInp.value.trim(),
            notify_to: notifyInp.value.trim() ? [notifyInp.value.trim()] : [],
           };
           const nextEmailPass = passInp.value.trim();
           if (nextEmailPass && nextEmailPass !== '[REDACTED]') {
            manualPayload.password = nextEmailPass;
           }
           await apiJson('/api/v1/email/config', {
            method: 'PUT',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(manualPayload),
           });
           onbState.emailDraft = {};
           await fetchOnboardingStatus(true);
           onbState.inlineNotice = { kind: 'ok', text: 'Saved manual email configuration.' };
          } catch (e) {
           onbState.inlineNotice = { kind: 'err', text: e.message };
          } finally {
           onbState.busyAction = null;
          }
          renderOnboardingWizard();
         },
        })
       )
      )
     )
    );
   } else if (sub === 'irc') {
    // TRACKER IRC (LISTEN-ONLY)
    const presets = [
     { id: 'btn', title: 'BTN (BroadcasTheNet)', desc: 'irc.broadcasthe.net:6697 TLS · Barney 4-line parser · #BTN-Announce & #BTN', ch: '#BTN-Announce, #BTN', bot: 'Barney' },
     { id: 'ptp', title: 'PTP (PassThePopcorn)', desc: 'irc.passthepopcorn.me:7000 TLS · #ptp-announce', ch: '#ptp-announce', bot: 'Hummingbird' },
     { id: 'custom', title: 'Custom Tracker', desc: 'Any private tracker IRC announce channel with TLS + NickServ', ch: '#announce', bot: 'AnnounceBot' },
    ];
    const activePreset = presets.find(p => p.id === onbState.trackerPreset) || presets[0];
    const firstNet = ircNets[0] || {};
    if (!onbState.ircNick && firstNet.nick) onbState.ircNick = firstNet.nick;
    const cgParsed = parseCableGuyPaste(onbState.cableGuyRaw);
    const effectiveNick = (cgParsed && cgParsed.username) || onbState.ircNick || firstNet.nick || 'your_nick';
    const chansList = onbState.trackerPreset === 'btn'
     ? (onbState.ircIdleBtn ? ['#BTN-Announce', '#BTN'] : ['#BTN-Announce'])
     : activePreset.ch.split(',').map(s => s.trim()).filter(Boolean);

    const tomlSnippet = [
     '[modules]',
     'racer = true',
     '',
     '[racer]',
     'listen_only = true',
     '',
     '[[racer.irc_networks]]',
     `name = "${onbState.trackerPreset}"`,
     `tracker_preset = "${onbState.trackerPreset}"`,
     `server = "${onbState.trackerPreset === 'ptp' ? 'irc.passthepopcorn.me' : (onbState.trackerPreset === 'btn' ? 'irc.broadcasthe.net' : 'irc.example.net')}"`,
     `port = ${onbState.trackerPreset === 'ptp' ? 7000 : 6697}`,
     'use_tls = true',
     `nick = "${effectiveNick}"`,
     'nickserv_password = "YOUR_NICKSERV_PASSWORD"',
     `channels = [${chansList.map(c => `"${c}"`).join(', ')}]`,
     `announce_bot = "${activePreset.bot}"`,
     'reconnect_delay_secs = 60',
     'max_reconnect_delay_secs = 600',
    ].join('\n');

    children.push(
     el('div', { class: 'onb-card' },
      el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;' },
       el('div', {},
        el('strong', { text: 'Private Tracker IRC (Listen-Only Release Radar)' }),
        el('div', { class: 'small muted', text: 'Measures exact release timing for adaptive RSS windows while sending zero spam or unsolicited grabs.' })
       ),
       el('div', { class: 'flex', style: 'gap:6px;align-items:center;flex-wrap:wrap;' },
        pill(readiness.irc_ready ? `Connected (${ircNets.filter(n => n.connected).length} net)` : 'Not Connected', readiness.irc_ready ? 'ok' : 'warn'),
        onbState.ircStatusNote ? pill(onbState.ircStatusNote, 'info') : null,
        el('button', {
         class: 'btn sm',
         type: 'button',
         disabled: Boolean(onbState.ircReloadBusy),
         text: onbState.ircReloadBusy ? 'Reloading…' : 'Reload IRC Status',
         onclick: async () => {
          onbState.ircReloadBusy = true;
          renderOnboardingWizard();
          try {
           await fetchOnboardingStatus(true);
           const ts = new Date().toLocaleTimeString();
           onbState.ircStatusNote = `Reloaded ${ts}`;
           onbState.inlineNotice = { kind: 'ok', text: `Reloaded IRC & bridge status (${ts}).` };
           toast('IRC configuration & connection status reloaded', 'ok');
          } catch (e) {
           onbState.inlineNotice = { kind: 'err', text: `IRC reload failed: ${e.message}` };
           toast(`IRC reload failed: ${e.message}`, 'err');
          } finally {
           onbState.ircReloadBusy = false;
          }
          renderOnboardingWizard();
         },
        })
       )
      ),
      ircNets.length > 0
       ? el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' }, ...ircNets.map(n => {
          const netLabel = n.name || (n.tracker_preset ? String(n.tracker_preset).toUpperCase() : '') || n.server || 'irc';
          const chans = (n.joined_channels && n.joined_channels.length ? n.joined_channels : (n.configured_channels || [])).join(', ') || 'none';
          return pill(`${netLabel}: ${n.connected ? 'LIVE' : 'offline'} · channels: ${chans} · seen: ${n.announces_seen || 0}`, n.connected ? 'ok' : 'warn');
         }))
       : el('div', { class: 'small muted', text: 'No IRC networks active in monarr.toml yet.' })
     ),
     el('div', { class: 'onb-card' },
      el('strong', { text: 'Choose Tracker Preset' }),
      el('div', { class: 'onb-preset-grid' }, ...presets.map(p =>
       el('button', {
        class: 'onb-preset-btn' + (onbState.trackerPreset === p.id ? ' active' : ''),
        type: 'button',
        onclick: () => { onbState.trackerPreset = p.id; renderOnboardingWizard(); },
       },
        el('div', { class: 'small', style: 'font-weight:700;', text: p.title }),
        el('div', { class: 'small muted', style: 'margin-top:3px;', text: p.desc })
       )
      )),
      onbState.trackerPreset === 'btn' ? el('div', { class: 'view-stack', style: 'gap:8px;margin-top:4px;' },
       el('label', { class: 'small soft', text: 'Optional: Paste your BTN Profile CableGuy line to auto-fill nick (never stored/re-sent on reconnects):' }),
       el('input', {
        type: 'password',
        value: onbState.cableGuyRaw,
        placeholder: '/msg CableGuy IDENTIFY your_username your_irc_key',
        oninput: (e) => { onbState.cableGuyRaw = e.target.value; },
        onblur: () => renderOnboardingWizard(),
       }),
       cgParsed ? el('div', { class: 'hint-box', text: `Detected BTN user '${cgParsed.username}' (key ${cgParsed.keyMasked} masked). BTN rule: run CableGuy IDENTIFY once during onboarding, then use NickServ IDENTIFY only.` }) : null,
       el('label', { class: 'check-label' },
        el('input', {
         type: 'checkbox',
         checked: onbState.ircIdleBtn,
         onchange: (e) => { onbState.ircIdleBtn = e.target.checked; renderOnboardingWizard(); },
        }),
        el('span', { text: 'Silently idle in #BTN for passive IRC bonus (zero channel messages sent unless you reply via email)' })
       )
      ) : el('div', { class: 'view-stack', style: 'gap:4px;' },
       el('label', { class: 'small soft', text: 'IRC Nick' }),
       el('input', { type: 'text', value: effectiveNick, oninput: (e) => { onbState.ircNick = e.target.value; } })
      ),
      el('div', { class: 'hint-box', text: 'Checklist: In BTN Edit Profile -> IRC, make sure #BTN and #BTN-Announce are checked so NickServ auto-permits entry.' }),
      el('div', { class: 'onb-code-copy' },
       el('pre', { style: 'margin:0;white-space:pre-wrap;flex:1;', text: tomlSnippet }),
       el('button', { class: 'btn sm', type: 'button', text: 'Copy TOML', onclick: () => copyTextWithToast(tomlSnippet, 'monarr.toml IRC block') })
      )
     )
    );
   } else {
    // TWO-WAY IRC EMAIL BRIDGE (irc@)
    const bd = onbState.bridgeDraft || (onbState.bridgeDraft = {});
    const bindBridgeDraft = (node, key, isCheck = false) => {
     node.addEventListener(isCheck ? 'change' : 'input', () => { bd[key] = isCheck ? Boolean(node.checked) : node.value; });
     return node;
    };
    const domainInp = bindBridgeDraft(el('input', { type: 'text', value: bd.domain ?? (emailCfg.muddlemail_domain || ''), placeholder: 'example.com' }), 'domain');
    const localInp = bindBridgeDraft(el('input', { type: 'text', value: bd.local ?? (bridgeCfg.bridge_address || 'irc@example.com').split('@')[0], placeholder: 'irc' }), 'local');
    const replySendersInp = bindBridgeDraft(el('input', { type: 'text', value: bd.replySenders ?? (bridgeCfg.allowed_reply_senders || emailCfg.notify_to || []).join(', '), placeholder: 'you@gmail.com' }), 'replySenders');
    const blockedInp = bindBridgeDraft(el('input', { type: 'text', value: bd.blocked ?? (bridgeCfg.blocked_outbound_channels || ['#BTN-Announce']).join(', '), placeholder: '#BTN-Announce' }), 'blocked');
    const dkimChk = bindBridgeDraft(el('input', { type: 'checkbox', checked: bd.dkim ?? (bridgeCfg.require_dkim_or_spf_pass !== false) }), 'dkim', true);
    const agyChk = bindBridgeDraft(el('input', { type: 'checkbox', checked: bd.agy ?? (bridgeCfg.summarize_with_assistant !== false) }), 'agy', true);
    const advAddr = bindBridgeDraft(el('input', { type: 'email', value: bd.advAddr ?? (bridgeCfg.bridge_address || '') }), 'advAddr');
    const advPass = bindBridgeDraft(el('input', {
     type: 'password',
     autocomplete: 'new-password',
     value: bd.password ?? '',
     placeholder: bridgeCfg.has_password ? 'Saved (leave blank to keep existing)' : 'Enter bridge mailbox password',
    }), 'password');
    const advImap = bindBridgeDraft(el('input', { type: 'text', value: bd.advImap ?? (bridgeCfg.imap_host || 'mail.muddlemail.com') }), 'advImap');
    const advSmtp = bindBridgeDraft(el('input', { type: 'text', value: bd.advSmtp ?? (bridgeCfg.smtp_host || 'mail.muddlemail.com') }), 'advSmtp');

    children.push(
     el('div', { class: 'onb-card' },
      el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;' },
       el('div', {},
        el('strong', { text: 'Two-Way IRC Email Bridge (irc@)' }),
        el('div', { class: 'small muted', text: 'Never open an IRC client: get alerted with 50-line AI context and just hit Reply in Gmail.' })
       ),
       pill(readiness.irc_bridge_ready ? `Active: ${bridgeCfg.bridge_address}` : 'Not Configured', readiness.irc_bridge_ready ? 'ok' : 'warn')
      ),
      el('div', { class: 'onb-flow' },
       el('div', { class: 'onb-flow-step' }, el('strong', { class: 'small', text: '1. Mention / DM arrives' }), el('div', { class: 'small muted', text: 'Captures triggering line + previous 50 chat lines.' })),
       el('div', { class: 'onb-flow-step' }, el('strong', { class: 'small', text: '2. Briefing emailed' }), el('div', { class: 'small muted', text: 'AI writes a 2–4 sentence summary from irc@.' })),
       el('div', { class: 'onb-flow-step' }, el('strong', { class: 'small', text: '3. Hit Reply in Gmail' }), el('div', { class: 'small muted', text: 'Monarr verifies DKIM, strips quotes, and posts back.' }))
      ),
      bridgeTel.last_poll_at ? el('div', { class: 'small muted', text: `Last IMAP poll: ${bridgeTel.last_poll_at} · Relayed: ${bridgeTel.replies_relayed || 0} · Rejected: ${bridgeTel.replies_rejected || 0}${bridgeTel.last_error ? ' · Error: ' + bridgeTel.last_error : ''}` }) : null
     ),
     el('div', { class: 'onb-card' },
      el('strong', { text: 'Configure & Provision Bridge Mailbox' }),
      el('div', { class: 'yt-oauth-grid' },
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Bridge Domain' }), domainInp),
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Mailbox Localpart' }), localInp),
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Authorized Reply Senders (comma-sep)' }), replySendersInp),
       el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Write-Blocked Channels' }), blockedInp)
      ),
      el('div', { class: 'flex', style: 'gap:16px;flex-wrap:wrap;' },
       el('label', { class: 'check-label' }, dkimChk, el('span', { text: 'Require DKIM/SPF pass on inbound email replies (anti-spoof lock)' })),
       el('label', { class: 'check-label' }, agyChk, el('span', { text: 'Summarize previous 50 lines with AI before sending' }))
      ),
      el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
       el('button', {
        class: 'btn sm primary',
        type: 'button',
        disabled: onbState.busyAction === 'bridge-provision',
        text: onbState.busyAction === 'bridge-provision' ? 'Provisioning…' : '1-Click Provision irc@ via MuddleMail',
        onclick: async () => {
         const dom = domainInp.value.trim();
         if (!dom) {
          onbState.inlineNotice = { kind: 'err', text: 'Enter your Bridge Domain (e.g. example.com) before provisioning irc@ via MuddleMail.' };
          renderOnboardingWizard();
          return;
         }
         onbState.busyAction = 'bridge-provision';
         renderOnboardingWizard();
         try {
          const senders = replySendersInp.value.split(',').map(s => s.trim()).filter(Boolean);
          const res = await apiJson('/api/v1/onboarding/irc-bridge/provision', {
           method: 'POST',
           headers: { 'Content-Type': 'application/json' },
           body: JSON.stringify({
            domain: dom,
            localpart: localInp.value.trim() || 'irc',
            notify_to: senders,
            allowed_reply_senders: senders,
           }),
          });
          await fetchOnboardingStatus(true);
          onbState.bridgeDraft = {};
          const okTest = res.test && res.test.ok;
          const msg = okTest ? `Provisioned ${res.config?.bridge_address} and verified IMAPS login.` : `Provisioned mailbox, IMAP check note: ${res.test?.error || 'pending'}`;
          onbState.ircStatusNote = okTest ? `Saved ${new Date().toLocaleTimeString()}` : 'Saved (IMAP pending)';
          onbState.inlineNotice = { kind: okTest ? 'ok' : 'err', text: msg };
          toast(msg, okTest ? 'ok' : 'err');
         } catch (e) {
          onbState.inlineNotice = { kind: 'err', text: e.message };
          toast(e.message, 'err');
         } finally {
          onbState.busyAction = null;
         }
         renderOnboardingWizard();
        },
       }),
       el('button', {
        class: 'btn sm',
        type: 'button',
        disabled: onbState.busyAction === 'bridge-save',
        text: onbState.busyAction === 'bridge-save' ? 'Saving & Testing…' : 'Save & Test Bridge Settings',
        onclick: async () => {
         onbState.busyAction = 'bridge-save';
         renderOnboardingWizard();
         try {
          const senders = replySendersInp.value.split(',').map(s => s.trim()).filter(Boolean);
          const blocked = blockedInp.value.split(',').map(s => s.trim()).filter(Boolean);
          const nextBridgePass = advPass.value.trim();
          const bridgePayload = {
           enabled: true,
           bridge_address: advAddr.value.trim() || undefined,
           username: advAddr.value.trim() || undefined,
           imap_host: advImap.value.trim() || undefined,
           smtp_host: advSmtp.value.trim() || undefined,
           notify_to: senders,
           allowed_reply_senders: senders,
           blocked_outbound_channels: blocked,
           require_dkim_or_spf_pass: dkimChk.checked,
           summarize_with_assistant: agyChk.checked,
          };
          if (nextBridgePass && nextBridgePass !== '[REDACTED]') {
           bridgePayload.password = nextBridgePass;
          }
          const res = await apiJson('/api/v1/onboarding/irc-bridge', {
           method: 'PUT',
           headers: { 'Content-Type': 'application/json' },
           body: JSON.stringify(bridgePayload),
          });
          await fetchOnboardingStatus(true);
          onbState.bridgeDraft = {};
          const okTest = res.test && res.test.ok;
          const msg = okTest ? 'Saved bridge config and verified IMAPS connection.' : `Saved config, but IMAPS test failed: ${res.test?.error || 'unknown error'}`;
          onbState.ircStatusNote = okTest ? `Saved ${new Date().toLocaleTimeString()}` : 'Saved (test failed)';
          onbState.inlineNotice = { kind: okTest ? 'ok' : 'err', text: msg };
          toast(msg, okTest ? 'ok' : 'err');
         } catch (e) {
          onbState.inlineNotice = { kind: 'err', text: e.message };
          toast(e.message, 'err');
         } finally {
          onbState.busyAction = null;
         }
         renderOnboardingWizard();
        },
       })
      ),
      el('details', {},
       el('summary', { class: 'small soft', style: 'cursor:pointer;', text: 'Advanced: Manual Bridge IMAP/SMTP Credentials' }),
       el('div', { class: 'yt-oauth-grid', style: 'margin-top:10px;' },
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Bridge Email Address' }), advAddr),
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'Mailbox Password' }), advPass),
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'IMAP Host' }), advImap),
        el('div', { class: 'view-stack', style: 'gap:4px;' }, el('label', { class: 'small soft', text: 'SMTP Host' }), advSmtp)
       )
      )
     )
    );
   }
  } else if (onbState.step === 5) {
   // STEP 6: MULTI-BACKEND AI ASSISTANT SETUP (agy / claude / codex / ollama)
   const aiCfg = onbState.aiCfg || {};
   const backends = aiCfg.backends || aHealth.backends || {};
   const order = ['agy', 'claude', 'codex', 'ollama'];
   const activeId = aiCfg.active_backend || aHealth.active_backend || 'agy';
   const selId = order.includes(onbState.selectedAiBackend) ? onbState.selectedAiBackend : activeId;
   const sel = backends[selId] || { id: selId, label: selId.toUpperCase(), installed: false, authenticated: false, models: [] };
   const installJob = aiCfg.install_job || {};
   const jobRunning = installJob.status === 'running';
   const authSess = aiCfg.auth_session || {};
   const sshHint = aHealth.ssh_auth_hint || "docker exec -it monarr-assistant agy";
   const stTest = onbState.summaryTestResult;

   const defaultCardsMeta = {
    agy: { title: 'Antigravity (agy)', sub: 'Google OAuth sign-in right inside this screen.' },
    claude: { title: 'Claude Code (claude)', sub: 'Anthropic CLI via npm + ANTHROPIC_API_KEY.' },
    codex: { title: 'OpenAI Codex (codex)', sub: 'OpenAI CLI via npm + OPENAI_API_KEY.' },
    ollama: { title: 'Ollama (Local LLM)', sub: '100% private LAN/NAS models — zero cloud login.' },
   };

   const providerCards = order.map(id => {
    const info = backends[id] || {};
    const pMeta = defaultCardsMeta[id];
    const isSel = selId === id;
    const isAct = activeId === id;
    const isReady = Boolean(info.installed && info.authenticated);
    const stPill = !info.installed
     ? pill(id === 'ollama' ? 'Offline' : 'Not Installed', 'muted')
     : (isReady ? pill('Ready', 'ok') : pill('Needs Login / Key', 'warn'));
    return el('button', {
     type: 'button',
     class: 'onb-ai-card' + (isSel ? ' active' : ''),
     onclick: () => {
      onbState.selectedAiBackend = id;
      const b = backends[id] || {};
      const actDiag = aiCfg.diagnose_model || aiCfg.active_model || aHealth.diagnose_model || aHealth.active_model || '';
      const actRem = aiCfg.remediate_model || aiCfg.repair_model || aHealth.remediate_model || aHealth.repair_model || '';
      onbState.aiModel = (id === activeId ? actDiag : '') || (b.models && b.models[0]) || '';
      onbState.aiRepairModel = (id === activeId ? actRem : '') || '';
      onbState.aiApiKeyDraft = '';
      renderOnboardingWizard();
     },
    },
     el('div', { class: 'onb-ai-head' },
      el('strong', { text: info.label || pMeta.title }),
      el('div', { class: 'flex', style: 'gap:4px;' },
       isAct ? pill('Active', 'info') : null,
       stPill
      )
     ),
     el('div', { class: 'small muted', text: info.summary || pMeta.sub }),
     info.version ? el('div', { class: 'small mono muted', text: info.version }) : null
    );
   });

   const ollamaUrlInp = selId === 'ollama'
    ? el('input', {
       type: 'url',
       value: onbState.ollamaUrl || sel.ollama_url || 'http://127.0.0.1:11434',
       placeholder: 'http://127.0.0.1:11434',
       style: 'flex:1;min-width:200px;',
       oninput: (e) => { onbState.ollamaUrl = e.target.value; },
      })
    : null;
   const ollamaPullInp = selId === 'ollama'
    ? el('input', {
       type: 'text',
       value: onbState.ollamaPullModel || 'llama3.2',
       placeholder: 'e.g. llama3.2 or qwen2.5-coder:7b',
       style: 'flex:1;min-width:180px;',
       oninput: (e) => { onbState.ollamaPullModel = e.target.value; },
      })
    : null;

   const installInner = [
    selId === 'ollama'
     ? el('div', { class: 'view-stack', style: 'gap:8px;' },
        el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
         ollamaUrlInp,
         el('button', {
          class: 'btn sm primary',
          type: 'button',
          text: 'Detect Models',
          onclick: async () => {
           try {
            onbState.aiCfg = await apiJson('/api/v1/assistant/config', {
             method: 'POST',
             headers: { 'Content-Type': 'application/json' },
             body: JSON.stringify({ ollama_url: onbState.ollamaUrl }),
            });
            const det = (onbState.aiCfg.backends?.ollama?.detected_models) || [];
            if (det.length && !onbState.aiModel) onbState.aiModel = det[0];
            onbState.inlineNotice = det.length
             ? { kind: 'ok', text: `Connected to Ollama! Found ${det.length} model(s): ${det.join(', ')}` }
             : { kind: 'err', text: `Could not reach Ollama at ${onbState.ollamaUrl}. Ensure Ollama is running on NAS or LAN.` };
           } catch (e) {
            onbState.inlineNotice = { kind: 'err', text: e.message };
           }
           renderOnboardingWizard();
          },
         })
        ),
        el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
         ollamaPullInp,
         el('button', {
          class: 'btn sm',
          type: 'button',
          disabled: jobRunning,
          text: jobRunning ? 'Pulling…' : 'Pull Model',
          onclick: async () => {
           try {
            await apiJson('/api/v1/assistant/ollama/pull', {
             method: 'POST',
             headers: { 'Content-Type': 'application/json' },
             body: JSON.stringify({ model: onbState.ollamaPullModel, ollama_url: onbState.ollamaUrl }),
            });
            onbState.inlineNotice = { kind: 'info', text: `Pulling ${onbState.ollamaPullModel} from Ollama...` };
            await fetchAssistantConfig(false);
            startInstallPoll();
           } catch (e) {
            onbState.inlineNotice = { kind: 'err', text: e.message };
           }
           renderOnboardingWizard();
          },
         })
        )
       )
     : el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;align-items:center;' },
        el('button', {
         class: sel.installed ? 'btn sm' : 'btn sm primary',
         type: 'button',
         disabled: jobRunning,
         text: jobRunning ? `Installing ${installJob.backend}…` : (sel.installed ? `Reinstall / Update ${selId}` : `Install ${sel.label || selId}`),
         onclick: async () => {
          try {
           await apiJson('/api/v1/assistant/install', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ backend: selId }),
           });
           onbState.inlineNotice = { kind: 'info', text: `Started installing ${selId} inside monarr-assistant...` };
           await fetchAssistantConfig(false);
           startInstallPoll();
          } catch (e) {
           onbState.inlineNotice = { kind: 'err', text: e.message };
          }
          renderOnboardingWizard();
         },
        }),
        el('span', { class: 'small muted', text: selId === 'agy' ? 'Installs Antigravity CLI into /home/agent/.local/bin' : `Installs via npm inside monarr-assistant container` })
       ),
    (jobRunning || (installJob.logs && installJob.logs.length))
     ? el('pre', { id: 'onb-ai-install-log', class: 'onb-log-box', text: (installJob.logs || []).join('\n') })
     : null,
   ].filter(Boolean);

   let authBody;
   if (selId === 'agy') {
    const codeInp = el('input', {
     type: 'text',
     value: onbState.oauthCodeDraft || '',
     placeholder: 'Paste Google authorization code here...',
     style: 'flex:1;min-width:220px;',
     oninput: (e) => { onbState.oauthCodeDraft = e.target.value; },
    });
    authBody = el('div', { class: 'view-stack', style: 'gap:8px;' },
     el('div', { class: 'small muted', text: 'Zero-SSH browser login: click Start Google Sign-In, authorize in Google, then paste the returned code right here.' }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      el('button', {
       class: 'btn sm primary',
       type: 'button',
       disabled: !sel.installed,
       text: authSess.status === 'awaiting_code' ? 'Restart Google Sign-In' : 'Start Google Sign-In',
       onclick: async () => {
        try {
         const res = await apiJson('/api/v1/assistant/auth/start', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
         if (!onbState.aiCfg) onbState.aiCfg = {};
         onbState.aiCfg.auth_session = res;
         if (res.status === 'authenticated') {
          onbState.inlineNotice = { kind: 'ok', text: 'Antigravity CLI (agy) is already signed in!' };
          await fetchAssistantConfig(false);
         } else if (res.auth_url) {
          onbState.inlineNotice = { kind: 'info', text: 'Google OAuth link ready — open it, sign in, and paste your code below.' };
         } else {
          onbState.inlineNotice = { kind: 'err', text: res.message || 'Could not start OAuth prompt.' };
         }
        } catch (e) {
         onbState.inlineNotice = { kind: 'err', text: e.message };
        }
        renderOnboardingWizard();
       },
      }),
      el('button', {
       class: 'btn sm',
       type: 'button',
       text: 'Refresh Auth State',
       onclick: async () => {
        await fetchAssistantConfig(false);
        await fetchOnboardingStatus().catch(() => {});
        renderOnboardingWizard();
       },
      })
     ),
     (authSess.auth_url && !sel.authenticated) ? el('div', { class: 'onb-auth-box' },
      el('div', { class: 'flex', style: 'justify-content:space-between;gap:8px;flex-wrap:wrap;' },
       el('a', { class: 'btn sm primary', href: authSess.auth_url, target: '_blank', rel: 'noopener noreferrer', text: '1. Open Google Sign-In ↗' }),
       el('button', { class: 'btn sm', type: 'button', text: 'Copy Link', onclick: () => copyTextWithToast(authSess.auth_url, 'Google Sign-In URL') })
      ),
      el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
       codeInp,
       el('button', {
        class: 'btn sm primary',
        type: 'button',
        disabled: Boolean(onbState.submittingOAuth),
        text: onbState.submittingOAuth ? 'Completing Sign-In…' : '2. Complete Sign-In',
        onclick: async () => {
         if (onbState.submittingOAuth) return;
         onbState.submittingOAuth = true;
         renderOnboardingWizard();
         try {
          const res = await apiJson('/api/v1/assistant/auth/submit', {
           method: 'POST',
           headers: { 'Content-Type': 'application/json' },
           body: JSON.stringify({ code: onbState.oauthCodeDraft }),
          });
          if (!onbState.aiCfg) onbState.aiCfg = {};
          onbState.aiCfg.auth_session = res;
          if (res.ok) {
           onbState.oauthCodeDraft = '';
           onbState.inlineNotice = { kind: 'ok', text: 'Google Sign-In completed! AGY is now authenticated on the NAS.' };
           await fetchAssistantConfig(false);
           await fetchOnboardingStatus().catch(() => {});
          } else {
           onbState.inlineNotice = { kind: 'err', text: res.error || res.message || 'Sign-in failed.' };
          }
         } catch (e) {
          onbState.inlineNotice = { kind: 'err', text: e.message };
         } finally {
          onbState.submittingOAuth = false;
         }
         renderOnboardingWizard();
        },
       })
      )
     ) : null,
     el('details', {},
      el('summary', { class: 'small muted', style: 'cursor:pointer;', text: 'Optional terminal fallback (SSH)' }),
      el('div', { class: 'onb-code-copy', style: 'margin-top:6px;' },
       el('code', { style: 'flex:1;', text: sshHint }),
       el('button', { class: 'btn sm', type: 'button', text: 'Copy', onclick: () => copyTextWithToast(sshHint, 'AGY SSH login command') })
      )
     )
    );
   } else if (selId === 'claude' || selId === 'codex') {
    const fieldName = selId === 'claude' ? 'anthropic_api_key' : 'openai_api_key';
    const keyInp = el('input', {
     type: 'password',
     value: onbState.aiApiKeyDraft || '',
     placeholder: sel.key_set ? 'Saved in 0600 sidecar store (enter new key to replace)' : `Paste ${sel.key_label || 'API key'}...`,
     style: 'flex:1;min-width:220px;',
     oninput: (e) => { onbState.aiApiKeyDraft = e.target.value; },
    });
    authBody = el('div', { class: 'view-stack', style: 'gap:8px;' },
     el('div', { class: 'small muted', text: `Stored securely in /home/agent/.monarr-assistant/secrets.json (chmod 600) — never echoed back to the browser.` }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      keyInp,
      el('button', {
       class: 'btn sm primary',
       type: 'button',
       text: `Save ${sel.key_label || 'API Key'}`,
       onclick: async () => {
        try {
         const payload = { backend: selId, [fieldName]: onbState.aiApiKeyDraft };
         onbState.aiCfg = await apiJson('/api/v1/assistant/config', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(payload),
         });
         onbState.aiApiKeyDraft = '';
         onbState.inlineNotice = { kind: 'ok', text: `${sel.key_label} saved cleanly.` };
         await fetchOnboardingStatus().catch(() => {});
        } catch (e) {
         onbState.inlineNotice = { kind: 'err', text: e.message };
        }
        renderOnboardingWizard();
       },
      })
     )
    );
   } else {
    authBody = el('div', { class: 'small muted', text: 'No API key or cloud login required — Ollama runs 100% locally over HTTP.' });
   }

   const selReady = Boolean(sel.installed && sel.authenticated);
   const installBlock = selReady && !jobRunning
    ? el('details', { class: 'onb-ai-step' },
       el('summary', { class: 'flex', style: 'justify-content:space-between;cursor:pointer;gap:8px;' },
        el('div', { class: 'flex', style: 'gap:8px;' },
         el('span', { class: 'onb-ai-step-num', text: '✓' }),
         el('strong', { class: 'small', text: selId === 'ollama' ? `Local Ollama Connected` : `${sel.label || selId} Installed (${sel.version || 'ready'})` })
        ),
        pill('Manage', 'ok')
       ),
       el('div', { style: 'margin-top:8px;' }, ...installInner)
      )
    : el('div', { class: 'onb-ai-step' },
       el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;' },
        el('div', { class: 'flex', style: 'gap:8px;' },
         el('span', { class: 'onb-ai-step-num', text: '1' }),
         el('strong', { text: selId === 'ollama' ? 'Connect Local Ollama Endpoint' : `Install ${sel.label || selId}` })
        ),
        pill(sel.installed ? (sel.version || 'Installed') : 'Not Installed', sel.installed ? 'ok' : 'warn')
       ),
       ...installInner
      );

   const authBlock = selReady
    ? el('details', { class: 'onb-ai-step' },
       el('summary', { class: 'flex', style: 'justify-content:space-between;cursor:pointer;gap:8px;' },
        el('div', { class: 'flex', style: 'gap:8px;' },
         el('span', { class: 'onb-ai-step-num', text: '✓' }),
         el('strong', { class: 'small', text: selId === 'ollama' ? 'Local Privacy Verified' : 'Authenticated' })
        ),
        pill('Ready', 'ok')
       ),
       el('div', { style: 'margin-top:8px;' }, authBody)
      )
    : el('div', { class: 'onb-ai-step' },
       el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;' },
        el('div', { class: 'flex', style: 'gap:8px;' },
         el('span', { class: 'onb-ai-step-num', text: '2' }),
         el('strong', { text: selId === 'ollama' ? 'Local Privacy Check' : 'Authenticate (No SSH Required)' })
        ),
        pill(sel.authenticated ? 'Authenticated' : 'Action Needed', sel.authenticated ? 'ok' : 'warn')
       ),
       authBody
      );

   const suggestedModels = Array.isArray(sel.models) ? sel.models : [];
   const activeDiagModel = aiCfg.diagnose_model || aiCfg.active_model || aHealth.diagnose_model || aHealth.active_model || '';
   const activeRemModel = aiCfg.remediate_model || aiCfg.repair_model || aHealth.remediate_model || aHealth.repair_model || '';
   if (!onbState.aiModel && selId === activeId && activeDiagModel) onbState.aiModel = activeDiagModel;
   if (!onbState.aiRepairModel && selId === activeId && activeRemModel) onbState.aiRepairModel = activeRemModel;

   const ensureSelectOption = (selectEl, val) => {
    const clean = String(val || '').trim();
    if (!clean) return;
    if (!Array.from(selectEl.options).some(o => o.value === clean)) {
     selectEl.appendChild(el('option', { value: clean, text: clean }));
    }
    selectEl.value = clean;
   };

   const modelOptions = [...new Set([onbState.aiModel, selId === activeId ? activeDiagModel : '', ...suggestedModels].filter(Boolean))];
   const modelSelect = el('select', {
    style: 'min-width:210px;',
    'aria-label': 'Diagnose model',
    onchange: (e) => { onbState.aiModel = e.target.value; renderOnboardingWizard(); },
   }, ...modelOptions.map(m => el('option', { value: m, selected: m === onbState.aiModel, text: m })));
   if (onbState.aiModel) ensureSelectOption(modelSelect, onbState.aiModel);
   const modelCustomInp = el('input', {
    type: 'text',
    value: onbState.aiModel || '',
    placeholder: 'Custom diagnose model...',
    style: 'flex:1;min-width:170px;',
    oninput: (e) => {
     onbState.aiModel = e.target.value;
     ensureSelectOption(modelSelect, e.target.value);
    },
   });

   const repairOptions = [...new Set(['', onbState.aiRepairModel, selId === activeId ? activeRemModel : '', ...suggestedModels].filter(v => v !== undefined && v !== null))];
   const repairSelect = el('select', {
    style: 'min-width:210px;',
    'aria-label': 'Remediate model',
    onchange: (e) => { onbState.aiRepairModel = e.target.value; renderOnboardingWizard(); },
   }, ...repairOptions.map(m => el('option', { value: m, selected: m === (onbState.aiRepairModel || ''), text: m || 'Same as diagnose model' })));
   if (onbState.aiRepairModel) ensureSelectOption(repairSelect, onbState.aiRepairModel);
   const repairCustomInp = el('input', {
    type: 'text',
    value: onbState.aiRepairModel || '',
    placeholder: 'Optional remediate model...',
    style: 'flex:1;min-width:170px;',
    oninput: (e) => {
     onbState.aiRepairModel = e.target.value;
     if (e.target.value.trim()) ensureSelectOption(repairSelect, e.target.value);
    },
   });

   const activateBlock = el('div', { class: 'onb-ai-step' },
    el('div', { class: 'flex', style: 'justify-content:space-between;flex-wrap:wrap;gap:8px;' },
     el('div', { class: 'flex', style: 'gap:8px;' },
      el('span', { class: 'onb-ai-step-num', text: selReady ? '★' : '3' }),
      el('strong', { text: 'Choose Model, Activate & Verify Live' })
     ),
     activeId === selId ? pill(`Active: ${activeDiagModel || onbState.aiModel}`, 'info') : pill('Click Activate to switch', 'muted')
    ),
    el('div', { class: 'view-stack', style: 'gap:6px;' },
     el('label', { class: 'small soft', text: 'Diagnose Model' }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' }, modelSelect, modelCustomInp),
     el('label', { class: 'small soft', text: 'Remediate Model (Optional)' }),
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' }, repairSelect, repairCustomInp)
    ),
    el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
     el('button', {
      class: 'btn sm primary',
      type: 'button',
      disabled: onbState.busyAction === 'ai-activate',
      text: onbState.busyAction === 'ai-activate' ? 'Activating…' : `Use ${sel.label || selId}`,
      onclick: async () => {
       onbState.busyAction = 'ai-activate';
       renderOnboardingWizard();
       try {
        const bodyPayload = {
         backend: selId,
         model: onbState.aiModel || undefined,
         repair_model: onbState.aiRepairModel || undefined,
        };
        if (selId === 'ollama' && onbState.ollamaUrl) bodyPayload.ollama_url = onbState.ollamaUrl;
        onbState.aiCfg = await apiJson('/api/v1/assistant/config', {
         method: 'POST',
         headers: { 'Content-Type': 'application/json' },
         body: JSON.stringify(bodyPayload),
        });
        await fetchOnboardingStatus().catch(() => {});
        onbState.inlineNotice = { kind: 'ok', text: `Switched AI Assistant to ${sel.label || selId} (${onbState.aiCfg.active_model}).` };
       } catch (e) {
        onbState.inlineNotice = { kind: 'err', text: e.message };
       } finally {
        onbState.busyAction = null;
       }
       renderOnboardingWizard();
      },
     }),
     el('button', {
      class: 'btn sm',
      type: 'button',
      disabled: onbState.busyAction === 'ai-test-summary',
      text: onbState.busyAction === 'ai-test-summary' ? 'Running Live Check…' : 'Test 50-Line IRC Summary',
      onclick: async () => {
       onbState.busyAction = 'ai-test-summary';
       renderOnboardingWizard();
       try {
        onbState.summaryTestResult = await apiJson('/api/v1/onboarding/test-summary', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' });
        if (onbState.summaryTestResult.ok) {
         onbState.inlineNotice = { kind: 'ok', text: `${onbState.summaryTestResult.backend || activeId} generated a live 50-line IRC summary cleanly!` };
         await fetchAssistantConfig(false);
        } else {
         onbState.inlineNotice = { kind: 'err', text: onbState.summaryTestResult.error || 'Summary check failed (verify authentication above).' };
        }
       } catch (e) {
        onbState.inlineNotice = { kind: 'err', text: e.message };
       } finally {
        onbState.busyAction = null;
       }
       renderOnboardingWizard();
      },
     })
    ),
    stTest && stTest.ok && stTest.summary ? el('div', { class: 'subbox' },
     el('div', { class: 'small', style: 'font-weight:700;margin-bottom:4px;', text: `Live Summary Output (${stTest.backend || activeId} · ${stTest.model || ''}):` }),
     el('div', { class: 'small', text: stTest.summary })
    ) : null
   );

   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'AI Assistant' }),
      el('div', { class: 'onb-step-hero-sub', text: `Sidecar: ${assistant.url || 'http://127.0.0.1:8788'} · Active: ${activeId} (${aiCfg.active_model || aHealth.active_model || 'default'})` })
     ),
     pill(readiness.assistant_ready ? 'Sidecar Online' : 'Sidecar Offline', readiness.assistant_ready ? 'ok' : 'bad')
    ),
    el('div', { class: 'onb-card' },
     el('div', { class: 'small muted', text: 'Pick any AI engine for 50-line IRC context summaries and diagnostics. Even if offline, Monarr still emails raw IRC context safely.' }),
     el('div', { class: 'onb-ai-grid' }, ...providerCards),
     installBlock,
     authBlock,
     activateBlock
    )
   );
  } else {
   // STEP 7: SAFETY & REVIEW CHECKLIST
   const activeAiModel = aiCfgSnap.active_model || aHealth.active_model || aHealth.diagnose_model || 'default';
   const coreChecklist = [
    {
     stepIdx: 0,
     label: 'Secrets Vault (AES-256-GCM)',
     ok: r.vaultReady,
     detail: `${readyVaultCards}/${visibleVaultCards.length} vault slots ready`,
    },
    {
     stepIdx: 1,
     label: 'Metadata & Artwork (TMDB)',
     ok: r.metaReady && !artworkIncomplete,
     warn: r.metaReady && artworkIncomplete,
     detail: tmdbSet
      ? (artworkIncomplete
        ? `TMDB ready · ${postersDone}/${totalItems} posters (${missingPosters} missing) · sidecars: ${meta.sidecar_policy || 'read_only'}`
        : `TMDB ready · ${postersDone}/${totalItems} posters hydrated · sidecars: ${meta.sidecar_policy || 'read_only'}`)
      : 'TMDB API key not configured',
    },
    {
     stepIdx: 2,
     label: 'Native Indexers',
     ok: r.idxReady,
     detail: `${enabledCount} enabled indexer(s) (${nativeCount} native)`,
    },
    {
     stepIdx: 3,
     label: 'Plex Media Server',
     ok: r.plexReady,
     detail: plexConnected ? `${plexName} (${sectionsCnt} sections · ${Number(syncedItems).toLocaleString()} synced)` : 'Not connected',
    },
    {
     stepIdx: 4,
     label: 'Primary Email Alerts (monarr@)',
     ok: r.emailReady,
     detail: emailCfg.address || 'Not configured',
    },
   ];
   const optionalChecklist = [
    {
     stepIdx: 4,
     label: 'Private Tracker IRC Listener',
     ok: r.ircReady,
     optional: true,
     detail: ircNets.map(n => {
      const netLabel = n.name || (n.tracker_preset ? String(n.tracker_preset).toUpperCase() : '') || n.server || 'irc';
      const chans = (n.joined_channels && n.joined_channels.length ? n.joined_channels : (n.configured_channels || [])).join(', ') || 'connecting';
      return `${netLabel} (${chans})`;
     }).join(' | ') || 'Not connected',
    },
    {
     stepIdx: 4,
     label: 'Two-Way IRC Email Bridge (irc@)',
     ok: r.bridgeReady,
     optional: true,
     detail: bridgeCfg.bridge_address ? `${bridgeCfg.bridge_address} -> ${(bridgeCfg.allowed_reply_senders || []).join(', ')}` : 'Not configured',
    },
    {
     stepIdx: 5,
     label: `AI Assistant (${activeAiId})`,
     ok: Boolean(aiCfgSnap.active_ready || r.aiReady),
     optional: true,
     detail: `${activeAiId} · ${activeAiModel} (${assistant.url || '127.0.0.1:8788'})`,
    },
   ];
   const locks = [
    { name: 'Runtime Mutation Lock', ok: Boolean(safety.lock_runtime_mutations), tone: safety.lock_runtime_mutations ? 'info' : 'muted', badge: safety.lock_runtime_mutations ? 'Locked ON' : 'Unlocked', desc: 'Blocks config patches, download grabs, and disk sidecar writes while allowing read-only inspection and cache-only metadata refresh.' },
    { name: 'Listen-Only IRC Racing', ok: safety.racer_listen_only !== false, desc: 'Zero automatic torrent grabs or unsolicited IRC chatter.' },
    { name: 'Announce-Channel Write Lock', ok: (safety.blocked_outbound_channels || []).length > 0, desc: `Blocked outbound reply targets: ${(safety.blocked_outbound_channels || ['#BTN-Announce']).join(', ')}` },
    { name: 'DKIM/SPF Anti-Spoof Gate', ok: safety.require_dkim_or_spf_pass !== false, desc: 'Only cryptographically verified emails from allowlisted senders can relay to IRC.' },
    { name: 'qBit & Guardian Shadow Locks', ok: Boolean(safety.qbit_read_only && safety.guardian_dry_run), desc: `qBit write categories: ${(safety.qbit_allowed_write_categories || ['tv-sonarr']).join(', ') || 'none'} · Guardian dry-run: ${Boolean(safety.guardian_dry_run)}` },
   ];

   const renderChecklistRow = (item) => {
    const statusPill = item.ok
     ? pill('Ready', 'ok')
     : (item.warn ? pill('Attention', 'warn') : pill(item.optional ? 'Optional' : 'Action Needed', item.optional ? 'muted' : 'warn'));
    return el('button', {
     type: 'button',
     class: 'onb-check-row',
     onclick: () => goToOnbStep(item.stepIdx),
    },
     el('div', { style: 'min-width:0;' },
      el('div', { class: 'small', style: 'font-weight:700;', text: item.label }),
      el('div', { class: 'small muted', text: item.detail })
     ),
     el('div', { class: 'flex', style: 'gap:8px;align-items:center;flex-shrink:0;' },
      statusPill,
      el('span', { class: 'small muted', text: item.ok ? 'Review →' : 'Open →' })
     )
    );
   };

   children.push(
    el('div', { class: 'onb-step-hero' },
     el('div', {},
      el('h3', { class: 'onb-step-hero-title', text: 'Safety & Review' }),
      el('div', { class: 'onb-step-hero-sub', text: 'Click any item below to jump straight to that step and resolve or verify settings.' })
     ),
     pill(r.allReady && attentionCount === 0 ? 'All Ready' : `${r.coreDoneCount}/${r.coreTotalCount} Core`, r.allReady && attentionCount === 0 ? 'ok' : 'warn')
    ),
    el('div', { class: 'onb-card' },
     el('strong', { text: 'Core Setup Checklist' }),
     el('div', { class: 'view-stack', style: 'gap:8px;' }, ...coreChecklist.map(renderChecklistRow))
    ),
    el('div', { class: 'onb-card' },
     el('strong', { text: 'Optional Automation' }),
     el('div', { class: 'view-stack', style: 'gap:8px;' }, ...optionalChecklist.map(renderChecklistRow))
    ),
    el('div', { class: 'onb-card' },
     el('strong', { text: 'Active Safety Locks (Human-Factors Guardrails)' }),
     el('div', { class: 'onb-safety-grid' }, ...locks.map(l =>
      el('div', { class: 'subbox' },
       el('div', { class: 'flex', style: 'justify-content:space-between;gap:6px;margin-bottom:4px;' },
        el('span', { class: 'small', style: 'font-weight:700;', text: l.name }),
        pill(l.badge || (l.ok ? 'Locked ON' : 'Check'), l.tone || (l.ok ? 'ok' : 'warn'))
       ),
       el('div', { class: 'small muted', text: l.desc })
      )
     ))
    )
   );
  }

  body.replaceChildren(...children);

  const footer = document.getElementById('onb-footer');
  if (footer) {
   const nextStep = onbState.step < 6 ? stepsMeta[onbState.step + 1] : null;
   footer.replaceChildren(
    el('button', {
     class: 'btn sm',
     type: 'button',
     disabled: onbState.step === 0,
     text: '← Back',
     onclick: () => { if (onbState.step > 0) goToOnbStep(onbState.step - 1); },
    }),
    el('div', { class: 'flex', style: 'gap:8px;align-items:center;' },
     el('span', { class: 'small muted', text: `Step ${onbState.step + 1} of 7` }),
     el('span', { class: 'small muted', style: 'opacity:0.7;', text: '· Alt+←/→' })
    ),
    el('div', { class: 'flex', style: 'gap:8px;' },
     nextStep
      ? el('button', {
         class: 'btn sm primary',
         type: 'button',
         text: `Next: ${nextStep.title} →`,
         onclick: () => goToOnbStep(onbState.step + 1),
        })
      : el('button', {
         class: 'btn sm primary',
         type: 'button',
         text: 'Finish Setup',
         onclick: () => window.closeOnboardingWizard(),
        })
    )
   );
  }
 }

 window.openOnboardingWizard = async (startStep) => {
  if (typeof startStep === 'number') onbState.step = Math.max(0, Math.min(6, startStep));
  onbState.inlineNotice = null;
  onbState.confirmDeleteIndexerId = null;
  document.getElementById('onboarding-modal').classList.remove('hidden');
  pushModal('onboarding-modal', window.closeOnboardingWizard);
  renderOnboardingWizard();
  scrollOnbBodyTop();
  try {
   await Promise.all([fetchOnboardingStatus(), fetchAssistantConfig(true)]);
   renderOnboardingWizard();
  } catch (e) {
   onbState.inlineNotice = { kind: 'err', text: `Could not load status: ${e.message}` };
   renderOnboardingWizard();
  }
 };
 window.closeOnboardingWizard = () => {
  popModal('onboarding-modal');
  stopInstallPoll();
  stopOnbPlexPinPoll();
  onbState.confirmDeleteIndexerId = null;
  onbState.tmdbDraft = '';
  onbState.emailDraft = {};
  onbState.bridgeDraft = {};
  onbState.oauthCodeDraft = '';
  onbState.aiApiKeyDraft = '';
  const m = document.getElementById('onboarding-modal');
  if (m) m.classList.add('hidden');
 };
 // ---- BOOT ----
 const gateFormEl = document.getElementById('gate-form');
 if (gateFormEl) {
  gateFormEl.addEventListener('submit', (e) => {
   e.preventDefault();
   attemptUnlock(document.getElementById('gate-token-input').value, document.getElementById('gate-remember').checked);
  });
 } else {
  document.getElementById('gate-unlock-btn').addEventListener('click', () => {
   attemptUnlock(document.getElementById('gate-token-input').value, document.getElementById('gate-remember').checked);
  });
 }
 document.getElementById('gate-reveal-btn').addEventListener('click', () => {
  const inp = document.getElementById('gate-token-input');
  const btn = document.getElementById('gate-reveal-btn');
  const isPw = inp.type === 'password';
  inp.type = isPw ? 'text' : 'password';
  btn.textContent = isPw ? 'Hide' : 'Show';
 });
 document.getElementById('cmd-input').addEventListener('input', (e) => debounce('cmd', () => updateCmdResults(e.target.value), 140));
 window.addEventListener('popstate', (ev) => {
  if (!state.unlocked) return;
  let tab = ev.state && ev.state.tab ? String(ev.state.tab) : '';
  let sub = ev.state && ev.state.sub ? String(ev.state.sub) : '';
  if (!tab) {
   routeFromHash(window.location.hash);
   return;
  }
  state._inPopstate = true;
  try {
   if (tab === 'vault') {
    window.openSecretsVault(false);
   } else if (tab === 'wanted' && sub && WANTED_SUB_TITLES[sub]) {
    window.showWantedSub(sub);
   } else if (TAB_TITLES[tab]) {
    window.showTab(tab);
   } else {
    window.showTab('overview');
   }
  } finally {
   state._inPopstate = false;
  }
 });
 window.addEventListener('hashchange', () => {
  if (!state.unlocked || state._inPopstate) return;
  routeFromHash(window.location.hash);
 });
 document.addEventListener('click', (e) => {
  const wrap = document.querySelector('.modules-pill-wrap');
  const pop = document.getElementById('modules-popover');
  if (pop && !pop.classList.contains('hidden') && wrap && !wrap.contains(e.target) && !pop.contains(e.target)) {
   window.closeModulesPopover();
  }
 });
 window.addEventListener('resize', () => {
  syncLayoutMetrics();
  const pop = document.getElementById('modules-popover');
  if (pop && !pop.classList.contains('hidden')) positionModulesPopover();
 });
  document.addEventListener('keydown', (e) => {
  if (trapModalFocus(e)) return;
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
   e.preventDefault();
   window.openCmdPalette();
   return;
  }
  if (!document.getElementById('cmd-palette').classList.contains('hidden')) {
   if (e.key === 'Escape') { e.preventDefault(); window.closeCmdPalette(); return; }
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
   if (closeTopModal()) {
    e.preventDefault();
    return;
   }
   const sb = document.getElementById('sidebar');
   if (sb && sb.classList.contains('open')) {
    window.toggleMobileSidebar(false);
    e.preventDefault();
   }
   return;
  }
  const onbModal = document.getElementById('onboarding-modal');
  if (onbModal && !onbModal.classList.contains('hidden') && e.altKey && !e.ctrlKey && !e.metaKey) {
   const tag = (e.target && e.target.tagName) || '';
   const isTyping = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target && e.target.isContentEditable);
   if (!isTyping) {
    if (e.key === 'ArrowLeft' && onbState.step > 0) {
     e.preventDefault();
     goToOnbStep(onbState.step - 1);
     return;
    }
    if (e.key === 'ArrowRight' && onbState.step < 6) {
     e.preventDefault();
     goToOnbStep(onbState.step + 1);
     return;
    }
   }
  }
  if (state.activeTab === 'calendar' && !e.metaKey && !e.ctrlKey && !e.altKey) {
   const tag = (e.target && e.target.tagName) || '';
   const isTyping = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target && e.target.isContentEditable);
   const modalOpen = !document.getElementById('detail-drawer').classList.contains('hidden')
    || !document.getElementById('horizon-drawer').classList.contains('hidden')
    || !document.getElementById('help-assistant-modal').classList.contains('hidden')
    || !document.getElementById('pr-merge-modal')?.classList.contains('hidden')
    || !document.getElementById('interactive-search-modal').classList.contains('hidden')
    || !document.getElementById('add-modal').classList.contains('hidden')
    || !document.getElementById('onboarding-modal').classList.contains('hidden')
    || !document.getElementById('indexer-add-modal')?.classList.contains('hidden')
    || !document.getElementById('vault-secret-modal')?.classList.contains('hidden');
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
  hydrateIcons();
  syncNavTree();
  attachHelpBubbles();
  syncMediaViewButtons('tv');
  syncMediaViewButtons('movies');
  const tok = getStoredToken();
  try {
   const r = await fetch('/api/v1/status', tok ? { headers: { Authorization: 'Bearer ' + tok } } : {});
   if (r.ok) {
    const s = await r.json();
    readDedupeCache.set('/api/v1/status', { at: Date.now(), data: s });
    applyStatusHeader(s);
    showApp();
    connectWs();
    const h = String(window.location.hash || '').replace(/^#\/?/, '').trim();
    if (h) routeFromHash(h, s);
    else {
     loadOverview({ initialStatus: s, syncBadges: true });
     syncNavTree(true);
    }
    syncLayoutMetrics();
    refreshTvNagBanner();
    setInterval(refreshTvNagBanner, 30000);
    return;
   }
  } catch (_) {}
  showGate('');
 })();

 // ---- PLEX INTEGRATION ----
 async function refreshPlexLiveHeader() {
  try {
   const [st, status] = await Promise.all([
    apiJson('/api/v1/plex/status'),
    apiGetDeduped('/api/v1/status').catch(() => null),
   ]);
   state.plex.status = st;
   const activeN = (st.active_sessions || []).length;
   const badge = document.getElementById('nav-badge-plex');
   if (badge) {
    badge.textContent = String(activeN);
    badge.classList.toggle('hidden', activeN === 0);
   }
   if (status) renderTopbarBadges(status.clients || []);
   renderOverviewPlexSessions(st.active_sessions || []);
   if (state.activeTab === 'plex') renderPlexTabFromState();
  } catch (_) {}
 }

 function renderOverviewPlexSessions(sessions) {
  const card = document.getElementById('overview-plex-sessions');
  const list = document.getElementById('overview-plex-sessions-list');
  const pillEl = document.getElementById('overview-plex-stream-pill');
  if (!card || !list) return;
  if (!sessions || sessions.length === 0) {
   card.classList.add('hidden');
   list.replaceChildren();
   return;
  }
  card.classList.remove('hidden');
  const tc = sessions.filter(s => s.is_transcode).length;
  if (pillEl) {
   pillEl.textContent = tc > 0 ? `${sessions.length} playing (${tc} transcode)` : `${sessions.length} direct`;
   pillEl.className = `pill ${tc > 0 ? 'warn' : 'info'}`;
  }
  list.replaceChildren(...sessions.map(renderPlexSessionCard));
 }

 function renderPlexSessionCard(s) {
  const title = s.grandparent_title ? `${s.grandparent_title} — ${s.title}` : (s.title || 'Stream');
  const pct = Math.max(0, Math.min(100, Math.round(s.progress_pct || 0)));
  return el('div', { class: 'plex-session-card' },
   el('div', { class: 'row' },
    el('strong', { class: 'trunc', text: title }),
    pill(s.decision || 'Direct Play', s.is_transcode ? 'warn' : 'ok')
   ),
   el('div', { class: 'small muted row' },
    el('span', { text: `${s.user || 'User'} · ${s.player || 'Client'}` }),
    el('span', { class: 'mono', text: `${pct}%${s.bitrate_kbps ? ' · ' + Math.round(s.bitrate_kbps / 1000) + ' Mbps' : ''}` })
   ),
   s.transcode_detail ? el('div', { class: 'small muted', text: s.transcode_detail }) : null,
   el('div', { class: 'plex-progress-track' },
    el('div', { class: 'plex-progress-fill', style: `width:${pct}%;` })
   )
  );
 }

 async function loadPlexTab() {
  try {
   const [st, cfg, drift] = await Promise.all([
    apiJson('/api/v1/plex/status'),
    apiJson('/api/v1/config').catch(() => null),
    apiJson('/api/v1/plex/drift').catch(() => null),
   ]);
   state.plex.status = st;
   state.plex.drift = drift;
   const plexCfg = (cfg && cfg.plex) || {};
   const urlInp = document.getElementById('plex-cfg-url');
   if (urlInp && !urlInp.value) urlInp.value = plexCfg.url || st.url || '';
   const artSel = document.getElementById('plex-cfg-artwork-mode');
   if (artSel) artSel.value = plexCfg.artwork_mode || st.artwork_mode || 'fallback';
   const defChk = document.getElementById('plex-cfg-defer-maint');
   if (defChk) defChk.checked = plexCfg.defer_maintenance_during_streams ?? st.defer_maintenance_during_streams ?? true;
   renderPlexMappingsEditor(plexCfg.path_mappings || []);
   renderPlexTabFromState();
  } catch (_) {}
 }

 function renderPlexTabFromState() {
  const st = state.plex.status;
  if (!st) return;
  const hp = document.getElementById('plex-health-pill');
  if (hp) {
   if (!st.configured) { hp.className = 'pill muted'; hp.textContent = 'Not Configured'; }
   else if (st.health?.state === 'connected') {
    hp.className = 'pill ok';
    hp.textContent = `Connected · ${st.health.friendly_name || 'Plex'} (${st.health.version || '?'}) · ${st.health.latency_ms ?? 0}ms`;
   } else if (st.health?.state === 'auth_failed') {
    hp.className = 'pill bad'; hp.textContent = 'Auth Failed';
   } else if (st.health?.state === 'degraded') {
    hp.className = 'pill bad'; hp.textContent = `Degraded (${st.health.consecutive_failures || 1}×)`;
   } else {
    hp.className = 'pill info'; hp.textContent = 'Configured';
   }
  }
  updatePlexOAuthUi();
  const sessMeta = document.getElementById('plex-sessions-meta');
  const sessList = document.getElementById('plex-sessions-list');
  const sessions = st.active_sessions || [];
  if (sessMeta) sessMeta.textContent = `${sessions.length} active`;
  if (sessList) {
   if (sessions.length === 0) sessList.replaceChildren(el('div', { class: 'small muted', text: 'No active Plex streams right now.' }));
   else sessList.replaceChildren(el('div', { class: 'plex-sessions-strip' }, ...sessions.map(renderPlexSessionCard)));
  }
  const secList = document.getElementById('plex-sections-list');
  if (secList) {
   const secs = st.sections || [];
   if (secs.length === 0) secList.replaceChildren(el('div', { class: 'small muted', text: 'No sections synced yet.' }));
   else secList.replaceChildren(...secs.map(s => el('div', { class: 'subbox row', style: 'margin-bottom:6px;padding:8px 10px;' },
    el('div', {},
     el('strong', { text: `${s.title} (#${s.section_key})` }),
     el('div', { class: 'small mono muted', text: (s.locations || []).join(', ') || '-' })
    ),
    el('div', { class: 'flex', style: 'gap:6px;' },
     pill(s.section_type || '-', 'info'),
     pill(`${s.item_count ?? 0} items`, 'muted')
    )
   )));
  }
  const scanList = document.getElementById('plex-scans-list');
  if (scanList) {
   const scans = st.recent_scans || [];
   if (scans.length === 0) scanList.replaceChildren(el('div', { class: 'small muted', text: 'No scans triggered yet.' }));
   else scanList.replaceChildren(...scans.slice(0, 15).map(sc => el('div', { class: 'subbox row', style: 'margin-bottom:6px;padding:8px 10px;' },
    el('div', { style: 'min-width:0;' },
     el('div', { class: 'mono small trunc', text: sc.plex_path || `Section ${sc.section_key}` }),
     el('div', { class: 'small muted', text: `${sc.batched_files || 1} file(s) · ${fmtDate(sc.at)}` })
    ),
    pill(sc.error ? 'Error' : (sc.dry_run ? 'Dry-Run' : `HTTP ${sc.status_code || 200}`), sc.error ? 'bad' : (sc.dry_run ? 'warn' : 'ok'))
   )));
  }
  renderPlexDriftTable();
 }

 function renderPlexMappingsEditor(mappings) {
  const box = document.getElementById('plex-mappings-list');
  if (!box) return;
  const rows = (mappings && mappings.length) ? mappings : [];
  box.replaceChildren(...rows.map(m => makePlexMappingRow(m.monarr_prefix || '', m.plex_prefix || '')));
 }

 function makePlexMappingRow(monarrPrefix, plexPrefix) {
  const row = el('div', { class: 'flex plex-map-row', style: 'gap:6px;align-items:center;' },
   el('input', { class: 'plex-map-src mono', type: 'text', placeholder: '/data/tv', value: monarrPrefix, style: 'flex:1;' }),
   el('span', { class: 'muted', text: '→' }),
   el('input', { class: 'plex-map-dst mono', type: 'text', placeholder: '/share/Media/TV', value: plexPrefix, style: 'flex:1;' }),
   el('button', { class: 'btn sm', type: 'button', onclick: () => row.remove(), text: '×' })
  );
  return row;
 }

 function collectPlexMappingsFromDom() {
  return Array.from(document.querySelectorAll('#plex-mappings-list .plex-map-row')).map(r => ({
   monarr_prefix: r.querySelector('.plex-map-src')?.value?.trim() || '',
   plex_prefix: r.querySelector('.plex-map-dst')?.value?.trim() || '',
  })).filter(m => m.monarr_prefix && m.plex_prefix);
 }

 window.addPlexPathMappingRow = () => {
  const box = document.getElementById('plex-mappings-list');
  if (box) box.appendChild(makePlexMappingRow('', ''));
 };

 function updatePlexOAuthUi() {
  const btn = document.getElementById('plex-oauth-btn');
  const statusPill = document.getElementById('plex-oauth-status-pill');
  const st = state.plex.status;
  const phase = state.plex.oauthPhase || 'idle';
  const locked = Boolean(state.mutationsLocked);

  if (phase === 'starting') {
   if (statusPill) {
    statusPill.className = 'pill info';
    statusPill.textContent = 'Starting PIN...';
   }
   if (btn) {
    btn.className = 'btn sm';
    btn.textContent = 'Sign in with Plex';
    btn.disabled = true;
    btn.title = 'Requesting Plex PIN...';
   }
   return;
  }

  if (phase === 'polling') {
   if (statusPill) {
    statusPill.className = 'pill info';
    statusPill.textContent = 'Waiting for Plex...';
   }
   if (btn) btn.classList.add('hidden');
   return;
  }

  if (phase === 'authenticated') {
   if (statusPill) {
    statusPill.className = 'pill ok';
    statusPill.textContent = 'Plex Authorized';
   }
   if (btn) btn.classList.add('hidden');
   return;
  }

  if (phase === 'connecting') {
   if (statusPill) {
    statusPill.className = 'pill info';
    statusPill.textContent = 'Connecting...';
   }
   if (btn) btn.classList.add('hidden');
   return;
  }

  if (btn) btn.classList.remove('hidden');
  if (st?.configured && st.health?.state === 'connected') {
   if (statusPill) {
    statusPill.className = 'pill ok';
    statusPill.textContent = 'Signed In';
   }
   if (btn) {
    btn.className = 'btn sm' + (locked ? ' btn-locked' : '');
    btn.textContent = 'Reconnect Plex';
    btn.disabled = locked;
    btn.title = locked ? 'Disabled in Shadow Read-Only mode' : 'Re-authenticate with Plex.tv to refresh token or switch servers';
   }
  } else if (st?.configured && st.health?.state === 'auth_failed') {
   if (statusPill) {
    statusPill.className = 'pill bad';
    statusPill.textContent = 'Auth Failed';
   }
   if (btn) {
    btn.className = 'btn sm primary' + (locked ? ' btn-locked' : '');
    btn.textContent = 'Re-sign in with Plex';
    btn.disabled = locked;
    btn.title = locked ? 'Disabled in Shadow Read-Only mode' : 'Stored Plex token was rejected — sign in with Plex.tv again';
   }
  } else if (st?.configured) {
   if (statusPill) {
    statusPill.className = st.health?.state === 'degraded' ? 'pill warn' : 'pill info';
    statusPill.textContent = 'Token Stored';
   }
   if (btn) {
    btn.className = 'btn sm' + (locked ? ' btn-locked' : '');
    btn.textContent = 'Reconnect Plex';
    btn.disabled = locked;
    btn.title = locked ? 'Disabled in Shadow Read-Only mode' : 'Re-authenticate with Plex.tv to refresh token or switch servers';
   }
  } else {
   if (statusPill) {
    statusPill.className = 'pill hidden';
    statusPill.textContent = '';
   }
   if (btn) {
    btn.className = 'btn sm primary' + (locked ? ' btn-locked' : '');
    btn.textContent = 'Sign in with Plex';
    btn.disabled = locked;
    btn.title = locked ? 'Disabled in Shadow Read-Only mode' : 'Sign in with Plex.tv using PIN OAuth';
   }
  }
 }

 function cancelPlexPinOAuth() {
  if (state.plex.pinPollTimer) { clearInterval(state.plex.pinPollTimer); state.plex.pinPollTimer = null; }
  state.plex.pinId = null;
  state.plex.servers = [];
  state.plex.oauthPhase = 'idle';
  const box = document.getElementById('plex-oauth-box');
  if (box) {
   box.classList.add('hidden');
   box.replaceChildren();
  }
  updatePlexOAuthUi();
 }

 window.startPlexPinOAuth = async () => {
  if (state.mutationsLocked) {
   toast('Disabled in Shadow Read-Only mode', 'warn');
   return;
  }
  const box = document.getElementById('plex-oauth-box');
  if (state.plex.pinPollTimer) { clearInterval(state.plex.pinPollTimer); state.plex.pinPollTimer = null; }
  state.plex.oauthPhase = 'starting';
  updatePlexOAuthUi();
  try {
   const pin = await apiJson('/api/v1/plex/auth/pin', { method: 'POST' });
   state.plex.pinId = pin.id;
   state.plex.oauthPhase = 'polling';
   updatePlexOAuthUi();
   const safeAuth = safeHttpsUrl(pin.auth_url);
   if (box) {
    box.classList.remove('hidden');
    box.replaceChildren(
     el('div', { class: 'row', style: 'margin-bottom:6px;' },
      el('strong', { text: `PIN Code: ${pin.code}` }),
      pill('Waiting for Plex.tv sign-in...', 'info')
     ),
     el('div', { class: 'flex', style: 'gap:6px;' },
      safeAuth ? el('a', { class: 'btn sm primary', href: safeAuth, target: '_blank', rel: 'noopener noreferrer', text: 'Open Plex Sign-In Page' }) : null,
      el('button', { class: 'btn sm', type: 'button', onclick: () => cancelPlexPinOAuth(), text: 'Cancel' })
     )
    );
   }
   if (safeAuth) window.open(safeAuth, '_blank', 'noopener,noreferrer');
   state.plex.pinPollTimer = setInterval(async () => {
    try {
     const res = await apiJson(`/api/v1/plex/auth/pin/${encodeURIComponent(pin.id)}`);
     if (res.authenticated) {
      clearInterval(state.plex.pinPollTimer);
      state.plex.pinPollTimer = null;
      state.plex.servers = res.servers || [];
      state.plex.oauthPhase = 'authenticated';
      updatePlexOAuthUi();
      if (box) {
       const sel = state.plex.servers.length > 0
        ? el('select', { id: 'plex-oauth-server-sel', style: 'flex:1;' },
         ...state.plex.servers.map(srv => el('option', {
          value: srv.recommended_url || '',
          text: `${srv.name} (${srv.recommended_url || 'no URL'})`,
         }))
        )
        : null;
       const statusText = state.plex.servers.length > 0
        ? `Authenticated! Select your Plex server (${state.plex.servers.length} found):`
        : 'Authenticated! No Plex servers listed — click Connect Server to seal token for your configured Server URL:';
       box.replaceChildren(
        el('div', { class: 'small ok', style: 'margin-bottom:6px;', text: statusText }),
        el('div', { class: 'flex', style: 'gap:6px;' },
         sel,
         el('button', {
          id: 'plex-oauth-connect-btn',
          class: 'btn sm primary',
          type: 'button',
          onclick: () => connectPlexServer(pin.id, sel ? sel.value : ''),
          text: 'Connect Server',
         }),
         el('button', { class: 'btn sm', type: 'button', onclick: () => cancelPlexPinOAuth(), text: 'Cancel' })
        ),
        el('div', { id: 'plex-oauth-err', class: 'small bad hidden', style: 'margin-top:6px;' })
       );
      }
     }
    } catch (_) {}
   }, 2500);
  } catch (_) {
   state.plex.oauthPhase = 'idle';
   updatePlexOAuthUi();
  }
 };

 async function connectPlexServer(pinId, serverUrl) {
  const connectBtn = document.getElementById('plex-oauth-connect-btn');
  const errEl = document.getElementById('plex-oauth-err');
  state.plex.oauthPhase = 'connecting';
  updatePlexOAuthUi();
  if (connectBtn) {
   connectBtn.disabled = true;
   connectBtn.textContent = 'Connecting...';
  }
  if (errEl) {
   errEl.classList.add('hidden');
   errEl.textContent = '';
  }
  try {
   const q = new URLSearchParams({ apply: 'true', server_url: serverUrl || '' });
   const res = await apiJson(`/api/v1/plex/auth/pin/${encodeURIComponent(pinId)}?${q.toString()}`);
   if (res && res.applied) {
    toast('Plex server connected & token sealed in vault', 'ok');
    const urlInp = document.getElementById('plex-cfg-url');
    if (urlInp) urlInp.value = res.applied_url || serverUrl || '';
    state.plex.pinId = null;
    state.plex.servers = [];
    state.plex.oauthPhase = 'idle';
    const box = document.getElementById('plex-oauth-box');
    if (box) {
     box.classList.add('hidden');
     box.replaceChildren();
    }
    updatePlexOAuthUi();
    await loadPlexTab();
    await syncPlexIndexNow();
   } else {
    state.plex.oauthPhase = 'authenticated';
    updatePlexOAuthUi();
    if (connectBtn) {
     connectBtn.disabled = false;
     connectBtn.textContent = 'Connect Server';
    }
    if (errEl) {
     errEl.textContent = 'Plex credentials were not applied. Try again or save manually.';
     errEl.classList.remove('hidden');
    }
   }
  } catch (e) {
   state.plex.oauthPhase = 'authenticated';
   updatePlexOAuthUi();
   if (connectBtn) {
    connectBtn.disabled = false;
    connectBtn.textContent = 'Connect Server';
   }
   if (errEl) {
    errEl.textContent = (e && e.message) || 'Failed to connect Plex server';
    errEl.classList.remove('hidden');
   }
  }
 }

 window.testPlexConnection = async (btnEl = null) => {
  const prev = document.getElementById('plex-test-preview');
  await withBusyButton(btnEl, 'Testing...', async () => {
   try {
    const rawTok = document.getElementById('plex-cfg-token')?.value?.trim();
    const body = {
     url: document.getElementById('plex-cfg-url')?.value?.trim() || undefined,
     token: (rawTok && rawTok !== '[REDACTED]') ? rawTok : undefined,
     path_mappings: collectPlexMappingsFromDom(),
    };
    const res = await apiJson('/api/v1/plex/test', {
     method: 'POST',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify(body),
    });
    if (prev) {
     const id = res.identity || {};
     const previews = res.path_previews || [];
     prev.replaceChildren(
      el('div', { class: 'subbox view-stack', style: 'gap:6px;' },
       el('div', { class: 'flex', style: 'gap:6px;' },
        pill(`Connected: ${id.friendly_name || 'Plex'}`, 'ok'),
        pill(`v${id.version || '?'}`, 'info'),
        pill(`${(res.sections || []).length} sections`, 'muted')
       ),
       ...previews.map(p => el('div', { class: 'small row', style: 'gap:8px;' },
        el('span', { class: 'mono trunc', text: `${p.monarr_path} → ${p.mapped_plex_path}` }),
        pill(p.ok ? `Matches ${p.matched_section_title}` : 'No matching Plex section', p.ok ? 'ok' : 'warn')
       ))
      )
     );
    }
    toast('Plex connection verified', 'ok');
   } catch (e) {
    if (prev) prev.replaceChildren(el('div', { class: 'small bad', text: e.message || 'Test failed' }));
   }
  });
 };

 window.savePlexSettings = async (btnEl = null) => {
  await withBusyButton(btnEl, 'Saving...', async () => {
   try {
    const url = document.getElementById('plex-cfg-url')?.value?.trim();
    const tok = document.getElementById('plex-cfg-token')?.value?.trim();
    if (tok && tok !== '[REDACTED]') {
     await apiJson('/api/v1/secrets/plex.token', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ value: tok }),
     });
     document.getElementById('plex-cfg-token').value = '';
    }
    await apiJson('/api/v1/config', {
     method: 'PATCH',
     headers: { 'Content-Type': 'application/json' },
     body: JSON.stringify({
      plex: {
       enabled: Boolean(url),
       url: url || null,
       artwork_mode: document.getElementById('plex-cfg-artwork-mode')?.value || 'fallback',
       defer_maintenance_during_streams: Boolean(document.getElementById('plex-cfg-defer-maint')?.checked),
       path_mappings: collectPlexMappingsFromDom(),
      },
     }),
    });
    toast('Plex settings saved', 'ok');
    await loadPlexTab();
   } catch (_) {}
  });
 };

 window.syncPlexIndexNow = async () => {
  await withBusyButton('plex-sync-btn', 'Syncing...', async () => {
   const rep = await apiJson('/api/v1/plex/sync', { method: 'POST' });
   toast(`Synced ${rep.items_synced || 0} Plex items (${rep.matched_exact_guid || 0} exact matches)`, 'ok');
   await loadPlexTab();
  });
 };

 window.setPlexDriftBucket = (bucket) => {
  state.plex.driftBucket = bucket;
  document.querySelectorAll('#plex-drift-tabs .chip').forEach(c => {
   c.classList.toggle('active', c.dataset.drift === bucket);
  });
  renderPlexDriftTable();
 };

 function renderPlexDriftTable() {
  const box = document.getElementById('plex-drift-table');
  const sum = document.getElementById('plex-drift-summary');
  const drift = state.plex.drift;
  if (!box || !drift) return;
  const c = drift.counts || {};
  if (sum) {
   sum.textContent = `${c.total_matched || 0} matched · ${c.missing_in_plex || 0} missing · ${c.unmatched_in_plex || 0} unmatched · ${c.plex_only || 0} Plex-only · ${c.stale_in_plex || 0} stale`;
  }
  const bucket = state.plex.driftBucket || 'missing_in_plex';
  const rows = drift[bucket] || [];
  if (rows.length === 0) {
   box.replaceChildren(el('div', { class: 'small ok', text: 'Zero drift in this category.' }));
   return;
  }
  box.replaceChildren(
   el('table', { class: 'data-table' },
    el('thead', {}, el('tr', {},
     el('th', { text: 'Title' }),
     el('th', { text: 'Path / Detail' }),
     el('th', { text: 'Action' })
    )),
    el('tbody', {}, ...rows.slice(0, 100).map(r => {
     const scanPath = r.scan_path || r.file_path || '';
     const rTitle = cleanTitleDisplay(r.title || '-');
     const rShowYear = Boolean(r.year && !/\(\d{4}\)\s*$/.test(rTitle));
     return el('tr', {},
      el('td', {}, el('strong', { text: rTitle }), rShowYear ? el('span', { class: 'small muted', text: ` (${r.year})` }) : null),
      el('td', { class: 'mono small trunc', text: r.reason || scanPath || '-' }),
      el('td', {}, scanPath ? el('button', { type: 'button', class: 'btn sm', onclick: (ev) => withBusyButton(ev.currentTarget, 'Scanning...', () => scanPlexFolder(scanPath, r.section_key || null)), text: 'Scan Folder' }) : el('span', { class: 'muted', text: '-' }))
     );
    }))
   )
  );
 }

 async function scanPlexFolder(path, sectionKey) {
  try {
   const res = await apiJson('/api/v1/plex/scan', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ path, section_key: sectionKey, dry_run: false }),
   });
   toast(`Triggered Plex scan on section ${res.section_key || '?'}`, 'ok');
   if (state.activeTab === 'plex') loadPlexTab();
  } catch (_) {}
 }

 window.loadPlexTab = loadPlexTab;

 // ---- ZERO-CONFIG *ARR TRANSITION STUDIO ----
 const TX_STATE = {
  status: null,
  activeArtifact: 'monarr_toml',
  selectedDomains: new Set(['tv', 'movies', 'indexers', 'compat_shims']),
  compatShims: true,
  migrateTransfers: false,
  secretDrafts: {},
 };

 const TX_DOMAINS = [
  ['tv', 'TV (Sonarr)'],
  ['movies', 'Movies (Radarr)'],
  ['music', 'Music (Lidarr)'],
  ['books', 'Books (Readarr/Chaptarr)'],
  ['subtitles', 'Subtitles (Bazarr)'],
  ['indexers', 'Indexers (Prowlarr/Jackett)'],
  ['racer', 'IRC Racer (autobrr)'],
  ['crossseed', 'Cross-Seed'],
  ['requests', 'Requests (Seerr)'],
  ['retention', 'Retention (Maintainerr)'],
  ['transfers', 'BT Clients (qBit/Transmission)'],
  ['plex', 'Plex Sync'],
  ['compat_shims', 'Compat Shims (/sonarr /radarr /qbit)'],
 ];

 async function loadOverviewTransitionBanner() {
  const banner = document.getElementById('overview-transition-banner');
  if (!banner) return;
  try {
   const st = await apiJson('/api/v1/transition/status');
   TX_STATE.status = st;
   const phase = st.phase || 'idle';
   const show = Boolean(st.first_boot_recommended) || ['discovered', 'shadow_synced', 'parity_verified', 'cutover_ready'].includes(phase);
   if (!show) {
    banner.classList.add('hidden');
    return;
   }
   banner.classList.remove('hidden');
   const msg = st.first_boot_recommended
    ? 'Already running Sonarr, Radarr, Prowlarr, qBittorrent, Plex, or autobrr? Auto-discover your stack and migrate with zero manual TOML editing.'
    : `Transition Studio is in phase "${phase}". Review Parity Scorecard or complete cutover.`;
   banner.replaceChildren(
    el('div', { style: 'min-width:220px;flex:1;' },
     el('div', { class: 'flex', style: 'gap:8px;flex-wrap:wrap;' },
      pill(st.first_boot_recommended ? 'Zero-Config Import' : `Transition: ${phase}`, 'info'),
      el('strong', { text: st.first_boot_recommended ? 'Migrate Your Existing *arr Stack in 1 Click' : 'Resume *arr Transition' })
     ),
     el('div', { class: 'small muted', style: 'margin-top:3px;', text: msg })
    ),
    el('div', { class: 'flex', style: 'gap:8px;flex-shrink:0;' },
     el('button', { class: 'btn sm primary', type: 'button', text: 'Open Transition Studio', onclick: () => window.showTab('transition') }),
     el('button', { class: 'btn sm', type: 'button', text: 'Auto-Discover Now', onclick: () => { window.showTab('transition'); runTransitionDiscover(); } })
    )
   );
  } catch (_) {
   banner.classList.add('hidden');
  }
 }

 async function loadTransitionStudio() {
  try {
   const st = await apiJson('/api/v1/transition/status');
   TX_STATE.status = st;
   renderTransitionStudio();
  } catch (e) {
   toast(`Transition status error: ${e.message || e}`, 'err');
  }
 }

 function renderTransitionStudio() {
  const st = TX_STATE.status || { phase: 'idle', vault_secrets_count: 0 };
  const phase = st.phase || 'idle';
  const phasePill = document.getElementById('tx-phase-pill');
  if (phasePill) {
   phasePill.textContent = phase;
   phasePill.className = 'pill ' + (phase === 'cut_over' ? 'ok' : (phase === 'idle' ? 'muted' : 'info'));
  }
  const vaultPill = document.getElementById('tx-vault-pill');
  if (vaultPill) vaultPill.textContent = `${st.vault_secrets_count || 0} vault secrets sealed`;

  const stepper = document.getElementById('tx-stepper');
  if (stepper) {
   const order = { idle: 0, discovered: 1, shadow_synced: 2, parity_verified: 3, cutover_ready: 3, cut_over: 4, rolled_back: 2 };
   const cur = order[phase] ?? 0;
   const steps = [
    ['1. Discover & Verify Hardlinks', 'Docker, Compose, Unraid & local DBs', 1],
    ['2. Safe Shadow Sync', 'Dry-run / Read-only parallel sync', 2],
    ['3. Parity Scorecard', 'Catalog, profiles, indexers & whitelist', 3],
    ['4. Progressive Cutover', 'Flip domains & preserve API keys', 4],
   ];
   stepper.replaceChildren(...steps.map(([title, sub, idx]) => {
    const cls = cur >= idx ? 'tx-step-pill done' : (cur + 1 === idx ? 'tx-step-pill active' : 'tx-step-pill');
    return el('div', { class: cls },
     el('strong', { style: 'font-size:13px;', text: title }),
     el('span', { class: 'small muted', text: sub })
    );
   }));
  }

  renderTransitionDiscovery(st.discovery || null, st.topology || null);
  renderTransitionPlanAndArtifacts(st.plan || null);
  renderTransitionParity(st.parity || null);
  renderTransitionCutoverControls(st);
 }

 function renderTransitionDiscovery(disc, topo) {
  const promptBox = document.getElementById('tx-secrets-prompt-box');
  const appsBox = document.getElementById('tx-apps-container');
  const topoBox = document.getElementById('tx-topology-container');
  if (!appsBox || !topoBox || !promptBox) return;

  if (!disc) {
   promptBox.classList.add('hidden');
   appsBox.replaceChildren(el('div', { class: 'small muted', text: 'Click "1. Auto-Discover Stack" above to inspect Docker containers, docker-compose files, Unraid XMLs, and local *arr configs/DBs (strictly read-only).' }));
   topoBox.replaceChildren();
   return;
  }

  const unresolved = Array.isArray(disc.unresolved_secrets) ? disc.unresolved_secrets : [];
  if (unresolved.length > 0) {
   promptBox.classList.remove('hidden');
   promptBox.replaceChildren(
    el('div', { class: 'row', style: 'margin-bottom:8px;' },
     el('strong', { text: `${unresolved.length} Credential(s) Need Manual Entry (Sealed Directly to AES-256-GCM Vault)` }),
     el('button', { class: 'btn sm primary', type: 'button', text: 'Seal Entered Secrets', onclick: () => submitTransitionSecrets(unresolved) })
    ),
    ...unresolved.map(u => el('div', { class: 'flex', style: 'gap:8px;margin-top:6px;flex-wrap:wrap;align-items:center;' },
     el('span', { class: 'small', style: 'min-width:190px;', text: `${u.app_name} (${u.field})` }),
     el('input', {
      type: 'password',
      placeholder: u.reason || u.vault_key,
      style: 'flex:1;min-width:220px;',
      oninput: (ev) => { TX_STATE.secretDrafts[u.vault_key] = ev.target.value; }
     })
    ))
   );
  } else {
   promptBox.classList.add('hidden');
   promptBox.replaceChildren();
  }

  const apps = Array.isArray(disc.apps) ? disc.apps : [];
  if (apps.length === 0) {
   appsBox.replaceChildren(el('div', { class: 'small muted', text: 'No upstream *arr or media apps found yet. Add an extra config folder or remote URL above and re-scan.' }));
  } else {
   const famLabels = {
    core_arr: 'Core *arr & Indexers',
    download_clients: 'Download Clients',
    media_and_companions: 'Media & Companions',
    extended_arr: 'Extended *arr',
   };
   const groups = {};
   for (const a of apps) {
    const f = a.family || 'core_arr';
    if (!groups[f]) groups[f] = [];
    groups[f].push(a);
   }
   const nodes = Object.entries(groups).map(([fam, list]) =>
    el('div', {},
     el('div', { class: 'small muted', style: 'font-weight:600;margin-bottom:6px;text-transform:uppercase;', text: famLabels[fam] || fam }),
     el('div', { class: 'tx-family-grid' },
      ...list.map(a => {
       const authStatus = (a.auth_status && a.auth_status.status) || 'no_auth_required';
       const authTone = authStatus === 'needs_manual_secret' ? 'warn' : (authStatus === 'no_auth_required' ? 'muted' : 'ok');
       const authText = authStatus === 'harvested_from_config' ? 'Config Vaulted' : (authStatus === 'harvested_from_db' ? 'DB Vaulted' : (authStatus === 'needs_manual_secret' ? 'Needs Secret' : 'No Auth'));
       return el('div', { class: 'tx-app-card' },
        el('div', { class: 'row' },
         el('strong', { text: a.name || a.kind }),
         el('div', { class: 'flex', style: 'gap:4px;' },
          pill(a.reachable ? 'live' : 'offline', a.reachable ? 'ok' : 'muted'),
          pill(authText, authTone)
         )
        ),
        el('div', { class: 'small muted mono trunc', text: a.url || a.config_dir || a.compose_file || '-' }),
        el('div', { class: 'small muted', text: `Sources: ${(a.sources || []).join(', ')}` })
       );
      })
     )
    )
   );
   appsBox.replaceChildren(...nodes);
  }

  // Topology & Hardlink Proof table
  const hl = (topo && Array.isArray(topo.hardlink_checks)) ? topo.hardlink_checks : [];
  const wl = (topo && Array.isArray(topo.whitelist_checks)) ? topo.whitelist_checks : [];
  const issues = (topo && Array.isArray(topo.path_issues)) ? topo.path_issues : [];
  const topoChildren = [];
  if (hl.length > 0) {
   topoChildren.push(
    el('div', { style: 'font-weight:600;margin-bottom:6px;', text: 'Mount & Hardlink Proof' }),
    el('div', { class: 'table-wrap' },
     el('table', {},
      el('thead', {}, el('tr', {}, el('th', { text: 'Domain' }), el('th', { text: 'Download Path' }), el('th', { text: 'Library Path' }), el('th', { text: 'Hardlink Status' }))),
      el('tbody', {}, ...hl.map(h => el('tr', {},
       el('td', { text: h.domain }),
       el('td', { class: 'mono small', text: h.download_path }),
       el('td', { class: 'mono small', text: h.library_path }),
       el('td', {}, pill(h.status === 'verified_same_fs' ? 'Same FS (Instant Hardlink)' : (h.status === 'cross_filesystem_copy' ? 'Cross-FS (Copy Warning)' : 'Unreachable'), h.status === 'verified_same_fs' ? 'ok' : 'warn'))
      )))
     )
    )
   );
  }
  if (wl.length > 0) {
   topoChildren.push(
    el('div', { class: 'hint-box', style: 'margin-top:8px;', text: wl.map(w => w.reason).join(' | ') })
   );
  }
  if (issues.length > 0) {
   topoChildren.push(
    el('div', { class: 'hint-box', style: 'margin-top:8px;', text: issues.map(i => `${i.issue} -> ${i.fix_hint}`).join(' | ') })
   );
  }
  topoBox.replaceChildren(...topoChildren);
 }

 function renderTransitionPlanAndArtifacts(plan) {
  const sumBox = document.getElementById('tx-plan-summary');
  const tabsBox = document.getElementById('tx-artifact-tabs');
  const pre = document.getElementById('tx-artifact-pre');
  if (!sumBox || !tabsBox || !pre) return;
  if (!plan) {
   sumBox.replaceChildren(el('div', { class: 'small muted', text: 'No transition plan synthesized yet.' }));
   tabsBox.replaceChildren();
   pre.textContent = 'Run Auto-Discover to generate secret-free monarr.toml, docker-compose.monarr.yml, and proxy snippets.';
   return;
  }
  const notes = Array.isArray(plan.summary_notes) ? plan.summary_notes : [];
  const mods = Array.isArray(plan.recommended_modules) ? plan.recommended_modules : [];
  sumBox.replaceChildren(
   ...notes.map(n => el('div', { class: 'small', text: n })),
   el('div', { class: 'flex', style: 'gap:6px;flex-wrap:wrap;' }, ...mods.map(m => pill(m, 'info')))
  );

  const artTabs = [
   ['monarr_toml', 'monarr.toml'],
   ['docker_compose_yml', 'docker-compose.yml'],
   ['caddy_snippet', 'Caddy'],
   ['nginx_snippet', 'Nginx'],
   ['traefik_snippet', 'Traefik'],
  ];
  tabsBox.replaceChildren(...artTabs.map(([k, lbl]) => el('button', {
   type: 'button',
   class: 'btn sm' + (TX_STATE.activeArtifact === k ? ' primary' : ''),
   text: lbl,
   onclick: () => { TX_STATE.activeArtifact = k; renderTransitionPlanAndArtifacts(plan); }
  })));
  const art = plan.artifacts || {};
  pre.textContent = art[TX_STATE.activeArtifact] || '';
 }

 function renderTransitionParity(parity) {
  const box = document.getElementById('tx-parity-container');
  if (!box) return;
  if (!parity || !Array.isArray(parity.dimensions)) {
   box.replaceChildren(el('div', { class: 'small muted', text: 'Run Shadow Sync or Parity Check to inspect migration parity across catalog, rules, indexers, hardlinks, and secrets.' }));
   return;
  }
  const badgeTone = parity.readiness === 'ready' ? 'ok' : (parity.readiness === 'ready_with_warnings' ? 'warn' : 'bad');
  const children = [
   el('div', { class: 'row' },
    el('strong', { style: 'font-size:18px;', text: `Overall Score: ${parity.overall_score ?? 0}%` }),
    pill(parity.readiness || 'unknown', badgeTone)
   ),
   ...parity.dimensions.map(d => el('div', { class: 'cutover-check-row' },
    pill((d.badge || 'warn').toUpperCase(), d.badge === 'pass' ? 'ok' : (d.badge === 'fail' ? 'bad' : 'warn')),
    el('strong', { style: 'min-width:170px;', text: d.label }),
    el('span', { class: 'cutover-check-detail', text: d.detail })
   ))
  ];
  if (Array.isArray(parity.blockers) && parity.blockers.length > 0) {
   children.push(el('div', { class: 'hint-box', text: `Blockers: ${parity.blockers.join(' | ')}` }));
  }
  if (Array.isArray(parity.warnings) && parity.warnings.length > 0) {
   children.push(el('div', { class: 'small muted', text: `Warnings: ${parity.warnings.join(' | ')}` }));
  }
  box.replaceChildren(...children);
 }

 function renderTransitionCutoverControls(st) {
  const ctrlBox = document.getElementById('tx-cutover-controls');
  if (!ctrlBox) return;
  const snaps = Array.isArray(st.snapshots) ? st.snapshots : [];
  ctrlBox.replaceChildren(
   el('div', { class: 'tx-domain-grid' },
    ...TX_DOMAINS.map(([key, label]) => el('label', { class: 'tx-domain-chip' },
     el('input', {
      type: 'checkbox',
      checked: TX_STATE.selectedDomains.has(key),
      onchange: (ev) => {
       if (ev.target.checked) TX_STATE.selectedDomains.add(key);
       else TX_STATE.selectedDomains.delete(key);
      }
     }),
     el('span', { text: label })
    ))
   ),
   el('div', { class: 'flex', style: 'gap:14px;flex-wrap:wrap;align-items:center;' },
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' },
     el('input', {
      type: 'checkbox',
      checked: TX_STATE.compatShims,
      onchange: (ev) => { TX_STATE.compatShims = ev.target.checked; }
     }),
     el('span', { text: 'Reuse legacy Sonarr/Radarr API keys on /sonarr & /radarr compat shims' })
    ),
    el('label', { class: 'small flex', style: 'gap:6px;align-items:center;' },
     el('input', {
      type: 'checkbox',
      checked: TX_STATE.migrateTransfers,
      onchange: (ev) => { TX_STATE.migrateTransfers = ev.target.checked; }
     }),
     el('span', { text: 'Also hand off non-whitelist qBit torrents to native_bt (strict-whitelist trackers stay on qBit)' })
    ),
    el('span', { class: 'small muted mono', text: `Rollback snapshots available: ${snaps.length}` })
   )
  );
 }

 async function runTransitionDiscover() {
  const btn = document.getElementById('tx-discover-btn');
  const rootsRaw = (document.getElementById('tx-extra-roots') || {}).value || '';
  const remoteRaw = (document.getElementById('tx-remote-spec') || {}).value || '';
  const probeLocal = (document.getElementById('tx-probe-localhost') || { checked: true }).checked;
  const search_roots = rootsRaw.split(',').map(s => s.trim()).filter(Boolean);
  const remote_apps = remoteRaw.split(',').map(s => s.trim()).filter(Boolean).map(spec => {
   const idx = spec.indexOf('=');
   if (idx <= 0) return null;
   return { kind: spec.slice(0, idx).trim(), url: spec.slice(idx + 1).trim() };
  }).filter(Boolean);

  await withBusyButton(btn, 'Scanning...', async () => {
   const res = await apiJson('/api/v1/transition/discover', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ search_roots, probe_localhost: probeLocal, use_default_paths: true, remote_apps }),
   });
   toast(`Discovered ${(res.discovery && res.discovery.apps ? res.discovery.apps.length : 0)} app(s); sealed ${(res.discovery ? res.discovery.secrets_sealed_count : 0)} secret(s)`, 'ok');
   await loadTransitionStudio();
  });
 }

 async function submitTransitionSecrets(unresolved) {
  const secrets = unresolved
   .map(u => ({ key: u.vault_key, label: `${u.app_name} ${u.field}`, value: (TX_STATE.secretDrafts[u.vault_key] || '').trim() }))
   .filter(s => s.value.length > 0);
  if (secrets.length === 0) {
   toast('Enter at least one credential first', 'warn');
   return;
  }
  try {
   const res = await apiJson('/api/v1/transition/secrets', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ secrets }),
   });
   TX_STATE.secretDrafts = {};
   toast(`Sealed ${res.sealed_count || 0} secret(s) into AES-256-GCM vault`, 'ok');
   await loadTransitionStudio();
  } catch (e) {
   toast(`Vault save failed: ${e.message || e}`, 'err');
  }
 }

 async function runTransitionShadowSync() {
  const btn = document.getElementById('tx-shadow-btn');
  await withBusyButton(btn, 'Shadow Syncing...', async () => {
   const res = await apiJson('/api/v1/transition/shadow', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ dry_run: false }),
   });
   toast(`Shadow Sync complete (${res.native_indexers_loaded || 0} native indexers active)`, 'ok');
   await loadTransitionStudio();
  });
 }

 async function runTransitionParity() {
  const btn = document.getElementById('tx-parity-btn');
  await withBusyButton(btn, 'Checking...', async () => {
   const res = await apiJson('/api/v1/transition/parity', { method: 'POST' });
   const score = res.parity ? res.parity.overall_score : 0;
   toast(`Parity Scorecard: ${score}%`, 'ok');
   await loadTransitionStudio();
  });
 }

 async function runTransitionCutover(dryRun) {
  try {
   const res = await apiJson('/api/v1/transition/cutover', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
     domains: Array.from(TX_STATE.selectedDomains),
     enable_compat_shims: TX_STATE.compatShims,
     migrate_non_whitelist_transfers: TX_STATE.migrateTransfers,
     dry_run: dryRun,
    }),
   });
   const outBox = document.getElementById('tx-cutover-output');
   if (outBox) {
    const stops = (res.stop_commands || []).map(c => c.stop_command).join('\n');
    outBox.replaceChildren(
     el('div', { class: 'hint-box', text: dryRun ? 'Dry-run preview (no changes applied yet). Review stop commands below.' : `Cutover applied! Snapshot ${res.snapshot_id || ''} saved. Run the stop commands below on your host to prevent split-brain.` }),
     el('div', { class: 'row' },
      el('strong', { text: 'Stop Legacy Services Runbook' }),
      el('button', { class: 'btn sm', type: 'button', text: 'Copy Commands', onclick: () => copyTextWithToast(stops || '# No legacy stop commands needed', 'stop commands') })
     ),
     el('pre', { class: 'tx-code-pre', text: stops || '# No legacy apps selected for stop.' })
    );
   }
   toast(dryRun ? 'Cutover preview ready' : 'Cutover executed!', dryRun ? 'info' : 'ok');
   if (!dryRun) await loadTransitionStudio();
  } catch (e) {
   toast(`Cutover failed: ${e.message || e}`, 'err');
  }
 }

 async function runTransitionRollback(dryRun) {
  try {
   const res = await apiJson('/api/v1/transition/rollback', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ dry_run: dryRun }),
   });
   const outBox = document.getElementById('tx-cutover-output');
   if (outBox) {
    const starts = (res.restart_commands || []).map(c => c.start_command).join('\n');
    outBox.replaceChildren(
     el('div', { class: 'hint-box', text: res.note || 'Rolled back cleanly.' }),
     el('pre', { class: 'tx-code-pre', text: starts || '# Legacy services unchanged.' })
    );
   }
   toast(`Rolled back to snapshot ${res.snapshot_label || ''}`, 'ok');
   await loadTransitionStudio();
  } catch (e) {
   toast(`Rollback failed: ${e.message || e}`, 'err');
  }
 }

 function copyActiveTransitionArtifact() {
  const pre = document.getElementById('tx-artifact-pre');
  if (pre) copyTextWithToast(pre.textContent || '', TX_STATE.activeArtifact);
 }

 window.loadTransitionStudio = loadTransitionStudio;
 window.runTransitionDiscover = runTransitionDiscover;
 window.runTransitionShadowSync = runTransitionShadowSync;
 window.runTransitionParity = runTransitionParity;
 window.runTransitionCutover = runTransitionCutover;
 window.runTransitionRollback = runTransitionRollback;
 window.copyActiveTransitionArtifact = copyActiveTransitionArtifact;
})();
