// Bridge between BraveRust internal pages and the Rust side.
//   brs.call('history.query', { q: '' }).then(res => ...)
//   brs.on('downloads', list => ...)
//   brs.boot  -> { lang: 'ar'|'en', dir: 'rtl'|'ltr', private: bool, version: '...' }
//   brs.t(dict) -> picks dict[lang] (dict = { ar: '...', en: '...' })
(() => {
  const pending = new Map();
  const listeners = new Map();
  let seq = 0;

  window.__brsReply = (id, ok, data) => {
    const p = pending.get(id);
    if (!p) return;
    pending.delete(id);
    ok ? p.resolve(data) : p.reject(new Error(String(data)));
  };
  window.__brsEvent = (name, data) => {
    for (const fn of listeners.get(name) || []) {
      try { fn(data); } catch (e) { console.error(e); }
    }
  };

  const boot = window.__BRS_BOOT__ || { lang: 'ar', dir: 'rtl', private: false };

  window.brs = {
    boot,
    lang: boot.lang,
    call(method, args) {
      return new Promise((resolve, reject) => {
        const id = ++seq;
        pending.set(id, { resolve, reject });
        window.ipc.postMessage(JSON.stringify({ t: 'api', id, method, args: args || {} }));
        setTimeout(() => {
          if (pending.has(id)) { pending.delete(id); reject(new Error('timeout: ' + method)); }
        }, 15000);
      });
    },
    on(name, fn) {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(fn);
    },
    t(dict) { return dict[boot.lang] ?? dict.en ?? dict.ar ?? ''; },
    toast(msg) {
      let el = document.querySelector('.toast-msg');
      if (!el) { el = document.createElement('div'); el.className = 'toast-msg'; document.body.appendChild(el); }
      el.textContent = msg; el.classList.add('show');
      clearTimeout(el._h); el._h = setTimeout(() => el.classList.remove('show'), 2200);
    },
    // Formats a byte count in the current language.
    bytes(n) {
      const u = boot.lang === 'ar' ? ['بايت', 'ك.ب', 'م.ب', 'ج.ب'] : ['B', 'KB', 'MB', 'GB'];
      let i = 0; n = Number(n) || 0;
      while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
      return n.toLocaleString(boot.lang, { maximumFractionDigits: i ? 1 : 0 }) + ' ' + u[i];
    },
    host(url) { try { return new URL(url).hostname; } catch (e) { return url; } },
  };
})();
