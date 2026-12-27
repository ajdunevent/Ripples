//! Replacing a running daemon with another version of it.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use glib::variant::ToVariant;
use ripples_ipc::{ConnStatus, HeldDelete, Status, BUS_NAME, INTERFACE, OBJECT_PATH};
use serde::{Deserialize, Serialize};

const FLATPAK_PORTAL: &str = "org.freedesktop.portal.Flatpak";
const FLATPAK_PATH: &str = "/org/freedesktop/portal/Flatpak";
/// FLATPAK_SPAWN_FLAGS_LATEST_VERSION
const SPAWN_LATEST_VERSION: u32 = 1 << 1;
const OLD_VERSION_POLL: Duration = Duration::from_secs(2);

/// What the daemon keeps only in memory and its replacement needs.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub paused: bool,
    pub connections: BTreeMap<String, ConnState>,
    /// Shown notifications by key, with their server ids.
    pub shown: HashMap<String, u32>,
    pub links: HashMap<String, String>,
    pub newest_notification: Option<i64>,
    pub unreachable_secs: Option<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnState {
    pub held: Vec<HeldDelete>,
    /// Decided deletions not carried out yet.
    pub approve: Vec<String>,
    pub keep_excluded: Vec<String>,
    pub restore: Vec<String>,
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    pub errors: Vec<(String, String)>,
}

impl From<&ConnStatus> for ConnState {
    fn from(c: &ConnStatus) -> Self {
        ConnState {
            held: c.held.iter().flat_map(|g| g.members.iter().cloned()).collect(),
            last_sync: c.last_sync,
            last_error: c.last_error.clone(),
            errors: c.errors.clone(),
            ..Default::default()
        }
    }
}

async fn call(bus: &gio::DBusConnection, method: &str, timeout_ms: i32) -> Result<String, glib::Error> {
    let v = bus.call_future(Some(BUS_NAME), OBJECT_PATH, INTERFACE, method, None, None, gio::DBusCallFlags::NO_AUTO_START, timeout_ms).await?;
    Ok(v.get::<(String,)>().map(|(s,)| s).unwrap_or_default())
}

async fn status(bus: &gio::DBusConnection) -> Result<Status, String> {
    let text = call(bus, "GetStatus", 60_000).await.map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// Waits for the running daemon to reach a safe moment and returns its state. An error means
/// there is nothing to replace.
pub async fn take(bus: &gio::DBusConnection) -> Result<(State, String), String> {
    let s = status(bus).await?;
    if s.version == env!("CARGO_PKG_VERSION") && s.commit == ripples_ipc::flatpak_commit() {
        return Err("this version is already running".into());
    }
    let version = s.version.clone();
    let state = match call(bus, "HandOver", i32::MAX).await {
        Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
        Err(e) if e.matches(gio::DBusError::UnknownMethod) => take_from_old(bus, s).await,
        Err(e) => Err(e.to_string()),
    };
    state.map(|s| (s, version))
}

/// 0.2.3 and older have no `HandOver`; their status holds part of the state.
async fn take_from_old(bus: &gio::DBusConnection, mut s: Status) -> Result<State, String> {
    while s.connections.iter().any(|c| c.syncing || !c.waiting.is_empty()) {
        glib::timeout_future(OLD_VERSION_POLL).await;
        s = status(bus).await?;
    }
    Ok(from_status(&s))
}

fn from_status(s: &Status) -> State {
    let mut shown: HashMap<String, u32> = s
        .connections
        .iter()
        .flat_map(|c| c.held.iter().map(|g| (format!("mass-delete:{}{}", c.id, if g.away.is_some() { ":away" } else { "" }), 0)))
        .collect();
    if s.connections.iter().any(|c| c.conflicts > 0) {
        shown.insert("conflicts".into(), 0);
    }
    if s.sign_in_needed {
        shown.insert("account".into(), 0);
    }
    let connections = s.connections.iter().map(|c| (c.id.clone(), c.into())).collect();
    State { paused: s.state == "paused", connections, shown, ..Default::default() }
}

pub async fn has_owner(bus: &gio::DBusConnection) -> bool {
    bus.call_future(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        Some(&(BUS_NAME,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        5_000,
    )
    .await
    .ok()
    .and_then(|v| v.get::<(bool,)>())
    .is_some_and(|(b,)| b)
}

/// Starts the installed version of the daemon in a sandbox of its own.
pub async fn spawn_installed(bus: &gio::DBusConnection) -> Result<(), String> {
    let bytes = |s: &str| s.bytes().chain([0]).collect::<Vec<u8>>();
    let args = glib::Variant::tuple_from_iter([
        bytes("/").to_variant(),
        vec![bytes("ripples-daemon"), bytes("--takeover")].to_variant(),
        HashMap::<u32, glib::variant::Handle>::new().to_variant(),
        HashMap::<String, String>::new().to_variant(),
        SPAWN_LATEST_VERSION.to_variant(),
        glib::VariantDict::new(None).end(),
    ]);
    bus.call_future(Some(FLATPAK_PORTAL), FLATPAK_PATH, FLATPAK_PORTAL, "Spawn", Some(&args), None, gio::DBusCallFlags::NONE, 30_000)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ripples_ipc::HeldGroup;

    #[test]
    fn state_from_an_old_status() {
        let conn = ConnStatus { id: "a".into(), conflicts: 1, held: vec![HeldGroup { members: vec![HeldDelete { path: "x".into(), ..Default::default() }], ..Default::default() }], ..Default::default() };
        let st = from_status(&Status { state: "paused".into(), connections: vec![conn], ..Default::default() });
        assert_eq!(st.connections["a"].held[0].path, "x");
        assert!(st.paused && st.shown.contains_key("mass-delete:a") && st.shown.contains_key("conflicts") && !st.shown.contains_key("account"));
        assert_eq!(from_status(&Status { state: "idle".into(), ..Default::default() }), State::default());
    }

    #[test]
    fn state_tolerates_other_versions() {
        let st: State = serde_json::from_str(r#"{"paused":true,"added_later":1}"#).unwrap();
        assert!(st.paused && st.connections.is_empty());
    }
}
