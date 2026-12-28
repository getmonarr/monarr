function token() {
  try {
    for (const key of ['monarr_token', 'monarr_bearer']) {
      const value = localStorage.getItem(key) || sessionStorage.getItem(key);
      if (value) return value;
    }
  } catch (_) {}
}

function safeStatusError(status, fallback) {
  if (status === 401 || status === 403) return 'Sign in to read this item.';
  if (status === 404) return 'This book or page is unavailable.';
  if (status === 409) return 'This book changed on disk. Reload it to continue.';
  if (status === 503) return 'Reader is busy. Please try again.';
  return fallback;
}

async function apiFetch(path, options = {}) {
  const headers = new Headers(options.headers);
  const bearer = token();
  if (bearer) headers.set('Authorization', 'Bearer ' + bearer);
  const method = String(options.method || 'GET').toUpperCase();
  const isMutation = method !== 'GET' && method !== 'HEAD';
  return fetch(path, {
    ...options,
    ...(isMutation ? {referrerPolicy: 'origin'} : {}),
    headers,
    mode: 'same-origin',
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'error',
  });
}

async function apiJson(path, options = {}, fallback = 'Request failed.') {
  const response = await apiFetch(path, options);
  if (!response.ok) {
    const err = new Error(safeStatusError(response.status, fallback));
    err.status = response.status;
    throw err;
  }
  return response.json().catch(() => {
    throw new Error(fallback);
  });
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function btn(text, label, className = 'btn sm') {
  const b = el('button', className, text);
  b.type = 'button';
  b.setAttribute('aria-label', label);
  return b;
}

const ALLOWED_IMAGE_TYPES = new Set(['image/png', 'image/jpeg', 'image/webp', 'image/gif']);

// Changing pages or closing the reader cancels image loads, never a
// checkpoint for an image the reader already saw.
const pageSaves = new Map();
let current;

export async function openReader({read, file} = {}) {
  if (current) current();
  const prevFocus = document.activeElement;

  const dialog = el('dialog', 'modal-card wide reader-dialog workflow-modal');
  dialog.setAttribute('aria-label', 'Comic and manga reader');
  dialog.setAttribute('aria-modal', 'true');

  const head = el('div', 'modal-head wrap');
  const title = el('strong', 'card-title sensitive-text brk-word', 'Reader');
  const headActions = el('div', 'flex wrap g-8 ai-c mw-0 maxw-full');
  const picker = el('select', 'input-sm sensitive-text mw-0 maxw-full');
  picker.setAttribute('aria-label', 'Select book');
  picker.hidden = true;
  const firstBtn = btn('Start over', 'Start over at page 1');
  firstBtn.hidden = true;
  const closeBtn = btn('Close', 'Close reader');
  closeBtn.classList.add('shrink-0');
  headActions.append(picker, firstBtn, closeBtn);
  head.append(title, headActions);

  const body = el('div', 'modal-body stack ai-c');
  const status = el('div', 'field-hint ta-c', 'Loading book…');
  status.setAttribute('role', 'status');
  status.setAttribute('aria-live', 'polite');

  const retryBtn = btn('Try again', 'Try again');
  retryBtn.hidden = true;
  // Top-align tall pages so the first panel remains reachable when scrolling.
  const stage = el('div', 'w-full flex jc-c ai-start ofy-auto f-1');
  const pageImg = el('img', 'maxw-full');
  pageImg.hidden = true;
  stage.append(pageImg);
  body.append(status, retryBtn, stage);

  const foot = el('div', 'modal-foot jc-sb');
  const nav = el('div', 'flex g-8 ai-c');
  const prevBtn = btn('Previous', 'Previous page');
  const nextBtn = btn('Next', 'Next page', 'btn sm primary');
  prevBtn.disabled = true;
  nextBtn.disabled = true;
  nav.append(prevBtn, nextBtn);

  const progressWrap = el('div', 'flex g-8 ai-c f-1 mw-190');
  const counter = el('span', 'mono fs-xs fg-2 nowrap');
  counter.setAttribute('aria-live', 'polite');
  const progressBar = el('progress', 'w-full');
  progressBar.max = 1;
  progressBar.value = 0;
  progressBar.setAttribute('aria-label', 'Reading progress');
  progressWrap.append(counter, progressBar);
  foot.append(nav, progressWrap);
  foot.hidden = true;

  dialog.append(head, body, foot);
  document.body.append(dialog);
  dialog.showModal();

  let session = 0;
  let bookAc = null;
  let activeUrl = null;
  let inFlight = false;
  let currentFileId = null;
  let currentRevision = null;
  let currentPage = 0;
  let pageCount = 0;
  let pageAttempt = 0;

  function revokeActiveUrl() {
    if (activeUrl) {
      URL.revokeObjectURL(activeUrl);
      activeUrl = null;
    }
  }

  function closeReader() {
    if (current !== closeReader) return;
    current = null;
    session += 1;
    if (bookAc) {
      bookAc.abort();
      bookAc = null;
    }
    inFlight = false;
    revokeActiveUrl();
    pageImg.removeAttribute('src');
    pageImg.hidden = true;
    dialog.onkeydown = null;
    dialog.onclose = null;
    closeBtn.onclick = null;
    prevBtn.onclick = null;
    nextBtn.onclick = null;
    picker.onchange = null;
    if (dialog.open) dialog.close();
    dialog.remove();
    if (prevFocus && typeof prevFocus.focus === 'function' && prevFocus.isConnected) {
      prevFocus.focus();
    }
  }

  current = closeReader;
  dialog.onclose = closeReader;
  closeBtn.onclick = closeReader;

  function isActive(expectedSession) {
    return dialog.open && current === closeReader && session === expectedSession;
  }

  function showError(err, retry, label = 'Try again') {
    if (!dialog.open) return;
    if (err?.status === 401 || err?.status === 403) retry = null;
    status.className = 'banner danger w-full brk-word';
    status.textContent = err instanceof TypeError ? 'Couldn’t reach the reader.' :
      err?.message || 'Could not load this book.';
    retryBtn.hidden = !retry;
    retryBtn.textContent = label;
    retryBtn.setAttribute('aria-label', label);
    retryBtn.onclick = retry || null;
  }

  function clearStatus() {
    status.className = 'field-hint ta-c';
    status.textContent = '';
  }

  function syncControls() {
    const ready = currentPage > 0 && !inFlight;
    prevBtn.disabled = !ready || currentPage <= 1;
    firstBtn.hidden = currentPage <= 1;
    firstBtn.disabled = !ready;
    nextBtn.disabled = !ready || currentPage >= pageCount;
    foot.hidden = !currentPage;
    counter.textContent = currentPage ? `Page ${currentPage} of ${pageCount}` : '';
    progressBar.max = Math.max(1, pageCount);
    progressBar.value = Math.max(0, Math.min(currentPage, pageCount));
  }

  async function loadPage(pageIndex, expectedSession, signal) {
    if (inFlight || !isActive(expectedSession)) return;
    if (pageIndex < 1 || pageIndex > pageCount) return;
    inFlight = true;
    const attempt = ++pageAttempt;
    retryBtn.hidden = true;
    syncControls();
    status.className = 'field-hint ta-c';
    status.textContent = `Loading page ${pageIndex} of ${pageCount}…`;

    let nextUrl = null;
    try {
      const encodedId = encodeURIComponent(currentFileId).replaceAll('%3A', ':');
      const url = `/media/reader/items/${encodedId}/pages/${pageIndex}?revision=${encodeURIComponent(currentRevision)}`;
      const response = await apiFetch(url, {signal});
      if (!isActive(expectedSession)) return;
      if (!response.ok) {
        const err = new Error(safeStatusError(response.status, 'Could not load this page.'));
        err.status = response.status;
        throw err;
      }
      const ct = (response.headers.get('content-type') || '').split(';')[0].trim().toLowerCase();
      if (!ALLOWED_IMAGE_TYPES.has(ct)) {
        throw new Error('Unsupported page image format.');
      }
      const blob = await response.blob();
      if (!isActive(expectedSession)) return;
      nextUrl = URL.createObjectURL(blob);

      const probe = new Image();
      probe.src = nextUrl;
      await probe.decode().catch(() => { throw new Error('This page image could not be opened.'); });
      if (!isActive(expectedSession)) {
        URL.revokeObjectURL(nextUrl);
        nextUrl = null;
        return;
      }

      pageImg.src = nextUrl;
      pageImg.alt = `Page ${pageIndex} of ${pageCount}`;
      pageImg.hidden = false;
      revokeActiveUrl();
      activeUrl = nextUrl;
      nextUrl = null;

      currentPage = pageIndex;
      clearStatus();
      inFlight = false;
      syncControls();
      stage.scrollTop = 0;

      const body = JSON.stringify({revision: currentRevision, page_index: pageIndex});
      const save = () => apiJson('/media/reader/items/' + encodedId + '/progress', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        keepalive: true,
        body,
      }, 'Could not save reading progress.');
      const previous = pageSaves.get(encodedId);
      const work = (previous ? previous.then(save) : save()).then(() => {
        if (isActive(expectedSession) && attempt === pageAttempt) {
          status.textContent = 'Saved on page ' + pageIndex;
        }
      }).catch(() => {
        if (isActive(expectedSession) && attempt === pageAttempt) {
          status.className = 'field-hint ta-c';
          status.textContent = 'Could not save reading progress. Remember page ' + pageIndex + '.';
        }
      });
      pageSaves.set(encodedId, work);
      await work;
      if (pageSaves.get(encodedId) === work) pageSaves.delete(encodedId);
    } catch (err) {
      if (nextUrl) URL.revokeObjectURL(nextUrl);
      if (isActive(expectedSession) && err?.name !== 'AbortError') {
        inFlight = false;
        if (err.status === 409) {
          showError(err, () => selectBook(currentFileId), 'Reload book');
        } else {
          showError(err, () => loadPage(pageIndex, expectedSession, signal), 'Retry page ' + pageIndex);
        }
        syncControls();
      }
    }
  }

  async function selectBook(mediaFileId) {
    session += 1;
    const mySession = session;
    if (bookAc) bookAc.abort();
    bookAc = new AbortController();
    const {signal} = bookAc;

    inFlight = false;
    revokeActiveUrl();
    pageImg.removeAttribute('src');
    pageImg.hidden = true;
    currentFileId = mediaFileId;
    currentRevision = null;
    currentPage = 0;
    pageCount = 0;
    retryBtn.hidden = true;
    syncControls();
    status.className = 'field-hint ta-c';
    status.textContent = 'Loading book…';

    try {
      const encodedId = encodeURIComponent(mediaFileId).replaceAll('%3A', ':');
      await pageSaves.get(encodedId);
      if (!isActive(mySession)) return;
      const manifest = await apiJson(
        `/media/reader/items/${encodedId}/manifest`,
        {signal},
        'Could not load book.',
      );
      if (!isActive(mySession)) return;
      if (
        !manifest ||
        typeof manifest.revision !== 'string' ||
        !manifest.revision ||
        !Number.isInteger(manifest.page_count) ||
        manifest.page_count < 1
      ) {
        throw new Error('This book is not ready for reading.');
      }
      currentRevision = manifest.revision;
      pageCount = manifest.page_count;
      const saved = manifest.progress?.page_index;
      const startPage =
        Number.isInteger(saved) && saved >= 1 && saved <= pageCount ? saved : 1;
      syncControls();
      await loadPage(startPage, mySession, signal);
    } catch (err) {
      if (isActive(mySession) && err?.name !== 'AbortError') {
        showError(err, () => selectBook(mediaFileId), 'Reload book');
      }
    }
  }

  function stepPage(delta) {
    if (inFlight || !currentPage || !currentRevision || !bookAc) return;
    const target = currentPage + delta;
    if (target < 1 || target > pageCount) return;
    loadPage(target, session, bookAc.signal);
  }

  firstBtn.onclick = () => stepPage(1 - currentPage);
  prevBtn.onclick = () => stepPage(-1);
  nextBtn.onclick = () => stepPage(1);

  dialog.onkeydown = event => {
    if (
      event.defaultPrevented ||
      event.isComposing ||
      event.altKey ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      !currentPage ||
      event.target instanceof HTMLSelectElement
    ) {
      return;
    }
    if (event.key === 'ArrowLeft' || event.key === 'PageUp' || event.key === 'k') {
      event.preventDefault();
      stepPage(-1);
    } else if (
      event.key === 'ArrowRight' ||
      event.key === 'PageDown' ||
      event.key === 'j' ||
      (event.key === ' ' && !event.target.closest('button, a'))
    ) {
      event.preventDefault();
      stepPage(1);
    } else if (event.key === 'Home' && !inFlight && currentRevision && bookAc && currentPage !== 1) {
      event.preventDefault();
      loadPage(1, session, bookAc.signal);
    } else if (
      event.key === 'End' &&
      !inFlight &&
      currentRevision &&
      bookAc &&
      pageCount > 0 &&
      currentPage !== pageCount
    ) {
      event.preventDefault();
      loadPage(pageCount, session, bookAc.signal);
    }
  };

  try {
    if (file) {
      await selectBook(file);
      return;
    }
    if (!read) {
      throw new Error('No readable item selected.');
    }
    const initSession = session;
    bookAc = new AbortController();
    const details = await apiJson(
      '/api/v1/library/' + encodeURIComponent(read) + '/provenance',
      {signal: bookAc.signal},
      'Could not load library item.',
    );
    if (!isActive(initSession)) return;
    if (details.item?.title) title.textContent = details.item.title;
    const files = (details.files || []).filter(
      f => f && f.media_file_id && typeof f.path === 'string' && /\.cbz$/i.test(f.path.trim()),
    );
    if (!files.length) {
      showError(new Error('This title needs a .cbz comic file. Add one to your library, then open the reader again.'));
      return;
    }
    files.sort((a, b) => a.path.localeCompare(b.path, undefined, {numeric: true}));
    picker.replaceChildren();
    for (const f of files) {
      const name = f.path.split(/[\\/]/).pop() || 'Book';
      const option = el('option', '', name);
      option.value = f.media_file_id;
      picker.append(option);
    }
    picker.hidden = files.length < 2;
    picker.onchange = () => selectBook(picker.value);
    await selectBook(picker.value);
  } catch (err) {
    if (err?.name !== 'AbortError') showError(err, read ? () => openReader({read}) : null);
  }
}
