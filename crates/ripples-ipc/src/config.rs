//! Field-compatible with 0.1.x `config.json` and `custom-exclude-patterns.json`, read in place.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Nextcloud desktop's sync-exclude.lst without its auto-delete markers. The bool is auto_removable.
pub const DEFAULT_EXCLUDE_PATTERNS: &[(&str, bool)] = &[
    ("*.~lock*#", false),
    ("*.temp", false),
    ("*.swp", false),
    ("*.part", false),
    ("*.crdownload", false),
    ("~$*", false),
    (".~*", false),
    ("*.~*", true),
    ("Icon\r*", true),
    ("Thumbs.db", true),
    ("photothumb.db", true),
    ("desktop.ini", false),
    (".DS_Store", true),
    (".ds_store", true),
    (".TemporaryItems", true),
    (".Trashes", true),
    (".DocumentRevisions-V100", true),
    (".Trash-*", true),
    ("node_modules/", false),
    (".git/", false),
    ("*~", false),
    (".~lock.*", false),
    ("~*.tmp", false),
    ("*.textClipping", false),
    ("._*", false),
    ("System Volume Information", false),
    (".*.sw?", false),
    (".*.*sw?", false),
    (".fseventd", false),
    (".apdisk", false),
    (".Spotlight-V100", false),
    (".directory", false),
    ("*.filepart", false),
    ("*.kate-swp", false),
    ("*.gnucash.tmp-*", false),
    (".synkron.*", false),
    (".sync.ffs_db", false),
    (".symform", false),
    (".symform-store", false),
    (".fuse_hidden*", false),
    ("*.unison", false),
    (".nfs*", false),
    (".stfolder", false),
    (".stignore", false),
    (".stversions", false),
    ("My Saved Places.", false),
    ("*.sb-*", false),
    (".sync_*.db*", false),
    (".csync_journal.db*", false),
    (".owncloudsync.log*", false),
    (".nextcloudsync.log*", false),
    (".nextcloudpermissions.log*", false),
    ("*.idlk", false),
    ("*.prlock", false),
    ("*.dwl", false),
    ("*.dwl2", false),
    ("*~lock~", false),
    ("*.kextraction", false),
    (".cache/", false),
    ("/.var/app/*/cache/", false),
    ("cache2/", false),
    ("Code Cache/", false),
    ("GPUCache/", false),
    (".flatpak-builder/", false),
];

pub const MB: u64 = 1_000_000;
pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 500 * MB;
pub const DEFAULT_REMOTE_POLL_INTERVAL_MINUTES: u32 = 5;
pub const MIN_REMOTE_POLL_INTERVAL_MINUTES: u32 = 1;
pub const MAX_REMOTE_POLL_INTERVAL_MINUTES: u32 = 240;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncDirection {
    #[default]
    Bidirectional,
    UploadOnly,
    DownloadOnly,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SyncConnection {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub local_path: PathBuf,
    pub remote_subpath: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub direction: SyncDirection,
    #[serde(default)]
    pub excluded_subpaths: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DirectNextcloudAccount {
    pub account_id: String,
    pub server: String,
    pub login_name: String,
    /// Disconnected: the app password is revoked, but the id and connections stay for a re-add.
    #[serde(default)]
    pub signed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerTheme {
    pub background: String,
    pub background_text: String,
    pub primary: String,
    pub primary_text: String,
}

fn default_true() -> bool {
    true
}
fn default_max_file_size() -> u64 {
    DEFAULT_MAX_FILE_SIZE_BYTES
}
fn default_remote_poll_interval_minutes() -> u32 {
    DEFAULT_REMOTE_POLL_INTERVAL_MINUTES
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    #[serde(default)]
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub direct_accounts: Vec<DirectNextcloudAccount>,
    #[serde(default = "default_max_file_size")]
    pub max_file_size_bytes: u64,
    #[serde(default = "default_true")]
    pub move_deleted_to_trash: bool,
    #[serde(default = "default_true")]
    pub pause_on_metered: bool,
    #[serde(default = "default_true")]
    pub pause_on_power_save_mode: bool,
    #[serde(default = "default_true")]
    pub limit_busy_files: bool,
    #[serde(default)]
    pub bandwidth_limit_kbps: u32,
    #[serde(default)]
    pub launch_on_startup: bool,
    #[serde(default = "default_true")]
    pub apply_server_theming: bool,
    #[serde(default)]
    pub cached_server_themes: HashMap<String, ServerTheme>,
    #[serde(default = "default_remote_poll_interval_minutes")]
    pub remote_poll_interval_minutes: u32,
    #[serde(default = "default_true")]
    pub notifications_enabled: bool,
    #[serde(default = "default_true")]
    pub notify_server: bool,
    #[serde(default = "default_true")]
    pub notify_conflicts: bool,
    #[serde(default = "default_true")]
    pub notify_deletions: bool,
    #[serde(default = "default_true")]
    pub notify_sign_in: bool,
    #[serde(default = "default_true")]
    pub notify_connection: bool,
    #[serde(default)]
    pub connections: Vec<SyncConnection>,
}

impl Default for AppConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("every field has a default")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludePattern {
    pub pattern: String,
    #[serde(default)]
    pub auto_removable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomExcludePatterns {
    #[serde(default)]
    pub added: Vec<ExcludePattern>,
    #[serde(default)]
    pub removed_defaults: Vec<String>,
}

pub fn config_dir() -> PathBuf {
    glib::user_config_dir().join("ripples")
}

pub fn data_dir() -> PathBuf {
    glib::user_data_dir().join("ripples")
}

/// Folders with Ripples' own files, relative to `root`, for those inside it.
pub fn own_dirs_in(root: &Path) -> Vec<String> {
    let real = |p: PathBuf| p.canonicalize().unwrap_or(p);
    let app = real(glib::home_dir()).join(".var/app/net.dunevent.Ripples");
    dirs_in(&real(root.to_path_buf()), &[app, real(config_dir()), real(data_dir())])
}

/// The folder with other apps' data, relative to `root`, if Flatpak hides its contents.
pub fn no_access_in(root: &Path) -> Option<String> {
    let info = glib::KeyFile::new();
    info.load_from_file("/.flatpak-info", glib::KeyFileFlags::NONE).ok()?;
    let granted = info.string("Context", "filesystems").unwrap_or_default();
    if granted.split(';').any(|f| f.split(':').next() == Some("~/.var/app")) {
        return None;
    }
    let real = |p: PathBuf| p.canonicalize().unwrap_or(p);
    let app = real(glib::home_dir()).join(".var/app");
    dirs_in(&real(root.to_path_buf()), &[app]).into_iter().next()
}

fn dirs_in(root: &Path, dirs: &[PathBuf]) -> Vec<String> {
    dirs.iter()
        .filter_map(|d| if root.starts_with(d) { Some(String::new()) } else { d.strip_prefix(root).ok().map(|r| r.to_string_lossy().into_owned()) })
        .collect()
}

/// A file that fails to parse is kept as `<name>.corrupted` and defaults are used.
fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(text) = std::fs::read_to_string(path) else { return T::default() };
    match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            let mut backup = path.as_os_str().to_owned();
            backup.push(".corrupted");
            let _ = std::fs::rename(path, &backup);
            eprintln!("{} failed to parse ({e}); kept as {}", path.display(), PathBuf::from(backup).display());
            T::default()
        }
    }
}

fn save_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(v).map_err(std::io::Error::other)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl AppConfig {
    pub fn path() -> PathBuf {
        config_dir().join("config.json")
    }

    pub fn load_from(path: &Path) -> Self {
        let mut c: Self = load_json(path);
        // Earlier versions stored the limit in MiB steps; keep the number the user entered.
        let mib = 1024 * 1024;
        if c.max_file_size_bytes.is_multiple_of(mib) && !c.max_file_size_bytes.is_multiple_of(MB) {
            c.max_file_size_bytes = c.max_file_size_bytes / mib * MB;
        }
        c
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        save_json(path, self)
    }

    pub fn remote_poll_interval_secs(&self) -> u32 {
        self.remote_poll_interval_minutes.clamp(MIN_REMOTE_POLL_INTERVAL_MINUTES, MAX_REMOTE_POLL_INTERVAL_MINUTES) * 60
    }

    pub fn active_connections(&self) -> impl Iterator<Item = &SyncConnection> {
        let active = self.active_account_id.clone();
        self.connections.iter().filter(move |c| c.enabled && Some(&c.account_id) == active.as_ref())
    }
}

impl CustomExcludePatterns {
    pub fn path() -> PathBuf {
        config_dir().join("custom-exclude-patterns.json")
    }

    pub fn load_from(path: &Path) -> Self {
        load_json(path)
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        save_json(path, self)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_client_files_are_excluded() {
        let hit = |n: &str| DEFAULT_EXCLUDE_PATTERNS.iter().any(|(p, _)| crate::pattern::matches_pattern(p, n, n, false));
        for n in [".sync_1a2b.db", ".sync_1a2b.db-wal", "._sync_1a2b.db", ".nextcloudsync.log", ".nextcloudsync.log.1", "a.afphoto~lock~"] {
            assert!(hit(n), "{n}");
        }
        assert!(!hit("sync_notes.db") && !hit("photo.afphoto"));
    }

    #[test]
    fn own_dirs_relative_to_a_root() {
        let own = [PathBuf::from("/home/u/.var/app/R")];
        assert_eq!(dirs_in(Path::new("/home/u"), &own), [".var/app/R"]);
        assert_eq!(dirs_in(Path::new("/home/u/.var/app/R/data"), &own), [""]);
        assert!(dirs_in(Path::new("/home/u/Documents"), &own).is_empty());
    }
}
