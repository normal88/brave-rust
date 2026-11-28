#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! BraveRust: a Brave-style browser written in Rust.
//!
//! * Window: tao (frameless, Brave-like tab strip as the title bar).
//! * Web engine: WebView2 (Chromium) through wry; COM hooks in `hooks.rs`.
//! * Shields: Brave's own `adblock` crate (adblock-rust).
//! * UI: one full-window "chrome" webview clipped by a window region to the
//!   toolbar + open panels, and one webview per tab underneath it.

#[cfg(not(windows))]
compile_error!("BraveRust targets Windows (WebView2) only.");

mod hooks;
mod import;
mod shields;
mod store;


use serde_json::{Value, json};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use store::{Bookmarks, DownloadItem, Downloads, History, Session, Settings, SiteOverride, Stats, WindowSession};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::WindowBuilderExtWindows;
use tao::window::{Fullscreen, Icon, Window, WindowBuilder, WindowId};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadOperation;
use windows::Win32::Foundation::HWND;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::http::{Request, Response, header::CONTENT_TYPE};
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const NEWTAB_URL: &str = "http://brs.newtab/";
/// Toolbar height before the toolbar UI reports its real height (tab strip + toolbar).
const DEFAULT_TOP: f64 = 76.0;

const CONTENT_JS: &str = include_str!("ui/content.js");
const FP_JS: &str = include_str!("ui/fp.js");

/// Embedded UI files served at http://brs.ui/<name>.
fn asset(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "chrome.html" => ("text/html; charset=utf-8", include_str!("ui/chrome.html")),
        "common.css" => ("text/css; charset=utf-8", include_str!("ui/common.css")),
        "api.js" => ("text/javascript; charset=utf-8", include_str!("ui/api.js")),
        _ => return None,
    })
}

/// Internal pages served at http://brs.<name>/.
fn page(name: &str) -> Option<&'static str> {
    Some(match name {
        "newtab" => include_str!("ui/pages/newtab.html"),
        "settings" => include_str!("ui/pages/settings.html"),
        "history" => include_str!("ui/pages/history.html"),
        "bookmarks" => include_str!("ui/pages/bookmarks.html"),
        "downloads" => include_str!("ui/pages/downloads.html"),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug)]
pub enum KeyTarget {
    Tab(u32),
    Chrome(WindowId),
}

pub enum UserEvent {
    Chrome(WindowId, String),
    Content(u32, String),
    Title(u32, String),
    Load(u32, bool, String),
    Source(u32, String),
    History(u32, bool, bool),
    Favicon(u32, String),
    Audio(u32, bool),
    FullScreen(u32, bool),
    Zoom(u32, f64),
    Accel(KeyTarget, String),
    NewTab(u32, String),
    Blocked(u32, String, u64),
    Engine(Box<shields::LoadedEngine>),
    DownloadStarted(DownloadItem),
    DownloadProgress(u32, i64, i64, String, String),
    Find(u32, i32, i32),
    Suggest(WindowId, String, Vec<String>),
}

/// State shared with COM handlers (all on the UI thread).
pub struct Shared {
    pub engine: RefCell<Option<shields::Engines>>,
    pub settings: RefCell<Settings>,
    pub sites: RefCell<HashMap<String, SiteOverride>>,
    pub http_ok: RefCell<HashSet<String>>,
    pub download_ops: RefCell<HashMap<u32, ICoreWebView2DownloadOperation>>,
    pub next_download: Cell<u32>,
    pub proxy: EventLoopProxy<UserEvent>,
}

/// What the custom-protocol handler (other threads) needs to render pages.
struct PageEnv {
    lang: String,
    engine_name: String,
}

struct Tab {
    id: u32,
    webview: WebView,
    url: String,
    title: String,
    favicon: String,
    loading: bool,
    blocked: u32,
    blocked_list: Vec<String>,
    can_back: bool,
    can_forward: bool,
    audible: bool,
    muted: bool,
    zoom: f64,
    cosmetic_exceptions: HashSet<String>,
    generichide: bool,
    config_script: Rc<RefCell<Option<String>>>,
    doc_script: Rc<RefCell<hooks::DocScript>>,
    find: Option<(i32, i32)>,
}

struct Win {
    window: Window,
    chrome: WebView,
    chrome_hwnd: HWND,
    tabs: Vec<Tab>,
    active: usize,
    private: bool,
    ready: bool,
    dirty: bool,
    top: f64,
    region: Vec<(f64, f64, f64, f64, f64)>,
    content_fullscreen: bool,
    browser_fullscreen: bool,
}

struct App {
    shared: Rc<Shared>,
    context: WebContext,
    page_env: Arc<RwLock<PageEnv>>,
    wins: Vec<Win>,
    next_tab: u32,
    stats: Stats,
    history: History,
    bookmarks: Bookmarks,
    downloads: Downloads,
    paused_downloads: HashSet<u32>,
    lists: Vec<shields::ListInfo>,
    engine_rules: usize,
    lists_loading: bool,
    closed_tabs: Vec<String>,
    fp_seed: u64,
    dirty_history: bool,
    dirty_stats: bool,
    dirty_bookmarks: bool,
    dirty_downloads: bool,
    dirty_session: bool,
    push_stats: bool,
    push_downloads: bool,
    last_save: Instant,
    last_session: Option<WindowSession>,
    pending_import_toast: Option<String>,
}

// ---------------------------------------------------------------- helpers

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(w.max(1.0), h.max(1.0)).into(),
    }
}

fn js(v: &impl serde::Serialize) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
}

fn is_internal(url: &str) -> bool {
    url.starts_with("http://brs.")
}

/// "http://brs.settings/#shields" -> "brave://settings"
fn display_url(url: &str) -> String {
    if url.starts_with(NEWTAB_URL) {
        return String::new();
    }
    if let Some(rest) = url.strip_prefix("http://brs.") {
        let name = rest.split(['/', '#', '?']).next().unwrap_or("");
        let hash = rest.split_once('#').map(|(_, h)| h).unwrap_or("");
        return if hash.is_empty() { format!("brave://{name}") } else { format!("brave://{name}/{hash}") };
    }
    url.to_string()
}

/// Turns typed text into a URL: a web address, a brave:// page, or a search.
fn resolve_input(input: &str, settings: &Settings) -> String {
    let s = input.trim();
    if s.is_empty() {
        return NEWTAB_URL.into();
    }
    let lower = s.to_ascii_lowercase();
    for scheme in ["brave://", "chrome://", "edge://", "about:"] {
        if let Some(rest) = lower.strip_prefix(scheme) {
            let mut parts = rest.splitn(2, '/');
            let name = parts.next().unwrap_or("");
            let sub = parts.next().unwrap_or("").trim_matches('/');
            let name = match name {
                "newtab" | "blank" | "" => return NEWTAB_URL.into(),
                "extensions" | "flags" | "version" | "gpu" => "settings",
                "rewards" | "wallet" | "adblock" => "settings",
                n => n,
            };
            if page(name).is_some() {
                return if sub.is_empty() { format!("http://brs.{name}/") } else { format!("http://brs.{name}/#{sub}") };
            }
            return NEWTAB_URL.into();
        }
    }
    let has_scheme = ["http://", "https://", "file://", "view-source:", "data:", "ftp://"]
        .iter()
        .any(|p| lower.starts_with(p));
    if has_scheme {
        return s.into();
    }
    let host = s.split(['/', '?', '#']).next().unwrap_or("");
    let bare_host = host.split(':').next().unwrap_or("");
    let looks_like_host = !s.contains(' ')
        && (bare_host.contains('.') || bare_host == "localhost")
        && !bare_host.ends_with('.')
        && !bare_host.starts_with('.')
        && bare_host.rsplit('.').next().map(|tld| tld.chars().all(|c| c.is_alphanumeric() || c == '-')).unwrap_or(false);
    if looks_like_host {
        let local = bare_host == "localhost" || bare_host.parse::<std::net::IpAddr>().is_ok();
        return format!("{}://{s}", if local { "http" } else { "https" });
    }
    settings.search_url(s)
}

/// The black lion embedded by build.rs as icon resource #1 (all sizes, Windows picks the best one).
fn app_icon() -> Option<Icon> {
    use tao::platform::windows::IconExtWindows;
    Icon::from_resource(1, None).ok()
}

fn browser_args(settings: &Settings) -> String {
    let mut a = String::from("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection");
    if settings.shields.cookies == "cross-site" {
        a.push_str(" --test-third-party-cookie-phaseout");
    }
    a
}

fn theme_of(settings: &Settings) -> wry::Theme {
    match settings.theme.as_str() {
        "light" => wry::Theme::Light,
        "dark" => wry::Theme::Dark,
        _ => wry::Theme::Auto,
    }
}

/// Custom protocol: serves the toolbar UI, shared assets and brave:// pages.
fn protocol(env: Arc<RwLock<PageEnv>>, private: bool) -> impl Fn(wry::WebViewId, Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> + Send + Sync + 'static {
    move |_id, req| {
        let host = req.uri().host().unwrap_or("").to_string();
        let path = req.uri().path().trim_start_matches('/').to_string();
        let respond = |mime: &str, body: Vec<u8>, status: u16| {
            Response::builder()
                .status(status)
                .header(CONTENT_TYPE, mime)
                .header("Cache-Control", "no-store")
                .body(Cow::Owned(body))
                .unwrap()
        };
        let (lang, engine_name) = {
            let e = env.read().unwrap();
            (e.lang.clone(), e.engine_name.clone())
        };
        let dir = if lang == "ar" { "rtl" } else { "ltr" };
        let boot = json!({ "lang": lang, "dir": dir, "private": private, "version": VERSION, "engine": engine_name });
        let fill = |html: &str| {
            html.replace("{{LANG}}", &lang)
                .replace("{{DIR}}", dir)
                .replace("{{BOOT}}", &boot.to_string())
                .into_bytes()
        };
        // wry hands requests over as brs://<name>/... (host "ui"), but accept both forms.
        let host = host.strip_prefix("brs.").unwrap_or(&host).to_string();
        if host == "ui" {
            if path == "ntp-background" {
                let dir = store::data_dir();
                let mime = std::fs::read_to_string(dir.join("ntp-background.mime")).unwrap_or_else(|_| "image/jpeg".into());
                return match std::fs::read(dir.join("ntp-background")) {
                    Ok(b) => respond(&mime, b, 200),
                    Err(_) => respond("text/plain", vec![], 404),
                };
            }
            return match asset(&path) {
                Some((mime, body)) if mime.starts_with("text/html") => respond(mime, fill(body), 200),
                Some((mime, body)) => respond(mime, body.as_bytes().to_vec(), 200),
                None => respond("text/plain", b"not found".to_vec(), 404),
            };
        }
        match page(&host) {
            Some(html) => respond("text/html; charset=utf-8", fill(html), 200),
            None => respond("text/html; charset=utf-8", fill(page("newtab").unwrap()), 200),
        }
    }
}

fn spawn_engine_loader(proxy: EventLoopProxy<UserEvent>, force: bool) {
    let custom = store::custom_filters();
    std::thread::spawn(move || {
        let loaded = shields::load_engine(force, custom);
        let _ = proxy.send_event(UserEvent::Engine(Box::new(loaded)));
    });
}

fn open_path(path: &str, select: bool) {
    let mut cmd = std::process::Command::new("explorer.exe");
    if select {
        cmd.arg(format!("/select,{path}"));
    } else {
        cmd.arg(path);
    }
    let _ = cmd.spawn();
}

// ---------------------------------------------------------------- app

impl App {
    fn win_index(&self, id: WindowId) -> Option<usize> {
        self.wins.iter().position(|w| w.window.id() == id)
    }

    fn find_tab(&self, id: u32) -> Option<(usize, usize)> {
        for (wi, w) in self.wins.iter().enumerate() {
            if let Some(ti) = w.tabs.iter().position(|t| t.id == id) {
                return Some((wi, ti));
            }
        }
        None
    }

    fn tab_mut(&mut self, id: u32) -> Option<&mut Tab> {
        self.wins.iter_mut().flat_map(|w| w.tabs.iter_mut()).find(|t| t.id == id)
    }

    fn mark_dirty(&mut self, wi: usize) {
        if let Some(w) = self.wins.get_mut(wi) {
            w.dirty = true;
        }
    }

    fn mark_all_dirty(&mut self) {
        for w in self.wins.iter_mut() {
            w.dirty = true;
        }
    }

    fn fp_config_js(&self) -> String {
        let s = self.shared.settings.borrow();
        let sites = self.shared.sites.borrow();
        let mut on = Vec::new();
        let mut off = Vec::new();
        for (host, o) in sites.iter() {
            if o.shields == Some(false) || o.fingerprinting.as_deref() == Some("off") {
                off.push(host.clone());
            } else if o.fingerprinting.as_deref() == Some("standard") {
                on.push(host.clone());
            }
        }
        let cfg = json!({
            "seed": self.fp_seed,
            "fpDefault": s.shields.fingerprinting != "off",
            "fpOn": on,
            "fpOff": off,
            "gpc": s.shields.gpc,
        });
        format!("Object.defineProperty(window,'__brsCfg',{{value:{cfg},configurable:true}});")
    }

    // ------------------------------------------------------------ windows

    fn create_window(
        &mut self,
        elwt: &EventLoopWindowTarget<UserEvent>,
        private: bool,
        urls: Vec<String>,
        active: usize,
        maximized: bool,
    ) -> usize {
        let window = WindowBuilder::new()
            .with_title(if private { "BraveRust — نافذة خاصة" } else { "BraveRust" })
            .with_inner_size(tao::dpi::LogicalSize::new(1280.0, 820.0))
            .with_min_inner_size(tao::dpi::LogicalSize::new(500.0, 400.0))
            .with_decorations(false)
            .with_undecorated_shadow(true)
            .with_maximized(maximized)
            .with_window_icon(app_icon())
            .build(elwt)
            .expect("failed to create window");

        let wid = window.id();
        let proxy = self.proxy();
        let settings = self.shared.settings.borrow().clone();
        let size = window.inner_size().to_logical::<f64>(window.scale_factor());
        let bg = if private { (28, 21, 50, 255) } else { (30, 31, 35, 255) };
        let chrome = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_url("http://brs.ui/chrome.html")
            .with_bounds(rect(0.0, 0.0, size.width, size.height))
            .with_background_color(bg)
            .with_devtools(cfg!(debug_assertions))
            .with_hotkeys_zoom(false)
            .with_additional_browser_args(browser_args(&settings))
            .with_custom_protocol("brs".into(), protocol(self.page_env.clone(), private))
            .with_ipc_handler(move |req| {
                let _ = proxy.send_event(UserEvent::Chrome(wid, req.body().clone()));
            })
            .build_as_child(&window)
            .expect("failed to create toolbar");
        let _ = chrome.set_theme(theme_of(&settings));
        hooks::chrome_setup(&chrome, wid, self.proxy());
        let chrome_hwnd = chrome.hwnd();

        let w = Win {
            window,
            chrome,
            chrome_hwnd,
            tabs: Vec::new(),
            active: 0,
            private,
            ready: false,
            dirty: true,
            top: DEFAULT_TOP,
            region: Vec::new(),
            content_fullscreen: false,
            browser_fullscreen: false,
        };
        self.wins.push(w);
        let wi = self.wins.len() - 1;
        self.apply_region(wi);

        let urls = if urls.is_empty() { vec![NEWTAB_URL.to_string()] } else { urls };
        let active = active.min(urls.len() - 1);
        for (i, u) in urls.iter().enumerate() {
            self.open_tab(wi, u, i == active, None);
        }
        self.activate(wi, active);
        if urls[active] == NEWTAB_URL {
            self.focus_address(wi);
        }
        wi
    }

    fn proxy(&self) -> EventLoopProxy<UserEvent> {
        self.shared.proxy.clone()
    }

    /// Logical client size of a window.
    fn client_size(&self, wi: usize) -> (f64, f64) {
        let w = &self.wins[wi].window;
        let s = w.inner_size().to_logical::<f64>(w.scale_factor());
        (s.width, s.height)
    }

    fn layout(&mut self, wi: usize) {
        let (w, h) = self.client_size(wi);
        let win = &self.wins[wi];
        let _ = win.chrome.set_bounds(rect(0.0, 0.0, w, h));
        let fs = win.content_fullscreen || win.browser_fullscreen;
        let r = if fs { rect(0.0, 0.0, w, h) } else { rect(0.0, win.top, w, h - win.top) };
        for t in &win.tabs {
            let _ = t.webview.set_bounds(r);
        }
        self.apply_region(wi);
    }

    fn apply_region(&self, wi: usize) {
        let win = &self.wins[wi];
        if win.content_fullscreen || win.browser_fullscreen {
            hooks::set_region(win.chrome_hwnd, &[]);
            return;
        }
        let scale = win.window.scale_factor();
        let (w, _) = self.client_size(wi);
        let p = |v: f64| (v * scale).round() as i32;
        let mut rects = vec![(0, 0, p(w), p(win.top), 0)];
        for &(x, y, rw, rh, r) in &win.region {
            rects.push((p(x), p(y), p(rw), p(rh), p(r)));
        }
        hooks::set_region(win.chrome_hwnd, &rects);
    }

    fn content_rect(&self, wi: usize) -> Rect {
        let (w, h) = self.client_size(wi);
        let top = self.wins[wi].top;
        rect(0.0, top, w, h - top)
    }

    // ------------------------------------------------------------ tabs

    fn open_tab(&mut self, wi: usize, url: &str, activate: bool, index: Option<usize>) -> Option<u32> {
        let id = self.next_tab;
        self.next_tab += 1;
        let private = self.wins[wi].private;
        let bounds = self.content_rect(wi);
        let settings = self.shared.settings.borrow().clone();
        let top_url = Rc::new(RefCell::new(String::new()));
        let config_script = Rc::new(RefCell::new(None));
        let fp_js = format!("{}\n{}", self.fp_config_js(), FP_JS);

        let (p_ipc, p_title, p_load, p_new) = (self.proxy(), self.proxy(), self.proxy(), self.proxy());
        // Created blank: the URL is loaded only after the Shields hooks are attached and the
        // document-start script is registered (see below).
        let built = WebViewBuilder::new_with_web_context(&mut self.context)
            .with_bounds(bounds)
            .with_visible(false)
            .with_incognito(private)
            .with_devtools(true)
            .with_hotkeys_zoom(true)
            .with_clipboard(true)
            .with_additional_browser_args(browser_args(&settings))
            .with_initialization_script_for_main_only(fp_js, false)
            .with_initialization_script_for_main_only(CONTENT_JS, true)
            .with_custom_protocol("brs".into(), protocol(self.page_env.clone(), private))
            .with_ipc_handler(move |req| {
                let _ = p_ipc.send_event(UserEvent::Content(id, req.body().clone()));
            })
            .with_document_title_changed_handler(move |t| {
                let _ = p_title.send_event(UserEvent::Title(id, t));
            })
            .with_on_page_load_handler(move |ev, u| {
                let _ = p_load.send_event(UserEvent::Load(id, matches!(ev, PageLoadEvent::Finished), u));
            })
            .with_new_window_req_handler(move |u, _features| {
                let _ = p_new.send_event(UserEvent::NewTab(id, u));
                NewWindowResponse::Deny
            })
            .build_as_child(&self.wins[wi].window);

        let webview = match built {
            Ok(w) => w,
            Err(e) => {
                eprintln!("could not create tab: {e}");
                return None;
            }
        };
        let _ = webview.set_theme(theme_of(&settings));
        let doc_script = Rc::new(RefCell::new(hooks::DocScript::default()));
        let ctx = hooks::TabCtx {
            id,
            private,
            top_url,
            upgraded: Rc::new(RefCell::new(None)),
            doc_script: doc_script.clone(),
        };
        if let Err(e) = hooks::attach_tab(&webview, ctx, self.shared.clone()) {
            eprintln!("could not attach hooks: {e}");
        }
        hooks::prime_doc_script(&webview, &doc_script, url, &self.shared);
        let _ = webview.load_url(url);
        hooks::raise(self.wins[wi].chrome_hwnd);

        let tab = Tab {
            id,
            webview,
            url: url.into(),
            title: String::new(),
            favicon: String::new(),
            loading: true,
            blocked: 0,
            blocked_list: Vec::new(),
            can_back: false,
            can_forward: false,
            audible: false,
            muted: false,
            zoom: 1.0,
            cosmetic_exceptions: HashSet::new(),
            generichide: false,
            config_script,
            doc_script,
            find: None,
        };
        let win = &mut self.wins[wi];
        let at = index.unwrap_or(win.tabs.len()).min(win.tabs.len());
        win.tabs.insert(at, tab);
        if at <= win.active && win.tabs.len() > 1 && !activate {
            win.active += 1;
        }
        if activate {
            self.activate(wi, at);
        }
        self.dirty_session = true;
        self.mark_dirty(wi);
        Some(id)
    }

    fn activate(&mut self, wi: usize, index: usize) {
        let win = &mut self.wins[wi];
        if index >= win.tabs.len() {
            return;
        }
        if let Some(old) = win.tabs.get(win.active) {
            if win.active != index {
                hooks::find_stop(&old.webview);
            }
        }
        win.active = index;
        for (i, t) in win.tabs.iter().enumerate() {
            let _ = t.webview.set_visible(i == index);
        }
        let _ = win.tabs[index].webview.focus();
        let title = win.tabs[index].title.clone();
        self.update_title(wi, &title);
        let _ = self.wins[wi].chrome.evaluate_script("window.ui&&ui.closePanels(true)");
        self.mark_dirty(wi);
    }

    fn update_title(&self, wi: usize, title: &str) {
        let win = &self.wins[wi];
        let base = if win.private { "BraveRust (خاص)" } else { "BraveRust" };
        win.window.set_title(&if title.is_empty() { base.to_string() } else { format!("{title} - {base}") });
    }

    /// Returns false if the window should close.
    fn close_tab(&mut self, wi: usize, id: u32) -> bool {
        let Some(ti) = self.wins[wi].tabs.iter().position(|t| t.id == id) else { return true };
        if self.wins[wi].tabs.len() == 1 {
            let close_window = self.shared.settings.borrow().close_window_with_last_tab;
            if close_window {
                return false;
            }
            self.open_tab(wi, NEWTAB_URL, true, None);
        }
        let win = &mut self.wins[wi];
        let tab = win.tabs.remove(ti);
        if !win.private && !tab.url.is_empty() && !tab.url.starts_with(NEWTAB_URL) {
            self.closed_tabs.push(tab.url.clone());
        }
        drop(tab);
        let win = &mut self.wins[wi];
        let next = if ti < win.active {
            win.active - 1
        } else if ti == win.active {
            ti.min(win.tabs.len() - 1)
        } else {
            win.active
        };
        win.active = usize::MAX;
        self.activate(wi, next);
        self.dirty_session = true;
        true
    }

    fn close_window(&mut self, wi: usize) {
        if !self.wins[wi].private {
            self.last_session = Some(self.window_session(wi));
        }
        let win = self.wins.remove(wi);
        drop(win);
        self.dirty_session = true;
    }

    fn window_session(&self, wi: usize) -> WindowSession {
        let w = &self.wins[wi];
        WindowSession {
            tabs: w.tabs.iter().map(|t| t.url.clone()).filter(|u| !u.is_empty()).collect(),
            active: w.active,
            maximized: w.window.is_maximized(),
        }
    }

    fn save_session(&mut self) {
        let mut windows: Vec<WindowSession> =
            (0..self.wins.len()).filter(|&i| !self.wins[i].private).map(|i| self.window_session(i)).collect();
        if windows.is_empty() {
            if let Some(last) = self.last_session.clone() {
                windows.push(last);
            }
        }
        Session { windows }.save();
    }

    fn save_all(&mut self) {
        self.save_session();
        self.history.save();
        self.stats.save();
        self.bookmarks.save();
        self.downloads.save();
        self.dirty_history = false;
        self.dirty_stats = false;
        self.dirty_bookmarks = false;
        self.dirty_downloads = false;
        self.dirty_session = false;
    }

    fn focus_address(&self, wi: usize) {
        let w = &self.wins[wi];
        let _ = w.chrome.focus();
        let _ = w.chrome.evaluate_script("window.ui&&ui.focusAddress()");
    }

    fn active_tab(&self, wi: usize) -> Option<&Tab> {
        let w = self.wins.get(wi)?;
        w.tabs.get(w.active)
    }

    fn navigate(&mut self, wi: usize, input: &str, disposition: &str) {
        let url = resolve_input(input, &self.shared.settings.borrow());
        match disposition {
            "newtab" | "background" => {
                let at = self.wins[wi].active + 1;
                self.open_tab(wi, &url, disposition == "newtab", Some(at));
            }
            "newwindow" => {}
            _ => {
                let shared = self.shared.clone();
                let w = &mut self.wins[wi];
                if let Some(t) = w.tabs.get_mut(w.active) {
                    t.url = url.clone();
                    hooks::prime_doc_script(&t.webview, &t.doc_script, &url, &shared);
                    let _ = t.webview.load_url(&url);
                    let _ = t.webview.focus();
                }
            }
        }
        self.mark_dirty(wi);
    }

    /// Opens a brave:// page, reusing an existing tab of the same page (like Chromium).
    fn open_singleton(&mut self, wi: usize, url: &str) {
        let target = resolve_input(url, &self.shared.settings.borrow());
        let host = shields::host_of(&target);
        let w = &self.wins[wi];
        if let Some(i) = w.tabs.iter().position(|t| shields::host_of(&t.url) == host) {
            if target.contains('#') {
                let _ = w.tabs[i].webview.load_url(&target);
            }
            self.activate(wi, i);
        } else {
            let at = w.active + 1;
            self.open_tab(wi, &target, true, Some(at));
        }
    }

    fn site_shields(&self, url: &str) -> store::SiteShields {
        store::effective(&self.shared.settings.borrow(), &self.shared.sites.borrow(), &shields::host_of(url))
    }

    // ------------------------------------------------------------ toolbar state

    fn sync_chrome(&mut self, wi: usize) {
        if !self.wins[wi].ready {
            return;
        }
        self.wins[wi].dirty = false;
        let settings = self.shared.settings.borrow().clone();
        let win = &self.wins[wi];
        let tabs: Vec<Value> = win
            .tabs
            .iter()
            .map(|t| {
                json!({
                    "id": t.id, "title": t.title, "url": t.url, "display": display_url(&t.url),
                    "favicon": t.favicon, "loading": t.loading, "audible": t.audible, "muted": t.muted,
                    "internal": is_internal(&t.url),
                })
            })
            .collect();
        let tab = win.tabs.get(win.active).map(|t| {
            let web = t.url.starts_with("http") && !is_internal(&t.url);
            let site = self.site_shields(&t.url);
            let bookmark = self.bookmarks.find_url(&t.url);
            json!({
                "id": t.id,
                "url": t.url,
                "display": display_url(&t.url),
                "host": if web { shields::host_of(&t.url) } else { String::new() },
                "secure": t.url.starts_with("https://"),
                "web": web,
                "internal": is_internal(&t.url),
                "newtab": t.url.starts_with(NEWTAB_URL),
                "title": t.title,
                "favicon": t.favicon,
                "canBack": t.can_back,
                "canForward": t.can_forward,
                "loading": t.loading,
                "zoom": (t.zoom * 100.0).round(),
                "bookmark": bookmark.map(|b| json!({"id": b.id, "title": b.title, "folder": b.folder})),
                "blocked": t.blocked,
                "blockedList": t.blocked_list.iter().rev().take(100).collect::<Vec<_>>(),
                "find": t.find.map(|(c, a)| json!({"count": c, "active": a})),
                "shields": site,
            })
        });
        let bar: Vec<Value> = self
            .bookmarks
            .items
            .iter()
            .filter(|b| b.folder == "bar")
            .map(|b| json!({"id": b.id, "title": b.title, "url": b.url, "favicon": b.favicon}))
            .collect();
        let day_ago = store::now_ms() - 24 * 3600 * 1000;
        let downloads: Vec<&DownloadItem> = self.downloads.items.iter().rev().filter(|d| d.started > day_ago).take(8).collect();
        let state = json!({
            "lang": settings.language,
            "private": win.private,
            "maximized": win.window.is_maximized(),
            "fullscreen": win.content_fullscreen || win.browser_fullscreen,
            "tabs": tabs,
            "active": win.tabs.get(win.active).map(|t| t.id),
            "tab": tab,
            "settings": {
                "showHomeButton": settings.show_home_button,
                "bookmarksBar": settings.bookmarks_bar,
                "wideAddressBar": settings.wide_address_bar,
                "tabHoverCards": settings.tab_hover_cards,
                "showCount": settings.shields.show_count,
                "engine": settings.engine_name(),
                "suggestions": settings.search_suggestions,
            },
            "bookmarksBar": bar,
            "downloads": downloads,
            "engine": { "ready": self.shared.engine.borrow().is_some(), "rules": self.engine_rules, "loading": self.lists_loading },
            "closedTabs": self.closed_tabs.len(),
        });
        let _ = win.chrome.evaluate_script(&format!("window.ui&&ui.update({state})"));
    }

    fn eval_chrome(&self, wi: usize, script: &str) {
        if let Some(w) = self.wins.get(wi) {
            let _ = w.chrome.evaluate_script(script);
        }
    }

    // ------------------------------------------------------------ commands

    /// Runs a browser command in window `wi`. Returns false when the app should exit.
    fn command(&mut self, wi: usize, cmd: &str, a: &Value, elwt: &EventLoopWindowTarget<UserEvent>) -> bool {
        if wi >= self.wins.len() {
            return true;
        }
        let arg_id = a["id"].as_u64().map(|v| v as u32);
        let tab_id = arg_id.or_else(|| self.active_tab(wi).map(|t| t.id));
        match cmd {
            "ready" => {
                self.wins[wi].ready = true;
                self.wins[wi].dirty = true;
                if let Some(msg) = self.pending_import_toast.take() {
                    self.sync_chrome(wi);
                    self.eval_chrome(wi, &format!("window.ui&&ui.toast({})", js(&msg)));
                }
            }
            "importbrave" => {
                if !import::brave_installed() {
                    let m = if self.shared.settings.borrow().language == "en" { "Brave was not found." } else { "لم يُعثر على متصفح Brave." };
                    self.eval_chrome(wi, &format!("window.ui&&ui.toast({})", js(&m)));
                } else if import::brave_running() {
                    let m = if self.shared.settings.borrow().language == "en" {
                        "Close Brave completely first, then try again."
                    } else {
                        "أغلق متصفح Brave تمامًا أولًا ثم أعد المحاولة."
                    };
                    self.eval_chrome(wi, &format!("window.ui&&ui.toast({})", js(&m)));
                } else {
                    import::request();
                    // relaunch after this process exits and releases the profile lock
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new("cmd")
                            .args(["/C", &format!("ping -n 3 127.0.0.1 >nul & start \"\" \"{}\"", exe.display())])
                            .spawn();
                    }
                    return false;
                }
            }
            "region" => {
                let top = a["top"].as_f64().unwrap_or(DEFAULT_TOP).clamp(30.0, 400.0);
                let rects = a["rects"]
                    .as_array()
                    .map(|v| {
                        v.iter()
                            .filter_map(|r| {
                                let r = r.as_array()?;
                                let n = |i: usize| r.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0);
                                Some((n(0), n(1), n(2), n(3), n(4)))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let win = &mut self.wins[wi];
                let top_changed = (win.top - top).abs() > 0.5;
                win.top = top;
                win.region = rects;
                if top_changed {
                    self.layout(wi);
                } else {
                    self.apply_region(wi);
                }
            }
            "navigate" => {
                let url = a["url"].as_str().unwrap_or("").to_string();
                let disp = a["disposition"].as_str().unwrap_or("current").to_string();
                self.navigate(wi, &url, &disp);
            }
            "back" | "forward" | "reload" | "hardreload" | "stop" => {
                if let Some(t) = self.active_tab(wi) {
                    match cmd {
                        "back" => hooks::go_back(&t.webview),
                        "forward" => hooks::go_forward(&t.webview),
                        "stop" => hooks::stop(&t.webview),
                        _ => hooks::reload(&t.webview),
                    }
                }
            }
            "home" => {
                let home = self.shared.settings.borrow().homepage.clone();
                let target = if home.trim().is_empty() { NEWTAB_URL.to_string() } else { home };
                self.navigate(wi, &target, "current");
            }
            "newtab" => {
                self.open_tab(wi, NEWTAB_URL, true, None);
                self.focus_address(wi);
            }
            "newtabright" => {
                let at = self.wins[wi].tabs.iter().position(|t| Some(t.id) == tab_id).map(|i| i + 1);
                self.open_tab(wi, NEWTAB_URL, true, at);
                self.focus_address(wi);
            }
            "newwindow" | "newprivate" => {
                self.create_window(elwt, cmd == "newprivate", vec![], 0, false);
            }
            "reopentab" => {
                if let Some(url) = self.closed_tabs.pop() {
                    self.open_tab(wi, &url, true, None);
                }
            }
            "closetab" => {
                if let Some(id) = tab_id {
                    if !self.close_tab(wi, id) {
                        self.close_window(wi);
                        return !self.wins.is_empty();
                    }
                }
            }
            "closeothers" | "closeright" => {
                if let Some(id) = tab_id {
                    let pos = self.wins[wi].tabs.iter().position(|t| t.id == id).unwrap_or(0);
                    let ids: Vec<u32> = self.wins[wi]
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(i, t)| t.id != id && (cmd == "closeothers" || *i > pos))
                        .map(|(_, t)| t.id)
                        .collect();
                    for other in ids {
                        self.close_tab(wi, other);
                    }
                }
            }
            "closewindow" => {
                self.close_window(wi);
                return !self.wins.is_empty();
            }
            "exit" => return false,
            "switch" => {
                if let Some(i) = self.wins[wi].tabs.iter().position(|t| Some(t.id) == arg_id) {
                    self.activate(wi, i);
                }
            }
            "nexttab" | "prevtab" => {
                let n = self.wins[wi].tabs.len();
                if n > 1 {
                    let a = self.wins[wi].active;
                    self.activate(wi, if cmd == "nexttab" { (a + 1) % n } else { (a + n - 1) % n });
                }
            }
            c if c.starts_with("tab") && c[3..].parse::<usize>().is_ok() => {
                let i: usize = c[3..].parse().unwrap();
                if i >= 1 && i <= self.wins[wi].tabs.len() {
                    self.activate(wi, i - 1);
                }
            }
            "tablast" => {
                let n = self.wins[wi].tabs.len();
                self.activate(wi, n - 1);
            }
            "movetab" => {
                let index = a["index"].as_u64().unwrap_or(0) as usize;
                let win = &mut self.wins[wi];
                if let Some(from) = win.tabs.iter().position(|t| Some(t.id) == arg_id) {
                    let active_id = win.tabs[win.active].id;
                    let t = win.tabs.remove(from);
                    let to = index.min(win.tabs.len());
                    win.tabs.insert(to, t);
                    win.active = win.tabs.iter().position(|t| t.id == active_id).unwrap_or(0);
                    win.dirty = true;
                    self.dirty_session = true;
                }
            }
            "duplicate" => {
                if let Some((_, ti)) = tab_id.and_then(|id| self.find_tab(id)) {
                    let url = self.wins[wi].tabs[ti].url.clone();
                    self.open_tab(wi, &url, true, Some(ti + 1));
                }
            }
            "mutetab" => {
                if let Some(id) = tab_id {
                    if let Some(t) = self.tab_mut(id) {
                        t.muted = !t.muted;
                        hooks::set_muted(&t.webview, t.muted);
                    }
                }
            }
            "reloadtab" => {
                if let Some(t) = tab_id.and_then(|id| self.wins[wi].tabs.iter().find(|t| t.id == id)) {
                    hooks::reload(&t.webview);
                }
            }
            "focusaddr" => self.focus_address(wi),
            "focussearch" => {
                self.focus_address(wi);
                self.eval_chrome(wi, "window.ui&&ui.focusAddress('?')");
            }
            "find" => {
                let _ = self.wins[wi].chrome.focus();
                self.eval_chrome(wi, "window.ui&&ui.openFind()");
            }
            "findtext" => {
                let text = a["text"].as_str().unwrap_or("").to_string();
                if let Some(t) = self.active_tab(wi) {
                    hooks::find(&t.webview, &text);
                }
                if text.is_empty() {
                    let w = &mut self.wins[wi];
                    let active = w.active;
                    if let Some(t) = w.tabs.get_mut(active) {
                        t.find = None;
                    }
                    w.dirty = true;
                }
            }
            "findnext" | "findprev" => {
                if let Some(t) = self.active_tab(wi) {
                    if t.find.is_some() {
                        hooks::find_step(&t.webview, cmd == "findnext");
                    } else {
                        let _ = self.wins[wi].chrome.focus();
                        self.eval_chrome(wi, "window.ui&&ui.openFind()");
                    }
                }
            }
            "findclose" => {
                let w = &mut self.wins[wi];
                let active = w.active;
                if let Some(t) = w.tabs.get_mut(active) {
                    hooks::find_stop(&t.webview);
                    t.find = None;
                    let _ = t.webview.focus();
                }
                w.dirty = true;
            }
            "print" => {
                if let Some(t) = self.active_tab(wi) {
                    hooks::print(&t.webview);
                }
            }
            "devtools" => {
                if let Some(t) = self.active_tab(wi) {
                    t.webview.open_devtools();
                }
            }
            "viewsource" => {
                if let Some(t) = self.active_tab(wi) {
                    if t.url.starts_with("http") && !is_internal(&t.url) {
                        let u = format!("view-source:{}", t.url);
                        let at = self.wins[wi].active + 1;
                        self.open_tab(wi, &u, true, Some(at));
                    }
                }
            }
            "zoomin" | "zoomout" | "zoomreset" => {
                const STEPS: [f64; 13] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];
                if let Some(t) = self.active_tab(wi) {
                    let z = hooks::zoom_of(&t.webview);
                    let nz = match cmd {
                        "zoomin" => STEPS.iter().copied().find(|s| *s > z + 0.001).unwrap_or(3.0),
                        "zoomout" => STEPS.iter().rev().copied().find(|s| *s < z - 0.001).unwrap_or(0.25),
                        _ => 1.0,
                    };
                    hooks::set_zoom(&t.webview, nz);
                }
            }
            "fullscreen" => {
                let w = &mut self.wins[wi];
                w.browser_fullscreen = !w.browser_fullscreen;
                let fs = w.browser_fullscreen || w.content_fullscreen;
                w.window.set_fullscreen(if fs { Some(Fullscreen::Borderless(None)) } else { None });
                self.layout(wi);
                self.mark_dirty(wi);
            }
            "menu" => {
                let _ = self.wins[wi].chrome.focus();
                self.eval_chrome(wi, "window.ui&&ui.openMenu()");
            }
            "settings" | "history" | "bookmarks" | "downloads" => {
                self.open_singleton(wi, &format!("brave://{cmd}"));
            }
            "cleardata" => self.open_singleton(wi, "brave://settings/privacy"),
            "shieldsettings" => self.open_singleton(wi, "brave://settings/shields"),
            "open" => {
                let url = a["url"].as_str().unwrap_or("").to_string();
                if url.starts_with("brave://") {
                    self.open_singleton(wi, &url);
                } else {
                    self.navigate(wi, &url, a["disposition"].as_str().unwrap_or("newtab"));
                }
            }
            // ---- window controls
            "win.min" => self.wins[wi].window.set_minimized(true),
            "win.max" => {
                let w = &self.wins[wi].window;
                w.set_maximized(!w.is_maximized());
            }
            "win.close" => {
                self.close_window(wi);
                return !self.wins.is_empty();
            }
            "win.drag" => {
                let _ = self.wins[wi].window.drag_window();
            }
            // ---- bookmarks
            "bookmark" => {
                if let Some(t) = self.active_tab(wi) {
                    let (url, title, fav) = (t.url.clone(), t.title.clone(), t.favicon.clone());
                    if url.starts_with("http") && !url.starts_with(NEWTAB_URL) {
                        if self.bookmarks.find_url(&url).is_none() {
                            let t = if title.is_empty() { display_url(&url) } else { title };
                            self.bookmarks.add(&t, &url, &fav, "bar");
                            self.dirty_bookmarks = true;
                        }
                        self.mark_all_dirty();
                        self.sync_chrome(wi);
                        self.eval_chrome(wi, "window.ui&&ui.openBookmarkBubble()");
                    }
                }
            }
            "bookmark.update" => {
                if let Some(b) = self.bookmarks.items.iter_mut().find(|b| Some(b.id as u32) == arg_id) {
                    if let Some(t) = a["title"].as_str() {
                        b.title = t.to_string();
                    }
                    if let Some(f) = a["folder"].as_str() {
                        b.folder = if f == "other" { "other".into() } else { "bar".into() };
                    }
                    self.dirty_bookmarks = true;
                    self.mark_all_dirty();
                }
            }
            "bookmark.remove" => {
                if let Some(id) = arg_id {
                    self.bookmarks.remove(id as u64);
                    self.dirty_bookmarks = true;
                    self.mark_all_dirty();
                }
            }
            "togglebookmarksbar" => {
                let mut s = self.shared.settings.borrow_mut();
                s.bookmarks_bar = if s.bookmarks_bar == "always" { "never".into() } else { "always".into() };
                s.save();
                drop(s);
                self.mark_all_dirty();
            }
            // ---- shields
            "shields.set" => {
                let key = a["key"].as_str().unwrap_or("").to_string();
                let value = a["value"].clone();
                if let Some(t) = self.active_tab(wi) {
                    let host = shields::host_of(&t.url);
                    if !host.is_empty() && t.url.starts_with("http") && !is_internal(&t.url) {
                        self.set_site(&host, &key, value);
                        if let Some(t) = self.active_tab(wi) {
                            hooks::reload(&t.webview);
                        }
                    }
                }
            }
            "updatelists" => {
                if !self.lists_loading {
                    self.lists_loading = true;
                    spawn_engine_loader(self.proxy(), true);
                    self.mark_all_dirty();
                }
            }
            "suggest" => {
                let q = a["q"].as_str().unwrap_or("").to_string();
                self.suggest(wi, &q);
            }
            "download.action" => {
                let id = arg_id.unwrap_or(0);
                let action = a["action"].as_str().unwrap_or("").to_string();
                self.download_action(id, &action);
            }
            "pagedown" => self.eval_chrome(wi, "window.ui&&ui.closePanels()"),
            _ => {}
        }
        self.mark_dirty(wi);
        true
    }

    fn set_site(&mut self, host: &str, key: &str, value: Value) {
        {
            let defaults = self.shared.settings.borrow().shields.clone();
            let mut sites = self.shared.sites.borrow_mut();
            let o = sites.entry(host.to_string()).or_default();
            match key {
                "shields" => o.shields = value.as_bool().filter(|v| !*v),
                "ads" => o.ads = value.as_str().filter(|v| *v != defaults.ads).map(String::from),
                "https" => o.https = value.as_str().filter(|v| *v != defaults.https).map(String::from),
                "fingerprinting" => {
                    o.fingerprinting = value.as_str().filter(|v| *v != defaults.fingerprinting).map(String::from)
                }
                "scripts" => o.scripts = value.as_bool().filter(|v| *v != defaults.scripts),
                _ => {}
            }
            if o.is_empty() {
                sites.remove(host);
            }
            store::save_sites(&sites);
        }
        self.refresh_config_scripts();
        self.mark_all_dirty();
    }

    fn refresh_config_scripts(&self) {
        let cfg = self.fp_config_js();
        for w in &self.wins {
            for t in &w.tabs {
                hooks::set_config_script(&t.webview, &t.config_script, cfg.clone());
            }
        }
    }

    fn suggest(&mut self, wi: usize, q: &str) {
        let ql = q.trim().to_lowercase();
        if ql.is_empty() {
            self.eval_chrome(wi, "window.ui&&ui.suggestions('',[],null)");
            return;
        }
        let mut seen = HashSet::new();
        let mut local = Vec::new();
        for b in self.bookmarks.items.iter() {
            if (b.url.to_lowercase().contains(&ql) || b.title.to_lowercase().contains(&ql)) && seen.insert(b.url.clone()) {
                local.push(json!({"kind": "bookmark", "url": b.url, "title": b.title, "favicon": b.favicon}));
            }
            if local.len() >= 3 {
                break;
            }
        }
        if !self.wins[wi].private {
            for h in self.history.items.iter().rev().take(8000) {
                if local.len() >= 6 {
                    break;
                }
                let u = h.url.to_lowercase();
                let host_match = shields::host_of(&u).trim_start_matches("www.").starts_with(&ql);
                if (host_match || u.contains(&ql) || h.title.to_lowercase().contains(&ql))
                    && !is_internal(&h.url)
                    && seen.insert(h.url.clone())
                {
                    local.push(json!({"kind": "history", "url": h.url, "title": h.title, "favicon": h.favicon}));
                }
            }
        }
        self.eval_chrome(wi, &format!("window.ui&&ui.suggestions({},{},null)", js(&q), js(&local)));

        let settings = self.shared.settings.borrow();
        if settings.search_suggestions && !self.wins[wi].private && !q.contains("://") {
            let url = settings.suggest_url(q);
            let proxy = self.proxy();
            let wid = self.wins[wi].window.id();
            let q = q.to_string();
            std::thread::spawn(move || {
                let res = ureq::get(&url)
                    .header("User-Agent", "Mozilla/5.0 BraveRust")
                    .call()
                    .ok()
                    .and_then(|mut r| r.body_mut().read_to_string().ok())
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok());
                let list: Vec<String> = res
                    .as_ref()
                    .and_then(|v| v.get(1))
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).take(6).collect())
                    .unwrap_or_default();
                let _ = proxy.send_event(UserEvent::Suggest(wid, q, list));
            });
        }
    }

    fn download_action(&mut self, id: u32, action: &str) {
        let op = self.shared.download_ops.borrow().get(&id).cloned();
        let item = self.downloads.items.iter().find(|d| d.id == id).cloned();
        unsafe {
            match action {
                "open" => {
                    if let Some(i) = &item {
                        open_path(&i.path, false);
                    }
                }
                "show" => {
                    if let Some(i) = &item {
                        open_path(&i.path, true);
                    }
                }
                "cancel" => {
                    if let Some(op) = op {
                        let _ = op.Cancel();
                    }
                }
                "pause" => {
                    if let Some(op) = op {
                        self.paused_downloads.insert(id);
                        let _ = op.Pause();
                        if let Some(d) = self.downloads.get_mut(id) {
                            d.state = "paused".into();
                        }
                    }
                }
                "resume" => {
                    if let Some(op) = op {
                        self.paused_downloads.remove(&id);
                        let _ = op.Resume();
                        if let Some(d) = self.downloads.get_mut(id) {
                            d.state = "in_progress".into();
                        }
                    }
                }
                "remove" => {
                    self.downloads.items.retain(|d| d.id != id);
                }
                "retry" => {
                    if let Some(i) = item {
                        if let Some(wi) = (0..self.wins.len()).find(|&w| !self.wins[w].private) {
                            let _ = self.active_tab(wi).map(|t| t.webview.load_url(&i.url));
                        }
                    }
                }
                _ => {}
            }
        }
        self.dirty_downloads = true;
        self.push_downloads = true;
        self.mark_all_dirty();
    }

    // ------------------------------------------------------------ content messages & page API

    fn on_content(&mut self, id: u32, raw: &str, elwt: &EventLoopWindowTarget<UserEvent>) -> bool {
        let Ok(msg) = serde_json::from_str::<Value>(raw) else { return true };
        let Some((wi, ti)) = self.find_tab(id) else { return true };
        match msg["t"].as_str().unwrap_or("") {
            "pagedown" => self.eval_chrome(wi, "window.ui&&ui.closePanels()"),
            "sc" => debug_log(&format!("scriptlets at DOMContentLoaded: {} ({})", msg["v"], msg["u"].as_str().unwrap_or(""))),
            "cosm_init" => {
                let url = msg["u"].as_str().unwrap_or("").to_string();
                if !url.starts_with("http") || is_internal(&url) || !self.site_shields(&url).shields {
                    return true;
                }
                if self.site_shields(&url).ads == "allow" {
                    return true;
                }
                let res = {
                    let engine = self.shared.engine.borrow();
                    let Some(engine) = engine.as_ref() else { return true };
                    engine.cosmetic(&url)
                };
                let css: String = res.hide_selectors.iter().map(|s| format!("{s}{{display:none!important}}\n")).collect();
                let procedural: Vec<&String> = res.procedural_actions.iter().collect();
                let t = &mut self.wins[wi].tabs[ti];
                t.cosmetic_exceptions = res.exceptions.clone();
                t.generichide = res.generichide;
                if !css.is_empty() {
                    let _ = t.webview.evaluate_script(&format!("window.__brsHide&&__brsHide({})", js(&css)));
                }
                if !procedural.is_empty() {
                    let _ = t.webview.evaluate_script(&format!("window.__brsProcedural&&__brsProcedural({})", js(&procedural)));
                }
                // Scriptlets normally run at document start (registered on NavigationStarting);
                // this is only a fallback if that didn't happen for this document.
                if !res.injected_script.trim().is_empty() {
                    let _ = t.webview.evaluate_script(&format!(
                        "if(!window.__brsSc){{Object.defineProperty(window,'__brsSc',{{value:2}});try{{{}}}catch(e){{}}}}",
                        res.injected_script
                    ));
                }
            }
            "cosm" => {
                let t = &self.wins[wi].tabs[ti];
                if t.generichide || !self.site_shields(&t.url).shields || self.site_shields(&t.url).ads == "allow" {
                    return true;
                }
                let to_vec = |v: &Value| -> Vec<String> {
                    v.as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).take(5000).collect())
                        .unwrap_or_default()
                };
                let selectors = {
                    let engine = self.shared.engine.borrow();
                    let Some(engine) = engine.as_ref() else { return true };
                    engine.hidden(&to_vec(&msg["c"]), &to_vec(&msg["i"]), &t.cosmetic_exceptions)
                };
                if !selectors.is_empty() {
                    let css: String = selectors.iter().map(|s| format!("{s}{{display:none!important}}\n")).collect();
                    let _ = t.webview.evaluate_script(&format!("window.__brsHide&&__brsHide({})", js(&css)));
                }
            }
            "api" => {
                // Only internal brave:// pages may use the browser API.
                if !is_internal(&self.wins[wi].tabs[ti].url) {
                    return true;
                }
                let call_id = msg["id"].as_u64().unwrap_or(0);
                let method = msg["method"].as_str().unwrap_or("").to_string();
                let result = self.api(wi, id, &method, &msg["args"], elwt);
                if let Some((wi, ti)) = self.find_tab(id) {
                    let (ok, data) = match result {
                        Ok(v) => (true, v),
                        Err(e) => (false, Value::String(e)),
                    };
                    let _ = self.wins[wi].tabs[ti]
                        .webview
                        .evaluate_script(&format!("window.__brsReply&&__brsReply({call_id},{ok},{data})"));
                }
            }
            _ => {}
        }
        true
    }

    fn settings_json(&self) -> Value {
        serde_json::to_value(&*self.shared.settings.borrow()).unwrap_or(Value::Null)
    }

    fn lists_json(&self) -> Value {
        json!({ "lists": self.lists, "customFilters": store::custom_filters(), "engineRules": self.engine_rules, "loading": self.lists_loading })
    }

    fn stats_json(&self) -> Value {
        json!({ "blocked": self.stats.blocked, "bandwidth": self.stats.bandwidth, "timeSaved": self.stats.time_saved_secs() })
    }

    fn api(&mut self, wi: usize, tab: u32, method: &str, a: &Value, elwt: &EventLoopWindowTarget<UserEvent>) -> Result<Value, String> {
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        match method {
            "settings.get" => Ok(self.settings_json()),
            "settings.set" => {
                let path = s("path");
                let value = a["value"].clone();
                let old = self.shared.settings.borrow().clone();
                let ok = self.shared.settings.borrow_mut().set_path(&path, value);
                if !ok {
                    return Err(format!("invalid setting {path}"));
                }
                let new = self.shared.settings.borrow().clone();
                new.save();
                self.settings_changed(&old, &new);
                Ok(self.settings_json())
            }
            "history.query" => {
                let limit = a["limit"].as_u64().unwrap_or(100).min(500) as usize;
                let before = a["before"].as_i64();
                Ok(json!({ "items": self.history.query(&s("q"), before, limit) }))
            }
            "history.delete" => {
                let ids: Vec<u64> = a["ids"].as_array().map(|v| v.iter().filter_map(|x| x.as_u64()).collect()).unwrap_or_default();
                self.history.delete_ids(&ids);
                self.dirty_history = true;
                Ok(json!({}))
            }
            "data.clear" => {
                let since_ms = match s("since").as_str() {
                    "hour" => store::now_ms() - 3_600_000,
                    "day" => store::now_ms() - 86_400_000,
                    "week" => store::now_ms() - 7 * 86_400_000,
                    "month" => store::now_ms() - 28 * 86_400_000,
                    _ => 0,
                };
                if a["history"].as_bool().unwrap_or(false) {
                    self.history.clear_since(since_ms);
                    self.closed_tabs.clear();
                    self.dirty_history = true;
                }
                if a["downloads"].as_bool().unwrap_or(false) {
                    self.downloads.items.retain(|d| d.started < since_ms || d.state == "in_progress");
                    self.dirty_downloads = true;
                }
                let cookies = a["cookies"].as_bool().unwrap_or(false);
                let cache = a["cache"].as_bool().unwrap_or(false);
                if cookies || cache {
                    if let Some(t) = self.wins.iter().filter(|w| !w.private).flat_map(|w| w.tabs.iter()).next() {
                        hooks::clear_browsing_data(&t.webview, cookies, cache, since_ms as f64 / 1000.0);
                    }
                }
                Ok(json!({}))
            }
            "bookmarks.list" => Ok(json!({ "items": self.bookmarks.items })),
            "bookmarks.add" => {
                let b = self.bookmarks.add(&s("title"), &s("url"), "", &s("folder"));
                self.dirty_bookmarks = true;
                self.mark_all_dirty();
                Ok(serde_json::to_value(b).unwrap())
            }
            "bookmarks.update" => {
                let id = a["id"].as_u64().unwrap_or(0);
                let b = self.bookmarks.items.iter_mut().find(|b| b.id == id).ok_or("not found")?;
                if let Some(t) = a["title"].as_str() {
                    b.title = t.into();
                }
                if let Some(u) = a["url"].as_str() {
                    b.url = resolve_input(u, &self.shared.settings.borrow());
                }
                if let Some(f) = a["folder"].as_str() {
                    b.folder = if f == "other" { "other".into() } else { "bar".into() };
                }
                let out = serde_json::to_value(&*b).unwrap();
                self.dirty_bookmarks = true;
                self.mark_all_dirty();
                Ok(out)
            }
            "bookmarks.delete" => {
                self.bookmarks.remove(a["id"].as_u64().unwrap_or(0));
                self.dirty_bookmarks = true;
                self.mark_all_dirty();
                Ok(json!({}))
            }
            "bookmarks.move" => {
                self.bookmarks.move_to(a["id"].as_u64().unwrap_or(0), a["index"].as_u64().unwrap_or(0) as usize);
                self.dirty_bookmarks = true;
                self.mark_all_dirty();
                Ok(json!({}))
            }
            "downloads.list" => Ok(json!({ "items": self.downloads.items.iter().rev().collect::<Vec<_>>() })),
            "downloads.action" => {
                self.download_action(a["id"].as_u64().unwrap_or(0) as u32, &s("action"));
                Ok(json!({}))
            }
            "downloads.clear" => {
                self.downloads.items.retain(|d| d.state == "in_progress" || d.state == "paused");
                self.dirty_downloads = true;
                self.push_downloads = true;
                self.mark_all_dirty();
                Ok(json!({}))
            }
            "shields.stats" => Ok(self.stats_json()),
            "shields.lists" => Ok(self.lists_json()),
            "shields.updateLists" => {
                if !self.lists_loading {
                    self.lists_loading = true;
                    spawn_engine_loader(self.proxy(), true);
                }
                Ok(json!({}))
            }
            "shields.setCustomFilters" => {
                store::save_custom_filters(&s("text"));
                if !self.lists_loading {
                    self.lists_loading = true;
                    spawn_engine_loader(self.proxy(), false);
                }
                Ok(json!({}))
            }
            "sites.list" => {
                let sites = self.shared.sites.borrow();
                let settings = self.shared.settings.borrow();
                let mut items: Vec<Value> = sites
                    .keys()
                    .map(|h| {
                        let e = store::effective(&settings, &sites, h);
                        json!({"host": h, "shields": e.shields, "ads": e.ads, "https": e.https, "fingerprinting": e.fingerprinting, "scripts": e.scripts})
                    })
                    .collect();
                items.sort_by(|a, b| a["host"].as_str().cmp(&b["host"].as_str()));
                Ok(json!({ "items": items }))
            }
            "sites.reset" => {
                self.shared.sites.borrow_mut().remove(&s("host"));
                store::save_sites(&self.shared.sites.borrow());
                self.refresh_config_scripts();
                self.mark_all_dirty();
                Ok(json!({}))
            }
            "ntp.topSites" => {
                let items: Vec<Value> = self
                    .history
                    .top_sites(&self.stats.removed_top_sites, 8)
                    .into_iter()
                    .map(|(url, title, favicon)| json!({"url": url, "title": title, "favicon": favicon}))
                    .collect();
                Ok(json!({ "items": items }))
            }
            "ntp.removeTopSite" => {
                self.stats.removed_top_sites.push(s("url"));
                self.dirty_stats = true;
                Ok(json!({}))
            }
            "ntp.setBackgroundImage" => {
                let data = s("dataUrl");
                let (meta, b64) = data.split_once(',').ok_or("bad data url")?;
                let mime = meta.trim_start_matches("data:").split(';').next().unwrap_or("image/jpeg").to_string();
                let bytes = base64_decode(b64).ok_or("bad base64")?;
                let dir = store::data_dir();
                std::fs::write(dir.join("ntp-background"), bytes).map_err(|e| e.to_string())?;
                let _ = std::fs::write(dir.join("ntp-background.mime"), mime);
                Ok(json!({}))
            }
            "open" => {
                let url = s("url");
                let disp = a["disposition"].as_str().unwrap_or("current").to_string();
                if disp == "current" {
                    if let Some(t) = self.wins[wi].tabs.iter().find(|t| t.id == tab) {
                        let target = resolve_input(&url, &self.shared.settings.borrow());
                        let _ = t.webview.load_url(&target);
                    }
                } else {
                    self.navigate(wi, &url, &disp);
                }
                Ok(json!({}))
            }
            "app.info" => {
                let wv2 = wry::webview_version().unwrap_or_default();
                Ok(json!({ "version": VERSION, "webview2": wv2, "adblock": "0.13", "wry": "0.58", "rust": "2024 edition" }))
            }
            _ => {
                let _ = elwt;
                Err(format!("unknown method {method}"))
            }
        }
    }

    fn settings_changed(&mut self, old: &Settings, new: &Settings) {
        if old.theme != new.theme {
            let theme = theme_of(new);
            for w in &self.wins {
                let _ = w.chrome.set_theme(theme);
                for t in &w.tabs {
                    let _ = t.webview.set_theme(theme);
                }
            }
        }
        if old.language != new.language || old.search_engine != new.search_engine {
            {
                let mut env = self.page_env.write().unwrap();
                env.lang = new.language.clone();
                env.engine_name = new.engine_name().to_string();
            }
            if old.language != new.language {
                for w in self.wins.iter_mut() {
                    w.ready = false;
                    let _ = w.chrome.load_url("http://brs.ui/chrome.html");
                }
            }
        }
        if old.shields.fingerprinting != new.shields.fingerprinting || old.shields.gpc != new.shields.gpc {
            self.refresh_config_scripts();
        }
        self.mark_all_dirty();
    }

    fn push_event(&self, host_prefix: &str, name: &str, data: &Value) {
        let script = format!("window.__brsEvent&&__brsEvent({},{data})", js(&name));
        for w in &self.wins {
            for t in &w.tabs {
                if t.url.starts_with(host_prefix) {
                    let _ = t.webview.evaluate_script(&script);
                }
            }
        }
    }
}

/// Appends a line to <data>/debug.log when BRAVERUST_DEBUG is set (developer aid).
pub fn debug_log(msg: &str) {
    if std::env::var_os("BRAVERUST_DEBUG").is_none() {
        return;
    }
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(store::data_dir().join("debug.log")) {
        let _ = writeln!(f, "{} {msg}", store::now_ms());
    }
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

// ---------------------------------------------------------------- main

fn main() {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let settings = Settings::load();
    let page_env = Arc::new(RwLock::new(PageEnv {
        lang: settings.language.clone(),
        engine_name: settings.engine_name().to_string(),
    }));
    // Run a requested "Import from Brave" before anything opens the profile, and
    // before the stores below load, so imported bookmarks/history are picked up.
    let pending_import_toast = if import::pending() {
        let r = import::run();
        let ar = r.error.as_deref().map(|e| match e {
            "brave-open" => "تعذّر الاستيراد: Brave ما زال مفتوحًا.".to_string(),
            "no-brave" => "لم يُعثر على متصفح Brave.".to_string(),
            _ => "تعذّر الاستيراد.".to_string(),
        });
        let en = r.error.as_deref().map(|e| match e {
            "brave-open" => "Import failed: Brave is still open.".to_string(),
            "no-brave" => "Brave was not found.".to_string(),
            _ => "Import failed.".to_string(),
        });
        let (ar, en) = match (ar, en) {
            (Some(a), Some(e)) => (a, e),
            _ => {
                let _ = r.site_data;
                (
                    format!("تم الاستيراد من Brave: {} إشارة مرجعية. قد تحتاج لتسجيل الدخول مرة في بعض المواقع.", r.bookmarks),
                    format!("Imported from Brave: {} bookmarks. Some sites may need signing in once.", r.bookmarks),
                )
            }
        };
        Some(if settings.language == "en" { en } else { ar })
    } else {
        None
    };

    let downloads = Downloads::load();
    let shared = Rc::new(Shared {
        engine: RefCell::new(None),
        next_download: Cell::new(downloads.items.iter().map(|d| d.id).max().unwrap_or(0)),
        settings: RefCell::new(settings.clone()),
        sites: RefCell::new(store::load_sites()),
        http_ok: RefCell::new(HashSet::new()),
        download_ops: RefCell::new(HashMap::new()),
        proxy: proxy.clone(),
    });

    let mut app = App {
        shared,
        context: WebContext::new(Some(store::data_dir().join("profile"))),
        page_env,
        wins: Vec::new(),
        next_tab: 1,
        stats: Stats::load(),
        history: History::load(),
        bookmarks: Bookmarks::load(),
        downloads,
        paused_downloads: HashSet::new(),
        lists: Vec::new(),
        engine_rules: 0,
        lists_loading: true,
        closed_tabs: Vec::new(),
        fp_seed: (store::now_ms() as u64).wrapping_mul(6364136223846793005) ^ std::process::id() as u64,
        dirty_history: false,
        dirty_stats: false,
        dirty_bookmarks: false,
        dirty_downloads: false,
        dirty_session: false,
        push_stats: false,
        push_downloads: false,
        last_save: Instant::now(),
        last_session: None,
        pending_import_toast,
    };

    // Like Brave: have Shields ready before the first page loads, from the compiled cache;
    // rebuild in the background only when lists are missing or stale.
    let cached = shields::load_cache();
    let have_cache = cached.is_some();
    if let Some(c) = cached {
        app.engine_rules = c.rules;
        app.lists = c.lists;
        app.lists_loading = false;
        *app.shared.engine.borrow_mut() = Some(c.engines);
    }
    if !have_cache || shields::needs_refresh() {
        app.lists_loading = true;
        spawn_engine_loader(proxy.clone(), false);
    }

    // What to open at startup.
    let cli_url = std::env::args().nth(1).filter(|a| !a.starts_with("--")).map(|a| resolve_input(&a, &settings));
    let mut startup: Vec<WindowSession> = Vec::new();
    match settings.startup.as_str() {
        "continue" => startup = Session::load().windows.into_iter().filter(|w| !w.tabs.is_empty()).collect(),
        "home" if !settings.homepage.trim().is_empty() => {
            startup.push(WindowSession { tabs: vec![resolve_input(&settings.homepage, &settings)], active: 0, maximized: false })
        }
        _ => {}
    }
    if let Some(url) = cli_url {
        if let Some(w) = startup.first_mut() {
            w.tabs.push(url);
            w.active = w.tabs.len() - 1;
        } else {
            startup.push(WindowSession { tabs: vec![url], active: 0, maximized: false });
        }
    }
    let mut started = false;

    event_loop.run(move |event, elwt, control_flow| {
        *control_flow = ControlFlow::Wait;
        let mut keep_running = true;

        if !started {
            started = true;
            if startup.is_empty() {
                app.create_window(elwt, false, vec![], 0, false);
            }
            for w in std::mem::take(&mut startup) {
                app.create_window(elwt, false, w.tabs, w.active, w.maximized);
            }
        }

        match event {
            Event::WindowEvent { window_id, event, .. } => {
                if let Some(wi) = app.win_index(window_id) {
                    match event {
                        WindowEvent::CloseRequested => {
                            app.close_window(wi);
                            keep_running = !app.wins.is_empty();
                        }
                        WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                            app.layout(wi);
                            app.mark_dirty(wi);
                        }
                        WindowEvent::Focused(false) => app.eval_chrome(wi, "window.ui&&ui.closePanels()"),
                        _ => {}
                    }
                }
            }
            Event::UserEvent(ev) => match ev {
                UserEvent::Chrome(wid, raw) => {
                    if let (Some(wi), Ok(msg)) = (app.win_index(wid), serde_json::from_str::<Value>(&raw)) {
                        let cmd = msg["t"].as_str().unwrap_or("").to_string();
                        keep_running = app.command(wi, &cmd, &msg, elwt);
                    }
                }
                UserEvent::Accel(target, cmd) => {
                    let wi = match target {
                        KeyTarget::Tab(id) => app.find_tab(id).map(|(w, _)| w),
                        KeyTarget::Chrome(wid) => app.win_index(wid),
                    };
                    if let Some(wi) = wi {
                        keep_running = app.command(wi, &cmd, &json!({}), elwt);
                    }
                }
                UserEvent::Content(id, raw) => keep_running = app.on_content(id, &raw, elwt),
                UserEvent::Title(id, title) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        let private = app.wins[wi].private;
                        let t = &mut app.wins[wi].tabs[ti];
                        t.title = title.clone();
                        let url = t.url.clone();
                        if !private && url.starts_with("http") && !is_internal(&url) {
                            app.history.update_title(&url, &title);
                            app.dirty_history = true;
                        }
                        if app.wins[wi].active == ti {
                            app.update_title(wi, &title);
                        }
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::Load(id, finished, url) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        let private = app.wins[wi].private;
                        let t = &mut app.wins[wi].tabs[ti];
                        t.loading = !finished;
                        if !url.is_empty() {
                            t.url = url.clone();
                        }
                        if !finished {
                            t.blocked = 0;
                            t.blocked_list.clear();
                            t.cosmetic_exceptions.clear();
                            t.generichide = false;
                            t.find = None;
                        } else if !private && t.url.starts_with("http") && !is_internal(&t.url) {
                            let (u, ti_, f) = (t.url.clone(), t.title.clone(), t.favicon.clone());
                            app.history.visit(&u, &ti_, &f);
                            app.dirty_history = true;
                        }
                        app.dirty_session = true;
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::Source(id, url) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        if !url.is_empty() && url != "about:blank" {
                            app.wins[wi].tabs[ti].url = url;
                            app.dirty_session = true;
                        }
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::History(id, back, fwd) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        let t = &mut app.wins[wi].tabs[ti];
                        t.can_back = back;
                        t.can_forward = fwd;
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::Favicon(id, fav) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        let private = app.wins[wi].private;
                        let t = &mut app.wins[wi].tabs[ti];
                        t.favicon = fav.clone();
                        if !private && t.url.starts_with("http") && !is_internal(&t.url) && !fav.is_empty() {
                            let u = t.url.clone();
                            app.history.update_favicon(&u, &fav);
                            if let Some(b) = app.bookmarks.items.iter_mut().find(|b| b.url == u) {
                                b.favicon = fav.clone();
                                app.dirty_bookmarks = true;
                            }
                            app.dirty_history = true;
                        }
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::Audio(id, playing) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        app.wins[wi].tabs[ti].audible = playing;
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::FullScreen(id, fs) => {
                    if let Some((wi, _)) = app.find_tab(id) {
                        let w = &mut app.wins[wi];
                        w.content_fullscreen = fs;
                        let any = w.content_fullscreen || w.browser_fullscreen;
                        w.window.set_fullscreen(if any { Some(Fullscreen::Borderless(None)) } else { None });
                        app.layout(wi);
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::Zoom(id, z) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        app.wins[wi].tabs[ti].zoom = z;
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::NewTab(opener, url) => {
                    if let Some((wi, ti)) = app.find_tab(opener) {
                        app.open_tab(wi, &url, true, Some(ti + 1));
                    }
                }
                UserEvent::Blocked(id, url, bytes) => {
                    debug_log(&format!("blocked {url}"));
                    if let Some((wi, ti)) = app.find_tab(id) {
                        let private = app.wins[wi].private;
                        let t = &mut app.wins[wi].tabs[ti];
                        t.blocked += 1;
                        if t.blocked_list.len() < 500 {
                            t.blocked_list.push(url);
                        }
                        if !private {
                            app.stats.blocked += 1;
                            app.stats.bandwidth += bytes;
                            app.dirty_stats = true;
                            app.push_stats = true;
                        }
                        app.mark_dirty(wi);
                    }
                }
                UserEvent::Engine(loaded) => {
                    app.engine_rules = loaded.rules;
                    app.lists = loaded.lists;
                    app.lists_loading = false;
                    let first = app.shared.engine.borrow().is_none();
                    *app.shared.engine.borrow_mut() = Some(loaded.engines);
                    // Very first run (no cache): pages opened before Shields was ready get reloaded.
                    if first {
                        for w in &app.wins {
                            for t in &w.tabs {
                                if t.url.starts_with("http") && !is_internal(&t.url) {
                                    hooks::reload(&t.webview);
                                }
                            }
                        }
                    }
                    let lists = app.lists_json();
                    app.push_event("http://brs.settings", "lists", &lists);
                    app.mark_all_dirty();
                }
                UserEvent::DownloadStarted(item) => {
                    app.downloads.items.push(item);
                    if app.downloads.items.len() > 500 {
                        app.downloads.items.remove(0);
                    }
                    app.dirty_downloads = true;
                    app.push_downloads = true;
                    app.mark_all_dirty();
                    for wi in 0..app.wins.len() {
                        app.sync_chrome(wi);
                    }
                    app.eval_chrome(0, "window.ui&&ui.downloadStarted()");
                }
                UserEvent::DownloadProgress(id, received, total, state, err) => {
                    let paused = app.paused_downloads.contains(&id);
                    if let Some(d) = app.downloads.get_mut(id) {
                        d.received = received;
                        if total > 0 {
                            d.total = total;
                        }
                        if !state.is_empty() {
                            d.state = if paused && state == "in_progress" { "paused".into() } else { state.clone() };
                            d.error = err;
                        }
                        if state == "completed" || state == "cancelled" {
                            app.shared.download_ops.borrow_mut().remove(&id);
                            app.paused_downloads.remove(&id);
                        }
                    }
                    app.dirty_downloads = true;
                    app.push_downloads = true;
                    app.mark_all_dirty();
                }
                UserEvent::Find(id, count, active) => {
                    if let Some((wi, ti)) = app.find_tab(id) {
                        app.wins[wi].tabs[ti].find = Some((count, active));
                        app.eval_chrome(wi, &format!("window.ui&&ui.findResult({count},{active})"));
                    }
                }
                UserEvent::Suggest(wid, q, list) => {
                    if let Some(wi) = app.win_index(wid) {
                        app.eval_chrome(wi, &format!("window.ui&&ui.suggestions({},null,{})", js(&q), js(&list)));
                    }
                }
            },
            Event::MainEventsCleared => {
                for wi in 0..app.wins.len() {
                    if app.wins[wi].dirty {
                        app.sync_chrome(wi);
                    }
                }
                if app.push_stats {
                    app.push_stats = false;
                    let s = app.stats_json();
                    app.push_event(NEWTAB_URL, "stats", &s);
                }
                if app.push_downloads {
                    app.push_downloads = false;
                    let d = json!({ "items": app.downloads.items.iter().rev().collect::<Vec<_>>() });
                    app.push_event("http://brs.downloads", "downloads", &d);
                }
                if app.last_save.elapsed().as_secs() >= 5 {
                    app.last_save = Instant::now();
                    if app.dirty_history {
                        app.history.save();
                        app.dirty_history = false;
                    }
                    if app.dirty_stats {
                        app.stats.save();
                        app.dirty_stats = false;
                    }
                    if app.dirty_bookmarks {
                        app.bookmarks.save();
                        app.dirty_bookmarks = false;
                    }
                    if app.dirty_downloads {
                        app.downloads.save();
                        app.dirty_downloads = false;
                    }
                    if app.dirty_session && !app.wins.is_empty() {
                        app.save_session();
                        app.dirty_session = false;
                    }
                }
            }
            _ => {}
        }

        if !keep_running {
            app.save_all();
            app.wins.clear();
            *control_flow = ControlFlow::Exit;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_resolution() {
        let s = Settings::default();
        assert_eq!(resolve_input("github.com", &s), "https://github.com");
        assert_eq!(resolve_input("localhost:3000", &s), "http://localhost:3000");
        assert_eq!(resolve_input("brave://settings", &s), "http://brs.settings/");
        assert_eq!(resolve_input("brave://settings/shields", &s), "http://brs.settings/#shields");
        assert_eq!(resolve_input("brave://newtab", &s), NEWTAB_URL);
        assert!(resolve_input("rust browser", &s).starts_with("https://search.brave.com/search?q=rust+browser"));
        assert!(resolve_input("مرحبا", &s).starts_with("https://search.brave.com/search?q=%D9"));
        assert!(resolve_input("v1.2", &s).starts_with("https://")); // looks like a host
    }

    #[test]
    fn display_urls() {
        assert_eq!(display_url(NEWTAB_URL), "");
        assert_eq!(display_url("http://brs.settings/#shields"), "brave://settings/shields");
        assert_eq!(display_url("https://x.com/a"), "https://x.com/a");
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
    }

    #[test]
    fn accelerators() {
        assert_eq!(hooks::accelerator('T' as u32, true, false, false), Some("newtab"));
        assert_eq!(hooks::accelerator('T' as u32, true, true, false), Some("reopentab"));
        assert_eq!(hooks::accelerator(0x74, false, false, false), Some("reload"));
        assert_eq!(hooks::accelerator('A' as u32, true, false, false), None);
    }
}
