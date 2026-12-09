/* ==========================================================================
   Monarr Brand Portal Controller (brand.html)
   Strict CSP · Safe textContent DOM updates · Zero network requests
   ========================================================================== */
(() => {
  'use strict';

  const SURFACE_META = {
    obsidian: {
      className: 'is-obsidian',
      label: 'Dark Obsidian (#070a0f)',
      announcement: 'Brand showcase surface set to Dark Obsidian.',
    },
    paper: {
      className: 'is-paper',
      label: 'Light Paper (#f8fafd)',
      announcement: 'Brand showcase surface set to Light Paper.',
    },
    blueprint: {
      className: 'is-blueprint',
      label: 'Blueprint Grid (#09131f)',
      announcement: 'Brand showcase surface set to Blueprint Grid.',
    },
  };

  const POLARITY_META = {
    all: {
      className: 'polarity-all',
      announcement: 'Showing Dark and Light OKLCH token pairs side-by-side.',
    },
    dark: {
      className: 'polarity-dark',
      announcement: 'Showing Dark Obsidian OKLCH tokens only.',
    },
    light: {
      className: 'polarity-light',
      announcement: 'Showing Light Paper OKLCH tokens only.',
    },
  };

  function announce(message) {
    const liveEl = document.getElementById('live-status');
    if (!liveEl || !message) return;
    liveEl.textContent = '';
    window.requestAnimationFrame(() => {
      liveEl.textContent = message;
    });
  }

  function initSurfaceShowcase() {
    const stageGrid = document.getElementById('brand-stage-grid');
    const stageLabel = document.getElementById('brand-stage-label');
    const buttons = Array.from(document.querySelectorAll('[data-surface-mode]'));
    if (!stageGrid || buttons.length === 0) return;

    function setSurface(mode, shouldAnnounce) {
      const cfg = SURFACE_META[mode] || SURFACE_META.obsidian;
      Object.values(SURFACE_META).forEach((entry) => {
        stageGrid.classList.remove(entry.className);
      });
      stageGrid.classList.add(cfg.className);
      stageGrid.dataset.surface = mode;

      buttons.forEach((btn) => {
        const active = btn.getAttribute('data-surface-mode') === mode;
        btn.setAttribute('aria-pressed', active ? 'true' : 'false');
        btn.classList.toggle('active', active);
      });

      if (stageLabel) {
        stageLabel.textContent = cfg.label;
      }

      if (shouldAnnounce) {
        announce(cfg.announcement);
      }
    }

    buttons.forEach((btn) => {
      btn.addEventListener('click', () => {
        const mode = btn.getAttribute('data-surface-mode') || 'obsidian';
        setSurface(mode, true);
      });
    });

    setSurface('obsidian', false);
  }

  function initPalettePolarityToggle() {
    const swatchGrid = document.getElementById('swatch-grid');
    const buttons = Array.from(document.querySelectorAll('[data-palette-polarity]'));
    if (!swatchGrid || buttons.length === 0) return;

    function setPolarity(polarity, shouldAnnounce) {
      const cfg = POLARITY_META[polarity] || POLARITY_META.all;
      Object.values(POLARITY_META).forEach((entry) => {
        swatchGrid.classList.remove(entry.className);
      });
      swatchGrid.classList.add(cfg.className);

      buttons.forEach((btn) => {
        const active = btn.getAttribute('data-palette-polarity') === polarity;
        btn.setAttribute('aria-pressed', active ? 'true' : 'false');
        btn.classList.toggle('active', active);
      });

      if (shouldAnnounce) {
        announce(cfg.announcement);
      }
    }

    buttons.forEach((btn) => {
      btn.addEventListener('click', () => {
        const polarity = btn.getAttribute('data-palette-polarity') || 'all';
        setPolarity(polarity, true);
      });
    });

    setPolarity('all', false);
  }

  function bootstrap() {
    initSurfaceShowcase();
    initPalettePolarityToggle();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', bootstrap, { once: true });
  } else {
    bootstrap();
  }
})();
