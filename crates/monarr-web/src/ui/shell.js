// Also cover browser shortcuts and context-menu copies of a selection
// that already existed when the user switched modes.
for (const name of ['copy', 'cut']) {
  D.addEventListener(name, event => {
    if (D.documentElement.dataset.incognito === 'true') {
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  }, true);
}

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
        console.error("Monarr could not load the globe.");
      }
    }
  }
};
window.MonarrGlobe = globeLoader;

// Keep focus inside the active layer, even when Leptos replaces its children.
const focusable = root => [...root.querySelectorAll('a[href],button,input,select,textarea,summary,[tabindex]')]
  .filter(el => el.tabIndex >= 0 && !el.disabled && !el.closest('[inert]') && el.getClientRects().length && getComputedStyle(el).visibility === 'visible');
const openers = new WeakMap();
let layer, selected, trigger, openTab, route = location.pathname, headingId = 0;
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
    window.scrollTo(0, 0);
    app.scrollTop = atEnd ? app.scrollHeight : y;
  } else {
    window.scrollTo(0, atEnd ? D.scrollingElement.scrollHeight : y);
  }
}
function syncFocus() {
  syncNoticeSpace();
  if (Q('.auth-gate')) D.querySelectorAll('dialog[open]').forEach(d => d.close());
  // Native dialogs manage their own focus and may be mounted outside #app.
  if (Q('dialog[open]')) return;
  const changed = route !== location.pathname;
  route = location.pathname;
  const last = selector => [...D.querySelectorAll(selector)].at(-1);
  const next = last('.confirm-layer > [aria-modal]') || last('.backdrop > [aria-modal]')
    || last('.drawer-backdrop > [aria-modal]') || Q('.popover-card')
    || Q('.status-toggle[aria-expanded=true] + .topbar-tools');
  if (next !== layer) {
    let previous = openers.get(layer);
    // Asynchronous reports can replace the opener while a drawer is active.
    // Restore only the same action on the same item, even if rows reordered.
    const key = previous?.dataset?.focusKey;
    if (!changed && key && !previous.isConnected) {
      previous = [...D.querySelectorAll('[data-focus-key]')].find(el => el.dataset.focusKey === key);
    }
    if (previous?.isConnected && (!next || next.contains(previous))) {
      openers.delete(layer);
      // A refreshed Home card starts with More actions collapsed. Restore
      // only the disclosure containing this exact, still-authorized opener.
      if (key && !changed) {
        const menu = previous.closest('details');
        if (menu) menu.open = true;
      }
      previous.focus();
    }
    if (next && !openers.has(next)) {
      // Loading and loaded drawers are separate nodes with the same trigger.
      const opener = layer && !layer.getClientRects().length && previous?.isConnected ? previous : trigger || D.activeElement;
      openers.set(next, opener);
      const title = next.querySelector('.modal-head :is(h2,h3,strong),.drawer-head h3');
      if (title && !next.matches('[aria-label],[aria-labelledby]')) {
        if (!title.id) title.id = 'dialog-title-' + ++headingId;
        next.setAttribute('aria-labelledby', title.id);
      }
    }
    layer = next;
  }
  if (layer && !layer.contains(D.activeElement)) {
    layer.tabIndex = -1;
    (layer.querySelector('.cmd-input,#find-media') || focusable(layer)[0] || layer).focus({preventScroll:true});
  }
  if (changed && !layer) {
    const heading = Q('main .workspace-title') || Q('main h2') || Q('.topbar-title') || Q('main');
    if (heading) {
      heading.tabIndex = -1;
      heading.focus();
    }
  }
  // On a phone the tabs scroll sideways. Bring the open one into view.
  const tab = [...D.querySelectorAll('.subnav-tab.active')].at(-1);
  if (tab && tab !== openTab) {
    const tabs = tab.parentElement;
    tabs.scrollLeft = tab.offsetLeft - (tabs.clientWidth - tab.offsetWidth) / 2;
  }
  openTab = tab;
  const row = layer?.querySelector('.cmd-item.selected');
  if (row && selected !== row) row.scrollIntoView({block:'nearest'});
  selected = row;
}
function closeStatus() {
  Q('.status-toggle[aria-expanded=true]')?.setAttribute('aria-expanded', 'false');
}
// Safari does not focus a button or link that is clicked. Every window goes back
// to the focused control when it closes, so give the clicked one focus first.
D.addEventListener('click', e => {
  const control = e.detail && e.target.closest?.('button,a[href],summary');
  if (control && !control.contains(D.activeElement)) control.focus({preventScroll:true, focusVisible:false});
}, true);
D.addEventListener('click', e => {
  // Keep the tool's menu open so closing the dialog can return focus to it.
  // A tab change may already have removed the clicked element.
  if (e.composedPath().some(node => node.tagName === 'DIALOG')) return;
  // A click on artwork or a row need not move browser focus.
  trigger = e.target.closest('button,a[href],[tabindex="0"]')
    || e.target.closest('.poster-card,.series-row,tr.clickable')?.querySelector('button');
  requestAnimationFrame(() => { trigger = null; });
  const button = e.target.closest('.status-toggle');
  if (button) button.setAttribute('aria-expanded', String(button.getAttribute('aria-expanded') !== 'true'));
  else if (!e.target.closest('#monarr-workflows-bar summary')) closeStatus();
});
D.addEventListener('keydown', e => {
  if (e.target.closest?.('dialog[open]')) return e.stopImmediatePropagation();
  if (e.target.matches?.('[role=tab]') && !e.altKey && !e.ctrlKey && !e.metaKey &&
      ['ArrowLeft','ArrowRight','Home','End'].includes(e.key)) {
    const group = e.target.closest('[role=tablist]');
    const tabs = group && focusable(group).filter(el => el.matches('[role=tab]'));
    if (tabs?.length) {
      e.preventDefault();
      e.stopImmediatePropagation();
      const step = e.key === 'ArrowLeft' ? -1 : 1;
      const index = e.key === 'Home' ? 0 : e.key === 'End' ? tabs.length - 1
        : (tabs.indexOf(e.target) + step + tabs.length) % tabs.length;
      tabs[index].focus();
      tabs[index].click();
      return;
    }
  }
  if (!layer?.isConnected) return;
  // Leptos delegates input key handlers (including palette arrows) to window.
  if (e.key === 'Escape' && e.target.matches?.('.show-tags input')) return e.preventDefault();
  if (e.target.matches?.('input,textarea,select') && e.key !== 'Escape' && e.key !== 'Tab'
    && !e.metaKey && !e.ctrlKey) return;
  const key = e.key.toLowerCase();
  if (e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey && key === 'i') return;
  // Let the same shortcut close its own list, ignoring a held opening key.
  if (key === '?' && !e.repeat && layer.id === 'keyboard-shortcuts') return;
  if ((e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey && key === 'k'
    && (layer.matches('.cmd-palette,#cmd-palette') || layer.querySelector('.cmd-palette,#cmd-palette,.cmd-input,#command-list'))) return;
  e.stopImmediatePropagation();
  if (e.defaultPrevented || e.isComposing) return;
  if (e.key === 'Escape') {
    e.preventDefault();
    if (e.repeat) return;
    // Respect each backdrop's own cancel handler, including busy guards.
    if (layer.matches('.topbar-tools')) closeStatus();
    else if (layer.matches('.popover-card')) layer.previousElementSibling.click();
    else layer.parentElement.click();
    return;
  }
  if (e.key !== 'Tab') return;
  const items = focusable(layer);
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
    try {
      sessionStorage.removeItem('monarr_token');
      sessionStorage.removeItem('monarr_bearer');
      localStorage.removeItem('monarr_token');
      localStorage.removeItem('monarr_bearer');
    } catch (_) {}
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
        row:el.closest('.poster-card,.title-frame,.series-row,tr'), initial:el.dataset.titleInitial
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
      const target = initial ? Q('.library-catalog [data-title-initial="'+initial+'"]')?.closest('.poster-card,.title-frame,.series-row,tr') : Q('.library-catalog');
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

if ((location.pathname === '/requests' || location.pathname.startsWith('/requests/')) && navigator.serviceWorker) {
  navigator.serviceWorker.register('/requests/sw.js', { scope: '/requests' }).catch(() => {});
}
