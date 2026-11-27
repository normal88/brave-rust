# Internal page contract (brave:// pages)

Pages are plain HTML files in `src/ui/pages/`, embedded into the exe and served by the
browser's custom protocol. Address bar shows `brave://<name>`; the real URL is `http://brs.<name>/`.

| page file          | URL                    | shown as           |
|--------------------|------------------------|--------------------|
| `newtab.html`      | `http://brs.newtab/`   | (empty omnibox)    |
| `settings.html`    | `http://brs.settings/` (`#shields`, `#appearance`, ... deep links) | `brave://settings` |
| `history.html`     | `http://brs.history/`  | `brave://history`  |
| `bookmarks.html`   | `http://brs.bookmarks/`| `brave://bookmarks`|
| `downloads.html`   | `http://brs.downloads/`| `brave://downloads`|

## Every page must

```html
<!doctype html>
<html lang="{{LANG}}" dir="{{DIR}}">
<head>
<meta charset="utf-8">
<title>...</title>
<link rel="stylesheet" href="http://brs.ui/common.css">
<script>window.__BRS_BOOT__ = {{BOOT}};</script>
<script src="http://brs.ui/api.js"></script>
...
```

`{{LANG}}`, `{{DIR}}`, `{{BOOT}}` are replaced by the server. `{{BOOT}}` is JSON:
`{ "lang": "ar"|"en", "dir": "rtl"|"ltr", "private": bool, "version": "0.2.0" }`.

* Every user-visible string exists in Arabic **and** English: `brs.t({ ar: '...', en: '...' })`.
  Default language is Arabic (RTL). Use logical CSS (`margin-inline-start`, `inset-inline-end`)
  so both directions work.
* Use the tokens/classes in `common.css` (Leo-style). Light and dark both come from
  `prefers-color-scheme`. Never hard-code a single theme.
* Icons are inline SVG (stroke `currentColor`, 1.5px, 20x20, rounded caps) — no external files,
  no web fonts, no CDNs (pages must work offline).
* Favicons of sites: use the item's `favicon` field when non-empty, otherwise
  `https://<host>/favicon.ico`, with `onerror` falling back to a globe SVG.
* No `alert/confirm/prompt` — use the `.backdrop/.dialog` styles.

## Calling the browser

`brs.call(method, args) -> Promise<result>`; `brs.on(event, fn)` for pushed events.

### settings
* `settings.get` -> settings object (shape below)
* `settings.set {path, value}` -> full settings object. `path` is dotted, e.g. `"shields.ads"`.

```json
{
  "language": "ar",                 // "ar" | "en"
  "theme": "system",                // "system" | "light" | "dark"
  "showHomeButton": false,
  "bookmarksBar": "ntp",            // "always" | "ntp" | "never"
  "wideAddressBar": false,
  "tabHoverCards": true,
  "searchEngine": "brave",          // "brave" | "google" | "duckduckgo" | "bing" | "startpage" | "qwant" | "ecosia"
  "searchSuggestions": true,
  "startup": "ntp",                 // "ntp" | "continue" | "home"
  "homepage": "",
  "closeWindowWithLastTab": true,
  "shields": {
    "ads": "standard",              // "aggressive" | "standard" | "allow"
    "https": "standard",            // "strict" | "standard" | "disabled"
    "fingerprinting": "standard",   // "standard" | "off"   (Brave calls on = "standard")
    "scripts": false,               // block scripts by default
    "cookies": "cross-site",        // "cross-site" | "allow"   (applied at next start)
    "showCount": true,              // show blocked count badge on the shields icon
    "gpc": true                     // send Global Privacy Control
  },
  "downloads": { "dir": "C:\\Users\\x\\Downloads", "ask": false },
  "ntp": {
    "background": "brave-1",        // "brave-1".."brave-6" gradients | "solid-<hex>" e.g. "solid-#1e2a4a" | "custom"
    "showStats": true, "showClock": true, "showTopSites": true, "showSearch": true
  }
}
```

### history
* `history.query {q, limit, before}` -> `{ items: [{ id, url, title, favicon, time }] }`
  newest first; `time` is ms since epoch; `before` (ms) pages backwards; default limit 100.
* `history.delete {ids:[...]}` -> `{}`
* `data.clear {history, downloads, cookies, cache, since}` -> `{}`
  (`since`: "hour" | "day" | "week" | "month" | "all"; the booleans pick what to clear)

### bookmarks
* `bookmarks.list` -> `{ items: [{ id, title, url, favicon, folder, added }] }`
  (`folder`: "bar" = Bookmarks bar, "other" = Other bookmarks)
* `bookmarks.add {title, url, folder}` -> item
* `bookmarks.update {id, title, url, folder}` -> item
* `bookmarks.delete {id}` -> `{}`
* `bookmarks.move {id, index}` -> `{}` (reorder within its folder)

### downloads
* `downloads.list` -> `{ items: [{ id, url, file, path, received, total, state, started, error }] }`
  `state`: "in_progress" | "paused" | "completed" | "interrupted" | "cancelled"; `total` may be 0 (unknown).
* `downloads.action {id, action}` -> `{}` with action: "open" | "show" | "cancel" | "pause" | "resume" | "remove" | "retry"
* `downloads.clear` -> `{}` (removes finished/cancelled entries from the list)
* event `downloads` -> `{ items: [...] }` pushed whenever progress or the list changes.

### shields / filter lists
* `shields.stats` -> `{ blocked, bandwidth, timeSaved }` (bandwidth bytes, timeSaved seconds)
* `shields.lists` -> `{ lists: [{ name, title, url, updated, rules }], customFilters, engineRules }`
  (`updated`: ms epoch or 0)
* `shields.updateLists` -> `{}` (event `lists` follows when done, same shape as `shields.lists`)
* `shields.setCustomFilters {text}` -> `{}` (engine rebuilds)
* `sites.list` -> `{ items: [{ host, shields, ads, https, fingerprinting, scripts }] }` (only sites that differ from defaults)
* `sites.reset {host}` -> `{}`

### new tab page
* `ntp.topSites` -> `{ items: [{ url, title, favicon }] }` (most visited, up to 8)
* `ntp.removeTopSite {url}` -> `{}`
* `ntp.setBackgroundImage {dataUrl}` -> `{}` (custom image; afterwards set `ntp.background` = "custom").
  The image is then served at `http://brs.ui/ntp-background`.
* event `stats` -> `{ blocked, bandwidth, timeSaved }` while the page is open.

### misc
* `open {url, disposition}` -> `{}`; disposition "current" | "newtab" | "background".
  Accepts `brave://` URLs.
* `app.info` -> `{ version, webview2, adblock, wry, rust }`
