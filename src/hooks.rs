//! WebView2 COM-level integration: Shields network blocking, HTTPS upgrades,
//! per-site script blocking, downloads, find-in-page, keyboard shortcuts,
//! audio/fullscreen/favicon/zoom notifications, window regions.

use crate::shields::{self, host_of, site_of};
use crate::store::{self, DownloadItem};
use crate::{KeyTarget, Shared, UserEvent};
use adblock::request::Request;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, RGN_OR, SetWindowRgn};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos};
use windows::core::{BOOL, HSTRING, Interface, PWSTR};
use wry::{WebView, WebViewExtWindows};

/// Per-tab state shared with the COM handlers.
pub struct TabCtx {
    pub id: u32,
    pub private: bool,
    pub top_url: Rc<RefCell<String>>,
    /// Original http:// URL while an automatic HTTPS upgrade is in flight.
    pub upgraded: Rc<RefCell<Option<String>>>,
    /// The document-start Shields script (scriptlets + early CSS) currently registered.
    pub doc_script: Rc<RefCell<DocScript>>,
}

/// Document-start Shields scripts registered in a tab, one per site (most recent first).
/// Each script only activates on its own hostname, so keeping several registered means
/// reloads and repeat visits always have them in place before the page's own scripts run.
#[derive(Default)]
pub struct DocScript {
    entries: Vec<DocEntry>,
    generation: u64,
}

struct DocEntry {
    host: String,
    hash: u64,
    generation: u64,
    id: Option<String>,
}

const DOC_SCRIPT_SITES: usize = 6;

fn hash_str(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn remove_script(core: &ICoreWebView2, id: Option<String>) {
    if let Some(id) = id {
        unsafe {
            let _ = core.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(id));
        }
    }
}

/// Makes sure `host` has `js` registered as its document-start script (or none, if `js` is
/// None). Registration is async; a generation number lets a late completion for a replaced
/// script remove itself.
fn register_doc_script(core: &ICoreWebView2, slot: &Rc<RefCell<DocScript>>, host: &str, js: Option<String>) {
    let mut s = slot.borrow_mut();
    let pos = s.entries.iter().position(|e| e.host == host);
    let Some(js) = js else {
        if let Some(i) = pos {
            let e = s.entries.remove(i);
            remove_script(core, e.id);
        }
        return;
    };
    let hash = hash_str(&js);
    if let Some(i) = pos {
        if s.entries[i].hash == hash {
            let e = s.entries.remove(i);
            s.entries.insert(0, e); // already registered: just mark as recent
            return;
        }
        let e = s.entries.remove(i);
        remove_script(core, e.id);
    }
    s.generation += 1;
    let generation = s.generation;
    s.entries.insert(0, DocEntry { host: host.to_string(), hash, generation, id: None });
    while s.entries.len() > DOC_SCRIPT_SITES {
        let e = s.entries.pop().unwrap();
        remove_script(core, e.id);
    }
    drop(s);

    let slot = slot.clone();
    let core2 = core.clone();
    unsafe {
        let _ = core.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(js),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |res, id| {
                if res.is_err() {
                    return Ok(());
                }
                let mut s = slot.borrow_mut();
                match s.entries.iter_mut().find(|e| e.generation == generation) {
                    Some(e) => e.id = Some(id),
                    None => remove_script(&core2, Some(id)), // replaced or evicted meanwhile
                }
                Ok(())
            })),
        );
    }
}

/// Registers the document-start Shields script for `url` *before* the browser starts that
/// navigation (address bar, bookmarks, new tabs, session restore), so it is guaranteed to be
/// in place when the page's first script runs. NavigationStarting then finds it already
/// registered (same content) and leaves it alone.
pub fn prime_doc_script(w: &WebView, slot: &Rc<RefCell<DocScript>>, url: &str, shared: &Shared) {
    if !url.starts_with("http") || url.starts_with("http://brs.") {
        return;
    }
    let host = host_of(url);
    let eff = {
        let s = shared.settings.borrow();
        let sites = shared.sites.borrow();
        store::effective(&s, &sites, &host)
    };
    if !eff.shields || eff.ads == "allow" {
        return;
    }
    let early = shared.engine.borrow().as_ref().map(|e| document_start_script(&host, &e.cosmetic(url)));
    if early.is_some() {
        register_doc_script(&w.webview(), slot, &host, early);
    }
}

/// Script injected at document start for `host`: early hide CSS, procedural filters for
/// content.js, and the uBO/Brave scriptlets. Runs in any frame whose hostname is `host`.
fn document_start_script(host: &str, res: &adblock::cosmetic_filter_cache::UrlSpecificResources) -> String {
    let css: String = res.hide_selectors.iter().map(|s| format!("{s}{{display:none!important}}\n")).collect();
    let procedural: Vec<&String> = res.procedural_actions.iter().collect();
    fn enc<T: serde::Serialize + ?Sized>(v: &T) -> String {
        serde_json::to_string(v).unwrap_or_else(|_| "null".into())
    }
    format!(
        "(function(){{\
if(location.hostname!=={host}||window.__brsSc)return;\
Object.defineProperty(window,'__brsSc',{{value:1}});\
var css={css};\
if(css){{var add=function(){{var s=document.createElement('style');s.id='__brs_early';s.textContent=css;(document.head||document.documentElement).appendChild(s);}};\
if(document.documentElement)add();else new MutationObserver(function(m,o){{if(document.documentElement){{o.disconnect();add();}}}}).observe(document,{{childList:true}});}}\
window.__brsEarlyProcedural={procedural};\
try{{\n{scripts}\n}}catch(e){{}}\
}})();",
        host = enc(host),
        css = enc(&css),
        procedural = enc(&procedural),
        scripts = res.injected_script,
    )
}

fn is_local_host(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".test")
        || host.parse::<std::net::IpAddr>().is_ok()
        || !host.contains('.')
}

fn pwstr(f: impl FnOnce(&mut PWSTR) -> windows::core::Result<()>) -> windows::core::Result<String> {
    let mut p = PWSTR::null();
    f(&mut p)?;
    Ok(take_pwstr(p))
}

/// Attaches all handlers to a content tab.
pub fn attach_tab(webview: &WebView, ctx: TabCtx, shared: Rc<Shared>) -> windows::core::Result<()> {
    let core = webview.webview();
    let controller = webview.controller();
    let env = webview.environment();
    let id = ctx.id;
    let proxy = shared.proxy.clone();
    let mut token = 0i64;

    unsafe {
        // Browser-level shortcuts are handled by BraveRust itself.
        if let Ok(s3) = core.Settings()?.cast::<ICoreWebView2Settings3>() {
            let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
        }
        attach_accelerators(&controller, KeyTarget::Tab(id), proxy.clone())?;

        // ------------------------------------------------------------ network blocking
        let filter = HSTRING::from("*");
        match core.cast::<ICoreWebView2_22>() {
            Ok(w22) => w22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                &filter,
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            Err(_) => core.AddWebResourceRequestedFilter(&filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
        }
        {
            let shared = shared.clone();
            let top_url = ctx.top_url.clone();
            let env = env.clone();
            core.add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let request = args.Request()?;
                    let uri = pwstr(|p| request.Uri(p))?;
                    let is_web = uri.starts_with("https://")
                        || uri.starts_with("http://")
                        || uri.starts_with("wss://")
                        || uri.starts_with("ws://");
                    if !is_web || uri.starts_with("http://brs.") {
                        return Ok(());
                    }
                    let top = top_url.borrow().clone();
                    if !top.starts_with("http") || top.starts_with("http://brs.") {
                        return Ok(());
                    }
                    let mut rc = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                    args.ResourceContext(&mut rc)?;
                    if rc.0 == 1 && uri == top {
                        return Ok(()); // the page itself
                    }

                    let top_host = host_of(&top);
                    let eff = {
                        let s = shared.settings.borrow();
                        let sites = shared.sites.borrow();
                        store::effective(&s, &sites, &top_host)
                    };
                    if !eff.shields {
                        return Ok(());
                    }

                    // None = allow; Some(None) = block; Some(Some(data_url)) = serve a $redirect stub.
                    let mut verdict: Option<Option<String>> = None;
                    // Per-site "Block scripts".
                    if eff.scripts && rc.0 == 6 {
                        verdict = Some(None);
                    }
                    if verdict.is_none() && eff.ads != "allow" {
                        let engines = shared.engine.borrow();
                        if let Some(engines) = engines.as_ref() {
                            let method = pwstr(|p| request.Method(p))?.to_ascii_lowercase();
                            if let Ok(req) = Request::new(&uri, &top, shields::request_type(rc.0), &method) {
                                // Brave's first-party protections: in Standard mode same-site
                                // requests are only checked against the "always" lists.
                                let first_party = site_of(&req.hostname) == site_of(&top_host);
                                if let Some(v) = engines.check(&req, first_party, eff.ads == "aggressive") {
                                    verdict = Some(v.redirect);
                                }
                            }
                        }
                    }
                    if let Some(redirect) = verdict {
                        let stub = redirect.as_deref().and_then(shields::decode_data_url);
                        let resp = match stub {
                            Some((mime, body)) => {
                                let stream = SHCreateMemStream(Some(&body));
                                let headers = format!("Content-Type: {mime}\nAccess-Control-Allow-Origin: *");
                                env.CreateWebResourceResponse(stream.as_ref(), 200, &HSTRING::from("OK"), &HSTRING::from(headers))?
                            }
                            None => env.CreateWebResourceResponse(None, 403, &HSTRING::from("Blocked by Shields"), &HSTRING::new())?,
                        };
                        args.SetResponse(&resp)?;
                        let _ = shared.proxy.send_event(UserEvent::Blocked(id, uri, shields::estimated_bytes(rc.0)));
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }

        // ------------------------------------------------------------ navigation: HTTPS upgrade, scripts
        {
            let shared = shared.clone();
            let top_url = ctx.top_url.clone();
            let upgraded = ctx.upgraded.clone();
            let doc_script = ctx.doc_script.clone();
            core.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |sender, args| {
                    let (Some(wv), Some(args)) = (sender, args) else { return Ok(()) };
                    let uri = pwstr(|p| args.Uri(p))?;
                    *top_url.borrow_mut() = uri.clone();
                    if !uri.starts_with("http") || uri.starts_with("http://brs.") {
                        if let Ok(s) = wv.Settings() {
                            let _ = s.SetIsScriptEnabled(true);
                        }
                        return Ok(());
                    }
                    let host = host_of(&uri);
                    let eff = {
                        let s = shared.settings.borrow();
                        let sites = shared.sites.borrow();
                        store::effective(&s, &sites, &host)
                    };
                    if let Ok(s) = wv.Settings() {
                        let _ = s.SetIsScriptEnabled(!(eff.shields && eff.scripts));
                    }
                    // Brave's query filtering: drop known tracking parameters.
                    if eff.shields {
                        if let Some(clean) = shields::strip_tracking(&uri) {
                            args.SetCancel(true)?;
                            wv.Navigate(&HSTRING::from(clean))?;
                            return Ok(());
                        }
                    }
                    // Scriptlets (+ early hide CSS) must run before the page's own scripts, so
                    // they are registered for the document this navigation is about to create.
                    let early = if eff.shields && eff.ads != "allow" {
                        shared.engine.borrow().as_ref().map(|e| document_start_script(&host, &e.cosmetic(&uri)))
                    } else {
                        None
                    };
                    crate::debug_log(&format!(
                        "doc-start script for {host}: {} bytes",
                        early.as_ref().map(|s| s.len()).unwrap_or(0)
                    ));
                    if std::env::var_os("BRAVERUST_DEBUG").is_some() {
                        if let Some(s) = &early {
                            let _ = std::fs::write(store::data_dir().join(format!("docstart-{host}.js")), s);
                        }
                    }
                    register_doc_script(&wv, &doc_script, &host, early);
                    if uri.starts_with("http://")
                        && eff.shields
                        && eff.https != "disabled"
                        && !is_local_host(&host)
                        && !shared.http_ok.borrow().contains(&host)
                    {
                        let https = format!("https://{}", &uri["http://".len()..]);
                        *upgraded.borrow_mut() = Some(uri);
                        args.SetCancel(true)?;
                        wv.Navigate(&HSTRING::from(https))?;
                        return Ok(());
                    }
                    let keep = upgraded
                        .borrow()
                        .as_ref()
                        .map(|orig| uri == format!("https://{}", &orig["http://".len()..]))
                        .unwrap_or(false);
                    if !keep {
                        *upgraded.borrow_mut() = None;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
        {
            let shared = shared.clone();
            let upgraded = ctx.upgraded.clone();
            core.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                    let (Some(wv), Some(args)) = (sender, args) else { return Ok(()) };
                    let mut ok = BOOL(0);
                    args.IsSuccess(&mut ok)?;
                    let orig = upgraded.borrow_mut().take();
                    if !ok.as_bool() {
                        if let Some(orig) = orig {
                            let mode = shared.settings.borrow().shields.https.clone();
                            if mode == "standard" {
                                // HTTPS failed: fall back to HTTP for this host (Brave's standard mode).
                                shared.http_ok.borrow_mut().insert(host_of(&orig));
                                wv.Navigate(&HSTRING::from(orig))?;
                            }
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }

        // ------------------------------------------------------------ history / url / favicon / audio / fullscreen
        let p = proxy.clone();
        core.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(wv) = sender {
                    let (mut back, mut fwd) = (BOOL(0), BOOL(0));
                    wv.CanGoBack(&mut back)?;
                    wv.CanGoForward(&mut fwd)?;
                    let _ = p.send_event(UserEvent::History(id, back.as_bool(), fwd.as_bool()));
                }
                Ok(())
            })),
            &mut token,
        )?;
        let p = proxy.clone();
        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(wv) = sender {
                    let _ = p.send_event(UserEvent::Source(id, pwstr(|x| wv.Source(x))?));
                }
                Ok(())
            })),
            &mut token,
        )?;
        let p = proxy.clone();
        core.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(wv) = sender {
                    let mut fs = BOOL(0);
                    wv.ContainsFullScreenElement(&mut fs)?;
                    let _ = p.send_event(UserEvent::FullScreen(id, fs.as_bool()));
                }
                Ok(())
            })),
            &mut token,
        )?;
        if let Ok(w15) = core.cast::<ICoreWebView2_15>() {
            let p = proxy.clone();
            w15.add_FaviconChanged(
                &FaviconChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(wv) = sender.and_then(|s| s.cast::<ICoreWebView2_15>().ok()) {
                        let _ = p.send_event(UserEvent::Favicon(id, pwstr(|x| wv.FaviconUri(x))?));
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
        if let Ok(w8) = core.cast::<ICoreWebView2_8>() {
            let p = proxy.clone();
            w8.add_IsDocumentPlayingAudioChanged(
                &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |sender, _| {
                    if let Some(wv) = sender.and_then(|s| s.cast::<ICoreWebView2_8>().ok()) {
                        let mut playing = BOOL(0);
                        wv.IsDocumentPlayingAudio(&mut playing)?;
                        let _ = p.send_event(UserEvent::Audio(id, playing.as_bool()));
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
        let p = proxy.clone();
        controller.add_ZoomFactorChanged(
            &ZoomFactorChangedEventHandler::create(Box::new(move |sender, _| {
                if let Some(c) = sender {
                    let mut z = 1.0;
                    c.ZoomFactor(&mut z)?;
                    let _ = p.send_event(UserEvent::Zoom(id, z));
                }
                Ok(())
            })),
            &mut token,
        )?;

        // ------------------------------------------------------------ find in page
        if let Ok(w28) = core.cast::<ICoreWebView2_28>() {
            if let Ok(find) = w28.Find() {
                let p = proxy.clone();
                let send = move |f: &ICoreWebView2Find| -> windows::core::Result<()> {
                    let (mut count, mut active) = (0, 0);
                    f.MatchCount(&mut count)?;
                    f.ActiveMatchIndex(&mut active)?;
                    let _ = p.send_event(UserEvent::Find(id, count, active));
                    Ok(())
                };
                let s2 = send.clone();
                find.add_MatchCountChanged(
                    &FindMatchCountChangedEventHandler::create(Box::new(move |f, _| {
                        if let Some(f) = f {
                            s2(&f)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
                find.add_ActiveMatchIndexChanged(
                    &FindActiveMatchIndexChangedEventHandler::create(Box::new(move |f, _| {
                        if let Some(f) = f {
                            send(&f)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
        }

        // ------------------------------------------------------------ downloads
        if let Ok(w4) = core.cast::<ICoreWebView2_4>() {
            let shared = shared.clone();
            w4.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let (dir, ask) = {
                        let s = shared.settings.borrow();
                        (s.downloads.dir.clone(), s.downloads.ask)
                    };
                    if ask {
                        return Ok(()); // let WebView2 show its own Save dialog
                    }
                    let op = args.DownloadOperation()?;
                    let url = pwstr(|p| op.Uri(p))?;
                    let suggested = pwstr(|p| args.ResultFilePath(p))?;
                    let name = Path::new(&suggested)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "download".into());
                    let dir = PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let path = unique_path(&dir, &name);
                    let path_str = path.to_string_lossy().into_owned();
                    args.SetResultFilePath(&HSTRING::from(path_str.as_str()))?;
                    args.SetHandled(true)?;

                    let did = shared.next_download.get() + 1;
                    shared.next_download.set(did);
                    let mut total = 0i64;
                    let _ = op.TotalBytesToReceive(&mut total);
                    shared.download_ops.borrow_mut().insert(did, op.clone());
                    let _ = shared.proxy.send_event(UserEvent::DownloadStarted(DownloadItem {
                        id: did,
                        url,
                        file: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name),
                        path: path_str,
                        received: 0,
                        total: total.max(0),
                        state: "in_progress".into(),
                        started: store::now_ms(),
                        error: String::new(),
                    }));

                    let mut tok = 0i64;
                    let p = shared.proxy.clone();
                    let last = Cell::new(Instant::now());
                    op.add_BytesReceivedChanged(
                        &BytesReceivedChangedEventHandler::create(Box::new(move |op, _| {
                            if last.get().elapsed().as_millis() < 250 {
                                return Ok(());
                            }
                            last.set(Instant::now());
                            if let Some(op) = op {
                                let (mut r, mut t) = (0i64, 0i64);
                                op.BytesReceived(&mut r)?;
                                op.TotalBytesToReceive(&mut t)?;
                                let _ = p.send_event(UserEvent::DownloadProgress(did, r, t.max(0), String::new(), String::new()));
                            }
                            Ok(())
                        })),
                        &mut tok,
                    )?;
                    let p = shared.proxy.clone();
                    op.add_StateChanged(
                        &StateChangedEventHandler::create(Box::new(move |op, _| {
                            if let Some(op) = op {
                                let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
                                op.State(&mut st)?;
                                let (mut r, mut t) = (0i64, 0i64);
                                op.BytesReceived(&mut r)?;
                                op.TotalBytesToReceive(&mut t)?;
                                let (state, err) = match st.0 {
                                    2 => ("completed".to_string(), String::new()),
                                    1 => {
                                        let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                                        let _ = op.InterruptReason(&mut reason);
                                        if reason.0 == 26 {
                                            ("cancelled".to_string(), String::new()) // USER_CANCELED
                                        } else if reason.0 == 28 {
                                            ("paused".to_string(), String::new()) // USER_PAUSED
                                        } else {
                                            ("interrupted".to_string(), format!("{}", reason.0))
                                        }
                                    }
                                    _ => ("in_progress".to_string(), String::new()),
                                };
                                let _ = p.send_event(UserEvent::DownloadProgress(did, r, t.max(0), state, err));
                            }
                            Ok(())
                        })),
                        &mut tok,
                    )?;
                    Ok(())
                })),
                &mut token,
            )?;
        }
    }
    let _ = ctx.private;
    Ok(())
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| name.into());
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for i in 1..1000 {
        let c = dir.join(format!("{stem} ({i}){ext}"));
        if !c.exists() {
            return c;
        }
    }
    dir.join(format!("{stem}-{}{ext}", store::now_ms()))
}

/// Keyboard shortcuts while a webview (page or toolbar) has focus.
pub fn attach_accelerators(
    controller: &ICoreWebView2Controller,
    target: KeyTarget,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
) -> windows::core::Result<()> {
    let mut token = 0i64;
    unsafe {
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
                    return Ok(());
                }
                let mut vk = 0u32;
                args.VirtualKey(&mut vk)?;
                let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
                args.PhysicalKeyStatus(&mut status)?;
                let repeat = status.WasKeyDown.as_bool();
                let down = |k: u16| GetKeyState(k as i32) < 0;
                let (ctrl, shift, alt) = (down(VK_CONTROL.0), down(VK_SHIFT.0), down(VK_MENU.0));
                if let Some(cmd) = accelerator(vk, ctrl, shift, alt) {
                    let repeatable = matches!(cmd, "nexttab" | "prevtab" | "zoomin" | "zoomout" | "findnext" | "findprev");
                    args.SetHandled(true)?;
                    if !repeat || repeatable {
                        let _ = proxy.send_event(UserEvent::Accel(target, cmd.to_string()));
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Brave/Chromium keyboard shortcuts on Windows.
pub fn accelerator(vk: u32, ctrl: bool, shift: bool, alt: bool) -> Option<&'static str> {
    let key = |c: char| vk == c as u32;
    Some(match () {
        _ if ctrl && !shift && key('T') => "newtab",
        _ if ctrl && shift && key('T') => "reopentab",
        _ if ctrl && !shift && key('N') => "newwindow",
        _ if ctrl && shift && key('N') => "newprivate",
        _ if ctrl && !shift && (key('W') || vk == 0x73) => "closetab",
        _ if ctrl && shift && key('W') => "closewindow",
        _ if ctrl && vk == 0x09 => if shift { "prevtab" } else { "nexttab" },
        _ if ctrl && vk == 0x22 => "nexttab",
        _ if ctrl && vk == 0x21 => "prevtab",
        _ if ctrl && !shift && (0x31..=0x38).contains(&vk) => {
            ["tab1", "tab2", "tab3", "tab4", "tab5", "tab6", "tab7", "tab8"][(vk - 0x31) as usize]
        }
        _ if ctrl && !shift && vk == 0x39 => "tablast",
        _ if (ctrl && key('L')) || (alt && key('D')) || vk == 0x75 => "focusaddr",
        _ if ctrl && !shift && key('K') => "focussearch",
        _ if (ctrl && (vk == 0x74 || key('R')) && shift) || (shift && vk == 0x74) => "hardreload",
        _ if vk == 0x74 || (ctrl && key('R')) => "reload",
        _ if alt && vk == 0x25 => "back",
        _ if alt && vk == 0x27 => "forward",
        _ if alt && vk == 0x24 => "home",
        _ if ctrl && !shift && key('F') => "find",
        _ if (vk == 0x72 && shift) || (ctrl && shift && key('G')) => "findprev",
        _ if vk == 0x72 || (ctrl && key('G')) => "findnext",
        _ if ctrl && !shift && key('P') => "print",
        _ if ctrl && !shift && key('D') => "bookmark",
        _ if ctrl && shift && key('B') => "togglebookmarksbar",
        _ if ctrl && shift && key('O') => "bookmarks",
        _ if ctrl && !shift && key('H') => "history",
        _ if ctrl && !shift && key('J') => "downloads",
        _ if ctrl && shift && vk == 0x2E => "cleardata",
        _ if vk == 0x7A => "fullscreen",
        _ if vk == 0x7B || (ctrl && shift && (key('I') || key('J') || key('C'))) => "devtools",
        _ if ctrl && !shift && key('U') => "viewsource",
        _ if ctrl && (vk == 0xBB || vk == 0x6B) => "zoomin",
        _ if ctrl && (vk == 0xBD || vk == 0x6D) => "zoomout",
        _ if ctrl && (vk == 0x30 || vk == 0x60) => "zoomreset",
        _ if alt && (key('F') || key('E')) => "menu",
        _ => return None,
    })
}

// ---------------------------------------------------------------- simple actions

pub fn go_back(w: &WebView) {
    unsafe {
        let _ = w.webview().GoBack();
    }
}
pub fn go_forward(w: &WebView) {
    unsafe {
        let _ = w.webview().GoForward();
    }
}
pub fn stop(w: &WebView) {
    unsafe {
        let _ = w.webview().Stop();
    }
}
pub fn reload(w: &WebView) {
    unsafe {
        let _ = w.webview().Reload();
    }
}
pub fn set_muted(w: &WebView, muted: bool) {
    unsafe {
        if let Ok(w8) = w.webview().cast::<ICoreWebView2_8>() {
            let _ = w8.SetIsMuted(muted);
        }
    }
}
pub fn print(w: &WebView) {
    unsafe {
        if let Ok(w16) = w.webview().cast::<ICoreWebView2_16>() {
            let _ = w16.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER);
        }
    }
}
pub fn set_zoom(w: &WebView, z: f64) {
    unsafe {
        let _ = w.controller().SetZoomFactor(z.clamp(0.25, 5.0));
    }
}
pub fn zoom_of(w: &WebView) -> f64 {
    let mut z = 1.0;
    unsafe {
        let _ = w.controller().ZoomFactor(&mut z);
    }
    z
}

pub fn find(w: &WebView, text: &str) {
    unsafe {
        let Ok(env15) = w.environment().cast::<ICoreWebView2Environment15>() else { return };
        let Ok(w28) = w.webview().cast::<ICoreWebView2_28>() else { return };
        let Ok(find) = w28.Find() else { return };
        if text.is_empty() {
            let _ = find.Stop();
            return;
        }
        if let Ok(opts) = env15.CreateFindOptions() {
            let _ = opts.SetFindTerm(&HSTRING::from(text));
            let _ = opts.SetSuppressDefaultFindDialog(true);
            let _ = opts.SetShouldHighlightAllMatches(true);
            let _ = find.Start(&opts, &FindStartCompletedHandler::create(Box::new(|_| Ok(()))));
        }
    }
}
pub fn find_step(w: &WebView, forward: bool) {
    unsafe {
        if let Ok(f) = w.webview().cast::<ICoreWebView2_28>().and_then(|w| w.Find()) {
            let _ = if forward { f.FindNext() } else { f.FindPrevious() };
        }
    }
}
pub fn find_stop(w: &WebView) {
    unsafe {
        if let Ok(f) = w.webview().cast::<ICoreWebView2_28>().and_then(|w| w.Find()) {
            let _ = f.Stop();
        }
    }
}

/// Clears cookies/site data and/or cache for the profile behind `w`.
pub fn clear_browsing_data(w: &WebView, cookies: bool, cache: bool, since_secs: f64) {
    let mut kinds = 0i32;
    if cookies {
        kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_SITE.0;
    }
    if cache {
        kinds |= COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE.0;
    }
    if kinds == 0 {
        return;
    }
    unsafe {
        let Ok(w13) = w.webview().cast::<ICoreWebView2_13>() else { return };
        let Ok(profile) = w13.Profile().and_then(|p| p.cast::<ICoreWebView2Profile2>()) else { return };
        let now = store::now_ms() as f64 / 1000.0;
        let _ = profile.ClearBrowsingDataInTimeRange(
            COREWEBVIEW2_BROWSING_DATA_KINDS(kinds),
            since_secs,
            now + 60.0,
            &ClearBrowsingDataCompletedHandler::create(Box::new(|_| Ok(()))),
        );
    }
}

/// Replaces the tab's Shields config script (read by fp.js on every new document).
pub fn set_config_script(w: &WebView, ctx_script: &Rc<RefCell<Option<String>>>, js: String) {
    unsafe {
        let core = w.webview();
        if let Some(old) = ctx_script.borrow_mut().take() {
            let _ = core.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(old));
        }
        let slot = ctx_script.clone();
        let _ = core.AddScriptToExecuteOnDocumentCreated(
            &HSTRING::from(js),
            &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |res, id| {
                if res.is_ok() {
                    *slot.borrow_mut() = Some(id);
                }
                Ok(())
            })),
        );
    }
}

// ---------------------------------------------------------------- window helpers

/// Clips a child webview window to a set of (x, y, w, h, radius) rects in physical pixels.
pub fn set_region(hwnd: HWND, rects: &[(i32, i32, i32, i32, i32)]) {
    unsafe {
        let rgn = CreateRectRgn(0, 0, 0, 0);
        for &(x, y, w, h, r) in rects {
            if w <= 0 || h <= 0 {
                continue;
            }
            let part = if r > 0 {
                CreateRoundRectRgn(x, y, x + w + 1, y + h + 1, r * 2, r * 2)
            } else {
                CreateRectRgn(x, y, x + w, y + h)
            };
            CombineRgn(Some(rgn), Some(rgn), Some(part), RGN_OR);
            let _ = DeleteObject(part.into());
        }
        // the system owns the region after this call
        SetWindowRgn(hwnd, Some(rgn), true);
    }
}

pub fn raise(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

pub fn chrome_setup(w: &WebView, window_id: tao::window::WindowId, proxy: tao::event_loop::EventLoopProxy<UserEvent>) {
    unsafe {
        if let Ok(s) = w.webview().Settings() {
            let _ = s.SetIsStatusBarEnabled(false);
            if let Ok(s3) = s.cast::<ICoreWebView2Settings3>() {
                let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
            }
        }
    }
    let _ = attach_accelerators(&w.controller(), KeyTarget::Chrome(window_id), proxy);
}
