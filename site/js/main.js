/* ==========================================================================
   Monarr Marketing Site Core Controller (Strict CSP, Zero Network, Zero Eval)
   ========================================================================== */
(() => {
  'use strict';

  const THEME_STORAGE_KEY = 'monarr_site_theme';

  const ALL_FEATURES = [
    'indexers',
    'bt-external',
    'swarm',
    'usenet',
    'media-tv',
    'media-movies',
    'media-subtitles',
    'media-feeds',
    'media-music',
    'media-books',
    'media-illustrated',
    'crossseed',
    'guardian',
    'racer',
    'transcode',
    'integrity',
    'collections',
    'policy-sync',
    'requests',
    'retention',
    'notifications',
    'live-tv',
    'horizon',
    'mediaserver',
    'plex',
    'web',
    'mcp',
  ];

  const PRESETS = {
    full: ALL_FEATURES.slice(),
    'nas-mediacenter': [
      'indexers',
      'bt-external',
      'swarm',
      'media-tv',
      'media-movies',
      'media-subtitles',
      'media-feeds',
      'media-music',
      'media-books',
      'media-illustrated',
      'crossseed',
      'guardian',
      'racer',
      'collections',
      'policy-sync',
      'requests',
      'retention',
      'live-tv',
      'plex',
      'horizon',
      'web',
      'mcp',
    ],
    'qbit-mcp': ['bt-external', 'mcp'],
  };

  function safeStorageGet(key) {
    try {
      return window.localStorage ? window.localStorage.getItem(key) : null;
    } catch (_) {
      return null;
    }
  }

  function safeStorageSet(key, value) {
    try {
      if (window.localStorage) {
        window.localStorage.setItem(key, value);
      }
    } catch (_) {
      // Ignore storage quota or sandbox restriction errors.
    }
  }

  function announce(message) {
    const liveEl = document.getElementById('live-status');
    if (!liveEl || !message) return;
    liveEl.textContent = '';
    window.requestAnimationFrame(() => {
      liveEl.textContent = message;
    });
  }

  function getStoredTheme() {
    const saved = safeStorageGet(THEME_STORAGE_KEY);
    if (saved === 'light' || saved === 'dark') {
      return saved;
    }
    if (window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches) {
      return 'light';
    }
    const attr = document.documentElement.dataset.theme;
    return attr === 'light' ? 'light' : 'dark';
  }

  function syncThemeControls(theme) {
    const isLight = theme === 'light';
    const nextActionLabel = isLight ? 'Switch to dark theme' : 'Switch to light theme';
    const visibleText = isLight ? 'Dark' : 'Light';
    const toggles = document.querySelectorAll('[data-theme-toggle]');

    toggles.forEach((btn) => {
      btn.setAttribute('aria-pressed', isLight ? 'true' : 'false');
      btn.setAttribute('title', nextActionLabel);
      btn.setAttribute('aria-label', nextActionLabel);
      btn.dataset.currentTheme = theme;

      const labelNode = btn.querySelector('[data-theme-label]') || btn.querySelector('span:not([aria-hidden="true"])');
      if (labelNode) {
        labelNode.textContent = visibleText;
      } else {
        const textChild = Array.from(btn.childNodes).find(
          (n) => n.nodeType === Node.TEXT_NODE && n.nodeValue && n.nodeValue.trim().length > 0
        );
        if (textChild) {
          textChild.nodeValue = ' ' + visibleText;
        } else if (btn.children.length === 0) {
          btn.textContent = visibleText;
        }
      }
    });
  }

  function applyTheme(theme, options) {
    const opts = options || {};
    const normalized = theme === 'light' ? 'light' : 'dark';
    // Swap ink and background together so controls stay legible in both themes.
    document.documentElement.classList.add('changing-theme');
    document.documentElement.dataset.theme = normalized;
    const metaTheme = document.querySelector('meta[name="theme-color"]');
    if (metaTheme) metaTheme.setAttribute('content', normalized === 'light' ? '#f3f5f8' : '#070a0f');
    syncThemeControls(normalized);
    requestAnimationFrame(() => requestAnimationFrame(() => {
      document.documentElement.classList.remove('changing-theme');
    }));

    if (opts.persist) {
      safeStorageSet(THEME_STORAGE_KEY, normalized);
    }

    document.documentElement.dispatchEvent(
      new CustomEvent('monarr:themechange', {
        detail: { theme: normalized },
        bubbles: true,
      })
    );

    if (opts.announce) {
      announce('Switched to ' + normalized + ' theme.');
    }
  }

  function initTheme() {
    const initial = getStoredTheme();
    applyTheme(initial, { persist: false, announce: false });

    document.addEventListener('click', (event) => {
      const target = event.target instanceof Element ? event.target.closest('[data-theme-toggle]') : null;
      if (!target) return;
      const current = document.documentElement.dataset.theme === 'light' ? 'light' : 'dark';
      const next = current === 'light' ? 'dark' : 'light';
      applyTheme(next, { persist: true, announce: true });
    });
  }

  function initMobileDrawer() {
    const drawer = document.getElementById('mobile-drawer');
    const toggles = Array.from(document.querySelectorAll('[data-mobile-nav-toggle]'));
    if (!drawer || toggles.length === 0) return;

    let isOpen = false;
    let lastTrigger = toggles[0];

    function setDrawerState(open, restoreFocus) {
      isOpen = Boolean(open);
      drawer.classList.toggle('open', isOpen);
      drawer.setAttribute('aria-hidden', isOpen ? 'false' : 'true');
      if ('inert' in drawer) {
        drawer.inert = !isOpen;
      }

      toggles.forEach((btn) => {
        btn.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
        btn.setAttribute('aria-label', isOpen ? 'Close navigation menu' : 'Open navigation menu');
      });

      if (!isOpen && restoreFocus && lastTrigger) {
        lastTrigger.focus();
      }
    }

    setDrawerState(false, false);

    toggles.forEach((btn) => {
      btn.addEventListener('click', () => {
        lastTrigger = btn;
        setDrawerState(!isOpen, false);
        announce(isOpen ? 'Navigation menu opened.' : 'Navigation menu closed.');
      });
    });

    document.addEventListener('focusin', ({target}) => {
      if (isOpen && !drawer.contains(target) && !toggles.some(btn => btn.contains(target))) {
        setDrawerState(false, false);
      }
    });

    drawer.addEventListener('click', (event) => {
      const link = event.target instanceof Element ? event.target.closest('a[href]') : null;
      if (link) {
        setDrawerState(false, false);
      }
    });

    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && isOpen) {
        setDrawerState(false, true);
        announce('Navigation menu closed.');
      }
    });

    document.addEventListener('click', (event) => {
      if (!isOpen) return;
      const target = event.target;
      if (!(target instanceof Node)) return;
      if (drawer.contains(target)) return;
      if (toggles.some((btn) => btn.contains(target))) return;
      setDrawerState(false, false);
    });

    if (typeof window.matchMedia === 'function') {
      const desktopMq = window.matchMedia('(min-width: 901px)');
      const onMediaChange = (e) => {
        if (e.matches && isOpen) {
          setDrawerState(false, false);
        }
      };
      if (typeof desktopMq.addEventListener === 'function') {
        desktopMq.addEventListener('change', onMediaChange);
      } else if (typeof desktopMq.addListener === 'function') {
        desktopMq.addListener(onMediaChange);
      }
    }
  }

  function fallbackCopyText(text) {
    const previous = document.activeElement;
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.className = 'sr-only';
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand('copy');
    } catch (_) {
      ok = false;
    }
    document.body.removeChild(ta);
    previous?.focus({ preventScroll: true });
    return ok;
  }

  async function writeClipboard(text) {
    if (!text) return false;
    if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch (_) {
        return fallbackCopyText(text);
      }
    }
    return fallbackCopyText(text);
  }

  function initCopyButtons() {
    const resetTimers = new WeakMap();
    const attempts = new WeakMap();

    document.addEventListener('click', async (event) => {
      const btn =
        event.target instanceof Element
          ? event.target.closest('[data-copy-target], [data-copy-text]')
          : null;
      if (!btn) return;

      let text = '';
      const targetId = btn.getAttribute('data-copy-target');
      if (targetId) {
        const sourceEl = document.getElementById(targetId);
        if (sourceEl) {
          text = (sourceEl.textContent || '').trim();
        }
      } else {
        text = (btn.getAttribute('data-copy-text') || '').trim();
      }

      if (!text) return;
      const attempt = {};
      attempts.set(btn, attempt);
      window.clearTimeout(resetTimers.get(btn));
      btn.classList.remove('copied', 'is-copied');
      delete btn.dataset.copied;
      const copied = await writeClipboard(text);
      if (attempts.get(btn) !== attempt) return;
      const feedback = copied ? 'Copied' : 'Copy failed';

      let labelNode =
        btn.querySelector('[data-copy-label]') ||
        btn.querySelector('span:not([aria-hidden="true"])');
      let textChild = null;
      if (!labelNode) {
        textChild = Array.from(btn.childNodes).find(
          (n) => n.nodeType === Node.TEXT_NODE && n.nodeValue && n.nodeValue.trim().length > 0
        ) || null;
        if (!textChild && btn.children.length === 0) {
          labelNode = btn;
        }
      }

      if (labelNode) {
        if (!btn.dataset.copyOriginal) {
          btn.dataset.copyOriginal = labelNode.textContent || 'Copy';
        }
        labelNode.textContent = feedback;
      } else if (textChild) {
        if (!btn.dataset.copyOriginal) {
          btn.dataset.copyOriginal = textChild.nodeValue;
        }
        textChild.nodeValue = ' ' + feedback;
      }

      if (copied) {
        btn.dataset.copied = 'true';
        btn.classList.add('copied', 'is-copied');
        announce('Copied to clipboard.');
      } else {
        const source = targetId && document.getElementById(targetId);
        if (source) {
          const range = document.createRange();
          range.selectNodeContents(source);
          const selection = window.getSelection();
          selection.removeAllRanges();
          selection.addRange(range);
        }
        announce('Copy failed. Select and copy the text manually.');
      }

      const timer = window.setTimeout(() => {
        if (labelNode && btn.dataset.copyOriginal) {
          labelNode.textContent = btn.dataset.copyOriginal;
        } else if (textChild && btn.dataset.copyOriginal) {
          textChild.nodeValue = btn.dataset.copyOriginal;
        }
        delete btn.dataset.copied;
        btn.classList.remove('copied', 'is-copied');
      }, 1800);

      resetTimers.set(btn, timer);
    });
  }

  function initTabGroup(tabAttr, panelAttr) {
    const tabs = Array.from(document.querySelectorAll('[' + tabAttr + ']'));
    const panels = Array.from(document.querySelectorAll('[' + panelAttr + ']'));
    if (tabs.length === 0 || panels.length === 0) return;

    function activateTab(tab, moveFocus) {
      const key = tab.getAttribute(tabAttr);
      tabs.forEach((candidate) => {
        const active = candidate === tab;
        candidate.classList.toggle('active', active);
        candidate.setAttribute('aria-selected', active ? 'true' : 'false');
        candidate.setAttribute('tabindex', active ? '0' : '-1');
      });

      panels.forEach((panel) => {
        const match = panel.getAttribute(panelAttr) === key;
        panel.classList.toggle('active', match);
        if (match) {
          panel.removeAttribute('hidden');
        } else {
          panel.setAttribute('hidden', '');
        }
      });

      if (moveFocus) {
        tab.focus();
      }
    }

    tabs.forEach((tab, idx) => {
      tab.addEventListener('click', () => {
        activateTab(tab, false);
      });

      tab.addEventListener('keydown', (event) => {
        let nextIdx = -1;
        if (event.key === 'ArrowRight') {
          nextIdx = (idx + 1) % tabs.length;
        } else if (event.key === 'ArrowLeft') {
          nextIdx = (idx - 1 + tabs.length) % tabs.length;
        } else if (event.key === 'Home') {
          nextIdx = 0;
        } else if (event.key === 'End') {
          nextIdx = tabs.length - 1;
        }
        if (nextIdx !== -1) {
          event.preventDefault();
          activateTab(tabs[nextIdx], true);
        }
      });
    });
  }

  function setsMatch(selectedSet, candidateList) {
    if (selectedSet.size !== candidateList.length) return false;
    return candidateList.every((item) => selectedSet.has(item));
  }

  function initFeatureBuilder() {
    const presetButtons = Array.from(document.querySelectorAll('[data-profile-preset]'));
    const chipButtons = Array.from(document.querySelectorAll('[data-feature-chip]'));
    const countBadge = document.getElementById('feature-count-badge');
    const cargoCmdEl = document.getElementById('generated-cargo-cmd');
    const dockerCmdEl = document.getElementById('generated-docker-cmd');

    if (chipButtons.length === 0 || !cargoCmdEl || !dockerCmdEl) return;

    const selected = new Set(ALL_FEATURES);
    let forceCustomPreset = false;

    function detectMatchingPreset() {
      if (forceCustomPreset) return 'custom';
      if (setsMatch(selected, PRESETS.full)) return 'full';
      if (setsMatch(selected, PRESETS['nas-mediacenter'])) return 'nas-mediacenter';
      if (setsMatch(selected, PRESETS['qbit-mcp'])) return 'qbit-mcp';
      return 'custom';
    }

    function orderedSelectedList() {
      return ALL_FEATURES.filter((feat) => selected.has(feat));
    }

    function renderBuilder(shouldAnnounce) {
      const ordered = orderedSelectedList();
      const matchedPreset = detectMatchingPreset();

      presetButtons.forEach((btn) => {
        const name = btn.getAttribute('data-profile-preset');
        const active = name === matchedPreset;
        btn.classList.toggle('active', active);
        btn.setAttribute('aria-pressed', active ? 'true' : 'false');
      });

      chipButtons.forEach((chip) => {
        const feat = chip.getAttribute('data-feature-chip');
        const active = selected.has(feat);
        chip.classList.toggle('active', active);
        chip.setAttribute('aria-pressed', active ? 'true' : 'false');
      });

      const archCards = document.querySelectorAll('[data-archetype-card]');
      archCards.forEach((card) => {
        const cardChips = card.querySelectorAll('[data-feature-chip]');
        const activeInCard = Array.from(cardChips).filter((el) =>
          selected.has(el.getAttribute('data-feature-chip'))
        ).length;
        const badge = card.querySelector('[data-archetype-count]');
        if (badge) {
          badge.textContent = activeInCard + '/' + cardChips.length;
        }
      });

      if (countBadge) {
        countBadge.textContent = ordered.length + ' / ' + ALL_FEATURES.length + ' runtime modules · ' + matchedPreset;
      }

      if (matchedPreset === 'full') {
        cargoCmdEl.textContent = 'cargo build --release --locked -p monarr';
        dockerCmdEl.textContent = 'MONARR_FEATURES=full docker compose up -d --build';
      } else if (matchedPreset === 'nas-mediacenter') {
        cargoCmdEl.textContent =
          'cargo build --release --locked -p monarr --no-default-features --features nas-mediacenter';
        dockerCmdEl.textContent = 'MONARR_FEATURES=nas-mediacenter docker compose up -d --build';
      } else if (ordered.length === 0) {
        cargoCmdEl.textContent = 'cargo build --release --locked -p monarr --no-default-features';
        dockerCmdEl.textContent = 'MONARR_FEATURES=none docker compose up -d --build';
      } else {
        const joined = ordered.join(',');
        cargoCmdEl.textContent =
          'cargo build --release --locked -p monarr --no-default-features --features "' + joined + '"';
        dockerCmdEl.textContent = 'MONARR_FEATURES="' + joined + '" docker compose up -d --build';
      }

      if (shouldAnnounce) {
        announce(
          'Profile set to ' + matchedPreset + ' with ' + ordered.length + ' of ' + ALL_FEATURES.length + ' modules selected.'
        );
      }
    }

    presetButtons.forEach((btn) => {
      btn.addEventListener('click', () => {
        const preset = btn.getAttribute('data-profile-preset');
        if (!preset) return;
        forceCustomPreset = preset === 'custom';
        if (preset !== 'custom' && PRESETS[preset]) {
          selected.clear();
          PRESETS[preset].forEach((feat) => selected.add(feat));
        }
        renderBuilder(true);
      });
    });

    chipButtons.forEach((chip) => {
      chip.addEventListener('click', () => {
        const feat = chip.getAttribute('data-feature-chip');
        if (!feat) return;
        forceCustomPreset = false;
        if (selected.has(feat)) {
          selected.delete(feat);
        } else {
          selected.add(feat);
        }
        renderBuilder(true);
      });
    });

    renderBuilder(false);
  }

  function bootstrap() {
    initTheme();
    initMobileDrawer();
    initCopyButtons();
    initTabGroup('data-preview-tab', 'data-preview-panel');
    initTabGroup('data-deploy-tab', 'data-deploy-panel');
    initFeatureBuilder();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', bootstrap, { once: true });
  } else {
    bootstrap();
  }
})();
