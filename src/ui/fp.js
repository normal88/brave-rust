// BraveRust fingerprinting protection ("farbling", in the spirit of Brave's standard mode)
// and Global Privacy Control. Runs in every frame before page scripts.
// window.__brsCfg = { seed, fpDefault, fpOn: [hosts], fpOff: [hosts], gpc } is defined by
// a config script registered just before this one (and replaced when settings change).
(() => {
  if (window.__brsFp) return;
  Object.defineProperty(window, '__brsFp', { value: true });
  if (location.protocol !== 'http:' && location.protocol !== 'https:') return;

  const cfg = () => window.__brsCfg || { seed: 1, fpDefault: true, fpOn: [], fpOff: [], gpc: true };

  // The top-level site decides (iframes ask their ancestor origins).
  const topHost = (() => {
    try {
      const anc = location.ancestorOrigins;
      if (anc && anc.length) return new URL(anc[anc.length - 1]).hostname;
    } catch (e) {}
    return location.hostname;
  })();
  const site = (() => {
    const p = topHost.split('.');
    return p.length > 2 ? p.slice(-2).join('.') : topHost;
  })();

  const enabled = () => {
    const c = cfg();
    if (c.fpOff.includes(topHost)) return false;
    if (c.fpOn.includes(topHost)) return true;
    return !!c.fpDefault;
  };

  // Global Privacy Control.
  if (cfg().gpc) {
    try {
      Object.defineProperty(Navigator.prototype, 'globalPrivacyControl', { get: () => true, configurable: true });
    } catch (e) {}
  }
  if (!enabled()) return;

  // Deterministic per-session, per-site PRNG (mulberry32).
  let h = (cfg().seed >>> 0) ^ 0x9e3779b9;
  for (let i = 0; i < site.length; i++) h = Math.imul(h ^ site.charCodeAt(i), 2654435761);
  const rand = (() => {
    let a = h >>> 0;
    return () => {
      a |= 0; a = (a + 0x6d2b79f5) | 0;
      let t = Math.imul(a ^ (a >>> 15), 1 | a);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  })();
  const fixed = rand();

  const define = (obj, prop, getter) => {
    try { Object.defineProperty(obj, prop, { get: getter, configurable: true }); } catch (e) {}
  };

  // Hardware details.
  define(Navigator.prototype, 'hardwareConcurrency', () => 2 + Math.floor(fixed * 7));
  define(Navigator.prototype, 'deviceMemory', () => [2, 4, 8][Math.floor(fixed * 3)]);

  // Canvas: tiny, stable per-site noise on read-back.
  const noisify = (data) => {
    const r = rand;
    for (let i = 0; i < data.length; i += 4 * 97) {
      const k = Math.floor(r() * 3);
      data[i + k] = data[i + k] ^ 1;
    }
  };
  const origGetImageData = CanvasRenderingContext2D.prototype.getImageData;
  CanvasRenderingContext2D.prototype.getImageData = function (...args) {
    const img = origGetImageData.apply(this, args);
    try { noisify(img.data); } catch (e) {}
    return img;
  };
  const touch = (canvas) => {
    try {
      const ctx = canvas.getContext('2d');
      if (!ctx || !canvas.width || !canvas.height) return;
      const w = Math.min(canvas.width, 16), hgt = Math.min(canvas.height, 16);
      const img = origGetImageData.call(ctx, 0, 0, w, hgt);
      noisify(img.data);
      ctx.putImageData(img, 0, 0);
    } catch (e) {}
  };
  const origToDataURL = HTMLCanvasElement.prototype.toDataURL;
  HTMLCanvasElement.prototype.toDataURL = function (...args) { touch(this); return origToDataURL.apply(this, args); };
  const origToBlob = HTMLCanvasElement.prototype.toBlob;
  HTMLCanvasElement.prototype.toBlob = function (...args) { touch(this); return origToBlob.apply(this, args); };

  // WebGL: generic vendor/renderer strings.
  const patchGL = (proto) => {
    if (!proto) return;
    const orig = proto.getParameter;
    proto.getParameter = function (p) {
      if (p === 0x9245) return 'Google Inc.';           // UNMASKED_VENDOR_WEBGL
      if (p === 0x9246) return 'ANGLE (Generic GPU)';   // UNMASKED_RENDERER_WEBGL
      return orig.call(this, p);
    };
  };
  patchGL(window.WebGLRenderingContext && WebGLRenderingContext.prototype);
  patchGL(window.WebGL2RenderingContext && WebGL2RenderingContext.prototype);

  // Web Audio: tiny noise in analysed/rendered data.
  try {
    const origGetChannelData = AudioBuffer.prototype.getChannelData;
    AudioBuffer.prototype.getChannelData = function (...args) {
      const data = origGetChannelData.apply(this, args);
      for (let i = 0; i < data.length; i += 100) data[i] += (fixed - 0.5) * 1e-7;
      return data;
    };
  } catch (e) {}
})();
