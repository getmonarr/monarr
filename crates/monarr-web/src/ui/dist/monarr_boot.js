import init from '/assets/monarr-ui.js?v=__WASM_JS_V__';

(async () => {
  try {
    try {
      const savedTheme = localStorage.getItem('monarr_theme');
      document.documentElement.dataset.theme = savedTheme === 'light' ? 'light' : 'dark';
      const savedDensity = localStorage.getItem('monarr_density');
      document.documentElement.dataset.density = savedDensity === 'compact' ? 'compact' : 'comfortable';
      const savedScale = localStorage.getItem('monarr_ui_scale');
      document.documentElement.dataset.scale =
        savedScale === '90' || savedScale === '110' || savedScale === '125' ? savedScale : '100';
      const savedIncognito = localStorage.getItem('monarr_incognito');
      if (savedIncognito === 'true') {
        document.documentElement.dataset.incognito = 'true';
      }
    } catch (_) {}

    await init({ module_or_path: '/assets/monarr-ui.wasm?v=__WASM_V__' });
    const bootEl = document.getElementById('monarr-boot-splash');
    if (bootEl) bootEl.remove();
  } catch (err) {
    console.error('Monarr WASM UI boot failed:', err);
    const root = document.getElementById('app') || document.body;
    root.replaceChildren();
    const box = document.createElement('div');
    box.style.cssText = 'max-width:520px;margin:64px auto;padding:20px;border-radius:10px;background:#1e222b;color:#f1f5f9;border:1px solid #ef4444;font-family:system-ui,sans-serif;';
    const h = document.createElement('h2');
    h.textContent = 'Monarr UI failed to initialize';
    h.style.margin = '0 0 8px 0';
    const p = document.createElement('p');
    p.textContent = String(err && err.message ? err.message : err);
    p.style.cssText = 'margin:0;color:#fca5a5;font-size:13px;word-break:break-word;';
    box.appendChild(h);
    box.appendChild(p);
    root.appendChild(box);
  }
})();
