//! StateZero Cloud (Nextcloud desktop client) presentation layer.
//!
//! The desktop client already owns the account and the syncing; like
//! Explorer's overlay icons, this module reads the client's local sync
//! journal (`.sync_*.db` in the cloud root) read-only to show each item's
//! state, and takes the server file id for web links from the same rows.
//! No credentials live here.
//!
//! - an outlined status icon beside (or on) every cloud file and folder — a
//!   circled check when the journal knows the item at its current
//!   size/modtime, a rotating refresh arc while it is uploading,
//!   downloading, changed locally, or just appeared, a circled cross when
//!   the journal blacklists it, and an outlined cloud-slash when the
//!   journal does not know it at all;
//! - a "StateZero Cloud" context-menu submenu (open in browser, copy
//!   internal link, share, per-item icon color) whose URLs use the journal's
//!   file id (`…/apps/files/files/{id}?dir=…&editing=false&openfile=true`),
//!   falling back to the folder URL when the id is not in the journal.
//!
//! Without a readable journal (client not installed) the watcher-only
//! behaviour remains: a folder's first listing baselines (everything
//! synced), later arrivals/changes spin for [`SYNC_SPIN`] and settle.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use cajonera_core::FileEntry;
use cajonera_core::config::CloudConfig;
use rune::{El, Pixels, SurfaceFit, Tx, el};

use crate::state::AppState;
use crate::theme::Palette;

/// How long a new or changed cloud item shows the syncing arc before it
/// settles (only observable without a journal; with one, the journal entry
/// settling is the signal).
pub const SYNC_SPIN: Duration = Duration::from_secs(2);

/// What the background link job should do with the resolved URL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudJobKind {
    #[default]
    OpenBrowser,
    CopyLink,
}

/// One file row of the desktop client's sync journal.
#[derive(Clone, Debug)]
pub struct JournalFile {
    /// Numeric server file id, parsed from the journal's fileid string.
    pub numeric_id: Option<String>,
    pub size: i64,
    pub modtime: i64,
    /// Server-side lock state from the journal row (older journals that
    /// lack the column report unlocked).
    pub locked: bool,
}

/// A snapshot of the desktop client's sync journal, keyed by cloud-relative
/// paths with forward slashes (the journal's own `path` format).
#[derive(Clone, Debug, Default)]
pub struct JournalSnapshot {
    pub files: HashMap<String, JournalFile>,
    /// Paths currently uploading (`uploadinfo`).
    pub uploading: HashSet<String>,
    /// Paths currently downloading (`downloadinfo`).
    pub downloading: HashSet<String>,
    /// Paths the client gave up on (`blacklist`).
    pub errors: HashSet<String>,
}

/// Identity of the journal files a snapshot was loaded from: the database
/// path plus (length, modified) of the database and its WAL sidecar.
pub type JournalSig = (PathBuf, u64, Option<SystemTime>, u64, Option<SystemTime>);

/// Live sync presentation state for the current window.
#[derive(Clone, Debug, Default)]
pub struct CloudSync {
    /// Folders whose first listing has been baselined.
    baselined: HashSet<PathBuf>,
    /// Last seen fingerprint per cloud path: (size, modified).
    seen: HashMap<PathBuf, (Option<u64>, Option<SystemTime>)>,
    /// Paths currently showing the syncing arc, with when they started.
    syncing: HashMap<PathBuf, Instant>,
    /// Latest journal snapshot loaded from the desktop client, if any.
    pub journal: Option<Arc<JournalSnapshot>>,
}

/// Presentation status of one cloud item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudStatus {
    Synced,
    /// Started syncing at this instant (drives the rotating arc).
    Syncing(Instant),
    /// The journal blacklisted this path (last sync attempt failed).
    Error,
    /// The journal does not know this path (never synced / excluded).
    NotSynced,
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

    /// Status of `entry`: the journal decides when one is loaded (transfer
    /// tables first, then the fingerprint against the journal row, then
    /// absence), the watcher decides otherwise.
    pub fn status(
        &self,
        config: &CloudConfig,
        entry: &FileEntry,
        now: Instant,
    ) -> Option<CloudStatus> {
        if !config.is_cloud_path(&entry.path) {
            return None;
        }
        let spinning_since = self.syncing.get(&entry.path).copied();
        let Some(journal) = &self.journal else {
            return Some(match spinning_since {
                Some(started) => CloudStatus::Syncing(started),
                None => CloudStatus::Synced,
            });
        };
        let rel = relative_key(config, &entry.path)?;
        if journal.uploading.contains(&rel) || journal.downloading.contains(&rel) {
            return Some(CloudStatus::Syncing(spinning_since.unwrap_or(now)));
        }
        if journal.errors.contains(&rel) {
            return Some(CloudStatus::Error);
        }
        match journal.files.get(&rel) {
            Some(record) => {
                let size_differs = record.size >= 0
                    && entry.size.is_some()
                    && record.size != entry.size.unwrap() as i64;
                let modified_differs = match entry.modified {
                    Some(modified) => modified
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .ok()
                        .is_some_and(|secs| record.modtime > 0 && secs != record.modtime),
                    None => false,
                };
                if size_differs || modified_differs {
                    Some(CloudStatus::Syncing(spinning_since.unwrap_or(now)))
                } else {
                    Some(CloudStatus::Synced)
                }
            }
            None => Some(match spinning_since {
                Some(started) => CloudStatus::Syncing(started),
                None => CloudStatus::NotSynced,
            }),
        }
    }

    /// Drop watcher spins whose window has finished; returns whether
    /// anything settled. Journal-backed states settle on their own when a
    /// fresher snapshot lands.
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
}

/// Journal-format relative key for a cloud path: `StateZero/Code/logo.png`.
fn relative_key(config: &CloudConfig, path: &Path) -> Option<String> {
    let relative = config.relative_path(path)?;
    let mut key = String::new();
    for component in relative.components() {
        if !key.is_empty() {
            key.push('/');
        }
        key.push_str(&component.as_os_str().to_string_lossy());
    }
    Some(key)
}

/// The journal database the desktop client keeps in `root`, newest first:
/// `.sync_*.db` (current clients) or the legacy `.csync_journal`.
pub fn find_journal_db(root: &Path) -> Option<PathBuf> {
    let read = std::fs::read_dir(root).ok()?;
    let mut candidates: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                (name.starts_with(".sync_") && name.ends_with(".db")) || name == ".csync_journal"
            })
        })
        .collect();
    candidates.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    });
    candidates.pop()
}

/// Signature of the journal `db` (and its `-wal` sidecar) for change checks.
pub fn journal_signature(db: &Path) -> Option<JournalSig> {
    fn stamp(path: &Path) -> (u64, Option<SystemTime>) {
        std::fs::metadata(path)
            .map(|meta| (meta.len(), meta.modified().ok()))
            .unwrap_or_default()
    }
    let (len, modified) = stamp(db);
    if len == 0 && modified.is_none() {
        return None;
    }
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let (wal_len, wal_modified) = stamp(&wal);
    Some((db.to_path_buf(), len, modified, wal_len, wal_modified))
}

/// Load the journal snapshot for `root` (blocking; call off the UI thread).
/// The client keeps the database open in WAL mode, so a consistent copy of
/// the db (+ wal + shm) is queried in a temp file and then removed — the
/// same read-only cooperation its own Explorer extension relies on.
pub fn load_journal(root: &Path) -> Option<Arc<JournalSnapshot>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let db = find_journal_db(root)?;
    let stamp = SEQ.fetch_add(1, Ordering::Relaxed);
    let copy = std::env::temp_dir().join(format!(
        "statezero-journal-{}-{}.db",
        std::process::id(),
        stamp
    ));
    let copied = copy_with_sidecars(&db, &copy);
    let snapshot = copied.then(|| read_snapshot(&copy)).flatten().map(Arc::new);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", copy.display()));
    }
    snapshot
}

fn copy_with_sidecars(db: &Path, copy: &Path) -> bool {
    if std::fs::copy(db, copy).is_err() {
        return false;
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", db.display()));
        if sidecar.exists() {
            let _ = std::fs::copy(
                &sidecar,
                PathBuf::from(format!("{}{suffix}", copy.display())),
            );
        }
    }
    true
}

fn read_snapshot(db: &Path) -> Option<JournalSnapshot> {
    let conn = rusqlite::Connection::open(db).ok()?;
    let mut snapshot = JournalSnapshot::default();
    // Current clients call the file index `metadata`; older ones `fileindex`.
    // (path, fileid, filesize, modtime)
    let file_query = "SELECT path, fileid, filesize, modtime FROM ";
    let mut loaded = false;
    for table in ["metadata", "fileindex"] {
        // Newer journals carry a `lock` column; older ones do not.
        let with_lock = conn.prepare(&format!("{file_query}{table}, lock")).is_ok();
        let query = if with_lock {
            format!("{file_query}{table}, lock")
        } else {
            format!("{file_query}{table}")
        };
        let Ok(mut stmt) = conn.prepare(&query) else {
            continue;
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0).unwrap_or_default(),
                row.get::<_, String>(1).unwrap_or_default(),
                row.get::<_, i64>(2).unwrap_or(-1),
                row.get::<_, i64>(3).unwrap_or(0),
                if with_lock {
                    row.get::<_, i64>(4).unwrap_or(0) != 0
                } else {
                    false
                },
            ))
        });
        let Ok(rows) = rows else { continue };
        for row in rows.flatten() {
            let (path, fileid, size, modtime, locked) = row;
            snapshot.files.insert(
                path,
                JournalFile {
                    numeric_id: parse_numeric_id(&fileid),
                    size,
                    modtime,
                    locked,
                },
            );
        }
        loaded = true;
        break;
    }
    if !loaded {
        return None;
    }
    for (table, target) in [
        ("uploadinfo", &mut snapshot.uploading),
        ("downloadinfo", &mut snapshot.downloading),
        ("blacklist", &mut snapshot.errors),
    ] {
        let Ok(mut stmt) = conn.prepare(&format!("SELECT path FROM {table}")) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
            continue;
        };
        target.extend(rows.flatten());
    }
    Some(snapshot)
}

/// The server's numeric file id out of a journal fileid (`00335533oc…` ->
/// `335533`), the form the files app URL takes.
fn parse_numeric_id(fileid: &str) -> Option<String> {
    let digits: String = fileid.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    Some(if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    })
}

/// The configured cloud settings, or the defaults before a config loads.
pub fn config_of(s: &AppState) -> CloudConfig {
    s.config
        .as_ref()
        .map_or_else(CloudConfig::default, |file| file.config().cloud.clone())
}

/// Outlined status icon for a cloud entry, `None` outside the cloud root.
/// Color: the per-item manual color when set, else accent (synced), muted
/// (syncing / not synced) or danger (journal error).
pub fn status_icon(
    sync: &CloudSync,
    config: &CloudConfig,
    entry: &FileEntry,
    palette: &Palette,
    size: f32,
) -> Option<El> {
    let status = sync.status(config, entry, Instant::now())?;
    let kind = match status {
        CloudStatus::Synced => BadgeKind::Synced,
        CloudStatus::Syncing(_) => BadgeKind::Syncing,
        CloudStatus::Error => BadgeKind::Error,
        CloudStatus::NotSynced => BadgeKind::NotSynced,
    };
    let hex = config
        .icon_color_for(&entry.path)
        .map(str::to_owned)
        .unwrap_or_else(|| match kind {
            BadgeKind::Synced => palette.accent.to_hex_rgb(),
            BadgeKind::Error => palette.danger.to_hex_rgb(),
            _ => palette.text_muted.to_hex_rgb(),
        });
    let pixels = badge_pixels(kind, &hex)?;
    let mut icon = el().size(size, size).pixels_fit(&pixels, SurfaceFit::Fit);
    if let CloudStatus::Syncing(started) = status {
        // One full turn per spin window keeps the arc visibly moving.
        let turns = started.elapsed().as_secs_f32() / SYNC_SPIN.as_secs_f32();
        icon = icon.rotate(turns * std::f32::consts::TAU);
    }
    Some(icon)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BadgeKind {
    Synced,
    Syncing,
    Error,
    NotSynced,
}

const SYNCED_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><circle cx=\"12\" cy=\"12\" r=\"9\"/><path d=\"m8.5 12.4 2.4 2.4 4.6-5.1\"/></svg>";
const SYNCING_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M3 12a9 9 0 1 0 9-9 9.8 9.8 0 0 0-6.7 2.7L3 8\"/><path d=\"M3 3v5h5\"/></svg>";
const ERROR_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><circle cx=\"12\" cy=\"12\" r=\"9\"/><path d=\"m9 9 6 6M15 9l-6 6\"/></svg>";
const NOT_SYNCED_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M4 4l16 16\"/><path d=\"M17.5 19h-11a4 4 0 0 1-.9-7.9 7 7 0 0 1 13-.1 4.5 4.5 0 0 1-1.1 8Z\"/></svg>";

fn badge_pixels(kind: BadgeKind, hex: &str) -> Option<Pixels> {
    static CACHE: OnceLock<Mutex<HashMap<(BadgeKind, String), Pixels>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    let key = (kind, hex.to_owned());
    if let Some(pixels) = cache.lock().ok()?.get(&key) {
        return Some(pixels.clone());
    }
    let template = match kind {
        BadgeKind::Synced => SYNCED_SVG,
        BadgeKind::Syncing => SYNCING_SVG,
        BadgeKind::Error => ERROR_SVG,
        BadgeKind::NotSynced => NOT_SYNCED_SVG,
    };
    let svg = template.replace("{color}", hex);
    let (width, height, rgba) = cajonera_core::thumb::rasterize_bundled_svg(&svg, 64)?;
    let pixels = Pixels::from_rgba(width, height, rgba);
    cache.lock().ok()?.insert(key, pixels.clone());
    Some(pixels)
}

/// Resolve the Nextcloud web URL for a cloud path from the journal snapshot:
/// `{web_base}/index.php/apps/files/files/{id}?dir={dir}&editing=false&openfile=true`
/// when the journal knows the item's file id, else the folder view URL for
/// its parent directory.
pub fn resolve_url(config: &CloudConfig, path: &Path, journal: Option<&JournalSnapshot>) -> String {
    let base = config.web_base.trim_end_matches('/');
    let relative = config.relative_path(path).unwrap_or_default();
    let dir = server_path(relative.parent());
    let id = relative_key(config, path)
        .and_then(|rel| journal?.files.get(&rel))
        .and_then(|record| record.numeric_id.as_deref());
    match id {
        Some(id) => {
            format!("{base}/index.php/apps/files/files/{id}?dir={dir}&editing=false&openfile=true")
        }
        None => format!("{base}/index.php/apps/files/files?dir={dir}"),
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
    let journal = s.cloud_sync.journal.clone();
    match rune::task::spawn_reply("cloud-link", s.wake.clone(), move || {
        resolve_url(&config, &path, journal.as_deref())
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

/// A StateZero Cloud desktop-client action, sent over its local GUI pipe
/// exactly like Explorer's shell extension sends them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudDesktopKind {
    /// Open the desktop client's sharing window for the item.
    #[default]
    Share,
    /// Open the desktop client's activity window for the item.
    Activity,
    /// Lock the item on the server (through the desktop client).
    Lock,
    /// Remove the server lock from the item.
    Unlock,
}

impl CloudDesktopKind {
    fn command(self) -> &'static str {
        match self {
            Self::Share => "SHARE",
            Self::Activity => "ACTIVITY",
            Self::Lock => "LOCK_FILE",
            Self::Unlock => "UNLOCK_FILE",
        }
    }
}

/// Whether the journal snapshot believes `path` is locked on the server.
pub fn journal_locked(s: &AppState, path: &Path) -> bool {
    let config = config_of(s);
    let Some(journal) = &s.cloud_sync.journal else {
        return false;
    };
    relative_key(&config, path)
        .and_then(|rel| journal.files.get(&rel))
        .is_some_and(|record| record.locked)
}

/// The desktop client's GUI pipe name (`statezerocloud-<user>` on this
/// machine), discovered from the pipe namespace like its shell extension
/// finds it. `None` when no cloud desktop client is running.
#[cfg(windows)]
fn desktop_pipe() -> Option<String> {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let suffix = format!("-{user}");
    let mut candidates: Vec<String> = std::fs::read_dir(r"\\.\pipe")
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| name.to_lowercase().contains("cloud") && name.ends_with(&suffix))
        .collect();
    candidates.sort();
    candidates
        .iter()
        .find(|name| name.to_lowercase().contains("statezero"))
        .or_else(|| candidates.first())
        .cloned()
}

#[cfg(not(windows))]
fn desktop_pipe() -> Option<String> {
    None
}

/// Send one line command (`SHARE:<path>` and friends) to the running
/// StateZero Cloud desktop client and read its one-line reply. Errors are
/// prefixed `unavailable:` (no client/pipe) or `failed:` (the client
/// answered with a refusal, or never answered).
pub fn send_desktop_command(command: &str, path: &Path) -> Result<String, String> {
    let Some(name) = desktop_pipe() else {
        return Err("unavailable: StateZero Cloud desktop pipe not found".to_owned());
    };
    let request = format!("{command}:{}\n", path.display());
    let lines = cajonera_winshare::named_pipe_lines(
        &name,
        request.as_bytes(),
        Duration::from_secs(3),
        Duration::from_millis(250),
    )
    .map_err(|error| format!("unavailable: {error}"))?;
    // The server may precede the reply with notification lines (it answers
    // a fresh connection with REGISTER_PATH for the sync root), so the
    // first line belonging to this command decides the outcome.
    for line in &lines {
        if let Some(outcome) = response_outcome(command, line) {
            return outcome;
        }
    }
    Err("failed: no response from the desktop client".to_owned())
}

/// Classify one reply line for `command`: `Some(Ok)` for its OK reply,
/// `Some(Err)` for its refusal, `None` for unrelated notification lines
/// the server interleaves (REGISTER_PATH and friends).
fn response_outcome(command: &str, line: &str) -> Option<Result<String, String>> {
    if !line.starts_with(&format!("{command}:")) {
        return None;
    }
    if line.contains(":OK:") {
        Some(Ok(line.to_owned()))
    } else {
        Some(Err(format!("failed:{line}")))
    }
}

/// Start (once) a desktop-client action for `path` in a worker; `poll`
/// delivers the outcome as a toast (share/activity open visibly in the
/// desktop window and need none).
pub fn start_desktop_action(s: &mut AppState, kind: CloudDesktopKind, path: PathBuf) {
    if s.cloud_desktop_job.is_some() {
        return;
    }
    let command = kind.command();
    match rune::task::spawn_reply("cloud-desktop-action", s.wake.clone(), move || {
        send_desktop_command(command, &path)
    }) {
        Ok(job) => {
            s.cloud_desktop_job = Some(job);
            s.cloud_desktop_kind = kind;
        }
        Err(error) => {
            s.push_toast(
                cajonera_core::ToastLevel::Error,
                crate::i18n::t_args("cloud.desktop_failed", &[("error", error.to_string())]),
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

/// Poll loop entry attached in `poll.rs`: keep the journal snapshot fresh
/// while a cloud folder is being viewed (reloading it in a worker when the
/// desktop client's database changes), observe the active pane's cloud
/// listing, settle finished watcher spins, keep frames coming while
/// anything spins, and deliver a finished link job.
pub fn poll(s: &mut AppState, tx: &mut Tx) -> bool {
    let mut changed = false;
    let config = config_of(s);
    let now = Instant::now();

    let viewing_cloud = s.files_pane().is_some_and(|pane| {
        pane.location()
            .is_some_and(|folder| config.is_cloud_path(folder))
    });
    if viewing_cloud && s.cloud_journal_job.is_none() {
        let due = s
            .cloud_journal_attempt
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(3));
        if due && let Some(db) = find_journal_db(&config.root) {
            let signature = journal_signature(&db);
            if signature != s.cloud_journal_sig {
                let root = config.root.clone();
                match rune::task::spawn_reply("cloud-journal", s.wake.clone(), move || {
                    load_journal(&root)
                }) {
                    Ok(job) => {
                        s.cloud_journal_job = Some(job);
                        s.cloud_journal_pending = signature;
                        s.cloud_journal_attempt = Some(now);
                    }
                    Err(_) => s.cloud_journal_attempt = Some(now),
                }
            }
        }
    }
    if let Some(reply) = s
        .cloud_journal_job
        .as_mut()
        .and_then(rune::task::Reply::take)
    {
        s.cloud_journal_job = None;
        s.cloud_journal_sig = s.cloud_journal_pending.take();
        if let Ok(Some(snapshot)) = reply {
            s.cloud_sync.journal = Some(snapshot);
            changed = true;
        }
    }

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
            changed |= s.cloud_sync.observe(&folder, &entries, now);
        }
    }
    changed |= s.cloud_sync.promote(now);
    if s.cloud_sync.any_syncing() {
        tx.animated();
        changed = true;
    }

    if let Some(reply) = s
        .cloud_desktop_job
        .as_mut()
        .and_then(rune::task::Reply::take)
    {
        s.cloud_desktop_job = None;
        changed = true;
        match reply {
            Ok(Ok(_)) => match s.cloud_desktop_kind {
                CloudDesktopKind::Lock => s.push_toast(
                    cajonera_core::ToastLevel::Success,
                    crate::i18n::t("cloud.locked"),
                ),
                CloudDesktopKind::Unlock => s.push_toast(
                    cajonera_core::ToastLevel::Success,
                    crate::i18n::t("cloud.unlocked"),
                ),
                // Share/activity open their window in the desktop app; the
                // visible window is the confirmation.
                CloudDesktopKind::Share | CloudDesktopKind::Activity => {}
            },
            Ok(Err(message)) => {
                let (key, detail) = match message.strip_prefix("unavailable:") {
                    Some(detail) => ("cloud.desktop_unavailable", detail.trim().to_owned()),
                    None => (
                        "cloud.desktop_failed",
                        message
                            .strip_prefix("failed:")
                            .unwrap_or(&message)
                            .trim()
                            .to_owned(),
                    ),
                };
                s.push_toast(
                    cajonera_core::ToastLevel::Error,
                    crate::i18n::t_args(key, &[("error", detail)]),
                );
            }
            Err(error) => s.push_toast(
                cajonera_core::ToastLevel::Error,
                crate::i18n::t_args("cloud.desktop_failed", &[("error", error.to_string())]),
            ),
        }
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

    fn entry_at(path: &str) -> FileEntry {
        let mut entry = FileEntry {
            id: 0,
            path: PathBuf::from(path),
            name: Default::default(),
            kind: cajonera_core::EntryKind::File,
            hidden: false,
            readonly: false,
            size: Some(1),
            modified: None,
            mime: None,
            icon: String::new(),
            meta: cajonera_core::MetaState::Ready,
        };
        entry.name = Path::new(path)
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        entry
    }

    #[test]
    fn first_listing_baselines_and_new_items_spin_then_settle() {
        let now = Instant::now();
        let folder = Path::new(r"C:\StateZero\Docs");
        let mut sync = CloudSync::default();

        // First listing: everything is already synced, nothing spins.
        assert!(!sync.observe(folder, &entries(&[r"C:\StateZero\Docs\a.txt"]), now));

        // A file added later spins.
        let later = now + Duration::from_secs(5);
        assert!(sync.observe(
            folder,
            &entries(&[r"C:\StateZero\Docs\a.txt", r"C:\StateZero\Docs\b.txt"]),
            later,
        ));

        // Still spinning just before the window, settled after it.
        assert!(!sync.promote(later + SYNC_SPIN - Duration::from_millis(50)));
        assert!(sync.promote(later + SYNC_SPIN + Duration::from_millis(50)));
    }

    #[test]
    fn journal_decides_status_without_a_login() {
        let config = CloudConfig {
            root: PathBuf::from(r"C:\StateZero"),
            ..CloudConfig::default()
        };
        let now = Instant::now();
        let mut sync = CloudSync::default();
        let mut journal = JournalSnapshot::default();
        journal.files.insert(
            "Docs/a.txt".to_owned(),
            JournalFile {
                numeric_id: Some("335533".to_owned()),
                size: 1,
                modtime: 0,
                locked: false,
            },
        );
        journal.uploading.insert("Docs/up.txt".to_owned());
        journal.errors.insert("Docs/bad.txt".to_owned());
        sync.journal = Some(Arc::new(journal));

        // (record fingerprint matches here: size 1, no modtime to compare)
        assert_eq!(
            sync.status(&config, &entry_at(r"C:\StateZero\Docs\a.txt"), now),
            Some(CloudStatus::Synced)
        );
        assert!(matches!(
            sync.status(&config, &entry_at(r"C:\StateZero\Docs\up.txt"), now),
            Some(CloudStatus::Syncing(_))
        ));
        assert_eq!(
            sync.status(&config, &entry_at(r"C:\StateZero\Docs\bad.txt"), now),
            Some(CloudStatus::Error)
        );
        assert_eq!(
            sync.status(&config, &entry_at(r"C:\StateZero\Docs\new.txt"), now),
            Some(CloudStatus::NotSynced)
        );
        // A changed size against the journal row is still uploading locally.
        let mut changed = entry_at(r"C:\StateZero\Docs\a.txt");
        changed.size = Some(2);
        assert!(matches!(
            sync.status(&config, &changed, now),
            Some(CloudStatus::Syncing(_))
        ));
        // Outside the cloud root: no badge at all.
        assert_eq!(
            sync.status(&config, &entry_at(r"C:\Elsewhere\a.txt"), now),
            None
        );
    }

    #[test]
    fn journal_file_ids_build_the_files_app_url() {
        assert_eq!(
            parse_numeric_id("00335533ocsku1zo88oh").as_deref(),
            Some("335533")
        );
        assert_eq!(
            parse_numeric_id("00003562ocsku1zo88oh").as_deref(),
            Some("3562")
        );
        assert_eq!(parse_numeric_id("ocsku"), None);

        let config = CloudConfig {
            root: PathBuf::from(r"C:\StateZero"),
            ..CloudConfig::default()
        };
        let mut journal = JournalSnapshot::default();
        journal.files.insert(
            "StateZero/Code/code logo white.png".to_owned(),
            JournalFile {
                numeric_id: parse_numeric_id("00335533ocsku1zo88oh"),
                size: 15194,
                modtime: 0,
                locked: false,
            },
        );
        let url = resolve_url(
            &config,
            Path::new(r"C:\StateZero\StateZero\Code\code logo white.png"),
            Some(&journal),
        );
        assert_eq!(
            url,
            "https://cloud.statezero.co/index.php/apps/files/files/335533?dir=/StateZero/Code&editing=false&openfile=true"
        );
        // Unknown to the journal: the folder-view fallback.
        let url = resolve_url(
            &config,
            Path::new(r"C:\StateZero\StateZero\Code\other.png"),
            Some(&journal),
        );
        assert_eq!(
            url,
            "https://cloud.statezero.co/index.php/apps/files/files?dir=/StateZero/Code"
        );
        assert_eq!(percent_encode("a b.png"), "a%20b.png");
    }

    #[test]
    fn desktop_replies_skip_notification_lines() {
        // The server answers a fresh connection with REGISTER_PATH before
        // the command's own reply; only the reply line decides the outcome.
        assert_eq!(
            response_outcome("SHARE", "REGISTER_PATH:C:\\StateZero"),
            None
        );
        assert!(matches!(
            response_outcome("SHARE", "SHARE:OK:C:\\StateZero\\f.txt"),
            Some(Ok(_))
        ));
        assert!(matches!(
            response_outcome("SHARE", "SHARE:NOTSYNCED:C:\\StateZero\\f.txt"),
            Some(Err(_))
        ));
        assert_eq!(response_outcome("LOCK_FILE", "SHARE:OK:x"), None);
    }
}
