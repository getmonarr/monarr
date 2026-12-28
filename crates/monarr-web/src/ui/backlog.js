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
    return 'The wanted list changed. Refresh the preview to review the new list.';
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
    case 'grabbed':
      return {label: 'Added to downloads', cls: 'badge ok'};
    case 'held':
      return {label: 'On hold', cls: 'badge warn'};
    case 'deferred':
      return {label: 'Deferred', cls: 'badge'};
    case 'no_match':
      return {label: 'No match', cls: 'badge'};
    default:
      return {label: 'Result unknown', cls: 'badge warn'};
  }
}

function summarizeOutcomes(items) {
  const counts = {grabbed: 0, held: 0, no_match: 0, deferred: 0, other: 0};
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

  const dialog = el('dialog', 'modal-card workflow-modal fg-1');
  const titleId = 'monarr-backlog-title';
  dialog.setAttribute('aria-labelledby', titleId);

  const head = el('div', 'modal-head');
  const titleEl = el('h2', 'card-title', mode === 'cutoff' ? 'Find upgrades' : 'Find missing titles');
  titleEl.id = titleId;
  const closeTopBtn = el('button', 'btn sm', 'Close');
  closeTopBtn.type = 'button';
  closeTopBtn.setAttribute('aria-label', 'Close backlog search dialog');
  head.append(titleEl, closeTopBtn);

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

  const listEl = el('div', 'ops-scroll-list');

  const confirmBox = el('div', 'banner warn');
  const confirmText = el('span', 'fs-sm');
  confirmText.id = 'monarr-backlog-effect';
  const confirmBtn = el('button', 'btn warning', 'Run search');
  confirmBtn.setAttribute('aria-describedby', confirmText.id);
  confirmBtn.type = 'button';
  confirmBox.append(confirmText, confirmBtn);
  confirmBox.hidden = true;

  body.append(controlsRow, statusBanner, listEl, confirmBox);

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
  let expiryTimer;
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
    clearTimeout(expiryTimer);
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
      Date.now() - p.fetchedAt < PREVIEW_TTL_MS
    );
  }

  function syncKindButtons() {
    tvBtn.className = activeKind === 'tv' ? 'seg-btn active' : 'seg-btn';
    tvBtn.setAttribute('aria-pressed', String(activeKind === 'tv'));
    movieBtn.className = activeKind === 'movie' ? 'seg-btn active' : 'seg-btn';
    movieBtn.setAttribute('aria-pressed', String(activeKind === 'movie'));
  }

  function expirePreview() {
    if (closed || !preview || preview.consumed) return;
    preview = null;
    statusBanner.className = 'banner warn';
    statusBanner.textContent = 'This preview expired. Refresh the preview before searching.';
    syncControls();
  }

  function renderItems(items, renderKind) {
    listEl.replaceChildren();
    listEl.hidden = !items.length;
    const listingItems = listings[renderKind];
    items.forEach((item, index) => {
      const row = el('div', 'ops-job-row');
      const top = el('div', 'row');
      top.append(el('span', 'fw-600 fs-sm sensitive-text brk-word', matchWantedLabel(listingItems, item, renderKind, index)));
      if (!preview) {
        const meta = outcomeMeta(item?.outcome);
        top.append(el('span', meta.cls, meta.label));
      }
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
      confirmText.textContent = 'If automation is enabled, this search can add up to ' + n + ' ' + dlWord + '.';
    }

    const activeState = preview || lastResult;
    const hasMore = Boolean(!busy && activeState && activeState.hasMore && activeState.nextAfter);
    nextPageBtn.disabled = !hasMore;
    firstPageBtn.disabled = busy || !currentAfter;
    pageHint.textContent = currentAfter ? 'More results' : '';
  }

  async function loadListing(targetKind, mySeq, signal) {
    if (listings[targetKind]) return;
    try {
      const data = await api('/api/v1/wanted/' + mode + '?kind=' + encodeURIComponent(targetKind), {signal});
      if (closed || mySeq !== seq) return;
      if (Array.isArray(data?.items)) {
        listings[targetKind] = data.items;
      }
    } catch (_) {
      // Friendly numbered entries remain if listing is unavailable.
    }
  }

  async function runPreview(afterCursor = null) {
    if (closed) return;
    abortPending();
    clearTimeout(expiryTimer);
    const mySeq = ++seq;
    const ctrl = new AbortController();
    controller = ctrl;
    preview = null;
    lastResult = null;
    currentAfter = afterCursor;

    statusBanner.className = 'banner info';
    statusBanner.textContent = 'Loading ' + (activeKind === 'tv' ? 'TV' : 'movie') + ' preview…';
    listEl.replaceChildren();
    syncControls();

    const listing = loadListing(activeKind, mySeq, ctrl.signal);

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
      // Keep the title lookup and the results together through confirmation.
      await listing;
      if (closed || mySeq !== seq) return;
      controller = null;

      const items = Array.isArray(data?.items) ? data.items : null;
      const rev = typeof data?.selection_revision === 'string' ? data.selection_revision : '';
      if (
        !items || items.length > LIMIT || items.some(item => item?.outcome !== 'preview' || !item.catalog_item_id) ||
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
        statusBanner.textContent = afterCursor ? 'No more items. Return to the first page.' :
          mode === 'cutoff' ? 'No upgrades needed for this list.' : 'No missing titles on this list.';
      } else {
        statusBanner.className = 'banner info';
        statusBanner.textContent = 'Preview ready (' + items.length + (items.length === 1 ? ' item' : ' items') + '). No downloads started.';
        expiryTimer = setTimeout(expirePreview, PREVIEW_TTL_MS);
      }
      renderItems(items, activeKind);
      syncControls();
    } catch (err) {
      if (closed || mySeq !== seq || err?.name === 'AbortError') return;
      controller = null;
      statusBanner.className = err?.status === 409 ? 'banner warn' : 'banner danger';
      statusBanner.textContent = err?.status ? err.message : 'Couldn’t load the list. Refresh the preview to try again.';
      syncControls();
    }
  }

  async function runLive() {
    if (controller !== null) return;
    if (!isValidPreview(preview)) return expirePreview();

    const snap = preview;
    clearTimeout(expiryTimer);
    snap.consumed = true;
    const mySeq = ++seq;
    const ctrl = new AbortController();
    controller = ctrl;

    statusBanner.className = 'banner info';
    statusBanner.textContent = 'Searching… Closing this window won’t stop the search.';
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
      const items = data?.items;
      if (!Array.isArray(items) || data.preview_only !== false || data.kind !== snap.kind ||
          data.cutoff !== snap.cutoff || data.selection_revision !== snap.selectionRevision ||
          items.length !== snap.items.length || items.some((item, index) =>
            item?.catalog_item_id !== snap.items[index].catalog_item_id ||
            item.node_id !== snap.items[index].node_id)) {
        throw new Error('Incomplete search results');
      }
      lastResult = {
        kind: snap.kind,
        items,
        hasMore: Boolean(data?.has_more),
        nextAfter: typeof data?.next_after === 'string' && data.next_after ? data.next_after : null,
      };
      preview = null;

      const c = summarizeOutcomes(items);
      statusBanner.className = c.other ? 'banner warn' : c.grabbed > 0 ? 'banner ok' : 'banner info';
      statusBanner.textContent = [
        c.grabbed && c.grabbed + ' added to downloads',
        c.held && c.held + ' on hold',
        c.no_match && c.no_match + ' without a match',
        c.deferred && c.deferred + ' deferred',
        c.other && 'Some results are unknown. Check Transfers before trying again.',
      ].filter(Boolean).join(' · ');
      renderItems(items, snap.kind);
      listings[snap.kind] = null;
      syncControls();
    } catch (err) {
      if (closed || mySeq !== seq || err?.name === 'AbortError') return;
      controller = null;
      preview = null;
      listings[snap.kind] = null;
      statusBanner.className = err?.status === 409 ? 'banner warn' : 'banner danger';
      statusBanner.textContent = err?.status && err.status < 500 ? err.message :
        'Couldn’t confirm the results. Check Transfers before trying again.';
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
    listings[activeKind] = null;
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
