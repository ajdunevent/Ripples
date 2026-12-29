//! What the daemon and the UI share: config files and D-Bus payloads.

pub mod config;
pub mod pattern;

use serde::{Deserialize, Serialize};

pub const BUS_NAME: &str = "net.dunevent.Ripples.Daemon";
pub const OBJECT_PATH: &str = "/net/dunevent/Ripples/Daemon";
pub const INTERFACE: &str = "net.dunevent.Ripples.Daemon1";

/// Written by Flatpak into the files of a version it has replaced.
pub const REPLACED_MARKER: &str = "/app/.updated";

/// Whether version `a` comes before `b`. An empty one, as services before 0.3.0 report, is oldest.
pub fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    parts(a) < parts(b)
}

/// The commit of the Flatpak this process runs in.
pub fn flatpak_commit() -> Option<String> {
    let info = glib::KeyFile::new();
    info.load_from_file("/.flatpak-info", glib::KeyFileFlags::NONE).ok()?;
    info.string("Instance", "app-commit").ok().map(|s| s.to_string())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnStatus {
    pub id: String,
    pub name: String,
    pub local_path: String,
    pub syncing: bool,
    /// The round has finished scanning and is changing files.
    #[serde(default)]
    pub changing: bool,
    /// Files this round uploads and downloads, and how many of them are done.
    #[serde(default)]
    pub to_upload: u64,
    #[serde(default)]
    pub to_download: u64,
    #[serde(default)]
    pub transferred: u64,
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    pub errors: Vec<(String, String)>,
    pub skipped: Vec<SkipInfo>,
    pub conflicts: usize,
    /// Deletes waiting for the user.
    pub held: Vec<HeldGroup>,
    /// Paths with a user choice still being carried out.
    #[serde(default)]
    pub waiting: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkipInfo {
    pub path: String,
    /// name, too-large, one-way, or permission
    pub kind: String,
    pub detail: String,
    /// For name issues: a close name the server accepts.
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeldGroup {
    /// path (the path itself), contents (everything inside the folder at `path`), files (some
    /// files directly inside `path`), or everything (everything in the connection)
    pub kind: String,
    pub path: String,
    /// local (deleted on this device) or remote (deleted on the server)
    pub deleted_on: String,
    pub files: u64,
    pub members: Vec<HeldDelete>,
    /// Why it may not be deleted at all: not-mounted, different-disk, or no-access
    #[serde(default)]
    pub away: Option<String>,
}

/// How the UI names a folder that is away, for a `HeldGroup::away` value.
pub fn away_title(away: &str, path: &str, conn_name: &str) -> String {
    let folder = if path.is_empty() { conn_name } else { path.rsplit('/').next().unwrap_or(path) };
    match away {
        "not-mounted" => format!("{folder} isn't mounted"),
        "different-disk" => format!("{folder} is a different disk"),
        _ => "No access to .var/app".into(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HeldDelete {
    pub path: String,
    pub is_dir: bool,
    /// local (deleted on this device) or remote (deleted on the server)
    pub deleted_on: String,
    /// Synced files at or under `path`.
    pub files: u64,
    /// Some of the server entries this device excludes that would be deleted along with it, and how
    /// many there are.
    #[serde(default)]
    pub excluded: Vec<String>,
    #[serde(default)]
    pub excluded_total: u64,
    #[serde(default)]
    pub away: Option<String>,
    #[serde(default)]
    pub stuck: Option<Stuck>,
}

/// An item deleted on the server that can't be moved to the trash here.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stuck {
    /// It can still be deleted permanently.
    pub deletable: bool,
    /// It can be uploaded again.
    pub readable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    /// The daemon's own version and Flatpak commit; empty before 0.3.0.
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub commit: Option<String>,
    /// idle, syncing, paused, held, offline, no-account, error
    pub state: String,
    pub active_account_id: Option<String>,
    /// Cached server colors for the active account; left out while `apply_server_theming` is off.
    pub theme: Option<config::ServerTheme>,
    /// The active account's server offers theming, whether or not it is applied.
    #[serde(default)]
    pub server_theming: bool,
    pub reason: Option<String>,
    pub account: Option<String>,
    pub server_version: Option<String>,
    pub push: bool,
    /// The file the daemon is logging to.
    #[serde(default)]
    pub log_file: Option<String>,
    /// The account error needs the user to sign in again.
    #[serde(default)]
    pub sign_in_needed: bool,
    pub connections: Vec<ConnStatus>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountInfo {
    pub id: String,
    /// direct or goa
    pub source: String,
    pub provider: String,
    pub label: String,
    /// Why it can't be used right now.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountList {
    pub active: Option<String>,
    pub accounts: Vec<AccountInfo>,
    pub goa_available: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConflictInfo {
    pub connection: String,
    pub path: String,
    /// both-changed, both-new, type-mismatch, read-only, local-read-only
    pub kind: String,
    pub detected_at: i64,
    /// Values accepted by `Resolve`.
    pub resolutions: Vec<String>,
}


#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SideInfo {
    pub exists: bool,
    pub is_dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: Option<i64>,
}

/// Both copies of a conflicted path as they are now.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConflictSides {
    pub local: SideInfo,
    pub remote: SideInfo,
}

#[cfg(test)]
mod tests {
    use super::older;

    #[test]
    fn version_order() {
        assert!(older("0.1.9", "0.1.10") && older("", "0.2.4") && older("0.2.4", "0.3.0"));
        assert!(!older("0.1.10", "0.1.9") && !older("0.2.4", "0.2.4") && !older("1.0.0", "0.9.9"));
    }
}
