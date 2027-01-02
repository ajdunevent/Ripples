use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{abortable, AbortHandle};
use gio::prelude::{FileExt, FileMonitorExt};
use ripples_core::account::{self, NamePolicy, ServerInfo};
use ripples_core::dav::{DavClient, Endpoint};
use ripples_core::engine::{ConnectionSpec, DeletedOn, Done, Engine, HeldGroupKind, Report, Resolution, RoundError, RoundOptions, TransferProgress, Tuning};
use ripples_core::exclude::{Rules, NO_SYNC_FILENAME};
use ripples_core::journal::{self, Journal, SkipKind};
use ripples_core::mounts::Away;
pub use ripples_ipc::{AccountInfo, AccountList, ConflictInfo, ConflictSides, ConnStatus, HeldDelete, HeldGroup, SideInfo, SkipInfo, Status, Stuck};

use crate::accounts::{self, Kind};
use crate::config::{data_dir, AppConfig, CustomExcludePatterns, SyncConnection};
use crate::log::Log;
use crate::policy::{self, Policy};
use crate::{handover, route};
use crate::push::{Push, PushEvent};
use crate::watch::{Change, Watcher};

const LOCAL_DEBOUNCE: Duration = Duration::from_secs(3);
const REMOTE_DEBOUNCE: Duration = Duration::from_secs(2);
const FULL_SCAN_EVERY: Duration = Duration::from_secs(6 * 3600);
const ACCOUNT_RETRY: Duration = Duration::from_secs(60);
const OWN_CHANGE_WINDOW: Duration = Duration::from_secs(30);
/// With notify_push connected, polling is a rare safety net.
const PUSH_POLL_MULTIPLIER: f64 = 32.0;
const BATTERY_POLL_MULTIPLIER: f64 = 1.5;
/// How long the server may be unreachable while the device is online before the user hears of it.
const UNREACHABLE_NOTICE: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy)]
enum Category {
    Server,
    Conflicts,
    Deletions,
    SignIn,
    Connection,
}

#[derive(Default)]
struct Pending {
    any: bool,
    full: bool,
    dirty: HashSet<String>,
    /// Runs despite a pause or a metered or power-saver hold.
    force: bool,
    /// The user asked, so files that change all the time go too.
    now: bool,
}

/// What one round left behind, for callers waiting on it.
#[derive(Clone)]
struct RoundOutcome {
    errors: Vec<(String, String)>,
    /// Paths with work deferred to a later round.
    deferred: Vec<String>,
    retry_after: Option<Duration>,
}

/// How long a replacement has to claim the bus name after it gets the state.
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(15);
/// Flatpak is still finishing the update when the marker appears.
const UPDATE_SETTLE: Duration = Duration::from_secs(5);
/// How long a switch to another version waits for a round in progress before stopping it.
const SWITCH_LIMIT: Duration = Duration::from_secs(600);
/// How often the number of transferred files is sent to the window.
const COUNT_INTERVAL: Duration = Duration::from_secs(1);
const UPDATE_RETRY: Duration = Duration::from_secs(3600);
/// Attempts at a resolution before it is reported as failed, and the wait between them.
const SLOW_ROUND: Duration = Duration::from_secs(2);
const APPLY_ATTEMPTS: u32 = 3;
const APPLY_RETRY_WAIT: Duration = Duration::from_secs(5);
/// Rounds a resolution may wait on deferred work (upload and deletion gates) before giving up.
const APPLY_MAX_DEFERRALS: u32 = 20;

fn resolution_name(r: Resolution) -> &'static str {
    match r {
        Resolution::KeepLocal => "keep-local",
        Resolution::KeepRemote => "keep-remote",
        Resolution::KeepBoth => "keep-both",
        Resolution::KeepBothRenameRemote => "rename-remote",
    }
}

fn kind_name(k: journal::ConflictKind) -> &'static str {
    match k {
        journal::ConflictKind::BothChanged => "both-changed",
        journal::ConflictKind::BothNew => "both-new",
        journal::ConflictKind::TypeMismatch => "type-mismatch",
        journal::ConflictKind::ReadOnly => "read-only",
        journal::ConflictKind::LocalReadOnly => "local-read-only",
    }
}

/// The first error at or under one of `paths`.
fn error_under(o: &RoundOutcome, paths: &[String]) -> Option<String> {
    o.errors.iter().find(|(p, _)| paths.iter().any(|x| p == x || p.starts_with(&format!("{x}/")))).map(|(p, e)| format!("{p}: {e}"))
}

fn background_message(s: &Status) -> String {
    let issues: usize = s.connections.iter().map(|c| c.conflicts + c.errors.len() + c.held.len() + c.skipped.iter().filter(|k| k.kind == "name").count()).sum();
    match s.state.as_str() {
        "no-account" => "No account set up".into(),
        "error" if s.reason.as_deref() == Some("starting") => String::new(),
        "error" if s.sign_in_needed => "Needs you to sign in again".into(),
        "error" => "Can't connect to the server".into(),
        "paused" => "Paused".into(),
        "offline" => "Waiting for a network connection".into(),
        "held" if s.reason.as_deref().is_some_and(|r| r.contains("metered")) => match network_name(s.reason.as_deref()) {
            Some(n) => format!("Paused on a metered connection ({n})"),
            None => "Paused on a metered connection".into(),
        },
        "held" => "Paused in power saver mode".into(),
        "syncing" => "Syncing".into(),
        _ if issues > 0 => count(issues, "sync issue", "sync issues"),
        _ => "Up to date".into(),
    }
}

type ChoiceWaiter = futures_channel::oneshot::Sender<Result<&'static str, String>>;

/// The connection name a metered hold reason ends with, in parentheses.
fn network_name(reason: Option<&str>) -> Option<&str> {
    reason?.strip_suffix(')')?.rsplit_once(" (").map(|(_, n)| n)
}

fn under_or_at(p: &str, dir: &str) -> bool {
    dir.is_empty() || p == dir || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// Deleted files, or the folders when only empty ones went.
fn deleted(files: u32, items: u32) -> String {
    if files > 0 { count(files as usize, "file", "files") } else { count(items as usize, "empty folder", "empty folders") }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "Uploaded 3, deleted 9 files on the server, 1 new conflict", leaving out zeros.
fn round_summary(r: &Report) -> String {
    let mut parts = Vec::new();
    let mut add = |n: usize, text: String| {
        if n > 0 {
            parts.push(text);
        }
    };
    add(r.uploads as usize, format!("uploaded {}", r.uploads as usize));
    add(r.downloads as usize, format!("downloaded {}", r.downloads as usize));
    add(r.remote_mkdirs as usize, format!("created {} on the server", count(r.remote_mkdirs as usize, "folder", "folders")));
    add(r.local_mkdirs as usize, format!("created {} on this device", count(r.local_mkdirs as usize, "folder", "folders")));
    add(r.remote_deletes as usize, format!("deleted {} on the server", deleted(r.remote_deleted_files, r.remote_deletes)));
    add(r.local_deletes as usize, format!("deleted {} on this device", deleted(r.local_deleted_files, r.local_deletes)));
    add(r.moves.len(), format!("moved {}", r.moves.len()));
    add(r.new_conflicts.len(), count(r.new_conflicts.len(), "new conflict", "new conflicts"));
    if parts.is_empty() {
        return "Recorded as synced".into();
    }
    sentence(&parts.join(", "))
}

fn open_url(url: String) {
    glib::spawn_future_local(async move {
        let _ = gio::AppInfo::launch_default_for_uri_future(&url, None::<&gio::AppLaunchContext>).await;
    });
}

fn sentence(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn deleted_on_name(d: DeletedOn) -> String {
    if d == DeletedOn::Local { "local".into() } else { "remote".into() }
}

fn held_delete(h: &ripples_core::engine::HeldDelete) -> HeldDelete {
    HeldDelete { path: h.path.clone(), is_dir: h.is_dir, deleted_on: deleted_on_name(h.deleted_on), files: h.files, excluded: h.excluded.clone(), excluded_total: h.excluded_total, away: h.away.map(away_name), stuck: h.stuck.map(|s| Stuck { deletable: s.deletable, readable: s.readable }) }
}

fn away_name(a: Away) -> String {
    match a {
        Away::NotMounted => "not-mounted",
        Away::DifferentDisk => "different-disk",
        Away::NoAccess => "no-access",
    }
    .into()
}

fn held_from(h: &HeldDelete) -> ripples_core::engine::HeldDelete {
    let deleted_on = if h.deleted_on == "local" { DeletedOn::Local } else { DeletedOn::Remote };
    let away = [Away::NotMounted, Away::DifferentDisk, Away::NoAccess].into_iter().find(|a| h.away.as_deref() == Some(&away_name(*a)));
    ripples_core::engine::HeldDelete { path: h.path.clone(), is_dir: h.is_dir, deleted_on, files: h.files, excluded: h.excluded.clone(), excluded_total: h.excluded_total, away, stuck: h.stuck.map(|s| ripples_core::engine::Stuck { deletable: s.deletable, readable: s.readable }) }
}

fn held_groups(engine: &Engine) -> Vec<HeldGroup> {
    engine
        .held_groups()
        .into_iter()
        .map(|g| HeldGroup {
            kind: match g.kind {
                HeldGroupKind::Path => "path",
                HeldGroupKind::Contents => "contents",
                HeldGroupKind::Files => "files",
                HeldGroupKind::Everything => "everything",
            }
            .into(),
            path: g.path,
            deleted_on: deleted_on_name(g.deleted_on),
            files: g.files,
            members: g.members.iter().map(held_delete).collect(),
            away: g.away.map(away_name),
        })
        .collect()
}

fn skip_infos(engine: &Engine, names: &NamePolicy) -> Vec<SkipInfo> {
    engine
        .skipped()
        .into_iter()
        .map(|s| SkipInfo {
            suggestion: (s.kind == SkipKind::Name).then(|| names.suggestion(ripples_core::dav::path::file_name(&s.path))).flatten(),
            kind: s.kind.as_str().into(),
            path: s.path,
            detail: s.detail,
        })
        .collect()
}

fn side_info<T>(v: Option<T>, f: impl Fn(&T) -> (bool, u64, Option<i64>)) -> SideInfo {
    match v {
        Some(x) => {
            let (is_dir, size, mtime) = f(&x);
            SideInfo { exists: true, is_dir, size, mtime }
        }
        None => SideInfo::default(),
    }
}

struct Conn {
    cfg: SyncConnection,
    engine: Engine,
    running: Cell<bool>,
    pending: RefCell<Pending>,
    timer: RefCell<Option<glib::SourceId>>,
    /// Kept until no held delete overlaps them, since a folder's parts can take several rounds.
    approve_deletes: RefCell<Vec<String>>,
    keep_excluded: RefCell<Vec<String>>,
    restore_deletes: RefCell<Vec<String>>,
    status: RefCell<ConnStatus>,
    /// Told the outcome of the next round that starts.
    abort: RefCell<Option<AbortHandle>>,
    held_back_timer: RefCell<Option<glib::SourceId>>,
    waiters: RefCell<Vec<futures_channel::oneshot::Sender<Result<RoundOutcome, String>>>>,
}

type StatusHandler = Box<dyn Fn(&Status)>;
type ProgressHandler = Rc<dyn Fn(&str, &TransferProgress)>;
type LoginHandler = Box<dyn Fn(Result<String, String>)>;

enum AccountState {
    None(String),
    Ready { label: String, info: Box<Option<ServerInfo>> },
}

/// Marks work a handover has to wait for; dropping it rechecks whether one can go ahead.
pub struct Busy(Weak<Service>);

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(s) = self.0.upgrade() {
            s.busy.set(s.busy.get() - 1);
            s.settle();
        }
    }
}

pub struct Service {
    me: RefCell<Weak<Service>>,
    busy: Cell<u32>,
    /// Set once the state is handed over or the daemon is quitting: nothing new starts.
    frozen: Cell<bool>,
    /// Replacements waiting for a safe moment.
    takers: RefCell<Vec<futures_channel::oneshot::Sender<String>>>,
    /// State from a replaced daemon that applies once its connections are up.
    carried: RefCell<handover::State>,
    commit: Option<String>,
    window_open: Cell<bool>,
    update_installed: Cell<bool>,
    update_ready: Cell<bool>,
    /// The installed version was started and hasn't asked for the state yet.
    switch_started: Cell<bool>,
    switch_timer: RefCell<Option<glib::SourceId>>,
    /// `SWITCH_LIMIT` has passed: no rounds at all until the switch is over.
    switch_now: Cell<bool>,
    update_tried: Cell<bool>,
    update_monitor: RefCell<Option<gio::FileMonitor>>,
    pub log: Rc<Log>,
    bus: gio::DBusConnection,
    background_message: RefCell<String>,
    choices: RefCell<std::collections::HashMap<(String, String), Vec<ChoiceWaiter>>>,
    sign_in_needed: Cell<bool>,
    config: RefCell<AppConfig>,
    config_path: PathBuf,
    patterns: RefCell<CustomExcludePatterns>,
    account: RefCell<AccountState>,
    client: RefCell<Option<Rc<DavClient>>>,
    conns: RefCell<BTreeMap<String, Rc<Conn>>>,
    watcher: Watcher,
    policy: RefCell<Option<Policy>>,
    push: RefCell<Option<Push>>,
    push_up: Cell<bool>,
    user_paused: Cell<bool>,
    poll_timer: RefCell<Option<glib::SourceId>>,
    retry_account: RefCell<Option<glib::SourceId>>,
    generation: Cell<u64>,
    on_status: RefCell<Option<StatusHandler>>,
    on_progress: RefCell<Option<ProgressHandler>>,
    on_login: RefCell<Option<LoginHandler>>,
    login_cancel: RefCell<Option<Rc<Cell<bool>>>>,
    notifier: RefCell<Option<crate::notify::Notifier>>,
    /// Server file ids this daemon changed recently, to skip the push echoes of its own writes.
    own_fileids: RefCell<std::collections::HashMap<String, std::time::Instant>>,
    on_config: RefCell<Option<Box<dyn Fn()>>>,
    /// Notices that arrived during a round, judged once the round's writes are known.
    deferred_push: RefCell<Vec<Option<Vec<String>>>>,
    on_battery: Cell<bool>,
    hashing: Cell<bool>,
    stop_hashing: Arc<AtomicBool>,
    names: RefCell<NamePolicy>,
    /// Server, login, and password for the notifications app, when the server has it.
    notify_creds: RefCell<Option<(String, String, zeroize::Zeroizing<String>)>>,
    /// Newest server notification already seen.
    notify_seen: Cell<i64>,
    notify_links: RefCell<std::collections::HashMap<String, String>>,
    /// The server's notifications at the last fetch, by key.
    notify_list: RefCell<std::collections::HashMap<String, account::ServerNotification>>,
    /// Set while the server can't be reached although the device is online.
    unreachable_since: Cell<Option<std::time::Instant>>,
    /// Metered state of the device the server is reached over, when NetworkManager knows it.
    route: RefCell<Option<route::Route>>,
}

fn now_unix() -> i64 {
    glib::real_time() / 1_000_000
}

fn journal_path(conn_id: &str) -> PathBuf {
    data_dir().join("journals").join(format!("{conn_id}.sqlite3"))
}

impl Service {
    pub fn new(bus: gio::DBusConnection, log: Rc<Log>) -> Rc<Service> {
        let config_path = AppConfig::path();
        let svc = Rc::new_cyclic(|weak: &Weak<Service>| {
            let w = weak.clone();
            let watcher = Watcher::new(move |conn, change| {
                if let Some(s) = w.upgrade() {
                    s.local_change(conn, change);
                }
            })
            .expect("inotify unavailable");
            Service {
                me: RefCell::new(weak.clone()),
                busy: Cell::new(0),
                frozen: Cell::new(false),
                takers: RefCell::default(),
                carried: RefCell::default(),
                commit: ripples_ipc::flatpak_commit(),
                window_open: Cell::new(true),
                update_installed: Cell::new(false),
                update_ready: Cell::new(false),
                switch_started: Cell::new(false),
                switch_timer: RefCell::default(),
                switch_now: Cell::new(false),
                update_tried: Cell::new(false),
                update_monitor: RefCell::default(),
                log,
                bus,
                background_message: RefCell::default(),
                choices: RefCell::default(),
                sign_in_needed: Cell::new(false),
                config: RefCell::new(AppConfig::load_from(&config_path)),
                config_path,
                patterns: RefCell::new(CustomExcludePatterns::load_from(&CustomExcludePatterns::path())),
                account: RefCell::new(AccountState::None("starting".into())),
                client: RefCell::default(),
                conns: RefCell::default(),
                watcher,
                policy: RefCell::default(),
                push: RefCell::default(),
                push_up: Cell::new(false),
                user_paused: Cell::new(false),
                poll_timer: RefCell::default(),
                retry_account: RefCell::default(),
                generation: Cell::new(0),
                on_status: RefCell::default(),
                on_progress: RefCell::default(),
                on_login: RefCell::default(),
                login_cancel: RefCell::default(),
                notifier: RefCell::default(),
                own_fileids: RefCell::default(),
                deferred_push: RefCell::default(),
                on_config: RefCell::default(),
                on_battery: Cell::new(false),
                hashing: Cell::new(false),
                stop_hashing: Arc::default(),
                names: RefCell::default(),
                notify_creds: RefCell::default(),
                notify_seen: Cell::new(i64::MAX),
                notify_links: RefCell::default(),
                notify_list: RefCell::default(),
                unreachable_since: Cell::new(None),
                route: RefCell::default(),
            }
        });
        let w = Rc::downgrade(&svc);
        let was_online = Rc::new(Cell::new(true));
        *svc.policy.borrow_mut() = Some(Policy::new(move |c| {
            if let Some(s) = w.upgrade() {
                s.log.debug(format!("conditions: {c:?}"));
                // Also what a resume from suspend looks like; the server may have changed meanwhile.
                if c.online && !was_online.replace(c.online) {
                    s.request_all(false);
                }
                was_online.set(c.online);
                if !c.online {
                    s.reachable();
                }
                if c.online {
                    if let Some(p) = s.push.borrow().as_ref() {
                        p.reconnect_now();
                    }
                }
                s.refresh_route();
                s.kick_all();
                s.emit_status();
            }
        }));
        {
            let log = svc.log.clone();
            let w = Rc::downgrade(&svc);
            let n = crate::notify::Notifier::new(&svc.bus, svc.log.clone(), move |key, button| {
                let Some(s) = w.upgrade() else { return };
                if let Some(i) = button {
                    return s.answer(key, i);
                }
                let link = s.notify_links.borrow().get(key).cloned();
                match link {
                    Some(url) => open_url(url),
                    None => crate::notify::open_ui(&log, Some(key)),
                }
            });
            *svc.notifier.borrow_mut() = Some(n);
        }
        svc.watch_window();
        svc.watch_updates();
        svc.watch_mounts();
        {
            let w = Rc::downgrade(&svc);
            policy::watch_battery(move |b| {
                if let Some(s) = w.upgrade() {
                    s.set_on_battery(b);
                }
            });
        }
        let w = Rc::downgrade(&svc);
        glib::timeout_add_local(FULL_SCAN_EVERY, move || {
            match w.upgrade() {
                Some(s) => {
                    s.request_all(true);
                    glib::ControlFlow::Continue
                }
                None => glib::ControlFlow::Break,
            }
        });
        svc
    }

    fn notify(&self, category: Category, key: &str, summary: &str, body: &str) {
        let cfg = self.config.borrow();
        let wanted = match category {
            Category::Server => cfg.notify_server,
            Category::Conflicts => cfg.notify_conflicts,
            Category::Deletions => cfg.notify_deletions,
            Category::SignIn => cfg.notify_sign_in,
            Category::Connection => cfg.notify_connection,
        };
        if cfg.notifications_enabled && wanted {
            if let Some(n) = self.notifier.borrow().as_ref() {
                let list = self.notify_list.borrow();
                let request = list.get(key);
                let buttons: Vec<&str> = request.map(|r| r.actions.iter().map(|a| a.label.as_str()).collect()).unwrap_or_default();
                n.show(key, summary, body, &buttons, request.is_some_and(|r| r.login_request));
            }
        }
    }

    /// Carries out button `i` of a server notification.
    fn answer(&self, key: &str, i: usize) {
        let Some(request) = self.notify_list.borrow().get(key).cloned() else { return };
        let Some(action) = request.actions.get(i).cloned() else { return };
        let Some(method) = action.method else { return open_url(action.url) };
        let Some((server, login, pass)) = self.notify_creds.borrow().clone() else { return };
        let (me, key) = (self.me(), key.to_string());
        let busy = self.busy();
        glib::spawn_future_local(async move {
            let r = account::run_action(&server, &login, &pass, &method, &action.url).await;
            drop(busy);
            me.log.info(format!("server notification \"{}\": {}{}", request.subject, action.label, match &r {
                Ok(()) => String::new(),
                Err(e) => format!(" failed: {e:?}"),
            }));
            match r {
                Ok(()) => me.forget_server_notification(&key),
                Err(account::ActionError::Gone) => {
                    me.forget_server_notification(&key);
                    me.notify(Category::Server, &format!("gone-{key}"), &request.subject, "This request has expired or was already answered.");
                    return;
                }
                Err(account::ActionError::Other(why)) => {
                    me.notify(Category::Server, &key, &request.subject, &format!("\u{201c}{}\u{201d} didn\u{2019}t work: {why}. Try again.", action.label));
                    return;
                }
            }
            me.fetch_server_notifications().await;
        });
    }

    fn forget_server_notification(&self, key: &str) {
        self.withdraw(key);
        self.notify_links.borrow_mut().remove(key);
        self.notify_list.borrow_mut().remove(key);
    }

    fn shown(&self, key: &str) -> bool {
        self.notifier.borrow().as_ref().is_some_and(|n| n.is_shown(key))
    }

    /// Notes that the server couldn't be reached; tells the user once it has lasted a while
    /// with the device online.
    fn unreachable(&self, why: &str) {
        let online = self.policy.borrow().as_ref().is_none_or(|p| p.conditions().online);
        if !online {
            self.reachable();
            return;
        }
        let since = *self.unreachable_since.get().get_or_insert_with(std::time::Instant::now);
        self.unreachable_since.set(Some(since));
        if since.elapsed() >= UNREACHABLE_NOTICE && !self.shown("connection") {
            self.notify(Category::Connection, "connection", "Ripples can't reach the server", &format!("{}. Syncing resumes once the server can be reached.", sentence(why)));
        }
    }

    fn reachable(&self) {
        if self.unreachable_since.take().is_some() {
            self.withdraw("connection");
        }
    }

    /// Shows server notifications newer than any seen, and withdraws those the server no longer
    /// has. The first fetch only records what's there, except for login requests.
    async fn fetch_server_notifications(&self) {
        let Some((server, login, pass)) = self.notify_creds.borrow().clone() else { return };
        if self.frozen.get() {
            return;
        }
        let _busy = self.busy();
        // Only these can be missing from the answer because the server dropped them.
        let before = self.notifier.borrow().as_ref().map(|n| n.shown()).unwrap_or_default();
        let list = match account::notifications(&server, &login, &pass).await {
            Ok(l) => l,
            Err(e) => {
                self.log.debug(format!("server notifications: {e}"));
                return;
            }
        };
        let seen = self.notify_seen.get();
        let newest = list.iter().map(|n| n.id).max().unwrap_or(0);
        for key in before.keys().filter(|k| k.strip_prefix("server:").and_then(|i| i.parse().ok()).is_some_and(|i: i64| !list.iter().any(|n| n.id == i))) {
            self.forget_server_notification(key);
        }
        self.notify_links.borrow_mut().retain(|k, _| self.shown(k));
        self.notify_list.borrow_mut().retain(|k, _| self.shown(k));
        // All of them: a daemon that took over has the shown ones without their buttons.
        for n in &list {
            let key = format!("server:{}", n.id);
            self.notify_links.borrow_mut().insert(key.clone(), n.link.clone().unwrap_or_else(|| server.clone()));
            self.notify_list.borrow_mut().insert(key, n.clone());
        }
        for n in list.iter().filter(|n| n.alert && if seen == i64::MAX { n.login_request } else { n.id > seen }) {
            let key = format!("server:{}", n.id);
            if !self.shown(&key) {
                self.notify(Category::Server, &key, &n.subject, &n.message);
            }
        }
        self.notify_seen.set(if seen == i64::MAX { newest } else { seen.max(newest) });
    }

    fn withdraw(&self, key: &str) {
        if let Some(n) = self.notifier.borrow().as_ref() {
            n.withdraw(key);
        }
    }

    fn watch_window(&self) {
        let (w1, w2) = (self.me.borrow().clone(), self.me.borrow().clone());
        // The watch lasts as long as the connection.
        let _ = gio::bus_watch_name_on_connection(
            &self.bus,
            "net.dunevent.Ripples",
            gio::BusNameWatcherFlags::NONE,
            move |_, _, _| {
                if let Some(s) = w1.upgrade() {
                    s.window_open.set(true);
                    if !s.switching() && !s.frozen.get() {
                        s.end_switch();
                    }
                }
            },
            move |_, _| {
                if let Some(s) = w2.upgrade() {
                    s.window_open.set(false);
                    s.settle();
                }
            },
        );
    }

    fn watch_updates(&self) {
        if !crate::autostart::in_flatpak() {
            return;
        }
        let marker = gio::File::for_path(ripples_ipc::REPLACED_MARKER);
        match marker.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) {
            Ok(m) => {
                let w = self.me.borrow().clone();
                m.connect_changed(move |_, _, _, _| {
                    if let Some(s) = w.upgrade() {
                        s.check_replaced();
                    }
                });
                *self.update_monitor.borrow_mut() = Some(m);
            }
            Err(e) => self.log.info(format!("updates won't be noticed: {e}")),
        }
        self.check_replaced();
    }

    fn watch_mounts(&self) {
        let file = match std::fs::File::open(ripples_core::mounts::MOUNTINFO) {
            Ok(f) => f,
            Err(e) => return self.log.info(format!("mounted disks won't be noticed: {e}")),
        };
        let w = self.me.borrow().clone();
        glib_unix::unix_fd_add_local(file.as_raw_fd(), glib::IOCondition::PRI, move |_, _| {
            let _open = &file;
            let Some(s) = w.upgrade() else { return glib::ControlFlow::Break };
            for c in s.conns.borrow().values() {
                let changed = c.engine.disks_changed();
                if changed.is_empty() {
                    continue;
                }
                for p in changed {
                    s.watcher.rewatch(&c.cfg.id, &p);
                }
                {
                    let mut p = c.pending.borrow_mut();
                    p.any = true;
                    p.full = true;
                }
                s.schedule(c, LOCAL_DEBOUNCE);
            }
            glib::ControlFlow::Continue
        });
    }

    fn check_replaced(&self) {
        if std::path::Path::new(ripples_ipc::REPLACED_MARKER).exists() && !self.update_installed.replace(true) {
            self.log.info("an update was installed; switching to it when idle and the window is closed");
            let me = self.me();
            glib::timeout_add_local_once(UPDATE_SETTLE, move || {
                me.update_ready.set(true);
                me.settle();
            });
        }
    }

    pub fn busy(&self) -> Busy {
        self.busy.set(self.busy.get() + 1);
        Busy(self.me.borrow().clone())
    }

    pub fn frozen(&self) -> bool {
        self.frozen.get()
    }

    /// Stops anything new from starting before the daemon quits.
    pub fn freeze(&self) {
        self.frozen.set(true);
    }

    /// The state for a replacement, once nothing is in progress.
    pub async fn hand_over(&self) -> Result<String, String> {
        let (tx, rx) = futures_channel::oneshot::channel();
        self.takers.borrow_mut().push(tx);
        self.settle();
        rx.await.map_err(|_| "not handed over".to_string())
    }

    /// Whether another version is waiting for this one to finish.
    fn switching(&self) -> bool {
        self.switch_started.get() || !self.takers.borrow().is_empty() || (self.update_ready.get() && !self.window_open.get() && !self.update_tried.get())
    }

    fn arm_switch_limit(&self) {
        if self.switch_timer.borrow().is_some() || self.switch_now.get() {
            return;
        }
        let me = self.me();
        *self.switch_timer.borrow_mut() = Some(glib::timeout_add_local_once(SWITCH_LIMIT, move || {
            me.switch_timer.borrow_mut().take();
            if !me.switching() || me.frozen.get() {
                return;
            }
            me.log.info("stopping the current sync to switch versions; the new version continues it");
            me.switch_now.set(true);
            for c in me.conns.borrow().values() {
                {
                    let mut p = c.pending.borrow_mut();
                    p.any = true;
                    p.full = true;
                }
                c.waiters.borrow_mut().clear();
                if let Some(a) = c.abort.borrow_mut().take() {
                    a.abort();
                }
            }
            me.settle();
        }));
    }

    /// Syncs again after a switch that didn't happen or no longer has to.
    fn end_switch(&self) {
        if let Some(t) = self.switch_timer.borrow_mut().take() {
            t.remove();
        }
        self.switch_now.set(false);
        self.kick_all();
    }

    /// Hands over, or switches to an installed update, if this is a safe moment.
    fn settle(&self) {
        if self.frozen.get() {
            return;
        }
        if self.busy.get() > 0 {
            if self.switching() {
                self.arm_switch_limit();
            }
            return;
        }
        let taker = self.takers.borrow_mut().pop();
        if let Some(tx) = taker {
            self.freeze();
            self.log.info("handing over to another version");
            let _ = tx.send(serde_json::to_string(&self.handover_state()).unwrap_or_default());
            let me = self.me();
            glib::timeout_add_local_once(HANDOVER_TIMEOUT, move || me.thaw());
            return;
        }
        if self.update_ready.get() && !self.window_open.get() && !self.update_tried.replace(true) {
            self.log.info("starting the installed version");
            self.switch_started.set(true);
            let me = self.me();
            glib::spawn_future_local(async move {
                if let Err(e) = handover::spawn_installed(&me.bus).await {
                    me.log.info(format!("couldn't start the installed version: {e}"));
                }
                glib::timeout_future(HANDOVER_TIMEOUT).await;
                me.switch_started.set(false);
                if !me.switching() && !me.frozen.get() {
                    me.end_switch();
                }
                glib::timeout_future(UPDATE_RETRY).await;
                me.update_tried.set(false);
                me.settle();
            });
        }
    }

    /// Carries on after a replacement took the state but not the bus name.
    fn thaw(&self) {
        self.log.info("the other version didn't take over; carrying on");
        self.frozen.set(false);
        self.end_switch();
        if self.client.borrow().is_none() {
            self.restart();
        } else {
            self.request_all(false);
        }
        self.settle();
    }

    fn handover_state(&self) -> handover::State {
        let mut st = self.carried.borrow().clone();
        st.paused = self.user_paused.get();
        for (id, c) in self.conns.borrow().iter() {
            let cs = handover::ConnState {
                held: c.engine.held().iter().map(held_delete).collect(),
                approve: c.approve_deletes.borrow().iter().cloned().collect(),
                keep_excluded: c.keep_excluded.borrow().clone(),
                restore: c.restore_deletes.borrow().iter().cloned().collect(),
                ..(&*c.status.borrow()).into()
            };
            st.connections.insert(id.clone(), cs);
        }
        st.shown = self.notifier.borrow().as_ref().map(|n| n.shown()).unwrap_or_default();
        st.links = self.notify_links.borrow().clone();
        if self.notify_seen.get() != i64::MAX {
            st.newest_notification = Some(self.notify_seen.get());
        }
        st.unreachable_secs = self.unreachable_since.get().map(|t| t.elapsed().as_secs());
        st
    }

    /// Takes over the state of the daemon this one replaces.
    pub fn adopt(&self, st: handover::State) {
        self.user_paused.set(st.paused);
        if let Some(n) = self.notifier.borrow().as_ref() {
            n.adopt(st.shown.clone());
        }
        *self.notify_links.borrow_mut() = st.links.clone();
        self.unreachable_since.set(st.unreachable_secs.and_then(|s| std::time::Instant::now().checked_sub(Duration::from_secs(s))));
        *self.carried.borrow_mut() = st;
    }

    fn me(&self) -> Rc<Service> {
        self.me.borrow().upgrade().expect("service alive")
    }

    pub fn set_status_handler(&self, f: impl Fn(&Status) + 'static) {
        *self.on_status.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_progress_handler(&self, f: impl Fn(&str, &TransferProgress) + 'static) {
        *self.on_progress.borrow_mut() = Some(Rc::new(f));
    }

    pub fn config(&self) -> AppConfig {
        self.config.borrow().clone()
    }

    /// Validates, saves, and applies a full config from the UI.
    pub fn set_config_handler(&self, f: impl Fn() + 'static) {
        *self.on_config.borrow_mut() = Some(Box::new(f));
    }

    fn config_changed(&self) {
        if let Some(f) = self.on_config.borrow().as_ref() {
            f();
        }
    }

    /// Saves a change the daemon made itself, without restarting anything.
    fn save_own_config(&self) {
        if let Err(e) = self.config.borrow().save_to(&self.config_path) {
            self.log.info(format!("saving config failed: {e}"));
        }
        self.config_changed();
    }

    fn cache_theme(&self, theme: Option<&account::Theme>) {
        let Some(id) = self.config.borrow().active_account_id.clone() else { return };
        let theme = theme.map(|t| crate::config::ServerTheme {
            background: t.background.clone(),
            background_text: t.background_text.clone(),
            primary: t.primary.clone(),
            primary_text: t.primary_text.clone(),
        });
        let mut cfg = self.config.borrow_mut();
        if cfg.cached_server_themes.get(&id) == theme.as_ref() {
            return;
        }
        match theme {
            Some(t) => cfg.cached_server_themes.insert(id, t),
            None => cfg.cached_server_themes.remove(&id),
        };
        drop(cfg);
        self.save_own_config();
    }

    /// Brings the login entry in line with config; `user_initiated` as in `autostart::apply`.
    pub fn apply_autostart(&self, user_initiated: bool) {
        let me = self.me();
        let enabled = self.config.borrow().launch_on_startup;
        glib::spawn_future_local(async move {
            if let Err(e) = crate::autostart::apply(&me.bus, enabled, user_initiated).await {
                me.log.info(format!("start at login: {e}"));
                if enabled && me.config.borrow().launch_on_startup {
                    me.config.borrow_mut().launch_on_startup = false;
                    me.save_own_config();
                }
            }
        });
    }

    pub fn set_config(&self, new: AppConfig) -> Result<(), String> {
        for c in &new.connections {
            for p in &c.excluded_subpaths {
                ripples_core::exclude::validate_pattern(p).map_err(|e| format!("{}: {p}: {e}", c.name))?;
            }
        }
        for (i, a) in new.connections.iter().enumerate() {
            for b in new.connections.iter().skip(i + 1) {
                if a.local_path.starts_with(&b.local_path) || b.local_path.starts_with(&a.local_path) {
                    return Err(format!("\"{}\" and \"{}\" overlap locally", a.name, b.name));
                }
                let (ra, rb) = (a.remote_subpath.trim_matches('/'), b.remote_subpath.trim_matches('/'));
                let nested = |x: &str, y: &str| y.is_empty() || x == y || x.starts_with(&format!("{y}/"));
                if a.account_id == b.account_id && (nested(ra, rb) || nested(rb, ra)) {
                    return Err(format!("\"{}\" and \"{}\" overlap on the server", a.name, b.name));
                }
            }
        }
        new.save_to(&self.config_path).map_err(|e| e.to_string())?;
        let autostart_changed = self.config.borrow().launch_on_startup != new.launch_on_startup;
        let dropped: Vec<String> = self.config.borrow().connections.iter().filter(|c| !new.connections.iter().any(|n| n.id == c.id)).map(|c| c.id.clone()).collect();
        let light = {
            let old = self.config.borrow();
            let mut a = old.clone();
            let mut b = new.clone();
            for c in [&mut a, &mut b] {
                c.notifications_enabled = true;
                c.notify_server = true;
                c.notify_conflicts = true;
                c.notify_deletions = true;
                c.notify_sign_in = true;
                c.notify_connection = true;
                c.launch_on_startup = false;
                c.apply_server_theming = true;
                c.bandwidth_limit_kbps = 0;
                c.remote_poll_interval_minutes = 0;
                c.pause_on_metered = true;
                c.pause_on_power_save_mode = true;
                c.limit_busy_files = true;
            }
            a == b
        };
        *self.config.borrow_mut() = new;
        if autostart_changed {
            self.apply_autostart(true);
        }
        if light {
            if let Some(c) = self.client.borrow().as_ref() {
                c.rate_limit().set_kib_per_sec(self.config.borrow().bandwidth_limit_kbps);
            }
            self.arm_poll();
            self.refresh_route();
            if !self.config.borrow().limit_busy_files {
                for c in self.conns.borrow().values() {
                    self.release_held_back(c, c.engine.take_all_held_back());
                }
            }
            self.kick_all();
            self.emit_status();
            self.config_changed();
            return Ok(());
        }
        self.config_changed();
        self.restart();
        for id in dropped {
            let _ = std::fs::remove_file(journal_path(&id));
        }
        Ok(())
    }

    pub fn exclude_patterns(&self) -> CustomExcludePatterns {
        self.patterns.borrow().clone()
    }

    pub fn set_exclude_patterns(&self, p: CustomExcludePatterns) -> Result<(), String> {
        for x in &p.added {
            ripples_core::exclude::validate_pattern(&x.pattern).map_err(|e| format!("{}: {e}", x.pattern))?;
        }
        p.save_to(&CustomExcludePatterns::path()).map_err(|e| e.to_string())?;
        *self.patterns.borrow_mut() = p;
        self.config_changed();
        self.restart();
        Ok(())
    }

    pub fn reload(&self) {
        *self.config.borrow_mut() = AppConfig::load_from(&self.config_path);
        *self.patterns.borrow_mut() = CustomExcludePatterns::load_from(&CustomExcludePatterns::path());
        self.config_changed();
        self.restart();
    }

    pub fn set_paused(&self, paused: bool) {
        self.user_paused.set(paused);
        self.log.info(if paused { "paused" } else { "resumed" });
        if !paused {
            self.kick_all();
        }
        self.emit_status();
    }

    pub fn sync_now(&self) {
        for c in self.conns.borrow().values() {
            c.pending.borrow_mut().now = true;
        }
        self.request_all(true);
    }

    fn hold_reason(&self) -> Option<String> {
        if self.user_paused.get() {
            return Some("paused".into());
        }
        let mut c = self.policy.borrow().as_ref()?.conditions();
        let route = self.route.borrow().clone();
        if let Some(r) = &route {
            c.metered = r.metered;
        }
        let cfg = self.config.borrow();
        let why = policy::hold_reason(c, cfg.pause_on_metered, cfg.pause_on_power_save_mode)?;
        Some(match route {
            Some(r) if c.metered && why.contains("metered") && !r.name.is_empty() => format!("{why} ({})", r.name),
            _ => why.to_string(),
        })
    }

    /// Rechecks which device reaches the server; a change lifts or sets a metered hold.
    fn refresh_route(&self) {
        if !self.config.borrow().pause_on_metered {
            self.route.borrow_mut().take();
            return;
        }
        let Some(peer) = self.client.borrow().as_ref().and_then(|c| c.peer()) else { return };
        let me = self.me();
        glib::spawn_future_local(async move {
            let Ok(sys) = gio::bus_get_future(gio::BusType::System).await else { return };
            let r = route::check(&sys, peer).await;
            if *me.route.borrow() == r || !me.config.borrow().pause_on_metered {
                return;
            }
            me.log.info(match &r {
                Some(r) => format!("server reached over {} ({})", if r.name.is_empty() { "an unnamed connection" } else { &r.name }, if r.metered { "metered" } else { "not metered" }),
                None => "server route unknown to NetworkManager; using the system's metered state".to_string(),
            });
            *me.route.borrow_mut() = r;
            me.kick_all();
            me.emit_status();
        });
    }

    /// Tears down and rebuilds everything that depends on config or credentials.
    pub fn restart(&self) {
        self.generation.set(self.generation.get() + 1);
        for (id, c) in std::mem::take(&mut *self.conns.borrow_mut()) {
            self.watcher.unwatch(&id);
            c.waiters.borrow_mut().clear();
            // Its plan could undo changes made after the new round starts.
            if let Some(a) = c.abort.borrow_mut().take() {
                a.abort();
            }
            if let Some(t) = c.held_back_timer.borrow_mut().take() {
                t.remove();
            }
        }
        self.push.borrow_mut().take();
        self.push_up.set(false);
        self.client.borrow_mut().take();
        self.notify_creds.borrow_mut().take();
        self.notify_seen.set(i64::MAX);
        if let Some(t) = self.poll_timer.borrow_mut().take() {
            t.remove();
        }
        if let Some(t) = self.retry_account.borrow_mut().take() {
            t.remove();
        }
        let me = self.me();
        let generation = self.generation.get();
        glib::spawn_future_local(async move {
            me.setup(generation).await;
        });
    }

    async fn setup(self: Rc<Self>, generation: u64) {
        let _busy = self.busy();
        let config = self.config.borrow().clone();
        if config.active_account_id.is_none() {
            *self.account.borrow_mut() = AccountState::None("no account".into());
            self.emit_status();
            return;
        }
        match self.connect_account(&config).await {
            Ok((client, label, info, push)) => {
                if generation != self.generation.get() {
                    return;
                }
                self.reachable();
                self.withdraw("account");
                if let Some(id) = self.carried.borrow_mut().newest_notification.take() {
                    self.notify_seen.set(id);
                }
                *self.names.borrow_mut() = info.as_ref().map(|i| i.names.clone()).unwrap_or_default();
                client.rate_limit().set_kib_per_sec(config.bandwidth_limit_kbps);
                let names = info.as_ref().map(|i| i.names.clone()).unwrap_or_default();
                let chunk_max = info.as_ref().and_then(|i| i.chunk_max_size);
                self.log.info(match &info {
                    Some(i) => format!("account {label}: Nextcloud {} (user id {})", i.version, i.user_id),
                    None => format!("account {label}: WebDAV"),
                });
                if let Some(i) = &info {
                    self.cache_theme(i.theme.as_ref());
                }
                *self.account.borrow_mut() = AccountState::Ready { label, info: Box::new(info) };
                *self.client.borrow_mut() = Some(client.clone());
                self.refresh_route();
                for c in config.active_connections() {
                    match self.make_conn(c, &client, &names, chunk_max, &config) {
                        Ok(conn) => {
                            self.conns.borrow_mut().insert(c.id.clone(), conn);
                        }
                        Err(e) => self.log.info(format!("[{}] can't start: {e}", c.name)),
                    }
                }
                if let Some((url, login, password)) = push {
                    let w = Rc::downgrade(&self);
                    *self.push.borrow_mut() = Some(Push::start(url, login, password, move |e| {
                        if let Some(s) = w.upgrade() {
                            s.push_event(e);
                        }
                    }));
                }
                self.arm_poll();
                self.request_all(true);
                let me = self.clone();
                glib::spawn_future_local(async move { me.fetch_server_notifications().await });
            }
            Err(e) => {
                if generation != self.generation.get() {
                    return;
                }
                self.log.info(format!("account unavailable: {e}"));
                if e.needs_user && !self.shown("account") {
                    self.notify(Category::SignIn, "account", "Ripples can't sign in", &format!("{}. Syncing is stopped until this is resolved.", sentence(&e.to_string())));
                } else if !e.needs_user {
                    self.unreachable(&e.message);
                }
                self.sign_in_needed.set(e.needs_user);
                *self.account.borrow_mut() = AccountState::None(e.message);
                let w = Rc::downgrade(&self);
                *self.retry_account.borrow_mut() = Some(glib::timeout_add_local_once(ACCOUNT_RETRY, move || {
                    if let Some(s) = w.upgrade() {
                        s.retry_account.borrow_mut().take();
                        // A thaw restarts it.
                        if !s.frozen() {
                            s.restart();
                        }
                    }
                }));
            }
        }
        self.emit_status();
    }

    #[allow(clippy::type_complexity)]
    async fn connect_account(
        &self,
        config: &AppConfig,
    ) -> Result<(Rc<DavClient>, String, Option<ServerInfo>, Option<(String, String, zeroize::Zeroizing<String>)>), accounts::AccountError> {
        let creds = accounts::resolve(config, &self.bus).await?;
        let r = match &creds.kind {
            Kind::Nextcloud { server } => match account::probe_nextcloud(server, &creds.login, &creds.password).await {
                Ok(info) => {
                    let ep = account::nextcloud_endpoint(server, &info, &creds.login, &creds.password);
                    let push = info.push_websocket.clone().map(|u| (u, creds.login.clone(), creds.password.clone()));
                    let label = format!("{}@{}", creds.login, server.split("://").nth(1).unwrap_or(server));
                    if info.notifications {
                        *self.notify_creds.borrow_mut() = Some((server.clone(), creds.login.clone(), creds.password.clone()));
                    }
                    Ok((Rc::new(DavClient::new(ep)), label, Some(info), push))
                }
                Err(account::ProbeError::NotNextcloud(why)) => {
                    self.log.info(format!("capabilities unavailable ({why}); using plain WebDAV paths"));
                    let ep = Endpoint {
                        files_url: format!("{server}/remote.php/dav/files/{}", ripples_core::dav::path::encode_segment(&creds.login)),
                        uploads_url: None,
                        login: creds.login.clone(),
                        password: creds.password.clone(),
                    };
                    Ok((Rc::new(DavClient::new(ep)), format!("{}@{server}", creds.login), None, None))
                }
                Err(account::ProbeError::Auth) => Err(accounts::AccountError::user(account::ProbeError::Auth.to_string())),
                Err(e) => Err(accounts::AccountError::transient(e.to_string())),
            },
            Kind::WebDav { files_url } => {
                let ep = Endpoint { files_url: files_url.clone(), uploads_url: None, login: creds.login.clone(), password: creds.password.clone() };
                Ok((Rc::new(DavClient::new(ep)), format!("{}@{files_url}", creds.login), None, None))
            }
        };
        if let Ok((client, ..)) = &r {
            match client.stat("").await {
                Ok(Some(root)) if root.etag.is_none() => {
                    return Err(accounts::AccountError::user("the server doesn't provide ETags, which Ripples needs to detect changes"));
                }
                Ok(_) => {}
                Err(e) if e.is_auth() => return Err(accounts::AccountError::user(account::ProbeError::Auth.to_string())),
                Err(e) => return Err(accounts::AccountError::transient(e.to_string())),
            }
        }
        r
    }

    fn make_conn(&self, c: &SyncConnection, client: &Rc<DavClient>, names: &NamePolicy, chunk_max: Option<u64>, config: &AppConfig) -> Result<Rc<Conn>, String> {
        let jp = journal_path(&c.id);
        let fresh = !jp.exists();
        std::fs::create_dir_all(jp.parent().unwrap()).map_err(|e| e.to_string())?;
        let journal = Journal::open(&jp).map_err(|e| e.to_string())?;
        let old = data_dir().join("journal.sqlite3");
        if fresh && old.exists() {
            match journal::import_v1(&old, &c.id, &c.local_path, &journal) {
                Ok(s) if s.rows > 0 => self.log.info(format!(
                    "[{}] imported {} journal rows from 0.1 ({} changed since, {} conflicts)",
                    c.name, s.rows, s.stale, s.conflicts
                )),
                Ok(_) => {}
                Err(e) => self.log.info(format!("[{}] journal import failed, starting fresh: {e}", c.name)),
            }
        }
        let rules = Rules { global: crate::config::effective_patterns(&self.patterns.borrow()), connection: c.excluded_subpaths.clone(), own: ripples_ipc::config::own_dirs_in(&c.local_path) };
        let spec = ConnectionSpec {
            local_root: c.local_path.clone(),
            remote_root: c.remote_subpath.trim_matches('/').to_string(),
            direction: crate::config::direction(c.direction),
            rules: rules.clone(),
            names: names.clone(),
            trash_local_deletes: config.move_deleted_to_trash,
            no_access: ripples_ipc::config::no_access_in(&c.local_path),
        };
        let mut tuning = Tuning { max_file_size: config.max_file_size_bytes, ..Tuning::default() };
        if let Some(m) = chunk_max {
            tuning.chunk_size = tuning.chunk_size.min(m);
        }
        let engine = Engine::new(spec, journal, client.clone(), tuning);
        if let Some(p) = self.on_progress.borrow().clone() {
            let id = c.id.clone();
            engine.set_progress_handler(move |t| p(&id, t));
        }
        let remote_no_sync = engine.journal().all_no_sync(false).unwrap_or_default();
        match self.watcher.watch(&c.id, &c.local_path, rules, remote_no_sync) {
            Ok(n) => self.log.debug(format!("[{}] watching {n} directories", c.name)),
            Err(e) => self.log.info(format!("[{}] file watching unavailable: {e}; relying on periodic scans", c.name)),
        }
        let carried = self.carried.borrow_mut().connections.remove(&c.id).unwrap_or_default();
        engine.disks_changed();
        engine.resume_held(carried.held.iter().map(held_from).collect());
        let status = ConnStatus {
            id: c.id.clone(),
            name: c.name.clone(),
            local_path: c.local_path.display().to_string(),
            skipped: skip_infos(&engine, names),
            conflicts: engine.journal().conflicts().map(|v| v.len()).unwrap_or(0),
            held: held_groups(&engine),
            last_sync: carried.last_sync,
            last_error: carried.last_error,
            errors: carried.errors,
            ..Default::default()
        };
        Ok(Rc::new(Conn {
            cfg: c.clone(),
            engine,
            running: Cell::new(false),
            pending: RefCell::default(),
            timer: RefCell::default(),
            approve_deletes: RefCell::new(carried.approve),
            keep_excluded: RefCell::new(carried.keep_excluded),
            restore_deletes: RefCell::new(carried.restore),
            status: RefCell::new(status),
            abort: RefCell::default(),
            held_back_timer: RefCell::default(),
            waiters: RefCell::default(),
        }))
    }

    fn poll_interval(&self) -> Duration {
        let mut secs = self.config.borrow().remote_poll_interval_secs() as f64;
        if self.push_up.get() {
            secs *= PUSH_POLL_MULTIPLIER;
        }
        if self.on_battery.get() {
            secs *= BATTERY_POLL_MULTIPLIER;
        }
        Duration::from_secs_f64(secs)
    }

    /// Re-arms the remote poll for the current interval; called whenever an input to it changes.
    fn arm_poll(&self) {
        if let Some(t) = self.poll_timer.borrow_mut().take() {
            t.remove();
        }
        if self.client.borrow().is_none() {
            return;
        }
        let w = Rc::downgrade(&self.me());
        *self.poll_timer.borrow_mut() = Some(glib::timeout_add_local_once(self.poll_interval(), move || {
            if let Some(s) = w.upgrade() {
                s.poll_timer.borrow_mut().take();
                s.log.debug("remote poll");
                s.request_all(false);
                s.arm_poll();
                if !s.push_up.get() {
                    glib::spawn_future_local(async move { s.fetch_server_notifications().await });
                }
            }
        }));
    }

    pub fn set_on_battery(&self, on: bool) {
        if self.on_battery.replace(on) != on {
            self.log.debug(format!("on battery: {on}"));
            self.arm_poll();
            self.stop_hashing.store(on, Ordering::Relaxed);
            self.hash_older_files();
        }
    }

    /// Records hashes of files synced before 0.3.1, one at a time, while plugged in and idle.
    fn hash_older_files(&self) {
        if !self.may_hash() || self.hashing.replace(true) {
            return;
        }
        let me = self.me();
        glib::spawn_future_local(async move {
            let conns: Vec<Rc<Conn>> = me.conns.borrow().values().cloned().collect();
            for c in conns {
                let mut n = 0;
                let current = || me.conns.borrow().get(&c.cfg.id).is_some_and(|x| Rc::ptr_eq(x, &c));
                while me.may_hash() && current() {
                    let started = std::time::Instant::now();
                    match c.engine.hash_next(&me.stop_hashing).await {
                        Ok(true) => n += 1,
                        Ok(false) => break,
                        Err(e) => {
                            me.log.detail_line(format!("[{}] hashing older files failed: {e}", c.cfg.name));
                            break;
                        }
                    }
                    // Leaves the disk free about half of the time.
                    glib::timeout_future(started.elapsed()).await;
                }
                if n > 0 {
                    me.log.detail_line(format!("[{}] looked at {} synced before 0.3.1", c.cfg.name, count(n, "file", "files")));
                }
            }
            me.hashing.set(false);
        });
    }

    fn may_hash(&self) -> bool {
        !self.on_battery.get() && !self.frozen.get() && self.hold_reason().is_none() && !self.conns.borrow().values().any(|c| c.running.get())
    }

    fn push_event(&self, e: PushEvent) {
        match e {
            PushEvent::Connected => {
                self.push_up.set(true);
                self.log.info("notify_push connected");
                self.arm_poll();
                self.request_all(false);
            }
            PushEvent::FilesChanged(ids) => {
                if self.conns.borrow().values().any(|c| c.running.get()) {
                    self.deferred_push.borrow_mut().push(ids);
                    return;
                }
                self.files_changed(ids);
            }
            PushEvent::Notification => {
                let me = self.me();
                glib::spawn_future_local(async move { me.fetch_server_notifications().await });
            }
            PushEvent::Disconnected(why) => {
                if self.push_up.replace(false) {
                    self.log.info(format!("notify_push disconnected: {why}"));
                    self.arm_poll();
                }
            }
        }
        self.emit_status();
    }

    fn files_changed(&self, ids: Option<Vec<String>>) {
        let now = std::time::Instant::now();
        let mut own = self.own_fileids.borrow_mut();
        own.retain(|_, t| now.duration_since(*t) < OWN_CHANGE_WINDOW);
        if let Some(ids) = &ids {
            let dirs: HashSet<String> = self.conns.borrow().values().flat_map(|c| c.engine.directory_fileids()).collect();
            // Folder-only notices follow a file's own notice as the server propagates ETags.
            if !own.is_empty() && ids.iter().all(|id| own.contains_key(id) || dirs.contains(id)) {
                self.log.debug(format!("notify_push: own change {ids:?}"));
                return;
            }
        }
        drop(own);
        self.log.debug(format!("notify_push: files changed {ids:?}"));
        for c in self.conns.borrow().values() {
            c.pending.borrow_mut().any = true;
            self.schedule(c, REMOTE_DEBOUNCE);
        }
    }

    fn local_change(&self, conn: &str, change: Change) {
        let Some(c) = self.conns.borrow().get(conn).cloned() else { return };
        if matches!(&change, Change::File(f) if self.config.borrow().limit_busy_files && c.engine.is_held_back(f)) {
            return;
        }
        {
            let mut p = c.pending.borrow_mut();
            p.any = true;
            match change {
                Change::Dir(d) => {
                    p.dirty.insert(d);
                }
                Change::File(f) => {
                    p.dirty.insert(ripples_core::dav::path::parent(&f).to_string());
                }
                Change::Overflow => p.full = true,
            }
        }
        self.schedule(&c, LOCAL_DEBOUNCE);
    }

    fn request_all(&self, full: bool) {
        for c in self.conns.borrow().values() {
            {
                let mut p = c.pending.borrow_mut();
                p.any = true;
                p.full |= full;
            }
            self.schedule(c, Duration::ZERO);
        }
    }

    /// Runs pending work for every connection now, if allowed.
    fn kick_all(&self) {
        for c in self.conns.borrow().values() {
            if c.pending.borrow().any {
                self.schedule(c, Duration::ZERO);
            }
        }
    }

    fn schedule(&self, c: &Rc<Conn>, after: Duration) {
        if let Some(t) = c.timer.borrow_mut().take() {
            t.remove();
        }
        let w = Rc::downgrade(&self.me());
        let id = c.cfg.id.clone();
        let generation = self.generation.get();
        *c.timer.borrow_mut() = Some(glib::timeout_add_local_once(after, move || {
            let Some(s) = w.upgrade() else { return };
            if s.generation.get() != generation {
                return;
            }
            let Some(c) = s.conns.borrow().get(&id).cloned() else { return };
            c.timer.borrow_mut().take();
            glib::spawn_future_local(async move {
                s.run(c, generation).await;
            });
        }));
    }

    async fn run(self: Rc<Self>, c: Rc<Conn>, generation: u64) {
        if self.frozen.get() || c.running.get() || !c.pending.borrow().any {
            return;
        }
        if self.switch_now.get() || (self.switching() && c.waiters.borrow().is_empty()) {
            self.settle();
            return;
        }
        if let Some(why) = self.hold_reason().filter(|why| !c.pending.borrow().force || why == "offline") {
            self.log.debug(format!("[{}] held: {why}", c.cfg.name));
            self.emit_status();
            return;
        }
        let p = std::mem::take(&mut *c.pending.borrow_mut());
        let waiters = std::mem::take(&mut *c.waiters.borrow_mut());
        let opts = RoundOptions { full_local_scan: p.full, limit_busy: self.config.borrow().limit_busy_files && !p.now, dirty: p.dirty, approve_deletes: c.approve_deletes.borrow().clone(), keep_excluded: c.keep_excluded.borrow().clone(), restore_deletes: std::mem::take(&mut *c.restore_deletes.borrow_mut()) };
        let _busy = self.busy();
        c.running.set(true);
        c.status.borrow_mut().syncing = true;
        {
            let (s, w) = (Rc::downgrade(&self), Rc::downgrade(&c));
            c.engine.set_changes_handler(move || {
                if let (Some(s), Some(c)) = (s.upgrade(), w.upgrade()) {
                    c.status.borrow_mut().changing = true;
                    s.emit_status();
                }
            });
        }
        {
            let (s, w) = (Rc::downgrade(&self), Rc::downgrade(&c));
            let shown = Cell::new(None::<std::time::Instant>);
            c.engine.set_count_handler(move |up, down, done| {
                let (Some(s), Some(c)) = (s.upgrade(), w.upgrade()) else { return };
                {
                    let mut st = c.status.borrow_mut();
                    (st.to_upload, st.to_download, st.transferred) = (up, down, done);
                }
                if shown.get().is_none_or(|t| t.elapsed() >= COUNT_INTERVAL) {
                    shown.set(Some(std::time::Instant::now()));
                    s.emit_status();
                }
            });
        }
        self.emit_status();
        let (round, abort) = abortable(c.engine.round(&opts));
        *c.abort.borrow_mut() = Some(abort);
        let result = round.await;
        c.running.set(false);
        {
            let mut st = c.status.borrow_mut();
            (st.to_upload, st.to_download, st.transferred) = (0, 0, 0);
        }
        let Ok(result) = result else { return };
        if generation != self.generation.get() {
            return;
        }
        let outcome = match &result {
            Ok(r) => Ok(RoundOutcome { errors: r.errors.clone(), deferred: r.deferred.clone(), retry_after: r.retry_after }),
            Err(e) => Err(e.to_string()),
        };
        for w in waiters {
            let _ = w.send(outcome.clone());
        }
        match result {
            Ok(r) => {
                if p.now && r.retry_after.is_some() {
                    c.pending.borrow_mut().now = true;
                }
                self.after_round(&c, r);
            }
            Err(e) => {
                self.log.info(format!("[{}] round failed: {e}", c.cfg.name));
                if matches!(&e, RoundError::Remote(d) if d.is_transient()) {
                    self.unreachable(&e.to_string());
                }
                let mut st = c.status.borrow_mut();
                st.last_error = Some(e.to_string());
                st.syncing = false;
                st.changing = false;
                drop(st);
                let mut p = c.pending.borrow_mut();
                p.any = true;
                p.full = true;
                drop(p);
                self.schedule(&c, Duration::from_secs(60));
            }
        }
        if !self.conns.borrow().values().any(|c| c.running.get()) {
            let deferred = std::mem::take(&mut *self.deferred_push.borrow_mut());
            for ids in deferred {
                self.files_changed(ids);
            }
        }
        if c.pending.borrow().any && c.timer.borrow().is_none() {
            self.schedule(&c, Duration::ZERO);
        }
        self.hash_older_files();
        self.emit_status();
    }

    fn after_round(&self, c: &Rc<Conn>, r: Report) {
        let name = &c.cfg.name;
        ripples_core::activity::set(format!("finishing a round for {name}"));
        self.refresh_route();
        for (dir, names) in &r.remote_no_sync {
            self.watcher.set_remote_no_sync(&c.cfg.id, dir, names.clone());
        }
        let summarized = r.changed_anything() || !r.new_conflicts.is_empty();
        if summarized {
            self.log.info(format!("[{name}] {}", round_summary(&r)));
            for (what, p) in &r.done {
                self.log.detail(match what {
                    Done::Uploaded => format!("uploaded: {p}"),
                    Done::Downloaded => format!("downloaded: {p}"),
                    Done::CreatedRemote => format!("created folder on server: {p}"),
                    Done::CreatedLocal => format!("created folder on this device: {p}"),
                    Done::DeletedRemote { dir } => format!("deleted {}on server: {p}", if *dir { "folder " } else { "" }),
                    Done::DeletedLocal { dir } => format!("deleted {}on this device: {p}", if *dir { "folder " } else { "" }),
                });
            }
        }
        for (p, t) in &r.held_back {
            let at = glib::DateTime::from_unix_local(*t).and_then(|d| d.format("%H:%M")).unwrap_or_default();
            self.log.detail_line(format!("[{name}] {p} changes often; next upload at {at}"));
        }
        let t = &r.timing;
        let total = t.scan + t.plan + t.apply + t.finish;
        if summarized || total > SLOW_ROUND {
            if !summarized {
                self.log.detail_line(format!("[{name}] round without changes"));
            }
            self.log.detail(format!(
                "took {:.1} s: examined {} and {} in {:.1} s, planned in {:.1} s, applied in {:.1} s, finished in {:.1} s, up to {} requests at once",
                total.as_secs_f64(),
                count(t.folders, "folder", "folders"),
                count(t.items, "item", "items"),
                t.scan.as_secs_f64(),
                t.plan.as_secs_f64(),
                t.apply.as_secs_f64(),
                t.finish.as_secs_f64(),
                t.at_once
            ));
        }
        for m in &r.moves {
            self.log.info(format!("[{name}] moved {} -> {}", m.from, m.to));
        }
        for p in &r.new_conflicts {
            self.log.info(format!("[{name}] conflict: {p}"));
        }
        for (p, e) in &r.errors {
            self.log.info(format!("[{name}] {p}: {e}"));
        }
        for (p, why) in &r.notes {
            self.log.info(format!("[{name}] {p}: {why}"));
        }
        for p in &r.resolved_conflicts {
            self.log.info(format!("[{name}] conflict resolved itself: {p}"));
        }
        if r.errors.is_empty() {
            self.reachable();
        }
        let before: HashSet<String> = c.status.borrow().held.iter().filter(|g| g.away.is_none()).flat_map(|g| g.members.iter().filter(|m| m.stuck.is_none()).map(|m| m.path.clone())).collect();
        let (stuck, held): (Vec<_>, Vec<_>) = r.held_deletes.iter().partition(|h| h.stuck.is_some());
        let (away, held): (Vec<_>, Vec<_>) = held.into_iter().partition(|h| h.away.is_some());
        {
            let status = c.status.borrow();
            let known: HashSet<&String> = status.held.iter().flat_map(|g| &g.members).filter(|m| m.stuck.is_some()).map(|m| &m.path).collect();
            for h in stuck.iter().filter(|h| h.stuck.is_some_and(|s| !s.deletable) && !known.contains(&h.path)) {
                self.log.info(format!("[{name}] {}: deleted on the server, but there's no permission to delete it here", h.path));
            }
        }
        let key = format!("mass-delete:{}", c.cfg.id);
        if held.is_empty() {
            self.withdraw(&key);
        } else if let Some(h) = held.iter().find(|h| h.excluded_total > 0 && !before.contains(&h.path)) {
            self.log.info(format!("[{name}] deleting {} is waiting for a decision: it holds {} on the server that this device doesn't sync", h.path, count(h.excluded_total as usize, "item", "items")));
            let folder = ripples_core::dav::path::file_name(&h.path);
            self.notify(Category::Deletions, &key, "Deletion waiting for confirmation", &format!("Deleting {folder} in {name} would also delete items this device doesn't sync. Open Ripples to review."));
        } else if before.is_empty() {
            let files: u64 = held.iter().map(|h| h.files).sum();
            self.log.info(format!("[{name}] {files} deletions are waiting for a decision"));
            if !self.shown(&key) {
                self.notify(Category::Deletions, &key, "Deletions waiting for confirmation", &format!("{files} files would be deleted in {name}. Open Ripples to review."));
            }
        }
        let key = format!("mass-delete:{}:away", c.cfg.id);
        let known: HashSet<(String, Option<String>)> = c.status.borrow().held.iter().map(|g| (g.path.clone(), g.away.clone())).collect();
        if away.is_empty() {
            self.withdraw(&key);
        }
        for h in &away {
            let why = h.away.map(away_name);
            if known.contains(&(h.path.clone(), why.clone())) {
                continue;
            }
            let title = ripples_ipc::away_title(why.as_deref().unwrap_or_default(), &h.path, name);
            self.log.info(format!("[{name}] {title}; syncing it is on hold"));
            if !self.shown(&key) {
                self.notify(Category::Deletions, &key, &title, "Syncing it is on hold. Nothing is deleted unless you choose to.");
            }
        }
        let overlaps = |a: &str| r.held_deletes.iter().any(|h| a.is_empty() || h.path == a || h.path.starts_with(&format!("{a}/")) || a.starts_with(&format!("{}/", h.path)));
        let unfinished = |a: &str| r.errors.iter().map(|(p, _)| p).chain(&r.deferred).any(|p| under_or_at(p, a));
        for list in [&c.approve_deletes, &c.keep_excluded] {
            list.borrow_mut().retain(|a| overlaps(a.trim_matches('/')) || unfinished(a.trim_matches('/')));
        }
        if !r.new_conflicts.is_empty() {
            let first = &r.new_conflicts[0];
            let body = match r.new_conflicts.len() {
                1 => format!("{first} in {name} changed in a way that needs your decision."),
                n => format!("{first} and {} more in {name} need your decision.", n - 1),
            };
            self.notify(Category::Conflicts, "conflicts", "Sync conflict", &body);
        } else if !r.resolved_conflicts.is_empty() {
            self.conflicts_went_away();
        }
        {
            let now = std::time::Instant::now();
            let mut own = self.own_fileids.borrow_mut();
            for id in &r.written_fileids {
                own.insert(id.clone(), now);
            }
        }
        let patterns = c.engine.connection_patterns();
        if patterns != c.cfg.excluded_subpaths {
            let mut cfg = self.config.borrow_mut();
            if let Some(sc) = cfg.connections.iter_mut().find(|x| x.id == c.cfg.id) {
                sc.excluded_subpaths = patterns;
            }
            if let Err(e) = cfg.save_to(&self.config_path) {
                self.log.info(format!("saving config failed: {e}"));
            }
        }
        {
            let mut st = c.status.borrow_mut();
            st.syncing = false;
            st.changing = false;
            st.last_sync = Some(now_unix());
            st.last_error = None;
            st.errors = r.errors.clone();
            st.skipped = skip_infos(&c.engine, &self.names.borrow());
            st.conflicts = c.engine.journal().conflicts().map(|v| v.len()).unwrap_or(0);
            st.held = held_groups(&c.engine);
        }
        let mut p = c.pending.borrow_mut();
        if !r.dirty_again.is_empty() {
            p.any = true;
            p.dirty.extend(r.dirty_again.iter().cloned());
        }
        // Deletions still settling report only a retry time.
        if !r.errors.is_empty() || r.retry_after.is_some() {
            p.any = true;
        }
        let again = p.any;
        drop(p);
        if again {
            let wait = r.retry_after.unwrap_or(if r.errors.is_empty() { Duration::ZERO } else { Duration::from_secs(60) });
            self.schedule(c, wait.max(Duration::from_millis(500)));
        }
        self.arm_held_back(c);
    }

    /// Wakes the connection when its next held back upload may go ahead.
    fn arm_held_back(&self, c: &Rc<Conn>) {
        if let Some(t) = c.held_back_timer.borrow_mut().take() {
            t.remove();
        }
        let Some(after) = c.engine.next_due() else { return };
        let (s, w) = (Rc::downgrade(&self.me()), Rc::downgrade(c));
        *c.held_back_timer.borrow_mut() = Some(glib::timeout_add_local_once(after + Duration::from_secs(1), move || {
            let (Some(s), Some(c)) = (s.upgrade(), w.upgrade()) else { return };
            c.held_back_timer.borrow_mut().take();
            s.release_held_back(&c, c.engine.take_due());
        }));
    }

    fn release_held_back(&self, c: &Rc<Conn>, dirs: Vec<String>) {
        if !dirs.is_empty() {
            let mut p = c.pending.borrow_mut();
            p.any = true;
            p.dirty.extend(dirs);
            drop(p);
            self.schedule(c, Duration::ZERO);
        }
        self.arm_held_back(c);
    }

    /// Held deletes at or under `approve` paths go ahead, as do those under `keep`, which leave
    /// entries excluded here on the server; those under `restore` are copied back.
    pub async fn decide_deletes(&self, conn: &str, approve: Vec<String>, restore: Vec<String>, keep: Vec<String>) -> Result<&'static str, String> {
        let c = self.conn(conn)?;
        let decided: Vec<String> = approve.iter().chain(&restore).chain(&keep).cloned().collect();
        c.keep_excluded.borrow_mut().extend(keep);
        c.approve_deletes.borrow_mut().extend(approve);
        c.restore_deletes.borrow_mut().extend(restore);
        let dirs: Vec<String> = decided.iter().map(|p| ripples_core::dav::path::parent(p).to_string()).collect();
        let targets = decided.clone();
        self.apply(&c, false, &dirs, &targets, move |c, o| {
            let held = c.engine.held_groups();
            let still = held.iter().flat_map(|g| &g.members).any(|m| decided.iter().any(|d| m.path == *d || m.path.starts_with(&format!("{d}/")) || (d.starts_with(&format!("{}/", m.path)) && c.engine.is_synced(d))));
            if still && o.retry_after.is_none() {
                return Some("the deletions are still waiting".into());
            }
            error_under(o, &decided)
        })
        .await
    }

    pub fn held_children(&self, conn: &str, dir: &str) -> Result<Vec<(String, bool, u64)>, String> {
        let c = self.conn(conn)?;
        Ok(c.engine.synced_children(dir))
    }

    pub fn excluded_under(&self, conn: &str, dir: &str) -> Result<Vec<String>, String> {
        Ok(self.conn(conn)?.engine.excluded_under(dir))
    }

    pub async fn list_accounts(&self) -> AccountList {
        let cfg = self.config.borrow().clone();
        let mut accounts: Vec<AccountInfo> = cfg
            .direct_accounts
            .iter()
            .filter(|d| !d.signed_out)
            .map(|d| AccountInfo {
                id: d.account_id.clone(),
                source: "direct".into(),
                provider: "Nextcloud".into(),
                label: format!("{}@{}", d.login_name, d.server.split("://").nth(1).unwrap_or(&d.server)),
                problem: None,
            })
            .collect();
        let goa = accounts::goa_accounts(&self.bus).await;
        let goa_available = goa.is_ok();
        for a in goa.unwrap_or_default() {
            let problem = if a.attention_needed {
                Some("Needs attention in Online Accounts".to_string())
            } else if a.files_uri.is_none() {
                Some("Enable Files access in Online Accounts".to_string())
            } else {
                None
            };
            let label = match a.files_uri.as_deref().and_then(|u| accounts::goa_kind(&a.provider, u)) {
                Some(Kind::Nextcloud { server }) => format!("{}@{}", a.identity, server.split("://").nth(1).unwrap_or(&server)),
                _ => a.identity.clone(),
            };
            let provider = if a.provider == "webdav" { "WebDAV" } else { "Nextcloud" };
            accounts.push(AccountInfo { id: a.id, source: "goa".into(), provider: provider.into(), label, problem });
        }
        AccountList { active: cfg.active_account_id, accounts, goa_available }
    }

    /// An empty id disconnects without forgetting anything.
    pub fn select_account(&self, id: &str) -> Result<(), String> {
        let mut cfg = self.config.borrow().clone();
        cfg.active_account_id = (!id.is_empty()).then(|| id.to_string());
        self.set_config(cfg)
    }

    /// Stops syncing an account. A direct account is also signed out: its app password is
    /// revoked and removed from the keyring. Connections stay for when the account returns.
    pub async fn remove_account(&self, id: &str) -> Result<(), String> {
        let mut cfg = self.config.borrow().clone();
        if let Some(d) = cfg.direct_accounts.iter_mut().find(|d| d.account_id == id) {
            if let Ok(pass) = accounts::keyring_password(id).await {
                if let Err(e) = account::revoke_app_password(&d.server, &d.login_name, &pass).await {
                    self.log.info(format!("couldn't revoke the app password: {e}"));
                }
            }
            if let Err(e) = accounts::delete_keyring_password(id).await {
                self.log.info(format!("keyring: {e}"));
            }
            d.signed_out = true;
            self.log.info(format!("signed out {}", d.login_name));
        }
        if cfg.active_account_id.as_deref() == Some(id) {
            cfg.active_account_id = None;
        }
        self.set_config(cfg)
    }

    fn conflicts_went_away(&self) {
        let n = self.conflicts().len();
        if n == 0 {
            self.withdraw("conflicts");
        } else if self.shown("conflicts") {
            self.notify(Category::Conflicts, "conflicts", "Sync conflicts", &format!("{n} files need your decision."));
        }
    }

    fn conn(&self, id: &str) -> Result<Rc<Conn>, String> {
        self.conns.borrow().get(id).cloned().ok_or_else(|| "no such connection".to_string())
    }


    pub async fn retry(&self, conn: &str, path: &str) -> Result<&'static str, String> {
        let c = self.conn(conn)?;
        c.pending.borrow_mut().full = true;
        let path = path.to_string();
        let parent = ripples_core::dav::path::parent(&path).to_string();
        let targets = vec![path.clone()];
        self.apply(&c, true, &[parent], &targets, move |_, o| error_under(o, std::slice::from_ref(&path))).await
    }

    pub async fn conflict_sides(&self, conn: &str, path: &str) -> Result<ConflictSides, String> {
        let c = self.conn(conn)?;
        let (l, r) = c.engine.sides(path).await.map_err(|e| e.to_string())?;
        Ok(ConflictSides {
            local: side_info(l, |l| (l.is_dir, l.size, Some(l.mtime_ns.div_euclid(1_000_000_000)))),
            remote: side_info(r, |r| (r.is_dir, r.size, r.mtime)),
        })
    }

    /// Renames a local file the server would refuse; the next round uploads it under the new name.
    pub async fn rename_local(&self, conn: &str, path: &str, new_name: &str) -> Result<&'static str, String> {
        let c = self.conn(conn)?;
        let new_name = new_name.trim();
        if new_name.is_empty() || new_name.contains('/') {
            return Err("enter a name without “/”".into());
        }
        if let Some(why) = self.names.borrow().violation(new_name) {
            return Err(why);
        }
        let parent = ripples_core::dav::path::parent(path).to_string();
        let from = c.cfg.local_path.join(path);
        let to = c.cfg.local_path.join(ripples_core::dav::path::join(&parent, new_name));
        if to.symlink_metadata().is_ok() {
            return Err(format!("“{new_name}” already exists"));
        }
        std::fs::rename(&from, &to).map_err(|e| e.to_string())?;
        self.log.info(format!("[{}] renamed {path} to {new_name}", c.cfg.name));
        let renamed = ripples_core::dav::path::join(&parent, new_name);
        let targets = vec![renamed.clone()];
        self.apply(&c, false, &[parent], &targets, move |_, o| error_under(o, std::slice::from_ref(&renamed))).await
    }

    /// Lists the file in its folder's .no-sync, so it stays on this device only.
    pub async fn ignore_local(&self, conn: &str, path: &str) -> Result<&'static str, String> {
        use std::io::Write;
        let c = self.conn(conn)?;
        let parent = ripples_core::dav::path::parent(path).to_string();
        let name = ripples_core::dav::path::file_name(path);
        let list = c.cfg.local_path.join(&parent).join(NO_SYNC_FILENAME);
        let existing = std::fs::read_to_string(&list).unwrap_or_default();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&list).map_err(|e| e.to_string())?;
        let sep = if existing.is_empty() || existing.ends_with('\n') { "" } else { "\n" };
        writeln!(f, "{sep}{name}").map_err(|e| e.to_string())?;
        self.log.info(format!("[{}] {path} added to {}", c.cfg.name, NO_SYNC_FILENAME));
        self.apply(&c, false, &[parent], &[], |_, _| None).await
    }

    fn active_client(&self) -> Result<Rc<DavClient>, String> {
        self.client.borrow().clone().ok_or_else(|| "the account isn't connected".to_string())
    }

    pub async fn list_remote_folders(&self, rel: &str) -> Result<Vec<String>, String> {
        let client = self.active_client()?;
        let rel = rel.trim_matches('/');
        let entries = client.list(rel).await.map_err(|e| e.to_string())?;
        let mut names: Vec<String> =
            entries.into_iter().filter(|e| e.is_dir && e.path.trim_matches('/') != rel).map(|e| ripples_core::dav::path::file_name(&e.path).to_string()).collect();
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    pub async fn create_remote_folder(&self, rel: &str) -> Result<(), String> {
        let client = self.active_client()?;
        match client.mkcol(rel.trim_matches('/')).await.map_err(|e| e.to_string())? {
            ripples_core::dav::Mkcol::Created(_) => Ok(()),
            ripples_core::dav::Mkcol::Exists => Err("a folder with that name already exists".into()),
        }
    }

    pub fn conflicts(&self) -> Vec<ConflictInfo> {
        let mut out = Vec::new();
        for c in self.conns.borrow().values() {
            for x in c.engine.journal().conflicts().unwrap_or_default() {
                out.push(ConflictInfo {
                    connection: c.cfg.id.clone(),
                    path: x.path,
                    kind: kind_name(x.kind).to_string(),
                    detected_at: x.detected_at,
                    resolutions: Resolution::allowed_for(x.kind).iter().map(|r| resolution_name(*r).to_string()).collect(),
                });
            }
        }
        out
    }

    pub async fn resolve(self: Rc<Self>, conn: &str, path: &str, how: &str) -> Result<&'static str, String> {
        let (how, label) = match how {
            "keep-local" => (Resolution::KeepLocal, "Keep local"),
            "keep-remote" => (Resolution::KeepRemote, "Keep remote"),
            "keep-both" => (Resolution::KeepBoth, "Rename local"),
            "rename-remote" => (Resolution::KeepBothRenameRemote, "Rename remote"),
            _ => return Err(format!("unknown resolution {how}")),
        };
        let c = self.conn(conn)?;
        c.engine.resolve(path, how).await.map_err(|e| e.to_string())?;
        self.log.info(format!("[{}] resolution chosen for {path}: {label}", c.cfg.name));
        c.status.borrow_mut().conflicts = c.engine.journal().conflicts().map(|v| v.len()).unwrap_or(0);
        self.emit_status();
        self.conflicts_went_away();
        let parent = ripples_core::dav::path::parent(path).to_string();
        let path = path.to_string();
        let targets = vec![path.clone()];
        self.apply(&c, false, &[parent], &targets, move |c, o| {
            if c.engine.journal().conflict(&path).ok().flatten().is_some() {
                return Some(format!("{path} changed again and needs a new decision"));
            }
            error_under(o, std::slice::from_ref(&path))
        })
        .await
    }

    /// Starts a round for `c` and waits for its outcome.
    async fn round_for(&self, c: &Rc<Conn>, force: bool, dirty: &[String]) -> Result<RoundOutcome, String> {
        let (tx, rx) = futures_channel::oneshot::channel();
        c.waiters.borrow_mut().push(tx);
        {
            let mut p = c.pending.borrow_mut();
            p.any = true;
            p.force |= force;
            p.now = true;
            p.dirty.extend(dirty.iter().cloned());
        }
        if !c.running.get() {
            self.schedule(c, Duration::ZERO);
        }
        rx.await.unwrap_or_else(|_| Err("the connection restarted".into()))
    }

    /// Carries out a user's choice now: runs rounds until `unsettled` finds nothing wrong,
    /// retrying failures a few times and waiting while work on `targets` is deferred. "paused"
    /// when a hold keeps it from running yet; the pending work then runs when the hold lifts.
    async fn apply(&self, c: &Rc<Conn>, force: bool, dirty: &[String], targets: &[String], unsettled: impl Fn(&Conn, &RoundOutcome) -> Option<String>) -> Result<&'static str, String> {
        let id = c.cfg.id.clone();
        let mut attempt = 1;
        let mut deferrals = 0;
        let result = loop {
            // A restart replaces the connection; the choice carries over to the new one.
            let c = match self.conn(&id) {
                Ok(c) => c,
                Err(e) => break Err(e),
            };
            if self.switch_now.get() || self.hold_reason().is_some_and(|why| !force || why == "offline") {
                let mut p = c.pending.borrow_mut();
                p.any = true;
                p.dirty.extend(dirty.iter().cloned());
                break Ok("paused");
            }
            let why = match self.round_for(&c, force, dirty).await {
                Ok(o) => match unsettled(&c, &o) {
                    None if o.retry_after.is_some() && targets.iter().any(|t| o.deferred.iter().any(|x| under_or_at(x, t) || under_or_at(t, x))) => {
                        deferrals += 1;
                        if deferrals > APPLY_MAX_DEFERRALS {
                            break Err("still waiting for the files to settle".into());
                        }
                        glib::timeout_future(o.retry_after.unwrap_or(APPLY_RETRY_WAIT)).await;
                        continue;
                    }
                    None => break Ok("done"),
                    Some(why) => why,
                },
                Err(e) => e,
            };
            if attempt >= APPLY_ATTEMPTS {
                break Err(why);
            }
            attempt += 1;
            glib::timeout_future(APPLY_RETRY_WAIT).await;
        };
        result
    }

    /// Runs a choice about `paths`, unless one about any of them is still being carried out;
    /// then this waits for that one's outcome instead of starting another.
    pub async fn choose(&self, conn: &str, paths: Vec<String>, work: impl std::future::Future<Output = Result<&'static str, String>>) -> Result<&'static str, String> {
        let keys: Vec<(String, String)> = paths.into_iter().map(|p| (conn.to_string(), p)).collect();
        if let Some(k) = keys.iter().find(|k| self.choices.borrow().contains_key(*k)) {
            let (tx, rx) = futures_channel::oneshot::channel();
            self.choices.borrow_mut().entry(k.clone()).or_default().push(tx);
            return rx.await.unwrap_or_else(|_| Err("the choice was dropped".into()));
        }
        for k in &keys {
            self.choices.borrow_mut().insert(k.clone(), Vec::new());
        }
        self.emit_status();
        let result = work.await;
        for k in &keys {
            for tx in self.choices.borrow_mut().remove(k).unwrap_or_default() {
                let _ = tx.send(result.clone());
            }
        }
        self.emit_status();
        result
    }

    /// The outcome of a choice about `path` still being carried out, or "done" when there is none.
    pub async fn await_choice(&self, conn: &str, path: &str) -> Result<&'static str, String> {
        let key = (conn.to_string(), path.to_string());
        if !self.choices.borrow().contains_key(&key) {
            return Ok("done");
        }
        let (tx, rx) = futures_channel::oneshot::channel();
        self.choices.borrow_mut().entry(key).or_default().push(tx);
        rx.await.unwrap_or_else(|_| Err("the choice was dropped".into()))
    }

    pub fn status(&self) -> Status {
        let hold = self.hold_reason();
        let (state, reason, account, version) = match &*self.account.borrow() {
            AccountState::None(why) if why == "no account" => ("no-account".to_string(), None, None, None),
            AccountState::None(why) => ("error".to_string(), Some(why.clone()), None, None),
            AccountState::Ready { label, info } => {
                let syncing = self.conns.borrow().values().any(|c| c.running.get());
                let state = match hold.as_deref() {
                    Some("paused") => "paused",
                    Some("offline") => "offline",
                    Some(_) => "held",
                    None if syncing => "syncing",
                    None => "idle",
                };
                (state.to_string(), hold.clone(), Some(label.clone()), info.as_ref().as_ref().map(|i| i.version.clone()))
            }
        };
        let cfg = self.config.borrow();
        let active = cfg.active_account_id.clone();
        let cached = active.as_ref().and_then(|a| cfg.cached_server_themes.get(a)).cloned();
        let server_theming = cached.is_some();
        let theme = cached.filter(|_| cfg.apply_server_theming);
        drop(cfg);
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            commit: self.commit.clone(),
            state,
            active_account_id: active,
            theme,
            server_theming,
            reason,
            account,
            server_version: version,
            push: self.push_up.get(),
            log_file: self.log.path().map(|p| p.to_string_lossy().into_owned()),
            sign_in_needed: self.sign_in_needed.get() && matches!(&*self.account.borrow(), AccountState::None(_)),
            connections: self
                .conns
                .borrow()
                .values()
                .map(|c| {
                    let mut waiting: Vec<String> = self.choices.borrow().keys().filter(|(id, _)| *id == c.cfg.id).map(|(_, p)| p.clone()).collect();
                    waiting.sort();
                    ConnStatus { waiting, ..c.status.borrow().clone() }
                })
                .collect(),
        }
    }

    fn emit_status(&self) {
        let status = self.status();
        if crate::autostart::in_flatpak() {
            let message = background_message(&status);
            if !message.is_empty() && self.background_message.replace(message.clone()) != message {
                crate::autostart::set_status(&self.bus, &message);
            }
        }
        if let Some(f) = self.on_status.borrow().as_ref() {
            f(&status);
        }
    }

    /// Adds a direct Nextcloud account, or replaces the app password of the matching one.
    pub async fn add_direct_account(&self, server: &str, login: &str, app_password: &str) -> Result<String, String> {
        let server = crate::login::normalize_server(server);
        let info = account::probe_nextcloud(&server, login, app_password).await.map_err(|e| e.to_string())?;
        let mut cfg = self.config.borrow().clone();
        let existing = cfg.direct_accounts.iter().find(|d| d.server == server && d.login_name == login).map(|d| d.account_id.clone());
        let id = existing.clone().unwrap_or_else(|| format!("direct-{:x}", glib::real_time()));
        accounts::store_keyring_password(&id, app_password).await?;
        match cfg.direct_accounts.iter_mut().find(|d| d.account_id == id) {
            Some(d) => d.signed_out = false,
            None => cfg.direct_accounts.push(crate::config::DirectNextcloudAccount {
                account_id: id.clone(),
                server: server.clone(),
                login_name: login.to_string(),
                signed_out: false,
            }),
        }
        if cfg.active_account_id.is_none() {
            cfg.active_account_id = Some(id.clone());
        }
        self.log.info(format!("{} account {login} on Nextcloud {}", if existing.is_some() { "updated" } else { "added" }, info.version));
        self.set_config(cfg)?;
        Ok(id)
    }

    pub fn set_login_handler(&self, f: impl Fn(Result<String, String>) + 'static) {
        *self.on_login.borrow_mut() = Some(Box::new(f));
    }

    /// Starts Login Flow v2 and returns the URL the user must open. Completion arrives through
    /// the login handler.
    pub async fn start_login(self: Rc<Self>, server: &str, open_browser: bool) -> Result<String, String> {
        self.cancel_login();
        let started = crate::login::start(server).await?;
        let url = started.login_url.clone();
        if open_browser {
            if let Err(e) = gio::AppInfo::launch_default_for_uri_future(&url, None::<&gio::AppLaunchContext>).await {
                self.log.info(format!("couldn't open the browser: {e}"));
            }
        }
        let cancel = Rc::new(Cell::new(false));
        *self.login_cancel.borrow_mut() = Some(cancel.clone());
        let me = self.clone();
        let busy = self.busy();
        glib::spawn_future_local(async move {
            let _busy = busy;
            let result = match crate::login::wait(&started, || cancel.get()).await {
                Ok(g) => me.add_direct_account(&g.server, &g.login_name, &g.app_password).await,
                Err(e) => Err(e),
            };
            if !cancel.get() {
                me.login_cancel.borrow_mut().take();
            }
            if let Err(e) = &result {
                me.log.info(format!("login: {e}"));
            }
            if let Some(f) = me.on_login.borrow().as_ref() {
                f(result);
            }
        });
        Ok(url)
    }

    pub fn cancel_login(&self) {
        if let Some(c) = self.login_cancel.borrow_mut().take() {
            c.set(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_messages() {
        let st = |state: &str, reason: Option<&str>| Status { state: state.into(), reason: reason.map(str::to_string), ..Default::default() };
        assert_eq!(background_message(&st("error", Some("starting"))), "");
        assert_eq!(background_message(&st("held", Some("paused on a metered network"))), "Paused on a metered connection");
        assert_eq!(background_message(&st("held", Some("paused while power saver is on"))), "Paused in power saver mode");
        assert_eq!(background_message(&st("idle", None)), "Up to date");
        assert_eq!(background_message(&st("held", Some("paused on a metered network (T-Mobile)"))), "Paused on a metered connection (T-Mobile)");
        assert_eq!(background_message(&Status { sign_in_needed: true, ..st("error", Some("expired")) }), "Needs you to sign in again");
        assert_eq!(background_message(&st("error", Some("timed out"))), "Can't connect to the server");
        let mut s = st("idle", None);
        s.connections.push(ConnStatus { conflicts: 2, errors: vec![("a".into(), "b".into())], ..Default::default() });
        assert_eq!(background_message(&s), "3 sync issues");
        s.state = "syncing".into();
        assert_eq!(background_message(&s), "Syncing");
    }
}
