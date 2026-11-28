// Builds assets/resources.json for adblock-rust: uBlock Origin's scriptlets and
// redirect resources (from its latest release) plus Brave's own extra resources.
//
// uBO's scriptlets are ES modules that register themselves when imported, so we
// import them in Node and serialize what they registered — the same approach
// Brave uses for its resources component.
//
//   node tools/build-resources.mjs
//
// Output licenses: uBlock Origin scriptlets/resources are GPL-3.0; Brave's
// resources are MPL-2.0. See assets/THIRD_PARTY_NOTICES.md.

import { mkdir, writeFile, readFile } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { join, dirname, extname } from 'node:path';
import { tmpdir } from 'node:os';
import { pathToFileURL, fileURLToPath } from 'node:url';

const UA = { 'User-Agent': 'brave-rust-resource-builder' };
const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const OUT = join(ROOT, 'assets', 'resources.json');

async function json(url) {
  const r = await fetch(url, { headers: { ...UA, Accept: 'application/vnd.github+json' } });
  if (!r.ok) throw new Error(`${r.status} ${url}`);
  return r.json();
}
async function bytes(url) {
  const r = await fetch(url, { headers: UA });
  if (!r.ok) throw new Error(`${r.status} ${url}`);
  return Buffer.from(await r.arrayBuffer());
}

const MIME = {
  '.js': 'application/javascript',
  '.html': 'text/html',
  '.gif': 'image/gif',
  '.png': 'image/png',
  '.mp3': 'audio/mp3',
  '.mp4': 'video/mp4',
  '.css': 'text/css',
  '.json': 'application/json',
  '.xml': 'text/xml',
  '.txt': 'text/plain',
  '': 'text/plain',
};

const tag = (await json('https://api.github.com/repos/gorhill/uBlock/releases/latest')).tag_name;
console.log(`uBlock Origin release: ${tag}`);
const raw = (p) => `https://raw.githubusercontent.com/gorhill/uBlock/${tag}/${p}`;
const work = join(tmpdir(), `brs-ubo-${tag}`);

// Mirror the files we need into a temp folder with the same layout.
async function mirrorDir(dir) {
  const list = await json(`https://api.github.com/repos/gorhill/uBlock/contents/${dir}?ref=${tag}`);
  for (const f of list) {
    if (f.type !== 'file') continue;
    const dest = join(work, f.path);
    if (existsSync(dest)) continue;
    await mkdir(dirname(dest), { recursive: true });
    await writeFile(dest, await bytes(raw(f.path)));
  }
}
await mirrorDir('src/js/resources');
await mirrorDir('src/web_accessible_resources');
const rr = join(work, 'src/js/redirect-resources.js');
if (!existsSync(rr)) await writeFile(rr, await bytes(raw('src/js/redirect-resources.js')));

// Some modules import files outside src/js/resources: follow relative imports until none are missing.
import { readdir } from 'node:fs/promises';
import { posix } from 'node:path';
async function jsFiles(dir) {
  const out = [];
  for (const e of await readdir(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) out.push(...(await jsFiles(p)));
    else if (p.endsWith('.js')) out.push(p);
  }
  return out;
}
for (let round = 0; round < 10; round++) {
  let fetched = 0;
  for (const file of await jsFiles(join(work, 'src'))) {
    const rel = file.slice(work.length + 1).split('\\').join('/');
    const src = await readFile(file, 'utf8');
    for (const m of src.matchAll(/(?:import|export)\s[^'"]*?['"](\.{1,2}\/[^'"]+)['"]|import\s*['"](\.{1,2}\/[^'"]+)['"]/g)) {
      const spec = m[1] || m[2];
      const target = posix.normalize(posix.join(posix.dirname(rel), spec));
      const dest = join(work, target);
      if (existsSync(dest)) continue;
      await mkdir(dirname(dest), { recursive: true });
      await writeFile(dest, await bytes(raw(target)));
      fetched++;
    }
  }
  if (!fetched) break;
}

const resources = new Map();
const b64 = (s) => Buffer.from(s).toString('base64');

// 1) Scriptlets
const { builtinScriptlets } = await import(pathToFileURL(join(work, 'src/js/resources/scriptlets.js')).href);
let trusted = 0;
for (const s of builtinScriptlets) {
  if (!s || !s.name || typeof s.fn !== 'function') continue;
  // adblock-rust only *injects* `application/javascript` scriptlets; `fn/javascript` is for
  // helper functions that scriptlets depend on (uBO names those `*.fn`).
  const res = {
    name: s.name,
    aliases: Array.isArray(s.aliases) ? s.aliases : [],
    kind: { mime: s.name.endsWith('.fn') ? 'fn/javascript' : 'application/javascript' },
    content: b64(s.fn.toString()),
  };
  if (Array.isArray(s.dependencies) && s.dependencies.length) res.dependencies = s.dependencies.filter((d) => typeof d === 'string');
  if (s.requiresTrust) { res.permission = 1; trusted++; }
  resources.set(res.name, res);
}
const scriptletCount = resources.size;

// 2) Redirect resources (noop.js, 1x1.gif, googletagservices_gpt.js, ...)
const redirects = (await import(pathToFileURL(rr).href)).default;
let redirectCount = 0;
for (const [name, details] of redirects) {
  const file = join(work, 'src/web_accessible_resources', name);
  if (!existsSync(file)) continue;
  if (resources.has(name)) continue; // never shadow a scriptlet
  const alias = details.alias ? (Array.isArray(details.alias) ? details.alias : [details.alias]) : [];
  resources.set(name, {
    name,
    aliases: alias,
    kind: { mime: MIME[extname(name)] ?? 'text/plain' },
    content: (await readFile(file)).toString('base64'),
  });
  redirectCount++;
}

// 3) Brave's own resources (override uBO entries with the same name, like Brave does)
const brave = await json('https://raw.githubusercontent.com/brave/adblock-resources/master/dist/resources.json');
for (const r of brave) resources.set(r.name, r);

await mkdir(dirname(OUT), { recursive: true });
await writeFile(OUT, JSON.stringify([...resources.values()]));
console.log(`scriptlets: ${scriptletCount} (${trusted} trusted), redirects: ${redirectCount}, brave: ${brave.length}`);
console.log(`wrote ${OUT} (${resources.size} resources)`);
