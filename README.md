# brave-rust

A Brave-style desktop browser for Windows, written in Rust.

It uses Chromium through **WebView2** (via [wry](https://github.com/tauri-apps/wry) / [tao](https://github.com/tauri-apps/tao)) and blocks ads and trackers with **[adblock-rust](https://github.com/brave/adblock-rust)**, the same engine Brave uses.

> Not affiliated with or endorsed by Brave Software. "Brave" and the Brave logo are trademarks of Brave Software, Inc.

## Features

- **Brave look**: frameless window with tabs in the title bar, centered address bar, light/dark themes, private windows
- **Shields** (per site), set up like Brave's:
  - the same default filter lists Brave enables (uBlock Origin incl. quick-fixes/unbreak, EasyList, EasyPrivacy, Brave's own lists, first-party, cookie-notice and app-promo blockers) + Liste AR + your custom filters
  - **scriptlets** (uBO + Brave) injected at document start — this is what removes YouTube/Twitch-style ads — and `$redirect` stubs
  - Standard mode with Brave's first-party protections, or Aggressive
  - cosmetic filtering incl. procedural filters (`:has-text`, `:upward`, `:remove()`, …)
  - tracking-parameter stripping (fbclid, gclid, …), automatic HTTPS upgrade with HTTP fallback
  - block scripts, fingerprinting protection, Global Privacy Control
  - the compiled engine is cached on disk, so Shields is ready before the first page loads
- **Tabs**: drag to reorder, context menu, hover cards, audio/mute indicator, tab search, reopen closed tab
- **Address bar**: suggestions from history, bookmarks and your search engine
- **Find in page**, zoom, print, full screen, developer tools
- **Internal pages**: `brave://settings`, `brave://history`, `brave://bookmarks`, `brave://downloads`, and a new tab page with blocking stats
- **Downloads** with progress, pause/resume and a downloads bubble
- **Session restore** and Chromium/Brave keyboard shortcuts
- **Languages**: Arabic (RTL) and English

## Build

Requirements: Windows 10/11, the [WebView2 runtime](https://developer.microsoft.com/microsoft-edge/webview2/) (preinstalled on Windows 11), Rust (MSVC toolchain), and the Windows SDK for embedding the app icon.

```powershell
cargo build --release
.\target\release\brave-rust.exe
```

Data (profile, history, bookmarks, filter lists, settings) is stored in `%LOCALAPPDATA%\BraveRust`
(override with the `BRAVERUST_DATA` environment variable; `BRAVERUST_DEBUG=1` writes a `debug.log` of blocked requests and scriptlet timing).

### Scriptlet resources

`assets/resources.json` (uBO scriptlets + redirect resources + Brave resources) is generated with Node.js:

```powershell
node tools/build-resources.mjs
```

The browser downloads it from this repository at runtime. See `assets/THIRD_PARTY_NOTICES.md` for licenses.

## Layout

| Path | What it is |
|------|------------|
| `src/main.rs` | windows, tabs, commands, the API used by internal pages |
| `src/hooks.rs` | WebView2 hooks: network blocking, HTTPS upgrade, downloads, find, shortcuts |
| `src/shields.rs` | filter lists and the adblock-rust engine |
| `src/store.rs` | settings, per-site Shields, history, bookmarks, downloads, session |
| `src/ui/chrome.html` | the toolbar (tab strip, address bar, panels) |
| `src/ui/pages/` | `brave://` pages |
| `src/ui/API.md` | contract between the internal pages and the browser |
