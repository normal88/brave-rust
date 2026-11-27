// Injected into every page's main frame by BraveRust: cosmetic filtering + panel dismissal.
(() => {
  if (window.__brsLoaded) return;
  Object.defineProperty(window, '__brsLoaded', { value: true });

  const post = (m) => {
    try { window.ipc.postMessage(JSON.stringify(m)); } catch (e) {}
  };

  // Clicking the page closes any open toolbar panel (menus, Shields...).
  window.addEventListener('mousedown', () => post({ t: 'pagedown' }), true);

  // Stylesheet used by Shields to hide ad elements.
  Object.defineProperty(window, '__brsHide', {
    value: (css) => {
      let s = document.getElementById('__brs_shields');
      if (!s) {
        s = document.createElement('style');
        s.id = '__brs_shields';
        (document.head || document.documentElement).appendChild(s);
      }
      s.textContent += css;
    },
  });

  if (location.protocol !== 'http:' && location.protocol !== 'https:') return;
  if (location.hostname.startsWith('brs.')) return;

  // Report class names and ids so generic hide rules can be applied.
  const seenC = new Set();
  const seenI = new Set();
  let qC = [], qI = [], timer = null;
  const flush = () => {
    timer = null;
    if (qC.length || qI.length) {
      post({ t: 'cosm', c: qC, i: qI });
      qC = []; qI = [];
    }
  };
  const take = (el) => {
    if (el.id && !seenI.has(el.id)) { seenI.add(el.id); qI.push(el.id); }
    if (el.classList) for (const c of el.classList) {
      if (!seenC.has(c)) { seenC.add(c); qC.push(c); }
    }
  };
  const scan = (root) => {
    if (root.nodeType !== 1) return;
    take(root);
    for (const el of root.querySelectorAll('[id],[class]')) take(el);
    if (!timer) timer = setTimeout(flush, 100);
  };

  post({ t: 'cosm_init', u: location.href });

  const start = () => {
    scan(document.documentElement);
    new MutationObserver((ms) => {
      for (const m of ms) {
        if (m.type === 'attributes') take(m.target);
        else for (const n of m.addedNodes) scan(n);
      }
      if ((qC.length || qI.length) && !timer) timer = setTimeout(flush, 100);
    }).observe(document.documentElement, {
      childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'id'],
    });
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start);
  else start();
})();
