//! `[cloud]` StateZero Cloud settings.
//!
//! The folder at [`CloudConfig::root`] (default `C:\StateZero` on Windows) is
//! the local folder a StateZero Cloud (Nextcloud) desktop client keeps in
//! sync. StateZero Files only *presents* that state: items under the root get
//! outlined sync-status icons, and the context menu gains cloud actions that
//! resolve the matching web URL on the Nextcloud server
//! ([`CloudConfig::web_base`]). The default host is the StateZero-branded
//! Nextcloud at `cloud.statezero.co`; everything is configurable.
//!
//! `username`/`app_password` are an optional Nextcloud app password used to
//! ask the server (WebDAV) for a file's numeric id, which its file-list URL
//! needs. They live in `config.toml` like every other setting; the password
//! is stored as plain text, exactly as the user wrote it there.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default StateZero Cloud web host (Nextcloud).
pub const DEFAULT_WEB_BASE: &str = "https://cloud.statezero.co";

/// The folder treated as the cloud root when the user has not chosen one.
pub fn default_root() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\StateZero")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join("StateZero")
    } else {
        PathBuf::from("StateZero")
    }
}

/// `[cloud]`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudConfig {
    /// Local folder the cloud client syncs; everything under it is "cloud".
    pub root: PathBuf,
    /// Nextcloud base URL, without a trailing slash.
    pub web_base: String,
    /// Nextcloud user name for the optional WebDAV id lookup.
    pub username: String,
    /// Nextcloud app password for the lookup (empty disables it).
    pub app_password: String,
    /// Manual sync-icon colors per cloud path (display string -> `#RRGGBB`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub icon_colors: BTreeMap<String, String>,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            root: default_root(),
            web_base: DEFAULT_WEB_BASE.to_owned(),
            username: String::new(),
            app_password: String::new(),
            icon_colors: BTreeMap::new(),
        }
    }
}

impl CloudConfig {
    /// Whether `path` is the cloud root or lives under it.
    pub fn is_cloud_path(&self, path: &Path) -> bool {
        self.relative_path(path).is_some()
    }

    /// `path` relative to the cloud root (empty for the root itself), when it
    /// is a cloud path. Comparison is component-wise and, on Windows,
    /// case-insensitive, because listings carry the spelling the user
    /// navigated with while the configured root may differ in case.
    pub fn relative_path(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(relative) = path.strip_prefix(&self.root) {
            return Some(relative.to_path_buf());
        }
        let mut root_components = self.root.components().peekable();
        let mut relative = PathBuf::new();
        for component in path.components() {
            match root_components.peek() {
                Some(&expected) if components_match(expected, component) => {
                    root_components.next();
                }
                _ => relative.push(component.as_os_str()),
            }
        }
        root_components.next().is_none().then_some(relative)
    }

    /// The manually chosen sync-icon color for `path`, when one is set.
    pub fn icon_color_for(&self, path: &Path) -> Option<&str> {
        self.icon_colors.get(&color_key(path)).map(String::as_str)
    }

    /// Set (or, with `None`, clear) the manual sync-icon color for `path`.
    /// Only `#RRGGBB` values are stored; returns whether anything changed.
    pub fn set_icon_color(&mut self, path: &Path, color: Option<&str>) -> bool {
        let key = color_key(path);
        match super::sidebar::normalize_hex_color(color) {
            Some(hex) => self.icon_colors.insert(key, hex.clone()).as_deref() != Some(&hex),
            None => self.icon_colors.remove(&key).is_some(),
        }
    }
}

fn color_key(path: &Path) -> String {
    path.display().to_string()
}

fn components_match(a: Component<'_>, b: Component<'_>) -> bool {
    if cfg!(windows) {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_point_at_statezero() {
        let config = CloudConfig::default();
        assert_eq!(config.web_base, DEFAULT_WEB_BASE);
        if cfg!(windows) {
            assert_eq!(config.root, PathBuf::from(r"C:\StateZero"));
        }
        assert!(config.username.is_empty() && config.app_password.is_empty());
        assert!(config.icon_colors.is_empty());
    }

    #[test]
    fn cloud_paths_are_the_root_and_everything_below() {
        let config = CloudConfig {
            root: PathBuf::from(r"C:\StateZero"),
            ..CloudConfig::default()
        };
        let file = Path::new(r"C:\StateZero\StateZero\Code\logo.png");
        assert!(config.is_cloud_path(file));
        assert_eq!(
            config.relative_path(file),
            Some(PathBuf::from(r"StateZero\Code\logo.png"))
        );
        assert_eq!(
            config.relative_path(Path::new(r"C:\StateZero")),
            Some(PathBuf::new())
        );
        assert!(!config.is_cloud_path(Path::new(r"C:\Other\logo.png")));
        assert!(!config.is_cloud_path(Path::new(r"C:\StateZeroBackup\logo.png")));
        assert!(!config.is_cloud_path(Path::new("relative/logo.png")));
    }

    #[test]
    fn icon_colors_round_trip_and_validate() {
        let mut config = CloudConfig::default();
        let path = Path::new(r"C:\StateZero\a.txt");
        assert!(config.icon_color_for(path).is_none());
        assert!(config.set_icon_color(path, Some("#f43f5e")));
        assert_eq!(config.icon_color_for(path), Some("#F43F5E"));
        assert!(!config.set_icon_color(path, Some("#F43F5E")));
        // Invalid colors are not stored (and report no change for a clear).
        assert!(!config.set_icon_color(Path::new(r"C:\StateZero\b.txt"), Some("red")));
        assert!(
            config
                .icon_color_for(Path::new(r"C:\StateZero\b.txt"))
                .is_none()
        );
        assert!(config.set_icon_color(path, None));
        assert!(config.icon_color_for(path).is_none());
        assert!(!config.set_icon_color(path, None));
    }
}
