//! What the daemon and the UI share: config files and D-Bus payloads.

pub mod config;
pub mod pattern;

use serde::{Deserialize, Serialize};

pub const BUS_NAME: &str = "net.dunevent.Ripples.Daemon";
pub const OBJECT_PATH: &str = "/net/dunevent/Ripples/Daemon";
pub const INTERFACE: &str = "net.dunevent.Ripples.Daemon1";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnStatus {
    pub id: String,
    pub name: String,
    pub local_path: String,
    pub syncing: bool,
    /// The round has finished scanning and is changing files.
    #[serde(default)]
    pub changing: bool,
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeldDelete {
    pub path: String,
    pub is_dir: bool,
    /// local (deleted on this device) or remote (deleted on the server)
    pub deleted_on: String,
    /// Synced files at or under `path`.
    pub files: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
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
