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

  // ---- Procedural cosmetic filters (uBO/Brave syntax: :has-text, :upward, :remove(), ...).
  // adblock-rust hands them over as JSON: {selector:[{type,arg}...], action:{type,arg}|null}
  const rules = [];
  const toRe = (arg) => {
    const m = /^\/(.+)\/([a-z]*)$/.exec(arg);
    if (m) { try { return new RegExp(m[1], m[2]); } catch (e) { return null; } }
    return null;
  };
  const textMatch = (text, arg) => {
    const re = toRe(arg);
    return re ? re.test(text) : text.includes(arg);
  };
  const relQuery = (el, sel) => {
    try { return [...el.querySelectorAll(/^[>+~]/.test(sel.trim()) ? ':scope' + sel : ':scope ' + sel)]; } catch (e) { return []; }
  };
  const ops = {
    'css-selector': (els, arg, first) => first
      ? (() => { try { return [...document.querySelectorAll(arg)]; } catch (e) { return []; } })()
      : els.flatMap((el) => relQuery(el, arg)),
    'has-text': (els, arg) => els.filter((el) => textMatch(el.textContent || '', arg)),
    'min-text-length': (els, arg) => els.filter((el) => (el.textContent || '').length >= Number(arg)),
    'matches-path': (els, arg) => (textMatch(location.pathname + location.search, arg) ? els : []),
    'matches-attr': (els, arg) => {
      const m = /^"?([^"=]+)"?(?:="?(.*?)"?)?$/.exec(arg);
      if (!m) return [];
      const nameRe = toRe(m[1]);
      return els.filter((el) => [...el.attributes].some((a) =>
        (nameRe ? nameRe.test(a.name) : a.name === m[1]) && (m[2] === undefined || textMatch(a.value, m[2]))));
    },
    'matches-css': (els, arg, _f, pseudo) => {
      const i = arg.indexOf(':');
      if (i < 0) return [];
      const prop = arg.slice(0, i).trim(), val = arg.slice(i + 1).trim();
      return els.filter((el) => textMatch(getComputedStyle(el, pseudo || null).getPropertyValue(prop), val));
    },
    'matches-css-before': (els, arg) => ops['matches-css'](els, arg, false, '::before'),
    'matches-css-after': (els, arg) => ops['matches-css'](els, arg, false, '::after'),
    'upward': (els, arg) => els.map((el) => {
      if (/^\d+$/.test(arg)) { let n = Number(arg), p = el; while (p && n-- > 0) p = p.parentElement; return p; }
      try { return el.parentElement && el.parentElement.closest(arg); } catch (e) { return null; }
    }).filter(Boolean),
    'xpath': (els, arg) => els.flatMap((el) => {
      const out = [];
      try {
        const r = document.evaluate(arg, el, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
        for (let i = 0; i < r.snapshotLength; i++) if (r.snapshotItem(i).nodeType === 1) out.push(r.snapshotItem(i));
      } catch (e) {}
      return out;
    }),
  };
  const runRule = (rule) => {
    let els = [document.documentElement];
    rule.selector.forEach((op, i) => {
      const f = ops[op.type];
      els = f ? f(els, op.arg, i === 0) : [];
    });
    for (const el of new Set(els)) {
      const a = rule.action;
      if (!a) el.style.setProperty('display', 'none', 'important');
      else if (a.type === 'remove') el.remove();
      else if (a.type === 'style') el.style.cssText += ';' + a.arg.replace(/;?\s*$/, '').split(';').map((d) => d + ' !important').join(';');
      else if (a.type === 'remove-attr') el.removeAttribute(a.arg);
      else if (a.type === 'remove-class') el.classList.remove(a.arg);
    }
  };
  let procTimer = null;
  const runAll = () => { procTimer = null; for (const r of rules) { try { runRule(r); } catch (e) {} } };
  const schedule = () => { if (rules.length && !procTimer) procTimer = setTimeout(runAll, 150); };
  const seenRules = new Set();
  Object.defineProperty(window, '__brsProcedural', {
    value: (list) => {
      for (const s of list || []) {
        if (seenRules.has(s)) continue;
        seenRules.add(s);
        try { const r = JSON.parse(s); if (Array.isArray(r.selector)) rules.push(r); } catch (e) {}
      }
      if (document.readyState !== 'loading') schedule();
    },
  });
  document.addEventListener('DOMContentLoaded', () => {
    // 1 = scriptlets ran at document start, 2 = late fallback, 0 = none (debug log only)
    post({ t: 'sc', v: window.__brsSc || 0, u: location.href });
    if (window.__brsEarlyProcedural) window.__brsProcedural(window.__brsEarlyProcedural);
    schedule();
    new MutationObserver(schedule).observe(document.documentElement, { childList: true, subtree: true });
  });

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
