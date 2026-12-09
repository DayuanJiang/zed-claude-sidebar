//! State behind the right pane of the remote projects modal: the connection a
//! server is listed through, the on-disk cache of folder listings, and small
//! helpers for remote path strings and relative times.

use crate::remote_connections::RemoteConnectionPrompt;
use anyhow::Context as _;
use chrono::{DateTime, Datelike, Local, Utc};
use gpui::{Entity, Task};
use project::Project;
use remote::RemoteClient;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

const CACHE_FILE: &str = "remote_projects_cache.json";

/// Folder listings seen on each server, so the pane can show something before
/// a connection exists. Keyed by the server's connection string.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct ListingCache {
    pub servers: HashMap<String, ServerCache>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct ServerCache {
    pub home: Option<String>,
    pub dirs: HashMap<String, CachedDir>,
    /// The host asked for a password or similar last time, so the modal does
    /// not connect to it on its own.
    #[serde(default)]
    pub needs_prompt: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedDir {
    pub folders: Vec<String>,
    pub listed_at: u64,
}

impl ListingCache {
    pub fn load() -> Self {
        // Tests share one data directory, so they keep the cache in memory.
        if cfg!(test) {
            return Self::default();
        }
        let path = paths::data_dir().join(CACHE_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                log::warn!("ignoring unreadable {}: {error}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        if cfg!(test) {
            return Ok(());
        }
        let path = paths::data_dir().join(CACHE_FILE);
        let json = serde_json::to_vec_pretty(self)?;
        std::fs::write(&path, json).with_context(|| format!("writing {}", path.display()))
    }

    pub fn server(&self, key: &str) -> Option<&ServerCache> {
        self.servers.get(key)
    }

    pub fn server_mut(&mut self, key: &str) -> &mut ServerCache {
        self.servers.entry(key.to_string()).or_default()
    }
}

pub(super) enum ConnectionStatus {
    NotConnected,
    Connecting {
        prompt: Entity<RemoteConnectionPrompt>,
        _task: Task<()>,
    },
    Connected {
        client: Entity<RemoteClient>,
        project: Entity<Project>,
    },
    Failed(String),
}

/// Per-server browsing state while the modal is open.
pub(super) struct ServerBrowser {
    pub status: ConnectionStatus,
    /// Directory shown instead of the root after the user entered a folder.
    pub current_dir: Option<String>,
    pub listing_task: Option<Task<()>>,
    pub listing_error: Option<String>,
    pub auto_connect_tried: bool,
}

impl ServerBrowser {
    pub fn new() -> Self {
        Self {
            status: ConnectionStatus::NotConnected,
            current_dir: None,
            listing_task: None,
            listing_error: None,
            auto_connect_tried: false,
        }
    }

    pub fn project(&self) -> Option<&Entity<Project>> {
        match &self.status {
            ConnectionStatus::Connected { project, .. } => Some(project),
            _ => None,
        }
    }

    pub fn client(&self) -> Option<&Entity<RemoteClient>> {
        match &self.status {
            ConnectionStatus::Connected { client, .. } => Some(client),
            _ => None,
        }
    }
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub(super) fn separator(path: &str) -> char {
    if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    }
}

/// Removes `.` components, doubled and trailing separators. The old folder
/// picker saved paths like `/home/me/project/./`, which made the same folder
/// show up twice.
pub(super) fn normalize_path(path: &str) -> String {
    let sep = separator(path);
    // UNC paths keep their two leading separators.
    if let Some(rest) = path.strip_prefix("\\\\")
        && !rest.starts_with('\\')
    {
        return format!("\\\\{}", normalize_path(rest));
    }
    let is_absolute = path.starts_with(sep);
    let parts: Vec<&str> = path
        .split(sep)
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() {
        return if is_absolute {
            sep.to_string()
        } else {
            path.to_string()
        };
    }
    // Windows drive roots like `C:` keep their trailing separator.
    if parts.len() == 1 && parts[0].ends_with(':') {
        return format!("{}{}", parts[0], sep);
    }
    let joined = parts.join(&sep.to_string());
    if is_absolute {
        format!("{sep}{joined}")
    } else {
        joined
    }
}

pub(super) fn file_name(path: &str) -> &str {
    let sep = separator(path);
    path.trim_end_matches(sep)
        .rsplit(sep)
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

pub(super) fn parent(path: &str) -> Option<String> {
    let sep = separator(path);
    let trimmed = path.trim_end_matches(sep);
    let index = trimmed.rfind(sep)?;
    if index == 0 {
        return Some(sep.to_string());
    }
    let parent = &trimmed[..index];
    if parent.ends_with(':') {
        return Some(format!("{parent}{sep}"));
    }
    Some(parent.to_string())
}

pub(super) fn join(dir: &str, name: &str) -> String {
    let sep = separator(dir);
    if dir.ends_with(sep) {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

pub(super) fn is_under(root: &str, path: &str) -> bool {
    let sep = separator(root);
    let root = root.trim_end_matches(sep);
    path.len() > root.len() + 1
        && path.starts_with(root)
        && path[root.len()..].starts_with(sep)
}

pub(super) fn relative_to<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    if !is_under(root, path) {
        return None;
    }
    let sep = separator(root);
    Some(path[root.trim_end_matches(sep).len() + 1..].trim_end_matches(sep))
}

/// Shows `/home/me/x` as `~/x` once the home directory is known.
pub(super) fn display_with_home(path: &str, home: Option<&str>) -> String {
    match home {
        Some(home) if path == home => "~".to_string(),
        Some(home) if is_under(home, path) => {
            format!("~{}{}", separator(path), relative_to(home, path).unwrap_or(""))
        }
        _ => path.to_string(),
    }
}

/// The clickable parts of the path bar: a label and the folder it opens,
/// starting at `~` inside the home directory and at the filesystem root
/// elsewhere.
pub(super) fn segments(dir: &str, home: Option<&str>) -> Vec<(String, String)> {
    let sep = separator(dir);
    if let Some(home) = home
        && (dir == home || is_under(home, dir))
    {
        let mut path = home.to_string();
        let mut segments = vec![("~".to_string(), path.clone())];
        for part in relative_to(home, dir).unwrap_or("").split(sep) {
            if part.is_empty() {
                continue;
            }
            path = join(&path, part);
            segments.push((part.to_string(), path.clone()));
        }
        return segments;
    }
    let mut segments: Vec<(String, String)> = Vec::new();
    if dir.starts_with(sep) {
        segments.push((sep.to_string(), sep.to_string()));
    }
    for part in dir.split(sep).filter(|part| !part.is_empty()) {
        let path = match segments.last() {
            Some((_, parent)) => join(parent, part),
            // A Windows drive: `C:` opens `C:\`.
            None => format!("{part}{sep}"),
        };
        segments.push((part.to_string(), path));
    }
    segments
}

/// Turns the saved root setting (`~`, `~/Dev`, or an absolute path) into an
/// absolute path. `None` until the home directory is known for a `~` root.
pub(super) fn resolve_root(setting: Option<&str>, home: Option<&str>) -> Option<String> {
    let setting = setting.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("~");
    if setting == "~" {
        return home.map(normalize_path);
    }
    if let Some(rest) = setting
        .strip_prefix("~/")
        .or_else(|| setting.strip_prefix("~\\"))
    {
        return home.map(|home| normalize_path(&join(home, rest)));
    }
    Some(normalize_path(setting))
}

pub(super) fn relative_time(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let elapsed = now.signed_duration_since(then);
    let minutes = elapsed.num_minutes();
    if minutes < 1 {
        return "just now".to_string();
    }
    if minutes < 60 {
        return format!("{minutes} min ago");
    }
    let hours = elapsed.num_hours();
    if hours < 24 {
        return format!("{hours} h ago");
    }
    let days = elapsed.num_days();
    if days == 1 {
        return "yesterday".to_string();
    }
    if days < 7 {
        return format!("{days} days ago");
    }
    let local = then.with_timezone(&Local);
    if local.year() == now.with_timezone(&Local).year() {
        local.format("%b %-d").to_string()
    } else {
        local.format("%b %-d, %Y").to_string()
    }
}

pub(super) fn listed_ago(listed_at: u64) -> String {
    let then = DateTime::<Utc>::from_timestamp(listed_at as i64, 0).unwrap_or_default();
    let text = relative_time(then, Utc::now());
    if text == "just now" {
        "listed just now".to_string()
    } else {
        format!("listed {text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dot_components_and_trailing_separators() {
        assert_eq!(normalize_path("/home/me/p/./"), "/home/me/p");
        assert_eq!(normalize_path("/home/me/p/."), "/home/me/p");
        assert_eq!(normalize_path("/home//me/"), "/home/me");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("C:\\Users\\me\\"), "C:\\Users\\me");
        assert_eq!(normalize_path("C:\\"), "C:\\");
        assert_eq!(normalize_path("\\\\server\\share\\x\\"), "\\\\server\\share\\x");
    }

    #[test]
    fn splits_paths() {
        assert_eq!(file_name("/home/me/Dev"), "Dev");
        assert_eq!(parent("/home/me/Dev"), Some("/home/me".to_string()));
        assert_eq!(parent("/home"), Some("/".to_string()));
        assert_eq!(parent("/"), None);
        assert_eq!(join("/home/me", "Dev"), "/home/me/Dev");
        assert_eq!(join("C:\\Users", "me"), "C:\\Users\\me");
        assert_eq!(parent("C:\\Users"), Some("C:\\".to_string()));
    }

    #[test]
    fn relates_paths_to_a_root() {
        assert!(is_under("/home/me/Dev", "/home/me/Dev/python/x"));
        assert!(!is_under("/home/me/Dev", "/home/me/Dev"));
        assert!(!is_under("/home/me/Dev", "/home/me/Development"));
        assert_eq!(
            relative_to("/home/me/Dev", "/home/me/Dev/python/x"),
            Some("python/x")
        );
        assert_eq!(display_with_home("/home/me/Dev", Some("/home/me")), "~/Dev");
        assert_eq!(display_with_home("/home/me", Some("/home/me")), "~");
        assert_eq!(display_with_home("/data/x", Some("/home/me")), "/data/x");
    }

    #[test]
    fn splits_paths_into_segments() {
        assert_eq!(
            segments("/home/me/Dev/python", Some("/home/me")),
            vec![
                ("~".to_string(), "/home/me".to_string()),
                ("Dev".to_string(), "/home/me/Dev".to_string()),
                ("python".to_string(), "/home/me/Dev/python".to_string()),
            ]
        );
        assert_eq!(
            segments("/home", Some("/home/me")),
            vec![
                ("/".to_string(), "/".to_string()),
                ("home".to_string(), "/home".to_string()),
            ]
        );
        assert_eq!(segments("/", None), vec![("/".to_string(), "/".to_string())]);
        assert_eq!(
            segments("C:\\Users\\me\\Dev", Some("C:\\Users\\me")),
            vec![
                ("~".to_string(), "C:\\Users\\me".to_string()),
                ("Dev".to_string(), "C:\\Users\\me\\Dev".to_string()),
            ]
        );
        assert_eq!(
            segments("C:\\Users", None),
            vec![
                ("C:".to_string(), "C:\\".to_string()),
                ("Users".to_string(), "C:\\Users".to_string()),
            ]
        );
    }

    #[test]
    fn resolves_root_settings() {
        assert_eq!(resolve_root(None, None), None);
        assert_eq!(resolve_root(None, Some("/home/me")), Some("/home/me".into()));
        assert_eq!(
            resolve_root(Some("~/Dev/"), Some("/home/me")),
            Some("/home/me/Dev".into())
        );
        assert_eq!(resolve_root(Some("~/Dev"), None), None);
        assert_eq!(
            resolve_root(Some("~\\Dev"), Some("C:\\Users\\me")),
            Some("C:\\Users\\me\\Dev".into())
        );
        assert_eq!(resolve_root(Some("/data/work"), None), Some("/data/work".into()));
    }

    #[test]
    fn formats_relative_times() {
        let now = Utc::now();
        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(
            relative_time(now - chrono::Duration::minutes(5), now),
            "5 min ago"
        );
        assert_eq!(relative_time(now - chrono::Duration::hours(3), now), "3 h ago");
        assert_eq!(relative_time(now - chrono::Duration::days(1), now), "yesterday");
        assert_eq!(relative_time(now - chrono::Duration::days(3), now), "3 days ago");
    }
}
