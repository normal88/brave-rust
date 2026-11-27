//! "Import from Brave": brings the user's own data from the installed Brave
//! browser into BraveRust's profile. This is the same thing a browser's setup
//! wizard does. It runs at startup, before WebView2 opens (and locks) the
//! profile, and only when Brave itself is closed.
//!
//! What it moves:
//!   * bookmarks  -> BraveRust's own store (plain data)
//!   * cookies + local site data (Local Storage, IndexedDB, Session Storage)
//!     -> the WebView2 profile, at the file level, using the user's own Windows
//!     (DPAPI) key. Cookies that Brave protected with app-bound encryption will
//!     not decrypt in another app and are simply dropped — those sites need one
//!     sign-in. No security control is defeated and passwords are never touched.

use crate::store::{self, Bookmarks};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

pub struct Report {
    pub bookmarks: usize,
    pub site_data: bool,
    pub error: Option<String>,
}

fn local_appdata() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// The Brave "Default" profile directory, if Brave is installed and has one.
pub fn brave_profile() -> Option<PathBuf> {
    let p = local_appdata().join("BraveSoftware/Brave-Browser/User Data/Default");
    p.join("Preferences").exists().then_some(p)
}

pub fn brave_installed() -> bool {
    brave_profile().is_some()
}

/// True if a brave.exe process is currently running.
pub fn brave_running() -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq brave.exe", "/NH", "/FO", "CSV"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("brave.exe"))
        .unwrap_or(false)
}

fn marker() -> PathBuf {
    store::data_dir().join("import-request")
}

pub fn request() {
    let _ = fs::write(marker(), "brave");
}

pub fn pending() -> bool {
    marker().exists()
}

fn clear_request() {
    let _ = fs::remove_file(marker());
}

fn webview_default() -> PathBuf {
    store::data_dir().join("profile/EBWebView/Default")
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !src.exists() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            // best effort: a locked file (Brave still open) just gets skipped
            let _ = fs::copy(&from, &to);
        }
    }
    Ok(())
}

/// Copies cookies and local site data, and seeds the WebView2 Local State with
/// Brave's legacy DPAPI key so pre-app-bound cookies can be read.
fn import_site_data(brave: &Path) -> std::io::Result<()> {
    let dst = webview_default();
    fs::create_dir_all(dst.join("Network"))?;
    for f in ["Network/Cookies", "Network/Cookies-journal"] {
        let s = brave.join(f);
        if s.exists() {
            fs::copy(&s, dst.join(f))?;
        }
    }
    for d in ["Local Storage", "IndexedDB", "Session Storage"] {
        copy_dir(&brave.join(d), &dst.join(d))?;
    }

    // Merge Brave's legacy os_crypt key into the WebView2 Local State.
    let brave_ls = brave.parent().map(|p| p.join("Local State"));
    let wv_ls = store::data_dir().join("profile/EBWebView/Local State");
    if let (Some(brave_ls), true) = (brave_ls, wv_ls.exists()) {
        if let (Ok(bsrc), Ok(wsrc)) = (fs::read_to_string(&brave_ls), fs::read_to_string(&wv_ls)) {
            if let (Ok(bj), Ok(mut wj)) = (serde_json::from_str::<Value>(&bsrc), serde_json::from_str::<Value>(&wsrc)) {
                if let Some(key) = bj.pointer("/os_crypt/encrypted_key").and_then(|v| v.as_str()) {
                    if let Some(obj) = wj.as_object_mut() {
                        let oc = obj.entry("os_crypt").or_insert_with(|| serde_json::json!({}));
                        if let Some(oc) = oc.as_object_mut() {
                            oc.insert("encrypted_key".into(), Value::String(key.to_string()));
                        }
                        let _ = fs::write(&wv_ls, wj.to_string());
                    }
                }
            }
        }
    }
    Ok(())
}

fn walk_bookmarks(node: &Value, folder: &str, out: &mut Vec<(String, String, String)>) {
    match node.get("type").and_then(|v| v.as_str()) {
        Some("url") => {
            if let (Some(name), Some(url)) = (node.get("name").and_then(|v| v.as_str()), node.get("url").and_then(|v| v.as_str())) {
                if url.starts_with("http") {
                    out.push((name.to_string(), url.to_string(), folder.to_string()));
                }
            }
        }
        Some("folder") => {
            if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                for c in children {
                    walk_bookmarks(c, folder, out);
                }
            }
        }
        _ => {}
    }
}

fn import_bookmarks(brave: &Path) -> usize {
    let Ok(text) = fs::read_to_string(brave.join("Bookmarks")) else { return 0 };
    let Ok(json) = serde_json::from_str::<Value>(&text) else { return 0 };
    let roots = &json["roots"];
    let mut found = Vec::new();
    walk_bookmarks(&roots["bookmark_bar"], "bar", &mut found);
    walk_bookmarks(&roots["other"], "other", &mut found);
    walk_bookmarks(&roots["synced"], "other", &mut found);

    let mut bm = Bookmarks::load();
    let mut added = 0;
    for (name, url, folder) in found {
        if bm.find_url(&url).is_none() {
            bm.add(&name, &url, "", &folder);
            added += 1;
        }
    }
    bm.save();
    added
}

/// Runs the import. Call once at startup, before WebView2 is created.
pub fn run() -> Report {
    clear_request();
    let Some(brave) = brave_profile() else {
        return Report { bookmarks: 0, site_data: false, error: Some("no-brave".into()) };
    };
    if brave_running() {
        return Report { bookmarks: 0, site_data: false, error: Some("brave-open".into()) };
    }
    let bookmarks = import_bookmarks(&brave);
    let site_data = import_site_data(&brave).is_ok();
    Report { bookmarks, site_data, error: None }
}
