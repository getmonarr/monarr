const LIMIT = 5;
const PREVIEW_TTL_MS = 5 * 60 * 1000;
const REV_RE = /^[0-9a-f]{64}$/;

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

function safeErrorMessage(status) {
  if (status === 409) {
    return 'The wanted list changed since this preview was created. Refresh preview before running a live search.';
  }
  if (status === 401 || status === 403) {
    return 'Administrator sign-in is required to run backlog search.';
  }
  if (status === 400 || status === 422) {
    return 'The backlog search request was rejected.';
  }
  if (status === 429) {
    return 'Too many search requests. Wait a moment and try again.';
  }
  if (status === 503) {
    return 'Backlog search is currently unavailable.';
  }
  return 'Backlog search request failed (' + status + ').';
}

async function api(path, options = {}) {
  const headers = new Headers(options.headers);
  const bearer = token();
  if (bearer) headers.set('Authorization', 'Bearer ' + bearer);
  const method = String(options.method || 'GET').toUpperCase();
  const isMutation = method !== 'GET' && method !== 'HEAD';
  const response = await fetch(path, {
    ...options,
    ...(isMutation ? {referrerPolicy: 'origin'} : {}),
    headers,
    mode: 'same-origin',
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'error',
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    const err = new Error(safeErrorMessage(response.status));
    err.status = response.status;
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

function normalizeMode(backlog) {
  if (backlog === 'missing' || backlog === 'cutoff') return backlog;
  return null;
}

function normalizeKind(kind) {
  return kind === 'movie' ? 'movie' : 'tv';
}

function matchWantedLabel(listingItems, item, kind, index) {
  const fallback = (kind === 'tv' ? 'TV episode #' : 'Movie #') + (index + 1);
  if (!Array.isArray(listingItems) || typeof item?.catalog_item_id !== 'string' || !item.catalog_item_id) {
    return fallback;
  }
  const wantNode = typeof item.node_id === 'string' && item.node_id ? item.node_id : null;
  const match = listingItems.find(row => {
    if (!row || typeof row !== 'object') return false;
    const rowCat = typeof row.catalog_item_id === 'string'
      ? row.catalog_item_id
      : (typeof row.id === 'string' ? row.id : null);
    if (rowCat !== item.catalog_item_id) return false;
    const rowNode = typeof row.node_id === 'string' && row.node_id ? row.node_id : null;
    return wantNode ? rowNode === wantNode : rowNode === null;
  });
  if (!match) return fallback;

  if (kind === 'tv') {
    const rawSeries = typeof match.series_title === 'string' ? match.series_title.trim() : '';
    const rawTitle = typeof match.title === 'string' ? match.title.trim() : '';
    const rawEpTitle = typeof match.episode_title === 'string' ? match.episode_title.trim() : '';
    const series = rawSeries || rawTitle;
    const season = Number.isInteger(match.season_number) && match.season_number >= 0
      ? match.season_number
      : (Number.isInteger(match.season) && match.season >= 0 ? match.season : null);
    const episode = Number.isInteger(match.episode_number) && match.episode_number >= 0
      ? match.episode_number
      : (Number.isInteger(match.episode) && match.episode >= 0 ? match.episode : null);
    const code = season !== null && episode !== null
      ? 'S' + String(season).padStart(2, '0') + 'E' + String(episode).padStart(2, '0')
      : '';
    const epTitleCandidate = rawEpTitle || (rawSeries ? rawTitle : '');
    const epTitle = epTitleCandidate && epTitleCandidate !== series ? epTitleCandidate : '';
    const label = [series, code, epTitle].filter(Boolean).join(' · ');
    return label || fallback;
  }

  const title = typeof match.title === 'string' ? match.title.trim() : '';
  if (!title) return fallback;
  const year = Number.isInteger(match.year) && match.year > 1800 ? ' (' + match.year + ')' : '';
  return title + year;
}

function outcomeMeta(outcome) {
  switch (outcome) {
    case 'preview':
      return {label: 'Ready', cls: 'badge info'};
    case 'grabbed':
      return {label: 'Grabbed', cls: 'badge ok'};
    case 'held':
      return {label: 'Held', cls: 'badge warn'};
    case 'no_match':
      return {label: 'Unmatched', cls: 'badge danger'};
    default:
      return {label: 'Pending', cls: 'badge'};
  }
}

function summarizeOutcomes(items) {
  const counts = {preview: 0, grabbed: 0, held: 0, no_match: 0, other: 0};
  for (const item of items) {
    if (item && Object.prototype.hasOwnProperty.call(counts, item.outcome)) {
      counts[item.outcome] += 1;
    } else {
      counts.other += 1;
    }
  }
  return counts;
}

let currentClose = null;

export async function openBacklog({backlog, kind} = {}) {
  if (currentClose) currentClose();

  const mode = normalizeMode(backlog);
  if (!mode) throw new Error('Unsupported backlog mode.');

  let activeKind = normalizeKind(kind);
  const returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;

  const dialog = el('dialog', 'modal-card fg-1');
  const titleId = 'monarr-backlog-title';
  dialog.setAttribute('aria-labelledby', titleId);

  const head = el('div', 'modal-head');
  const titleWrap = el('div', 'stack g-2');
  const titleEl = el('h2', 'card-title', mode === 'cutoff' ? 'Cutoff backlog search' : 'Missing backlog search');
  titleEl.id = titleId;
  const subEl = el('p', 'card-sub', 'Preview matching items first, then confirm to run live automation.');
  titleWrap.append(titleEl, subEl);
  const closeTopBtn = el('button', 'btn sm', 'Close');
  closeTopBtn.type = 'button';
  closeTopBtn.setAttribute('aria-label', 'Close backlog search dialog');
  head.append(titleWrap, closeTopBtn);

  const body = el('div', 'modal-body');

  const controlsRow = el('div', 'row');
  const kindGroup = el('div', 'segmented');
  kindGroup.setAttribute('role', 'group');
  kindGroup.setAttribute('aria-label', 'Media kind');
  const tvBtn = el('button', 'seg-btn', 'TV');
  tvBtn.type = 'button';
  const movieBtn = el('button', 'seg-btn', 'Movies');
  movieBtn.type = 'button';
  kindGroup.append(tvBtn, movieBtn);

  const refreshBtn = el('button', 'btn sm', 'Refresh preview');
  refreshBtn.type = 'button';
  controlsRow.append(kindGroup, refreshBtn);

  const statusBanner = el('div', 'banner info', 'Loading preview…');
  statusBanner.setAttribute('role', 'status');
  statusBanner.setAttribute('aria-live', 'polite');

  const countsRow = el('div', 'flex wrap g-8');
  const listEl = el('div', 'ops-scroll-list');

  const confirmBox = el('div', 'banner warn');
  const confirmText = el('span', 'fs-sm');
  const confirmBtn = el('button', 'btn warning');
  confirmBtn.type = 'button';
  confirmBox.append(confirmText, confirmBtn);
  confirmBox.hidden = true;

  body.append(controlsRow, statusBanner, countsRow, listEl, confirmBox);

  const foot = el('div', 'modal-foot');
  const pageHint = el('span', 'field-hint');
  const firstPageBtn = el('button', 'btn sm', 'First page');
  firstPageBtn.type = 'button';
  const nextPageBtn = el('button', 'btn sm', 'Next page');
  nextPageBtn.type = 'button';
  const closeFootBtn = el('button', 'btn sm ghost', 'Close');
  closeFootBtn.type = 'button';
  foot.append(pageHint, firstPageBtn, nextPageBtn, closeFootBtn);

  dialog.append(head, body, foot);
  document.body.append(dialog);
  dialog.showModal();
  closeTopBtn.focus();

  let closed = false;
  let seq = 0;
  let controller = null;
  let preview = null;
  let lastResult = null;
  let currentAfter = null;
  const listings = {tv: null, movie: null};

  function abortPending() {
    if (controller) {
      controller.abort();
      controller = null;
    }
  }

  function closeDialog() {
    if (closed) return;
    closed = true;
    if (currentClose === closeDialog) currentClose = null;
    abortPending();
    if (dialog.open) dialog.close();
    dialog.remove();
    if (returnFocus && returnFocus.isConnected) returnFocus.focus();
  }

  currentClose = closeDialog;
  closeTopBtn.onclick = closeDialog;
  closeFootBtn.onclick = closeDialog;
  dialog.onclose = closeDialog;
  dialog.onclick = e => {
    if (e.target !== dialog) return;
    const rect = dialog.getBoundingClientRect();
    if (e.clientX < rect.left || e.clientX > rect.right || e.clientY < rect.top || e.clientY > rect.bottom) {
      closeDialog();
    }
  };

  function isValidPreview(p) {
    return Boolean(
      !closed &&
      p &&
      !p.consumed &&
      p.kind === activeKind &&
      p.cutoff === (mode === 'cutoff') &&
      REV_RE.test(p.selectionRevision) &&
      Array.isArray(p.items) &&
      p.items.length > 0 &&
      Date.now() - p.fetchedAt <= PREVIEW_TTL_MS
    );
  }

  function syncKindButtons() {
    tvBtn.className = activeKind === 'tv' ? 'seg-btn active' : 'seg-btn';
    tvBtn.setAttribute('aria-pressed', String(activeKind === 'tv'));
    movieBtn.className = activeKind === 'movie' ? 'seg-btn active' : 'seg-btn';
    movieBtn.setAttribute('aria-pressed', String(activeKind === 'movie'));
  }

  function renderCounts(items) {
    countsRow.replaceChildren();
    if (!items.length) return;
    const c = summarizeOutcomes(items);
    countsRow.append(el('span', 'badge', 'Batch: ' + items.length));
    if (c.preview) countsRow.append(el('span', 'badge info', 'Ready: ' + c.preview));
    if (c.grabbed) countsRow.append(el('span', 'badge ok', 'Grabbed: ' + c.grabbed));
    if (c.held) countsRow.append(el('span', 'badge warn', 'Held: ' + c.held));
    if (c.no_match) countsRow.append(el('span', 'badge danger', 'Unmatched: ' + c.no_match));
  }

  function renderItems(items, renderKind) {
    listEl.replaceChildren();
    if (!items.length) {
      const empty = el('div', 'empty-state');
      empty.append(el('span', 'fs-sm fg-2', 'No ' + (renderKind === 'tv' ? 'TV' : 'movie') + ' items in this ' + mode + ' page.'));
      listEl.append(empty);
      return;
    }
    const listingItems = listings[renderKind];
    items.forEach((item, index) => {
      const row = el('div', 'ops-job-row');
      const top = el('div', 'row');
      const label = el('span', 'fw-600 fs-sm sensitive-text trunc', matchWantedLabel(listingItems, item, renderKind, index));
      const meta = outcomeMeta(item?.outcome);
      const badge = el('span', meta.cls, meta.label);
      top.append(label, badge);
      row.append(top);
      listEl.append(row);
    });
  }

  function syncControls() {
    syncKindButtons();
    const busy = controller !== null;
    tvBtn.disabled = busy;
    movieBtn.disabled = busy;
    refreshBtn.disabled = busy;

    const canLive = !busy && isValidPreview(preview);
    confirmBox.hidden = !canLive;
    confirmBtn.disabled = !canLive;
    if (canLive) {
      const n = preview.items.length;
      const dlWord = n === 1 ? 'download' : 'downloads';
      confirmText.textContent = 'Confirmation required before live search:';
      confirmBtn.textContent = 'Run live search (enabled automation can search and add up to ' + n + ' ' + dlWord + ')';
    }

    const activeState = preview || lastResult;
    const hasMore = Boolean(!busy && activeState && activeState.hasMore && activeState.nextAfter);
    nextPageBtn.disabled = !hasMore;
    firstPageBtn.disabled = busy || !currentAfter;
    pageHint.textContent = currentAfter ? 'Showing next page' : 'First page';
  }

  async function loadListing(targetKind, mySeq, signal) {
    if (listings[targetKind]) return;
    try {
      const data = await api('/api/v1/wanted/' + mode + '?kind=' + encodeURIComponent(targetKind), {signal});
      if (closed || mySeq !== seq) return;
      if (Array.isArray(data?.items)) {
        listings[targetKind] = data.items;
        const shown = preview || lastResult;
        if (shown && shown.kind === targetKind) renderItems(shown.items, targetKind);
      }
    } catch (_) {
      // Friendly numbered entries remain if listing is unavailable.
    }
  }

  async function runPreview(afterCursor = null) {
    if (closed) return;
    abortPending();
    const mySeq = ++seq;
    const ctrl = new AbortController();
    controller = ctrl;
    preview = null;
    lastResult = null;
    currentAfter = afterCursor;

    statusBanner.className = 'banner info';
    statusBanner.textContent = 'Loading ' + (activeKind === 'tv' ? 'TV' : 'movie') + ' preview…';
    countsRow.replaceChildren();
    listEl.replaceChildren();
    syncControls();

    loadListing(activeKind, mySeq, ctrl.signal);

    try {
      const body = {
        kind: activeKind,
        limit: LIMIT,
        preview_only: true,
        ...(afterCursor ? {after: afterCursor} : {}),
      };
      const data = await api('/api/v1/wanted/' + mode + '/search', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify(body),
        signal: ctrl.signal,
      });
      if (closed || mySeq !== seq) return;
      controller = null;

      const items = Array.isArray(data?.items) ? data.items : null;
      const rev = typeof data?.selection_revision === 'string' ? data.selection_revision : '';
      if (
        !items ||
        data.kind !== activeKind ||
        data.cutoff !== (mode === 'cutoff') ||
        data.preview_only !== true ||
        !REV_RE.test(rev)
      ) {
        statusBanner.className = 'banner danger';
        statusBanner.textContent = 'Preview response was incomplete. Refresh preview to try again.';
        syncControls();
        return;
      }

      preview = {
        kind: data.kind,
        cutoff: data.cutoff,
        after: afterCursor,
        selectionRevision: rev,
        items,
        hasMore: Boolean(data.has_more),
        nextAfter: typeof data.next_after === 'string' && data.next_after ? data.next_after : null,
        fetchedAt: Date.now(),
        consumed: false,
      };
      lastResult = preview;

      if (items.length === 0) {
        statusBanner.className = 'banner info';
        statusBanner.textContent = 'No matching items found on this page.';
      } else {
        statusBanner.className = 'banner info';
        statusBanner.textContent = 'Preview ready (' + items.length + (items.length === 1 ? ' item' : ' items') + '). Review before confirming live search.';
      }
      renderCounts(items);
      renderItems(items, activeKind);
      syncControls();
    } catch (err) {
      if (closed || mySeq !== seq || err?.name === 'AbortError') return;
      controller = null;
      statusBanner.className = err?.status === 409 ? 'banner warn' : 'banner danger';
      statusBanner.textContent = err?.message || 'Could not load preview.';
      syncControls();
    }
  }

  async function runLive() {
    if (!isValidPreview(preview) || controller !== null) return;

    const snap = preview;
    snap.consumed = true;
    const mySeq = ++seq;
    const ctrl = new AbortController();
    controller = ctrl;

    statusBanner.className = 'banner info';
    statusBanner.textContent = 'Running live backlog search…';
    syncControls();

    try {
      const body = {
        kind: snap.kind,
        limit: LIMIT,
        preview_only: false,
        expected_selection_revision: snap.selectionRevision,
        ...(snap.after ? {after: snap.after} : {}),
      };
      const data = await api('/api/v1/wanted/' + mode + '/search', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify(body),
        signal: ctrl.signal,
      });
      if (closed || mySeq !== seq) return;
      controller = null;
      listings[snap.kind] = null;

      const items = Array.isArray(data?.items) ? data.items : [];
      lastResult = {
        kind: snap.kind,
        items,
        hasMore: Boolean(data?.has_more),
        nextAfter: typeof data?.next_after === 'string' && data.next_after ? data.next_after : null,
      };
      preview = null;

      const c = summarizeOutcomes(items);
      statusBanner.className = c.grabbed > 0 ? 'banner ok' : 'banner info';
      statusBanner.textContent = 'Live search finished: ' + c.grabbed + ' grabbed, ' + c.held + ' held, ' + c.no_match + ' unmatched. Refresh preview before running another batch.';
      renderCounts(items);
      renderItems(items, snap.kind);
      syncControls();
    } catch (err) {
      if (closed || mySeq !== seq || err?.name === 'AbortError') return;
      controller = null;
      preview = null;
      statusBanner.className = err?.status === 409 ? 'banner warn' : 'banner danger';
      statusBanner.textContent = err?.message || 'Live backlog search failed.';
      syncControls();
    }
  }

  tvBtn.onclick = () => {
    if (activeKind === 'tv' || controller !== null) return;
    activeKind = 'tv';
    runPreview(null);
  };
  movieBtn.onclick = () => {
    if (activeKind === 'movie' || controller !== null) return;
    activeKind = 'movie';
    runPreview(null);
  };
  refreshBtn.onclick = () => {
    if (controller !== null) return;
    runPreview(currentAfter);
  };
  firstPageBtn.onclick = () => {
    if (controller !== null || !currentAfter) return;
    runPreview(null);
  };
  nextPageBtn.onclick = () => {
    const activeState = preview || lastResult;
    if (controller !== null || !activeState?.hasMore || !activeState?.nextAfter) return;
    runPreview(activeState.nextAfter);
  };
  confirmBtn.onclick = runLive;

  await runPreview(null);
}
