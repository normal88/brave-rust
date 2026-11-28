//! Shields: Brave's default filter lists + Brave's adblock-rust engine.
//!
//! Mirrors Brave's setup:
//!   * the same default lists Brave enables (from brave/adblock-resources list_catalog.json),
//!   * two engines: lists with "first-party protections" (not applied to same-site requests
//!     in Standard mode) and lists that always apply (first-party, cookie notices, app promos),
//!   * uBlock Origin scriptlets + redirect resources and Brave's resources, so `##+js(...)`
//!     rules (YouTube etc.) and `$redirect=` rules work,
//!   * permission 1 for catalog lists, so uBO's trusted scriptlets are allowed there.

use crate::store::data_dir;
use adblock::Engine;
use adblock::cosmetic_filter_cache::UrlSpecificResources;
use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;
use adblock::resources::{PermissionMask, Resource};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const UBO: &str = "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/";
const BRAVE: &str = "https://raw.githubusercontent.com/brave/adblock-lists/master/";

/// One filter list: (title, url, applies to first-party requests in Standard mode).
struct List {
    title: &'static str,
    url: String,
    always: bool,
}

fn lists() -> Vec<List> {
    let mut v = Vec::new();
    let mut main = |title: &'static str, url: String| v.push(List { title, url, always: false });
    // "Brave Default Adblock Filters"
    for f in [
        "filters.txt", "filters-2020.txt", "filters-2021.txt", "filters-2022.txt", "filters-2023.txt",
        "filters-2024.txt", "filters-2025.txt", "filters-2026.txt", "filters-general.txt", "badware.txt",
        "resource-abuse.txt", "unbreak.txt", "quick-fixes.txt", "ubo-link-shorteners.txt",
    ] {
        main("uBlock Origin", format!("{UBO}{f}"));
    }
    main("EasyList", "https://easylist.to/easylist/easylist.txt".into());
    main("Online Malicious URL Blocklist", "https://malware-filter.gitlab.io/malware-filter/urlhaus-filter-agh-online.txt".into());
    for f in [
        "brave-unbreak.txt", "brave-lists/brave-specific.txt", "brave-lists/brave-social.txt",
        "brave-lists/brave-unbreak.txt", "brave-lists/brave-android-specific.txt", "brave-lists/brave-sugarcoat.txt",
    ] {
        main("Brave", format!("{BRAVE}{f}"));
    }
    // "Brave Default Privacy Filters"
    main("EasyPrivacy", "https://easylist.to/easylist/easyprivacy.txt".into());
    main("uBlock Origin Privacy", format!("{UBO}privacy.txt"));
    // Regional list for Arabic (Brave enables the regional list matching the UI language)
    main("Liste AR", "https://easylist-downloads.adblockplus.org/Liste_AR.txt".into());

    let mut always = |title: &'static str, url: String| v.push(List { title, url, always: true });
    // "Brave First Party Adblock Filters"
    always("Brave First Party", format!("{BRAVE}brave-lists/brave-firstparty.txt"));
    always("Brave First Party (regional)", format!("{BRAVE}brave-lists/brave-firstparty-regional.txt"));
    // "Cookie notice blocker"
    always("Fanboy Cookiemonster", "https://secure.fanboy.co.nz/fanboy-cookiemonster_ubo.txt".into());
    always("uBlock Origin Cookie Notices", format!("{UBO}annoyances-cookies.txt"));
    always("Brave Cookie Notices", format!("{BRAVE}brave-lists/brave-cookie-specific.txt"));
    // "Mobile app promo blocker"
    always("Fanboy Mobile Notifications", "https://secure.fanboy.co.nz/fanboy-mobile-notifications.txt".into());
    v
}

/// uBO scriptlets/redirects + Brave resources, built by tools/build-resources.mjs.
const RESOURCES_URL: &str = "https://raw.githubusercontent.com/normal88/brave-rust/main/assets/resources.json";

const MAX_AGE: Duration = Duration::from_secs(4 * 24 * 3600);

/// Always-on rules so blocking works before any list was downloaded.
pub const BUILTIN: &str = "\
||doubleclick.net^
||googlesyndication.com^
||googleadservices.com^
||google-analytics.com^
||googletagmanager.com^
||adservice.google.com^
||amazon-adsystem.com^
||adnxs.com^
||taboola.com^
||outbrain.com^
||criteo.com^
||scorecardresearch.com^
||hotjar.com^
||facebook.net/*/fbevents.js
";

fn download(url: &str) -> Result<String, Box<dyn std::error::Error>> {
    let mut resp = ureq::get(url).header("User-Agent", "BraveRust-FilterUpdater/0.3").call()?;
    Ok(resp.body_mut().with_config().limit(64 * 1024 * 1024).read_to_string()?)
}

fn cache_name(url: &str) -> String {
    let tail = url.split("://").nth(1).unwrap_or(url);
    tail.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect()
}

fn modified_ms(path: &PathBuf) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Returns a cached copy of `url`, downloading it if missing, stale or forced.
fn fetch_cached(url: &str, force: bool, min_len: usize) -> Option<String> {
    let dir = data_dir().join("lists");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(cache_name(url));
    let stale = fs::metadata(&path)
        .and_then(|m| m.modified())
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > MAX_AGE)
        .unwrap_or(true);
    if stale || force {
        if let Ok(t) = download(url) {
            if t.len() >= min_len {
                let _ = fs::write(&path, &t);
                return Some(t);
            }
        }
    }
    fs::read_to_string(&path).ok()
}

#[derive(Serialize, Clone, Debug)]
pub struct ListInfo {
    pub name: String,
    pub title: String,
    pub url: String,
    pub updated: i64,
    pub rules: usize,
}

/// The two engines Brave uses: lists with first-party protections, and lists that always apply.
pub struct Engines {
    pub main: Engine,
    pub always: Engine,
}

pub struct Verdict {
    /// Body to serve instead of the request ($redirect), as a data: URL.
    pub redirect: Option<String>,
}

impl Engines {
    /// Network check. In Standard mode, first-party requests skip the main lists (Brave's
    /// first-party protections); Aggressive applies everything.
    pub fn check(&self, req: &Request, first_party: bool, aggressive: bool) -> Option<Verdict> {
        let mut engines: Vec<&Engine> = vec![&self.always];
        if aggressive || !first_party {
            engines.insert(0, &self.main);
        }
        for e in engines {
            let r = e.check_network_request(req);
            if r.should_block() {
                return Some(Verdict { redirect: r.redirect });
            }
        }
        None
    }

    /// Cosmetic resources for a page, merged from both engines.
    pub fn cosmetic(&self, url: &str) -> UrlSpecificResources {
        let mut a = self.main.url_cosmetic_resources(url);
        let b = self.always.url_cosmetic_resources(url);
        a.hide_selectors.extend(b.hide_selectors);
        a.procedural_actions.extend(b.procedural_actions);
        a.exceptions.extend(b.exceptions);
        if !b.injected_script.trim().is_empty() {
            a.injected_script.push('\n');
            a.injected_script.push_str(&b.injected_script);
        }
        a.generichide |= b.generichide;
        a
    }

    pub fn hidden(&self, classes: &[String], ids: &[String], exceptions: &HashSet<String>) -> Vec<String> {
        let mut v = self.main.hidden_class_id_selectors(classes, ids, exceptions);
        v.extend(self.always.hidden_class_id_selectors(classes, ids, exceptions));
        v
    }
}

pub struct LoadedEngine {
    pub engines: Engines,
    pub lists: Vec<ListInfo>,
    pub rules: usize,
    pub resources: usize,
}

fn count_rules(t: &str) -> usize {
    t.lines()
        .filter(|l| {
            let l = l.trim();
            !l.is_empty() && !l.starts_with('!') && !l.starts_with('[')
        })
        .count()
}

fn load_resources(force: bool) -> Vec<Resource> {
    // A local build (tools/build-resources.mjs) next to the data folder wins, for development.
    let local = data_dir().join("resources.json");
    let text = fs::read_to_string(&local).ok().or_else(|| fetch_cached(RESOURCES_URL, force, 10_000));
    text.and_then(|t| serde_json::from_str::<Vec<Resource>>(&t).ok()).unwrap_or_default()
}

/// Resources from disk only (no network), for the fast startup path.
fn load_resources_offline() -> Vec<Resource> {
    let local = data_dir().join("resources.json");
    let cached = data_dir().join("lists").join(cache_name(RESOURCES_URL));
    fs::read_to_string(&local)
        .or_else(|_| fs::read_to_string(&cached))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<Resource>>(&t).ok())
        .unwrap_or_default()
}

// ---- compiled-engine cache: Brave loads a pre-built engine before the first page loads.

#[derive(Serialize, serde::Deserialize)]
struct CacheMeta {
    rules: usize,
    lists: Vec<(String, String, String, i64, usize)>,
}

fn cache_paths() -> (PathBuf, PathBuf, PathBuf) {
    let d = data_dir().join("lists");
    (d.join("engine-main.dat"), d.join("engine-always.dat"), d.join("engine-meta.json"))
}

fn save_cache(l: &LoadedEngine) {
    let (m, a, meta) = cache_paths();
    let _ = fs::write(&m, l.engines.main.serialize());
    let _ = fs::write(&a, l.engines.always.serialize());
    let info = CacheMeta {
        rules: l.rules,
        lists: l.lists.iter().map(|i| (i.name.clone(), i.title.clone(), i.url.clone(), i.updated, i.rules)).collect(),
    };
    let _ = fs::write(&meta, serde_json::to_string(&info).unwrap_or_default());
}

/// Loads the compiled engines from disk (fast; no network). None if there is no cache yet.
pub fn load_cache() -> Option<LoadedEngine> {
    let (m, a, meta) = cache_paths();
    let resources = load_resources_offline();
    let load = |p: &PathBuf| -> Option<Engine> {
        let bytes = fs::read(p).ok()?;
        let mut e = Engine::default();
        e.deserialize(&bytes).ok()?;
        e.use_resources(resources.clone());
        Some(e)
    };
    let main = load(&m)?;
    let always = load(&a)?;
    let info: CacheMeta = serde_json::from_str(&fs::read_to_string(meta).ok()?).ok()?;
    let lists = info
        .lists
        .into_iter()
        .map(|(name, title, url, updated, rules)| ListInfo { name, title, url, updated, rules })
        .collect();
    Some(LoadedEngine { engines: Engines { main, always }, lists, rules: info.rules, resources: resources.len() })
}

/// True when any list (or the resources) is missing or older than the refresh interval.
pub fn needs_refresh() -> bool {
    let dir = data_dir().join("lists");
    let stale = |url: &str| {
        fs::metadata(dir.join(cache_name(url)))
            .and_then(|m| m.modified())
            .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > MAX_AGE)
            .unwrap_or(true)
    };
    lists().iter().any(|l| stale(&l.url)) || (!data_dir().join("resources.json").exists() && stale(RESOURCES_URL))
}

/// Downloads (in parallel) / loads cached lists and resources, and builds both engines.
/// Runs on a worker thread.
pub fn load_engine(force_refresh: bool, custom: String) -> LoadedEngine {
    let all = lists();
    let handles: Vec<_> = all
        .iter()
        .map(|l| {
            let url = l.url.clone();
            std::thread::spawn(move || fetch_cached(&url, force_refresh, 1))
        })
        .collect();
    let texts: Vec<Option<String>> = handles.into_iter().map(|h| h.join().ok().flatten()).collect();
    let resources = load_resources(force_refresh);

    let trusted = ParseOptions { permissions: PermissionMask::from_bits(1), ..ParseOptions::default() };
    let mut main = FilterSet::new(false);
    let mut always = FilterSet::new(false);
    let mut infos = Vec::new();
    let mut rules = 0;

    for (l, text) in all.iter().zip(texts) {
        let n = text.as_deref().map(count_rules).unwrap_or(0);
        rules += n;
        if let Some(t) = text {
            let set = if l.always { &mut always } else { &mut main };
            set.add_filter_list(t, trusted.clone());
        }
        let path = data_dir().join("lists").join(cache_name(&l.url));
        let name = l.url.rsplit('/').next().unwrap_or("").to_string();
        infos.push(ListInfo { name, title: l.title.to_string(), url: l.url.clone(), updated: modified_ms(&path), rules: n });
    }

    main.add_filter_list(BUILTIN.to_string(), ParseOptions::default());
    if !custom.trim().is_empty() {
        rules += count_rules(&custom);
        // user filters get no special permission (no trusted scriptlets), like Brave
        main.add_filter_list(custom, ParseOptions::default());
    }

    let mut main = Engine::new_with_filter_set(main);
    let mut always = Engine::new_with_filter_set(always);
    main.use_resources(resources.clone());
    always.use_resources(resources.clone());

    let loaded = LoadedEngine { engines: Engines { main, always }, lists: infos, rules, resources: resources.len() };
    save_cache(&loaded);
    loaded
}

/// Maps a WebView2 resource context to adblock-rust request types.
pub fn request_type(ctx: i32) -> &'static str {
    match ctx {
        1 => "subdocument",
        2 => "stylesheet",
        3 => "image",
        4 => "media",
        5 => "font",
        6 => "script",
        7 | 8 => "xmlhttprequest",
        11 => "websocket",
        14 => "ping",
        _ => "other",
    }
}

/// Rough bytes saved per blocked request (Brave shows a bandwidth estimate too).
pub fn estimated_bytes(ctx: i32) -> u64 {
    match ctx {
        1 => 60_000,
        3 => 25_000,
        4 => 150_000,
        6 => 40_000,
        2 => 15_000,
        5 => 30_000,
        _ => 3_000,
    }
}

/// Decodes a `data:<mime>[;base64],<body>` URL (adblock-rust redirect resources).
pub fn decode_data_url(url: &str) -> Option<(String, Vec<u8>)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, body) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("text/plain").to_string();
    let bytes = if meta.ends_with(";base64") {
        crate::base64_decode(body)?
    } else {
        body.as_bytes().to_vec()
    };
    Some((if mime.is_empty() { "text/plain".into() } else { mime }, bytes))
}

/// Brave's query filtering: tracking parameters stripped from top-level navigations.
const TRACKING_PARAMS: &[&str] = &[
    "__hsfp", "__hssc", "__hstc", "__s", "_hsenc", "_openstat", "dclid", "fbclid", "gbraid", "gclid",
    "hsCtaTracking", "igshid", "mc_eid", "ml_subscriber", "ml_subscriber_hash", "msclkid", "oft_c", "oft_ck",
    "oft_d", "oft_id", "oft_ids", "oft_k", "oft_lk", "oft_sk", "oly_anon_id", "oly_enc_id", "rb_clickid",
    "s_cid", "twclid", "vero_conv", "vero_id", "wbraid", "wickedid", "yclid",
];

/// Returns the URL without known tracking parameters, or None if nothing changed.
pub fn strip_tracking(url: &str) -> Option<String> {
    let (base, frag) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let (path, query) = base.split_once('?')?;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| {
            let k = kv.split('=').next().unwrap_or("");
            !k.is_empty() && !TRACKING_PARAMS.contains(&k)
        })
        .collect();
    if kept.len() == query.split('&').filter(|s| !s.is_empty()).count() {
        return None;
    }
    let mut out = path.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    Some(out)
}

/// Host part of a URL ("https://User@WWW.x.com:8/a" -> "www.x.com").
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    host.split(':').next().unwrap_or("").to_ascii_lowercase()
}

/// Very small registrable-domain approximation (last two labels, three for 2-letter SLD ccTLDs).
pub fn site_of(host: &str) -> String {
    let labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() <= 2 || host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_string();
    }
    let n = labels.len();
    let sld = labels[n - 2];
    let take = if labels[n - 1].len() == 2 && matches!(sld, "co" | "com" | "net" | "org" | "gov" | "edu" | "ac") {
        3
    } else {
        2
    };
    labels[n - take..].join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engines(rules: &str, resources: Vec<Resource>) -> Engines {
        let trusted = ParseOptions { permissions: PermissionMask::from_bits(1), ..ParseOptions::default() };
        let mut set = FilterSet::new(false);
        set.add_filter_list(rules.to_string(), trusted);
        let mut main = Engine::new_with_filter_set(set);
        main.use_resources(resources.clone());
        let mut always = Engine::new_with_filter_set(FilterSet::new(false));
        always.use_resources(resources);
        Engines { main, always }
    }

    #[test]
    fn builtin_rules_block_trackers() {
        let e = engines(BUILTIN, vec![]);
        let ad = Request::new("https://securepubads.g.doubleclick.net/tag/js/gpt.js", "https://news.example.com/", "script", "get").unwrap();
        assert!(e.check(&ad, false, false).is_some());
        let ok = Request::new("https://news.example.com/app.js", "https://news.example.com/", "script", "get").unwrap();
        assert!(e.check(&ok, true, false).is_none());
    }

    #[test]
    fn standard_mode_spares_first_party() {
        let e = engines("||example.com/ads/*\n", vec![]);
        let r = Request::new("https://example.com/ads/a.js", "https://example.com/", "script", "get").unwrap();
        assert!(e.check(&r, true, false).is_none(), "standard: first-party allowed");
        assert!(e.check(&r, true, true).is_some(), "aggressive: first-party blocked");
    }

    /// The resources built by tools/build-resources.mjs load, and YouTube's uBO scriptlet
    /// rules turn into injected code, and redirects produce a body.
    #[test]
    fn resources_enable_scriptlets_and_redirects() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/resources.json");
        let Ok(text) = fs::read_to_string(path) else { return };
        let res: Vec<Resource> = serde_json::from_str(&text).expect("resources.json parses");
        assert!(res.len() > 100);
        let e = engines(
            "youtube.com##+js(json-prune, playerResponse.adPlacements playerResponse.playerAds adPlacements playerAds)\n\
             ||example.com/ad.js$script,redirect=noopjs\n",
            res,
        );
        let c = e.cosmetic("https://www.youtube.com/watch?v=x");
        assert!(c.injected_script.contains("adPlacements"), "scriptlet injected");
        let r = Request::new("https://example.com/ad.js", "https://other.org/", "script", "get").unwrap();
        let v = e.check(&r, false, false).expect("blocked");
        let (mime, body) = decode_data_url(v.redirect.as_deref().expect("redirect body")).unwrap();
        assert!(mime.contains("javascript"));
        assert!(body.len() < 200);
    }

    #[test]
    fn query_filtering() {
        assert_eq!(strip_tracking("https://a.com/p?fbclid=1&x=2#h").as_deref(), Some("https://a.com/p?x=2#h"));
        assert_eq!(strip_tracking("https://a.com/p?gclid=1").as_deref(), Some("https://a.com/p"));
        assert_eq!(strip_tracking("https://a.com/p?x=2"), None);
    }

    #[test]
    fn hosts_and_sites() {
        assert_eq!(host_of("https://User@WWW.Example.com:8080/a?b"), "www.example.com");
        assert_eq!(host_of("http://brs.newtab/"), "brs.newtab");
        assert_eq!(site_of("a.b.example.com"), "example.com");
        assert_eq!(site_of("www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(site_of("www.google.com.sa"), "google.com.sa");
    }
}

