//! Small local preferences for the window (UI scale, listing-cache opt-in), kept beside the
//! core config but owned by the UI crate. Plain TOML; nothing secret lives here.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Layout scale multiplier (1.0 = design size). `None` means "use the display default".
    /// Applied as the root font-size so the whole rem-based design scales; HiDPI crispness is
    /// handled separately by the renderer.
    pub scale: Option<f32>,
    /// Whether drive listings may be persisted (encrypted) for instant navigation and for the
    /// cache-served answer when the drive refuses to talk.
    ///
    /// **On by default**, the same way the window's other durable behaviour is: the cache's whole
    /// point is answering during a lockout, and a feature that starts working only after the user
    /// finds a checkbox in a rail does not answer anything. The toggle still turns it off, and off
    /// means the encrypted file is removed — the keyring gate still means no keyring, no disk copy.
    #[serde(default = "cache_listings_default")]
    pub cache_listings: bool,
    /// Optional default local folder for downloads (`None` falls back to account config or
    /// `~/Downloads`).
    pub download_dir: Option<String>,
    /// Optional parallel file concurrency override (`None` uses the automatic tier default:
    /// 4 free / 24 premium).
    pub concurrency: Option<usize>,
    /// Optional per-file byte spans override (`None` uses core's `DEFAULT_SPANS`).
    pub spans: Option<usize>,
    /// Persist sanitized HTTP wire traffic and UI invocation arguments to
    /// `<state_dir>/wire-dump.jsonl` for debugging API drift and deep links.
    pub wire_dump: bool,
    /// Opt-in: when a `terabox://transfer/` deep link is redeemed under a secondary profile, hand
    /// off shared folder downloads (`download_share_items`) to the active profile (e.g. for
    /// premium download speed).
    pub invoker_handover: bool,
    /// Saved Drive view layout: `"list"` or `"grid"`.
    #[serde(default = "drive_view_mode_default")]
    pub drive_view_mode: String,
    /// Saved Drive grid tile size in pixels (clamped `96..=320`).
    #[serde(default = "drive_tile_size_default")]
    pub drive_tile_size: u32,
    /// Saved Drive sort column: `"name"`, `"size"`, or `"modified"`.
    #[serde(default = "drive_sort_key_default")]
    pub drive_sort_key: String,
    /// Saved Drive sort direction (`true` = descending).
    #[serde(default)]
    pub drive_sort_desc: bool,
    /// Saved Drive natural-sort toggle for names (`file2` before `file10`).
    #[serde(default = "drive_natural_sort_default")]
    pub drive_natural_sort: bool,
    /// Last visited Drive folder per account profile name.
    #[serde(default)]
    pub last_drive_path: BTreeMap<String, String>,
    /// Keep zoom level and pan offset when stepping Prev/Next in the Preview lightbox.
    #[serde(default = "preview_retain_view_default")]
    pub preview_retain_view: bool,
    /// Expand the Preview lightbox to fill the application window.
    #[serde(default)]
    pub preview_expanded: bool,
    /// Download full-resolution images to a temp folder for Drive previews.
    #[serde(default)]
    pub preview_full_res: bool,
    /// Show detailed EXIF fields (serial numbers, processing software, author, etc.) in previews.
    #[serde(default)]
    pub preview_exif_detailed: bool,
    /// Show the filmstrip thumbnail bar along the bottom of the Preview lightbox.
    #[serde(default = "preview_filmstrip_default")]
    pub preview_filmstrip: bool,
}

fn cache_listings_default() -> bool {
    true
}

fn preview_retain_view_default() -> bool {
    true
}

fn preview_filmstrip_default() -> bool {
    true
}

fn drive_view_mode_default() -> String {
    "list".to_string()
}

fn drive_tile_size_default() -> u32 {
    160
}

fn drive_sort_key_default() -> String {
    "name".to_string()
}

fn drive_natural_sort_default() -> bool {
    true
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            scale: None,
            cache_listings: cache_listings_default(),
            download_dir: None,
            concurrency: None,
            spans: None,
            wire_dump: false,
            invoker_handover: false,
            drive_view_mode: drive_view_mode_default(),
            drive_tile_size: drive_tile_size_default(),
            drive_sort_key: drive_sort_key_default(),
            drive_sort_desc: false,
            drive_natural_sort: drive_natural_sort_default(),
            last_drive_path: BTreeMap::new(),
            preview_retain_view: preview_retain_view_default(),
            preview_expanded: false,
            preview_full_res: false,
            preview_exif_detailed: false,
            preview_filmstrip: preview_filmstrip_default(),
        }
    }
}

impl Prefs {
    /// Return the saved Drive path for `profile`, falling back to `"/"`.
    pub fn last_drive_path_for(&self, profile: &str) -> String {
        self.last_drive_path
            .get(profile)
            .filter(|p| p.starts_with('/'))
            .cloned()
            .unwrap_or_else(|| "/".to_string())
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_path(p: Option<PathBuf>) {
    TEST_PATH.with(|cell| *cell.borrow_mut() = p);
}

pub fn path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(p) = TEST_PATH.with(|cell| cell.borrow().clone()) {
        return Some(p);
    }
    dirs::config_dir().map(|d| d.join("terabox").join("ui.toml"))
}

/// Default path for persistent UI wire dumps (`<state_dir>/wire-dump.jsonl`).
pub fn default_wire_dump_path() -> Option<PathBuf> {
    terabox_core::config::Paths::resolve()
        .ok()
        .map(|p| p.state_dir.join("wire-dump.jsonl"))
}

/// Append a JSONL record of the raw argv `terabox-ui` was invoked or handed off with.
pub fn append_ui_args_dump(path: &std::path::Path, source: &str, args: &[String]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let record = serde_json::json!({
        "ts": format!("{ts:.3}"),
        "kind": "ui_args",
        "source": source,
        "args": args,
    });
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = writeln!(file, "{record}");
    }
}

pub fn load() -> Prefs {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(prefs: &Prefs) {
    if let Some(p) = path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = toml::to_string(prefs) {
            let _ = std::fs::write(p, s);
        }
    }
}

/// A comfortable default layout scale for the display: a touch larger on HiDPI panels so the
/// window is not dwarfed, unity elsewhere. The user can override it in Settings.
pub fn default_scale(hidpi: f32) -> f32 {
    if hidpi >= 1.25 { 1.25 } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_roundtrip_and_missing_fields_default_cleanly() {
        let legacy: Prefs = toml::from_str("cache_listings = false\n").expect("parse legacy");
        assert!(!legacy.cache_listings);
        assert_eq!(legacy.scale, None);
        assert_eq!(legacy.download_dir, None);
        assert_eq!(legacy.concurrency, None);
        assert_eq!(legacy.spans, None);
        assert!(!legacy.wire_dump);
        assert!(!legacy.invoker_handover);
        assert_eq!(legacy.drive_view_mode, "list");
        assert_eq!(legacy.drive_tile_size, 160);
        assert_eq!(legacy.drive_sort_key, "name");
        assert!(!legacy.drive_sort_desc);
        assert!(legacy.drive_natural_sort);
        assert!(legacy.last_drive_path.is_empty());
        assert_eq!(legacy.last_drive_path_for("default"), "/");
        assert!(legacy.preview_retain_view);
        assert!(!legacy.preview_expanded);
        assert!(!legacy.preview_full_res);
        assert!(!legacy.preview_exif_detailed);
        assert!(legacy.preview_filmstrip);

        let mut last_drive_path = BTreeMap::new();
        last_drive_path.insert("default".to_string(), "/Photos/2026".to_string());
        last_drive_path.insert("work".to_string(), "relative-invalid".to_string());

        let full = Prefs {
            scale: Some(1.2),
            cache_listings: true,
            download_dir: Some("/tmp/dl".to_string()),
            concurrency: Some(16),
            spans: Some(4),
            wire_dump: true,
            invoker_handover: true,
            drive_view_mode: "grid".to_string(),
            drive_tile_size: 224,
            drive_sort_key: "modified".to_string(),
            drive_sort_desc: true,
            drive_natural_sort: false,
            last_drive_path,
            preview_retain_view: false,
            preview_expanded: true,
            preview_full_res: true,
            preview_exif_detailed: true,
            preview_filmstrip: false,
        };
        let encoded = toml::to_string(&full).expect("encode");
        let decoded: Prefs = toml::from_str(&encoded).expect("decode");
        assert_eq!(decoded, full);
        assert_eq!(decoded.last_drive_path_for("default"), "/Photos/2026");
        assert_eq!(decoded.last_drive_path_for("work"), "/");
        assert_eq!(decoded.last_drive_path_for("missing"), "/");
    }
}
