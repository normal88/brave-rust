//! Shields: filter lists + Brave's adblock-rust engine.

use crate::store::data_dir;
use adblock::Engine;
use adblock::lists::{FilterSet, ParseOptions};
use serde::Serialize;
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// (id, title, url) — Brave's defaults are built on EasyList/EasyPrivacy/uBO lists.
pub const LISTS: &[(&str, &str, &str)] = &[
    ("easylist", "EasyList", "https://easylist.to/easylist/easylist.txt"),
    ("easyprivacy", "EasyPrivacy", "https://easylist.to/easylist/easyprivacy.txt"),
    ("ublock-filters", "uBlock Origin filters", "https://ublockorigin.github.io/uAssets/filters/filters.txt"),
    ("ublock-privacy", "uBlock Origin privacy", "https://ublockorigin.github.io/uAssets/filters/privacy.txt"),
    ("liste-ar", "Liste AR (العربية)", "https://easylist-downloads.adblockplus.org/Liste_AR.txt"),
];

const MAX_AGE: Duration = Duration::from_secs(4 * 24 * 3600);

/// Always-on rules so blocking works before any list is downloaded.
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
    let mut resp = ureq::get(url)
        .header("User-Agent", "BraveRust-FilterUpdater/0.2")
        .call()?;
    Ok(resp.body_mut().with_config().limit(64 * 1024 * 1024).read_to_string()?)
}

#[derive(Serialize, Clone, Debug)]
pub struct ListInfo {
    pub name: String,
    pub title: String,
    pub url: String,
    pub updated: i64,
    pub rules: usize,
}

pub struct LoadedEngine {
    pub engine: Engine,
    pub lists: Vec<ListInfo>,
    pub rules: usize,
}

fn count_rules(t: &str) -> usize {
    t.lines()
        .filter(|l| {
            let l = l.trim();
            !l.is_empty() && !l.starts_with('!') && !l.starts_with('[')
        })
        .count()
}

/// Loads cached lists (downloading missing/stale ones, or all with `force`) plus the
/// user's custom filters, and builds the engine. Runs on a worker thread.
pub fn load_engine(force_refresh: bool, custom: String) -> LoadedEngine {
    let dir = data_dir().join("lists");
    let _ = fs::create_dir_all(&dir);

    let mut set = FilterSet::new(false);
    let mut lists = Vec::new();
    let mut rules = 0;

    for (name, title, url) in LISTS {
        let path = dir.join(format!("{name}.txt"));
        let modified = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let stale = modified
            .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > MAX_AGE)
            .unwrap_or(true);

        let text = if stale || force_refresh {
            match download(url) {
                Ok(t) if t.len() > 1000 => {
                    let _ = fs::write(&path, &t);
                    Some(t)
                }
                _ => fs::read_to_string(&path).ok(),
            }
        } else {
            fs::read_to_string(&path).ok()
        };

        let updated = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let n = text.as_deref().map(count_rules).unwrap_or(0);
        rules += n;
        if let Some(t) = text {
            set.add_filter_list(t, ParseOptions::default());
        }
        lists.push(ListInfo { name: name.to_string(), title: title.to_string(), url: url.to_string(), updated, rules: n });
    }

    set.add_filter_list(BUILTIN.to_string(), ParseOptions::default());
    if !custom.trim().is_empty() {
        rules += count_rules(&custom);
        set.add_filter_list(custom, ParseOptions::default());
    }

    LoadedEngine { engine: Engine::new_with_filter_set(set), lists, rules }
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
    use adblock::request::Request;

    #[test]
    fn builtin_rules_block_trackers() {
        let mut set = FilterSet::new(false);
        set.add_filter_list(BUILTIN.to_string(), ParseOptions::default());
        let engine = Engine::new_with_filter_set(set);
        let ad = Request::new(
            "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
            "https://news.example.com/",
            "script",
            "get",
        )
        .unwrap();
        assert!(engine.check_network_request(&ad).should_block());
        let ok = Request::new("https://news.example.com/app.js", "https://news.example.com/", "script", "get").unwrap();
        assert!(!engine.check_network_request(&ok).should_block());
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
