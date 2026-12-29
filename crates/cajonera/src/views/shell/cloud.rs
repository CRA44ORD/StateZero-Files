//! StateZero Cloud (Nextcloud) presentation layer.
//!
//! The desktop cloud client keeps [`CloudConfig::root`](cajonera_core::config::CloudConfig::root)
//! in sync; this module only *shows* that state in the file views:
//!
//! - an outlined status icon beside (or on) every cloud file and folder — a
//!   circled check when synced, a rotating refresh arc while the watcher
//!   reports the item has just appeared or changed;
//! - a "StateZero Cloud" context-menu submenu (open in browser, copy link,
//!   share, per-item icon color) backed by a WebDAV lookup of the item's
//!   Nextcloud file id, with a plain folder URL as fallback.
//!
//! Sync state is visual only: a folder's first listing is the baseline
//! (everything already synced), later arrivals/changes spin for
//! [`SYNC_SPIN`] and then settle to synced.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use cajonera_core::FileEntry;
use cajonera_core::config::CloudConfig;
use rune::{El, Pixels, SurfaceFit, Tx, el};

use crate::state::AppState;
use crate::theme::Palette;

/// How long a new or changed cloud item shows the syncing arc before it
/// settles to the synced check.
pub const SYNC_SPIN: Duration = Duration::from_secs(2);

/// What the background link job should do with the resolved URL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudJobKind {
    #[default]
    OpenBrowser,
    CopyLink,
}

/// Live sync presentation state for the current window.
#[derive(Clone, Debug, Default)]
pub struct CloudSync {
    /// Folders whose first listing has been baselined.
    baselined: HashSet<PathBuf>,
    /// Last seen fingerprint per cloud path: (size, modified).
    seen: HashMap<PathBuf, (Option<u64>, Option<SystemTime>)>,
    /// Paths currently showing the syncing arc, with when they started.
    syncing: HashMap<PathBuf, Instant>,
}

/// Presentation status of one cloud item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudStatus {
    Synced,
    /// Started syncing at this instant (drives the rotating arc).
    Syncing(Instant),
}

impl CloudSync {
    /// Fold one listing of `folder` into the tracked state. Returns whether
    /// anything started syncing. The first listing of a folder only
    /// baselines it: everything in it is already synced.
    pub fn observe(
        &mut self,
        folder: &Path,
        entries: &[(PathBuf, Option<u64>, Option<SystemTime>)],
        now: Instant,
    ) -> bool {
        if !self.baselined.insert(folder.to_path_buf()) {
            let mut changed = false;
            for (path, fingerprint) in entries.iter().map(|(p, s, m)| (p, (*s, *m))) {
                match self.seen.get(path) {
                    Some(&old) if old == fingerprint => {}
                    _ => {
                        self.seen.insert(path.clone(), fingerprint);
                        self.syncing.insert(path.clone(), now);
                        changed = true;
                    }
                }
            }
            // Items that vanished from this folder stop spinning.
            let present: HashSet<&PathBuf> = entries.iter().map(|(p, _, _)| p).collect();
            self.syncing
                .retain(|path, _| path.parent() != Some(folder) || present.contains(path));
            return changed;
        }
        for (path, size, modified) in entries {
            self.seen.insert(path.clone(), (*size, *modified));
        }
        false
    }

    /// Status of `path` while it spins, `Some(Synced)` for tracked cloud
    /// items at rest, `None` for anything not (yet) tracked.
    pub fn status(&self, path: &Path) -> Option<CloudStatus> {
        if let Some(&started) = self.syncing.get(path) {
            Some(CloudStatus::Syncing(started))
        } else if self.seen.contains_key(path) {
            Some(CloudStatus::Synced)
        } else {
            None
        }
    }

    /// Drop items whose spin has finished; returns whether anything settled.
    pub fn promote(&mut self, now: Instant) -> bool {
        let before = self.syncing.len();
        self.syncing
            .retain(|_, started| now.duration_since(*started) < SYNC_SPIN);
        self.syncing.len() != before
    }

    /// Whether any item is currently spinning (the view redraws while so).
    pub fn any_syncing(&self) -> bool {
        !self.syncing.is_empty()
    }

    /// Whether `path` is spinning right now (for tests and the poll loop).
    #[cfg(test)]
    pub fn is_syncing(&self, path: &Path) -> bool {
        self.syncing.contains_key(path)
    }
}

/// The configured cloud settings, or the defaults before a config loads.
pub fn config_of(s: &AppState) -> CloudConfig {
    s.config
        .as_ref()
        .map_or_else(CloudConfig::default, |file| file.config().cloud.clone())
}

/// Outlined status icon for a cloud entry, `None` outside the cloud root.
/// Color: the per-item manual color when set, else the palette accent for
/// synced and the muted text color while syncing.
pub fn status_icon(
    sync: &CloudSync,
    config: &CloudConfig,
    entry: &FileEntry,
    palette: &Palette,
    size: f32,
) -> Option<El> {
    if !config.is_cloud_path(&entry.path) {
        return None;
    }
    let status = sync.status(&entry.path).unwrap_or(CloudStatus::Synced);
    let (spinning, since) = match status {
        CloudStatus::Synced => (false, None),
        CloudStatus::Syncing(started) => (true, Some(started)),
    };
    let hex = config
        .icon_color_for(&entry.path)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if spinning {
                palette.text_muted.to_hex_rgb()
            } else {
                palette.accent.to_hex_rgb()
            }
        });
    let pixels = badge_pixels(spinning, &hex)?;
    let mut icon = el().size(size, size).pixels_fit(&pixels, SurfaceFit::Fit);
    if let Some(started) = since {
        // One full turn per spin window keeps the arc visibly moving.
        let turns = started.elapsed().as_secs_f32() / SYNC_SPIN.as_secs_f32();
        icon = icon.rotate(turns * std::f32::consts::TAU);
    }
    Some(icon)
}

const SYNCED_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><circle cx=\"12\" cy=\"12\" r=\"9\"/><path d=\"m8.5 12.4 2.4 2.4 4.6-5.1\"/></svg>";
const SYNCING_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M3 12a9 9 0 1 0 9-9 9.8 9.8 0 0 0-6.7 2.7L3 8\"/><path d=\"M3 3v5h5\"/></svg>";

fn badge_pixels(spinning: bool, hex: &str) -> Option<Pixels> {
    static CACHE: OnceLock<Mutex<HashMap<(bool, String), Pixels>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    let key = (spinning, hex.to_owned());
    if let Some(pixels) = cache.lock().ok()?.get(&key) {
        return Some(pixels.clone());
    }
    let template = if spinning { SYNCING_SVG } else { SYNCED_SVG };
    let svg = template.replace("{color}", hex);
    let (width, height, rgba) = cajonera_core::thumb::rasterize_bundled_svg(&svg, 64)?;
    let pixels = Pixels::from_rgba(width, height, rgba);
    cache.lock().ok()?.insert(key, pixels.clone());
    Some(pixels)
}

/// Resolve the Nextcloud web URL for a cloud path. With credentials this asks
/// the server (one WebDAV `PROPFIND`) for the file's numeric id, which the
/// files app needs to open the item directly:
///
/// `{web_base}/index.php/apps/files/files/{id}?dir={dir}&editing=false&openfile=true`
///
/// Without credentials (or when the lookup fails) it falls back to the
/// folder view URL for the item's parent directory. Blocking; call off the
/// UI thread.
pub fn resolve_url(config: &CloudConfig, path: &Path) -> String {
    let base = config.web_base.trim_end_matches('/');
    let relative = config.relative_path(path).unwrap_or_default();
    let dir_relative = relative.parent().map(Path::to_path_buf);
    let dav_relative = relative.clone();
    let dir = server_path(dir_relative.as_deref());
    if let Some(id) = lookup_file_id(config, &dav_relative) {
        format!("{base}/index.php/apps/files/files/{id}?dir={dir}&editing=false&openfile=true")
    } else {
        format!("{base}/index.php/apps/files/files?dir={dir}")
    }
}

/// `/StateZero/Code` style server path for the directory part of a cloud
/// relative path (`/` for the cloud root itself).
fn server_path(relative_dir: Option<&Path>) -> String {
    let relative_dir = relative_dir.unwrap_or_else(|| Path::new(""));
    let mut out = String::from("/");
    let mut first = true;
    for component in relative_dir.components() {
        if !first {
            out.push('/');
        }
        first = false;
        out.push_str(&percent_encode(&component.as_os_str().to_string_lossy()));
    }
    out
}

fn lookup_file_id(config: &CloudConfig, dav_relative: &Path) -> Option<String> {
    if config.username.is_empty() || config.app_password.is_empty() {
        return None;
    }
    let base = config.web_base.trim_end_matches('/');
    let mut url = format!(
        "{base}/remote.php/dav/files/{}",
        percent_encode(&config.username)
    );
    for component in dav_relative.components() {
        url.push('/');
        url.push_str(&percent_encode(&component.as_os_str().to_string_lossy()));
    }
    propfind(&config.username, &config.app_password, &url).and_then(|body| parse_oc_id(&body))
}

/// One WebDAV `PROPFIND` (Depth 0) via the system `curl` (shipped with
/// Windows, macOS and most Linux installs), which handles TLS for us.
/// Credentials travel in the `-K` config fed on stdin, never in argv.
fn propfind(username: &str, password: &str, url: &str) -> Option<String> {
    use std::io::Write;
    let mut child = std::process::Command::new("curl")
        .args(["-sS", "-K", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let config = format!(
        "user = \"{}:{}\"\nheader = \"Depth: 0\"\nrequest = \"PROPFIND\"\nmax-time = 8\nurl = \"{}\"\n",
        curl_escape(username),
        curl_escape(password),
        curl_escape(url),
    );
    child.stdin.take()?.write_all(config.as_bytes()).ok()?;
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn curl_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The numeric Nextcloud id from a WebDAV response body (`<oc:id>123</oc:id>`).
fn parse_oc_id(body: &str) -> Option<String> {
    for marker in ["<oc:id>", "<id>"] {
        if let Some(start) = body.find(marker) {
            let rest = &body[start + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return Some(digits);
            }
        }
    }
    None
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Start (once) the background job that resolves `path`'s web URL and then
/// opens it in the browser or copies it, per `kind`.
pub fn start_link_job(s: &mut AppState, kind: CloudJobKind, path: PathBuf) {
    if s.cloud_job.is_some() {
        return;
    }
    let config = config_of(s);
    match rune::task::spawn_reply("cloud-link", s.wake.clone(), move || {
        resolve_url(&config, &path)
    }) {
        Ok(job) => {
            s.cloud_job = Some(job);
            s.cloud_job_kind = kind;
        }
        Err(error) => {
            s.push_toast(
                cajonera_core::ToastLevel::Error,
                crate::i18n::t_args("cloud.link_failed", &[("error", error.to_string())]),
            );
        }
    }
}

/// Set (or clear, with `None`) the manual icon color of every selected cloud
/// path and persist the config.
pub fn set_icon_color(s: &mut AppState, paths: &[PathBuf], color: Option<&str>) {
    let Some(file) = s.config.as_mut() else {
        return;
    };
    let mut changed = false;
    for path in paths {
        changed |= file.config_mut().cloud.set_icon_color(path, color);
    }
    if changed && file.save().is_err() {
        s.push_toast(
            cajonera_core::ToastLevel::Error,
            crate::i18n::t("settings.unavailable"),
        );
    }
}

/// Poll loop entry attached in `poll.rs`: observe the active pane's cloud
/// listing, settle finished spins, keep frames coming while anything spins,
/// and deliver a finished link job (open in browser / copy to clipboard).
pub fn poll(s: &mut AppState, tx: &mut Tx) -> bool {
    let mut changed = false;

    let config = config_of(s);
    if config.is_cloud_path(&config.root) {
        let observed = s.files_pane().and_then(|pane| {
            let folder = pane.location()?.to_path_buf();
            let entries: Vec<(PathBuf, Option<u64>, Option<SystemTime>)> = pane
                .source_entries()
                .iter()
                .filter(|entry| config.is_cloud_path(&entry.path))
                .map(|entry| (entry.path.clone(), entry.size, entry.modified))
                .collect();
            Some((folder, entries))
        });
        if let Some((folder, entries)) = observed {
            changed |= s.cloud_sync.observe(&folder, &entries, Instant::now());
        }
    }
    changed |= s.cloud_sync.promote(Instant::now());
    if s.cloud_sync.any_syncing() {
        tx.animated();
        changed = true;
    }

    if let Some(reply) = s.cloud_job.as_mut().and_then(rune::task::Reply::take) {
        s.cloud_job = None;
        changed = true;
        match reply {
            Ok(url) => match s.cloud_job_kind {
                CloudJobKind::OpenBrowser => {
                    if let Err(error) = cajonera_core::platform::open_url(&url) {
                        s.push_toast(
                            cajonera_core::ToastLevel::Error,
                            crate::i18n::t_args(
                                "cloud.link_failed",
                                &[("error", error.to_string())],
                            ),
                        );
                    }
                }
                CloudJobKind::CopyLink => {
                    tx.copy(url);
                    s.push_toast(
                        cajonera_core::ToastLevel::Success,
                        crate::i18n::t("cloud.link_copied"),
                    );
                }
            },
            Err(error) => {
                s.push_toast(
                    cajonera_core::ToastLevel::Error,
                    crate::i18n::t_args("cloud.link_failed", &[("error", error.to_string())]),
                );
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entries(paths: &[&str]) -> Vec<(PathBuf, Option<u64>, Option<SystemTime>)> {
        paths
            .iter()
            .map(|p| (PathBuf::from(p), Some(1), None))
            .collect()
    }

    #[test]
    fn first_listing_baselines_and_new_items_spin_then_settle() {
        let now = Instant::now();
        let folder = Path::new(r"C:\StateZero\Docs");
        let mut sync = CloudSync::default();

        // First listing: everything is already synced, nothing spins.
        assert!(!sync.observe(folder, &entries(&[r"C:\StateZero\Docs\a.txt"]), now));
        assert_eq!(
            sync.status(Path::new(r"C:\StateZero\Docs\a.txt")),
            Some(CloudStatus::Synced)
        );

        // A file added later spins.
        let later = now + Duration::from_secs(5);
        assert!(sync.observe(
            folder,
            &entries(&[r"C:\StateZero\Docs\a.txt", r"C:\StateZero\Docs\b.txt"]),
            later,
        ));
        assert!(sync.is_syncing(Path::new(r"C:\StateZero\Docs\b.txt")));
        assert!(!sync.is_syncing(Path::new(r"C:\StateZero\Docs\a.txt")));

        // Still spinning just before the window, settled after it.
        assert!(!sync.promote(later + SYNC_SPIN - Duration::from_millis(50)));
        assert!(sync.promote(later + SYNC_SPIN + Duration::from_millis(50)));
        assert_eq!(
            sync.status(Path::new(r"C:\StateZero\Docs\b.txt")),
            Some(CloudStatus::Synced)
        );
    }

    #[test]
    fn webdav_id_and_url_shapes() {
        assert_eq!(
            parse_oc_id("<d:multistatus><oc:id>335533</oc:id></d:multistatus>"),
            Some("335533".to_owned())
        );
        assert_eq!(parse_oc_id("no id here"), None);

        let config = CloudConfig {
            root: PathBuf::from(r"C:\StateZero"),
            ..CloudConfig::default()
        };
        // No credentials: the folder-view fallback for the parent directory.
        let url = resolve_url(
            &config,
            Path::new(r"C:\StateZero\StateZero\Code\my logo.png"),
        );
        assert_eq!(
            url,
            "https://cloud.statezero.co/index.php/apps/files/files?dir=/StateZero/Code"
        );
        let dir_url = resolve_url(&config, Path::new(r"C:\StateZero\StateZero\Code"));
        assert_eq!(
            dir_url,
            "https://cloud.statezero.co/index.php/apps/files/files?dir=/StateZero"
        );
        assert_eq!(percent_encode("a b.png"), "a%20b.png");
    }
}
