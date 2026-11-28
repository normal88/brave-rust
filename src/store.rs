//! Persistent browser data: settings, per-site Shields, stats, history,
//! bookmarks, downloads and the last session. Stored as JSON in %LOCALAPPDATA%\BraveRust.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    // BRAVERUST_DATA overrides the profile folder (handy for testing a second instance).
    let dir = std::env::var_os("BRAVERUST_DATA").map(PathBuf::from).unwrap_or_else(|| base.join("BraveRust"));
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn load<T: DeserializeOwned + Default>(name: &str) -> T {
    fs::read_to_string(data_dir().join(name))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save<T: Serialize>(name: &str, value: &T) {
    let path = data_dir().join(name);
    let tmp = path.with_extension("tmp");
    if let Ok(s) = serde_json::to_string(value) {
        if fs::write(&tmp, s).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

// ---------------------------------------------------------------- settings

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub language: String,
    pub theme: String,
    pub show_home_button: bool,
    pub bookmarks_bar: String,
    pub wide_address_bar: bool,
    pub tab_hover_cards: bool,
    pub search_engine: String,
    pub search_suggestions: bool,
    pub startup: String,
    pub homepage: String,
    pub close_window_with_last_tab: bool,
    pub shields: ShieldsDefaults,
    pub downloads: DownloadSettings,
    pub ntp: NtpSettings,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct ShieldsDefaults {
    pub ads: String,
    pub https: String,
    pub fingerprinting: String,
    pub scripts: bool,
    pub cookies: String,
    pub show_count: bool,
    pub gpc: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct DownloadSettings {
    pub dir: String,
    pub ask: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct NtpSettings {
    pub background: String,
    pub show_stats: bool,
    pub show_clock: bool,
    pub show_top_sites: bool,
    pub show_search: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            language: "ar".into(),
            theme: "system".into(),
            show_home_button: false,
            bookmarks_bar: "ntp".into(),
            wide_address_bar: false,
            tab_hover_cards: true,
            search_engine: "brave".into(),
            search_suggestions: true,
            startup: "ntp".into(),
            homepage: String::new(),
            close_window_with_last_tab: true,
            shields: ShieldsDefaults::default(),
            downloads: DownloadSettings::default(),
            ntp: NtpSettings::default(),
        }
    }
}

impl Default for ShieldsDefaults {
    fn default() -> Self {
        ShieldsDefaults {
            ads: "standard".into(),
            https: "standard".into(),
            fingerprinting: "standard".into(),
            scripts: false,
            cookies: "cross-site".into(),
            show_count: true,
            gpc: true,
        }
    }
}

impl Default for DownloadSettings {
    fn default() -> Self {
        let dir = std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Downloads"))
            .unwrap_or_else(std::env::temp_dir);
        DownloadSettings { dir: dir.to_string_lossy().into_owned(), ask: false }
    }
}

impl Default for NtpSettings {
    fn default() -> Self {
        NtpSettings {
            background: "brave-1".into(),
            show_stats: true,
            show_clock: true,
            show_top_sites: true,
            show_search: true,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        load("settings.json")
    }
    pub fn save(&self) {
        save("settings.json", self);
    }

    /// Sets a dotted path ("shields.ads") from a JSON value; returns false if invalid.
    pub fn set_path(&mut self, path: &str, value: Value) -> bool {
        let Ok(mut root) = serde_json::to_value(&*self) else { return false };
        if path.is_empty() || path.contains('/') {
            return false;
        }
        let pointer = format!("/{}", path.replace('.', "/"));
        let Some(slot) = root.pointer_mut(&pointer) else { return false };
        // keep the same JSON type as the existing value
        let same = matches!(
            (&*slot, &value),
            (Value::Bool(_), Value::Bool(_)) | (Value::String(_), Value::String(_)) | (Value::Number(_), Value::Number(_))
        );
        if !same {
            return false;
        }
        *slot = value;
        match serde_json::from_value::<Settings>(root) {
            Ok(s) => {
                *self = s;
                true
            }
            Err(_) => false,
        }
    }

    pub fn search_url(&self, query: &str) -> String {
        let base = match self.search_engine.as_str() {
            "google" => "https://www.google.com/search?q=",
            "duckduckgo" => "https://duckduckgo.com/?q=",
            "bing" => "https://www.bing.com/search?q=",
            "startpage" => "https://www.startpage.com/do/search?q=",
            "qwant" => "https://www.qwant.com/?q=",
            "ecosia" => "https://www.ecosia.org/search?q=",
            _ => "https://search.brave.com/search?q=",
        };
        format!("{base}{}", url_encode(query))
    }

    pub fn suggest_url(&self, query: &str) -> String {
        let q = url_encode(query);
        match self.search_engine.as_str() {
            "google" => format!("https://suggestqueries.google.com/complete/search?client=firefox&q={q}"),
            "duckduckgo" => format!("https://duckduckgo.com/ac/?type=list&q={q}"),
            "bing" => format!("https://api.bing.com/osjson.aspx?query={q}"),
            _ => format!("https://search.brave.com/api/suggest?q={q}"),
        }
    }

    pub fn engine_name(&self) -> &'static str {
        match self.search_engine.as_str() {
            "google" => "Google",
            "duckduckgo" => "DuckDuckGo",
            "bing" => "Bing",
            "startpage" => "Startpage",
            "qwant" => "Qwant",
            "ecosia" => "Ecosia",
            _ => "Brave Search",
        }
    }
}

pub fn url_encode(s: &str) -> String {
    let mut q = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => q.push(*b as char),
            b' ' => q.push('+'),
            _ => q.push_str(&format!("%{b:02X}")),
        }
    }
    q
}

// ---------------------------------------------------------------- per-site shields

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct SiteOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shields: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ads: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub https: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprinting: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scripts: Option<bool>,
}

impl SiteOverride {
    pub fn is_empty(&self) -> bool {
        self.shields.is_none()
            && self.ads.is_none()
            && self.https.is_none()
            && self.fingerprinting.is_none()
            && self.scripts.is_none()
    }
}

/// Effective Shields settings for one site.
#[derive(Serialize, Clone, Debug)]
pub struct SiteShields {
    pub shields: bool,
    pub ads: String,
    pub https: String,
    pub fingerprinting: String,
    pub scripts: bool,
}

pub fn load_sites() -> HashMap<String, SiteOverride> {
    load("sites.json")
}
pub fn save_sites(sites: &HashMap<String, SiteOverride>) {
    save("sites.json", sites);
}

pub fn effective(settings: &Settings, sites: &HashMap<String, SiteOverride>, host: &str) -> SiteShields {
    let d = &settings.shields;
    let o = sites.get(host).cloned().unwrap_or_default();
    SiteShields {
        shields: o.shields.unwrap_or(true),
        ads: o.ads.unwrap_or_else(|| d.ads.clone()),
        https: o.https.unwrap_or_else(|| d.https.clone()),
        fingerprinting: o.fingerprinting.unwrap_or_else(|| d.fingerprinting.clone()),
        scripts: o.scripts.unwrap_or(d.scripts),
    }
}

// ---------------------------------------------------------------- stats

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Stats {
    pub blocked: u64,
    pub bandwidth: u64,
    pub removed_top_sites: Vec<String>,
}

impl Stats {
    pub fn load() -> Self {
        load("stats.json")
    }
    pub fn save(&self) {
        save("stats.json", self);
    }
    /// Brave estimates the time saved per blocked request.
    pub fn time_saved_secs(&self) -> u64 {
        self.blocked * 50 / 1000
    }
}

// ---------------------------------------------------------------- history

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryItem {
    pub id: u64,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub favicon: String,
    pub time: i64,
}

#[derive(Serialize, Deserialize, Default)]
pub struct History {
    pub items: Vec<HistoryItem>,
    pub next_id: u64,
}

const HISTORY_CAP: usize = 30_000;

impl History {
    pub fn load() -> Self {
        load("history.json")
    }
    pub fn save(&self) {
        save("history.json", self);
    }

    /// Records a visit. Repeated loads of the same URL within 30 min update the last entry.
    pub fn visit(&mut self, url: &str, title: &str, favicon: &str) {
        let now = now_ms();
        if let Some(last) = self.items.iter_mut().rev().take(20).find(|i| i.url == url) {
            if now - last.time < 30 * 60 * 1000 {
                last.time = now;
                if !title.is_empty() {
                    last.title = title.to_string();
                }
                if !favicon.is_empty() {
                    last.favicon = favicon.to_string();
                }
                return;
            }
        }
        self.next_id += 1;
        self.items.push(HistoryItem {
            id: self.next_id,
            url: url.into(),
            title: title.into(),
            favicon: favicon.into(),
            time: now,
        });
        if self.items.len() > HISTORY_CAP {
            let extra = self.items.len() - HISTORY_CAP;
            self.items.drain(..extra);
        }
    }

    pub fn update_title(&mut self, url: &str, title: &str) {
        if let Some(i) = self.items.iter_mut().rev().take(20).find(|i| i.url == url) {
            i.title = title.into();
        }
    }

    pub fn update_favicon(&mut self, url: &str, favicon: &str) {
        if let Some(i) = self.items.iter_mut().rev().take(20).find(|i| i.url == url) {
            i.favicon = favicon.into();
        }
    }

    pub fn query(&self, q: &str, before: Option<i64>, limit: usize) -> Vec<HistoryItem> {
        let q = q.to_lowercase();
        self.items
            .iter()
            .rev()
            .filter(|i| before.is_none_or(|b| i.time < b))
            .filter(|i| q.is_empty() || i.url.to_lowercase().contains(&q) || i.title.to_lowercase().contains(&q))
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn delete_ids(&mut self, ids: &[u64]) {
        self.items.retain(|i| !ids.contains(&i.id));
    }

    pub fn clear_since(&mut self, since_ms: i64) {
        self.items.retain(|i| i.time < since_ms);
    }

    /// Most visited sites (by origin + path), newest favicon/title.
    pub fn top_sites(&self, removed: &[String], limit: usize) -> Vec<(String, String, String)> {
        let mut score: HashMap<&str, (f64, &HistoryItem)> = HashMap::new();
        let now = now_ms();
        for item in self.items.iter().rev().take(5000) {
            if !item.url.starts_with("http") || item.url.starts_with("http://brs.") {
                continue;
            }
            let age_days = ((now - item.time) as f64 / 86_400_000.0).max(0.0);
            let w = 1.0 / (1.0 + age_days / 7.0);
            let e = score.entry(item.url.as_str()).or_insert((0.0, item));
            e.0 += w;
        }
        let mut v: Vec<_> = score
            .into_iter()
            .filter(|(u, _)| !removed.iter().any(|r| r == u))
            .collect();
        v.sort_by(|a, b| b.1.0.partial_cmp(&a.1.0).unwrap_or(std::cmp::Ordering::Equal));
        v.into_iter()
            .take(limit)
            .map(|(u, (_, i))| (u.to_string(), i.title.clone(), i.favicon.clone()))
            .collect()
    }
}

// ---------------------------------------------------------------- bookmarks

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Bookmark {
    pub id: u64,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub favicon: String,
    pub folder: String,
    pub added: i64,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Bookmarks {
    pub items: Vec<Bookmark>,
    pub next_id: u64,
}

impl Bookmarks {
    pub fn load() -> Self {
        load("bookmarks.json")
    }
    pub fn save(&self) {
        save("bookmarks.json", self);
    }
    pub fn find_url(&self, url: &str) -> Option<&Bookmark> {
        self.items.iter().find(|b| b.url == url)
    }
    pub fn add(&mut self, title: &str, url: &str, favicon: &str, folder: &str) -> Bookmark {
        self.next_id += 1;
        let b = Bookmark {
            id: self.next_id,
            title: title.into(),
            url: url.into(),
            favicon: favicon.into(),
            folder: if folder == "other" { "other".into() } else { "bar".into() },
            added: now_ms(),
        };
        self.items.push(b.clone());
        b
    }
    pub fn remove(&mut self, id: u64) {
        self.items.retain(|b| b.id != id);
    }
    pub fn move_to(&mut self, id: u64, index: usize) {
        let Some(pos) = self.items.iter().position(|b| b.id == id) else { return };
        let item = self.items.remove(pos);
        // index is relative to the item's folder
        let folder_positions: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, b)| b.folder == item.folder)
            .map(|(i, _)| i)
            .collect();
        let at = folder_positions
            .get(index)
            .copied()
            .unwrap_or_else(|| folder_positions.last().map(|i| i + 1).unwrap_or(self.items.len()));
        self.items.insert(at.min(self.items.len()), item);
    }
}

// ---------------------------------------------------------------- downloads

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DownloadItem {
    pub id: u32,
    pub url: String,
    pub file: String,
    pub path: String,
    pub received: i64,
    pub total: i64,
    pub state: String,
    pub started: i64,
    #[serde(default)]
    pub error: String,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Downloads {
    pub items: Vec<DownloadItem>,
    pub next_id: u32,
}

impl Downloads {
    pub fn load() -> Self {
        let mut d: Downloads = load("downloads.json");
        // anything that was running when the browser closed is now interrupted
        for i in d.items.iter_mut() {
            if i.state == "in_progress" || i.state == "paused" {
                i.state = "interrupted".into();
            }
        }
        d
    }
    pub fn save(&self) {
        save("downloads.json", self);
    }
    pub fn get_mut(&mut self, id: u32) -> Option<&mut DownloadItem> {
        self.items.iter_mut().find(|i| i.id == id)
    }
}

// ---------------------------------------------------------------- session

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct WindowSession {
    pub tabs: Vec<String>,
    pub active: usize,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Session {
    pub windows: Vec<WindowSession>,
}

impl Session {
    pub fn load() -> Self {
        load("session.json")
    }
    pub fn save(&self) {
        save("session.json", self);
    }
}

pub fn custom_filters() -> String {
    fs::read_to_string(data_dir().join("custom_filters.txt")).unwrap_or_default()
}

pub fn save_custom_filters(text: &str) {
    let _ = fs::write(data_dir().join("custom_filters.txt"), text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_set_path() {
        let mut s = Settings::default();
        assert!(s.set_path("shields.ads", Value::String("aggressive".into())));
        assert_eq!(s.shields.ads, "aggressive");
        assert!(s.set_path("showHomeButton", Value::Bool(true)));
        assert!(s.show_home_button);
        assert!(!s.set_path("nope", Value::Bool(true)));
        assert!(!s.set_path("showHomeButton", Value::String("x".into())));
    }

    #[test]
    fn bookmarks_move() {
        let mut b = Bookmarks::default();
        let a = b.add("a", "https://a", "", "bar").id;
        b.add("b", "https://b", "", "bar");
        let c = b.add("c", "https://c", "", "bar").id;
        b.move_to(c, 0);
        assert_eq!(b.items[0].id, c);
        b.move_to(a, 5);
        assert_eq!(b.items.last().unwrap().id, a);
    }
}
