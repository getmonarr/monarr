// Included in the boot module. Only load the renderer when a globe is mounted.
// A user can leave or change the filter while the download is still in flight.
const globeLoader = {
  pending: null, masked: false, ticket: 0,
  setPrivacyMask(value) { this.masked = value; },
  pause() { this.ticket++; },
  disconnect() { this.pause(); },
  async mount(hash) {
    const ticket = ++this.ticket;
    try {
      this.pending ||= import(Q('[data-globe-src]').dataset.globeSrc);
      await this.pending;
      const globe = window.MonarrGlobe;
      if (ticket !== this.ticket || !Q('#globe-stage')) return;
      globe.backendFilter = this.backendFilter || 'all';
      globe.setPrivacyMask(this.masked);
      globe.mount(hash);
    } catch (error) {
      this.pending = null;
      if (ticket === this.ticket && Q('#globe-stage')) {
        const message = M('div', 'globe-callout', 'Globe could not load. Reload to retry.');
        message.setAttribute('role', 'alert');
        Q('#globe-stage').append(message);
        console.error(error);
      }
    }
  }
};
window.MonarrGlobe = globeLoader;

// Keep focus inside the active layer, even when Leptos replaces its children.
const focusable = root => [...root.querySelectorAll('a[href],button,input,select,textarea,[tabindex]')]
  .filter(el => el.tabIndex >= 0 && !el.disabled && !el.closest('[inert]') && el.getClientRects().length && getComputedStyle(el).visibility === 'visible');
const openers = new WeakMap();
let layer, selected;
// During a burst the page scrolls inside a shorter viewport. Carry over the
// current scroll offset in both directions, including any scrolling during it.
let newestNotice;
function syncNoticeSpace() {
  const app = Q('#app');
  const newest = Q('.toast-stack .toast');
  if (newest && newest !== newestNotice) newest.parentElement.scrollTop = 0;
  newestNotice = newest;
  if (app.classList.contains('notice-space') === !!newest) return;
  const y = newest ? window.scrollY : app.scrollTop;
  const old = newest ? D.scrollingElement : app;
  const atEnd = y > 0 && y + old.clientHeight >= old.scrollHeight - 1;
  app.classList.toggle('notice-space', !!newest);
  if (newest) {
    // The native workflow strip follows the shell. Keep it in the same scroll
    // box so it cannot leave a second document offset above the sticky header.
    const bar = Q('#monarr-workflows-bar');
    if (bar && bar.parentElement !== app) app.append(bar);
    window.scrollTo(0, 0);
    app.scrollTop = atEnd ? app.scrollHeight : y;
  } else {
    window.scrollTo(0, atEnd ? D.scrollingElement.scrollHeight : y);
  }
}
function syncFocus() {
  syncNoticeSpace();
  const modal = [...D.querySelectorAll('.backdrop [role=dialog],.confirm-layer [role=alertdialog],dialog[open]')].at(-1);
  const next = modal || Q('.popover-card') || Q('.app-rail.open') || Q('.status-toggle[aria-expanded=true] + .topbar-tools');
  if (next !== layer) {
    const previous = openers.get(layer);
    if (previous?.isConnected && (!next || next.contains(previous))) previous.focus({preventScroll:true});
    if (next && !next.contains(D.activeElement)) {
      openers.set(next, D.activeElement);
      (next.querySelector('.cmd-input') || focusable(next)[0])?.focus({preventScroll:true});
    }
    layer = next;
  }
  const row = layer?.querySelector('.cmd-item.selected');
  if (row && selected !== row) row.scrollIntoView({block:'nearest'});
  selected = row;
}
function closeStatus() {
  Q('.status-toggle[aria-expanded=true]')?.setAttribute('aria-expanded', 'false');
}
D.addEventListener('click', e => {
  const button = e.target.closest('.status-toggle');
  if (button) button.setAttribute('aria-expanded', String(button.getAttribute('aria-expanded') !== 'true'));
  else closeStatus();
});
D.addEventListener('keydown', e => {
  if (e.key === 'Escape') closeStatus();
  if (e.key !== 'Tab' || !layer?.isConnected) return;
  const items = [...focusable(layer), ...D.querySelectorAll('.toast-stack .toast button')];
  const index = items.indexOf(D.activeElement);
  if (index < 0 || (e.shiftKey ? index === 0 : index === items.length - 1)) {
    e.preventDefault();
    items[e.shiftKey ? items.length - 1 : 0]?.focus();
  }
});
new MutationObserver(syncFocus).observe(Q('#app'), {
  childList:true, subtree:true, attributes:true, attributeFilter:['aria-expanded','class']
});

// Only an explicit sign-out in another tab may interrupt a local draft.
// Recheck on boot so even an offline reload stays locked until revocation.
addEventListener('storage', e => {
  if (e.key === 'monarr_logout_pending' && e.newValue === '1') {
    sessionStorage.removeItem('monarr_token');
    sessionStorage.removeItem('monarr_bearer');
    location.reload();
  }
});

// Read the visible Library row without changing the active filters or focus.
(() => {
  let wall, rail, jump, rows = [], frame = 0, dirty = true;
  const horizontal = () => getComputedStyle(rail).flexDirection === 'row';
  const header = () => Math.max(0, Q('.app-topbar')?.getBoundingClientRect().bottom || 0);
  const scroller = () => Q('#app.notice-space') || D.scrollingElement;
  const schedule = () => { if (!frame) frame = requestAnimationFrame(sync); };
  const resize = new ResizeObserver(schedule);
  const observe = new MutationObserver(() => { dirty = true; schedule(); });
  observe.observe(Q('#app'), {childList:true, subtree:true});
  function sync() {
    frame = 0;
    if (dirty) {
      dirty = false;
      const next = Q('.library-catalog .alpha-wall');
      if (wall !== next) {
        resize.disconnect();
        wall = next;
        rail = wall?.querySelector('.alpha-rail');
        if (wall) resize.observe(wall);
      }
      rows = rail ? [...wall.querySelectorAll('[data-title-initial]')].map(el => ({
        row:el.closest('.poster-card,tr'), initial:el.dataset.titleInitial
      })).filter(r => r.row) : [];
    }
    if (!rail || !rows.length || !wall.isConnected) return;
    const strip = horizontal();
    const top = header() + (strip ? rail.offsetHeight + 8 : 0);
    const scroll = scroller();
    const bottom = scroll.scrollTop + scroll.clientHeight >= scroll.scrollHeight - 1;
    // Binary search over row bottoms; columns in the same row have equal height.
    let lo = 0, hi = rows.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1, box = rows[mid].row.getBoundingClientRect();
      if (box.bottom <= top + Math.min(32, box.height * .35)) lo = mid + 1;
      else hi = mid;
    }
    const first = rows[0].row.getBoundingClientRect().top;
    let key = first > top + 14 ? '' : rows[Math.min(lo, rows.length-1)].initial;
    if (bottom && lo > 0) key = rows[rows.length-1].initial;
    // A poster row can straddle two initials. Keep the chosen letter until
    // its row leaves the top, even if the last row cannot scroll that far.
    if (jump) {
      const start = rows[Math.min(lo, rows.length-1)].row.getBoundingClientRect().top;
      if (wall.contains(jump.row) && (Math.abs(jump.row.getBoundingClientRect().top - start) < 1 ||
          (bottom && Math.abs(scroll.scrollTop - jump.y) < 1))) key = jump.initial;
      else jump = null;
    }
    const current = rail.querySelector('[aria-current]');
    const next = [...rail.children].find(el => el.dataset.jump === key);
    if (!next || current === next) return;
    current?.removeAttribute('aria-current');
    current?.classList.remove('active');
    next.classList.add('active');
    next.setAttribute('aria-current','location');
    const b=next.getBoundingClientRect(), r=rail.getBoundingClientRect();
    if (strip) {
      if (b.left<r.left+4) rail.scrollLeft += b.left-r.left-4;
      else if (b.right>r.right-4) rail.scrollLeft += b.right-r.right+4;
    } else {
      if (b.top<r.top+4) rail.scrollTop += b.top-r.top-4;
      else if (b.bottom>r.bottom-4) rail.scrollTop += b.bottom-r.bottom+4;
    }
  }
  D.addEventListener('click', e => {
    const button = e.target.closest('.alpha-rail [data-jump]');
    if (!button) return;
    const initial = button.dataset.jump;
    requestAnimationFrame(() => {
      const target = initial ? Q('.library-catalog [data-title-initial="'+initial+'"]')?.closest('.poster-card,tr') : Q('.library-catalog');
      const bar = Q('.library-catalog .alpha-rail');
      if (!target) return;
      const offset = initial && bar && getComputedStyle(bar).flexDirection === 'row' ? bar.offsetHeight + 8 : 0;
      const scroll = scroller();
      scroll.scrollTop += target.getBoundingClientRect().top - header() - offset - 6;
      jump = initial ? {row:target, initial, y:scroll.scrollTop} : null;
      schedule();
    });
  }, true);
  D.addEventListener('scroll', e => { if (e.target===D || e.target.id==='app') schedule(); }, {capture:true, passive:true});
  addEventListener('resize',schedule,{passive:true});
  schedule();
})();

// Keep tab offsets independent of panel loading and the console's fixed controls.
(() => {
  let panel, key, restoring = false;
  const offsets = new Map();
  const restore = () => {
    const next = Q('.qbit-scroll');
    if (!next) { panel = key = null; offsets.clear(); return; }
    const id = JSON.stringify([next.dataset.client, next.dataset.section]);
    if (panel !== next || key !== id) {
      panel = next;
      key = id;
      restoring = true;
    }
    if (restoring) {
      const target = offsets.get(key) || 0;
      panel.scrollTop = target;
      if (Math.abs(panel.scrollTop - target) < 1) restoring = false;
    }
  };
  D.addEventListener('scroll', event => {
    if (event.target === panel && !restoring) offsets.set(key, panel.scrollTop);
  }, true);
  for (const type of ['wheel','touchstart','keydown','pointerdown']) {
    D.addEventListener(type, e => {
      if (panel?.contains(e.target)) restoring = false;
    }, {passive:true,capture:true});
  }
  new MutationObserver(restore).observe(Q('#app'), {
    childList:true, subtree:true, attributes:true, attributeFilter:['data-client','data-section']
  });
})();
