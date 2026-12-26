use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use glib::variant::ToVariant;
use ripples_ipc::config::{AppConfig, CustomExcludePatterns};
use ripples_ipc::{AccountList, ConflictInfo, ConflictSides, Status, BUS_NAME, INTERFACE, OBJECT_PATH};
use serde::de::DeserializeOwned;

const CALL_TIMEOUT_MS: i32 = 60_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// Held by a pause or another hold; it runs when syncing resumes.
    Paused,
}

pub enum Event {
    Status(Box<Status>),
    Progress { connection: String, path: String, upload: bool, done: u64, total: u64 },
    LogLine(String),
    LoginFinished(Result<String, String>),
    ConfigChanged,
    /// The daemon was told to quit.
    Quitting,
    /// The daemon left the bus.
    Gone,
}

type Listener = Box<dyn Fn(&Event)>;

pub struct Daemon {
    bus: gio::DBusConnection,
    listeners: Rc<RefCell<Vec<Listener>>>,
    _subs: Vec<gio::SignalSubscription>,
    _watch: gio::WatcherId,
}

pub fn message(e: &glib::Error) -> String {
    let mut e = e.clone();
    gio::DBusError::strip_remote_error(&mut e);
    e.message().to_string()
}

impl Daemon {
    pub fn new(bus: &gio::DBusConnection) -> Rc<Daemon> {
        let listeners: Rc<RefCell<Vec<Listener>>> = Rc::default();
        let emit = {
            let l = listeners.clone();
            move |e: Event| {
                for f in l.borrow().iter() {
                    f(&e);
                }
            }
        };
        let emit = Rc::new(emit);
        let sub = {
            let emit = emit.clone();
            bus.subscribe_to_signal(Some(BUS_NAME), Some(INTERFACE), None, Some(OBJECT_PATH), None, gio::DBusSignalFlags::NONE, move |sig| {
                let p = sig.parameters;
                let ev = match sig.signal_name {
                    "StatusChanged" => p.get::<(String,)>().and_then(|(j,)| serde_json::from_str(&j).ok()).map(|s| Event::Status(Box::new(s))),
                    "Progress" => p.get::<(String, String, bool, u64, u64)>().map(|(connection, path, upload, done, total)| Event::Progress { connection, path, upload, done, total }),
                    "LogLine" => p.get::<(String,)>().map(|(l,)| Event::LogLine(l)),
                    "LoginFinished" => p.get::<(bool, String)>().map(|(ok, s)| Event::LoginFinished(if ok { Ok(s) } else { Err(s) })),
                    "ConfigChanged" => Some(Event::ConfigChanged),
                    "Quitting" => Some(Event::Quitting),
                    _ => None,
                };
                if let Some(ev) = ev {
                    emit(ev);
                }
            })
        };
        let watch = {
            let emit = emit.clone();
            gio::bus_watch_name_on_connection(bus, BUS_NAME, gio::BusNameWatcherFlags::NONE, |_, _, _| {}, move |_, _| emit(Event::Gone))
        };
        Rc::new(Daemon { bus: bus.clone(), listeners, _subs: vec![sub], _watch: watch })
    }

    pub fn connect(&self, f: impl Fn(&Event) + 'static) {
        self.listeners.borrow_mut().push(Box::new(f));
    }

    async fn call(&self, method: &str, args: Option<glib::Variant>, flags: gio::DBusCallFlags) -> Result<glib::Variant, glib::Error> {
        self.bus.call_future(Some(BUS_NAME), OBJECT_PATH, INTERFACE, method, args.as_ref(), None, flags, CALL_TIMEOUT_MS).await
    }

    /// For calls that return once the daemon has carried out a choice: "done", or "paused"
    /// when it waits for syncing to resume.
    async fn outcome(&self, method: &str, args: glib::Variant) -> Result<Applied, String> {
        let v = self
            .bus
            .call_future(Some(BUS_NAME), OBJECT_PATH, INTERFACE, method, Some(&args), None, gio::DBusCallFlags::NONE, i32::MAX)
            .await
            .map_err(|e| message(&e))?;
        let (o,) = v.get::<(String,)>().ok_or("unexpected reply")?;
        Ok(if o == "paused" { Applied::Paused } else { Applied::Done })
    }

    async fn void(&self, method: &str, args: Option<glib::Variant>) -> Result<(), String> {
        self.call(method, args, gio::DBusCallFlags::NONE).await.map(|_| ()).map_err(|e| message(&e))
    }

    async fn json<T: DeserializeOwned>(&self, method: &str) -> Result<T, String> {
        let v = self.call(method, None, gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        let (text,) = v.get::<(String,)>().ok_or("unexpected reply")?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    pub async fn ensure_running(&self) -> Result<Status, String> {
        match self.call("GetStatus", None, gio::DBusCallFlags::NONE).await {
            Ok(v) => return parse_status(&v),
            Err(e) if !e.matches(gio::DBusError::ServiceUnknown) => return Err(message(&e)),
            Err(_) => {}
        }
        spawn_service(&[])?;
        for _ in 0..50 {
            glib::timeout_future(Duration::from_millis(100)).await;
            if let Ok(v) = self.call("GetStatus", None, gio::DBusCallFlags::NO_AUTO_START).await {
                return parse_status(&v);
            }
        }
        Err("the Ripples background service didn't start".into())
    }

    /// Has this window's version of the service replace an older one.
    pub fn replace_older(&self, s: &Status) {
        if !ripples_ipc::older(&s.version, env!("CARGO_PKG_VERSION")) {
            return;
        }
        if let Err(e) = spawn_service(&["--takeover"]) {
            eprintln!("couldn't replace the background service: {e}");
        }
    }

    pub async fn config(&self) -> Result<AppConfig, String> {
        self.json("GetConfig").await
    }
    pub async fn set_config(&self, c: &AppConfig) -> Result<(), String> {
        let text = serde_json::to_string(c).map_err(|e| e.to_string())?;
        self.void("SetConfig", Some((text,).to_variant())).await
    }
    pub async fn exclude_patterns(&self) -> Result<CustomExcludePatterns, String> {
        self.json("GetExcludePatterns").await
    }
    pub async fn set_exclude_patterns(&self, p: &CustomExcludePatterns) -> Result<(), String> {
        let text = serde_json::to_string(p).map_err(|e| e.to_string())?;
        self.void("SetExcludePatterns", Some((text,).to_variant())).await
    }
    pub async fn conflicts(&self) -> Result<Vec<ConflictInfo>, String> {
        self.json("GetConflicts").await
    }
    pub async fn accounts(&self) -> Result<AccountList, String> {
        self.json("ListAccounts").await
    }
    pub async fn sync_now(&self) -> Result<(), String> {
        self.void("SyncNow", None).await
    }
    pub async fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.void("SetPaused", Some((paused,).to_variant())).await
    }
    pub async fn resolve(&self, conn: &str, path: &str, how: &str) -> Result<Applied, String> {
        self.outcome("Resolve", (conn, path, how).to_variant()).await
    }
    /// `keep` paths are deleted except for what this device excludes.
    pub async fn decide_deletes(&self, conn: &str, delete: &[String], restore: &[String], keep: &[String]) -> Result<Applied, String> {
        if !keep.is_empty() {
            return self.outcome("DecideDeletesKeeping", (conn, delete, restore, keep).to_variant()).await;
        }
        self.outcome("DecideDeletes", (conn, delete, restore).to_variant()).await
    }
    /// Server entries under the deleted folder `dir` that this device excludes.
    pub async fn excluded_under(&self, conn: &str, dir: &str) -> Vec<String> {
        let v = self.call("GetExcludedUnder", Some((conn, dir).to_variant()), gio::DBusCallFlags::NONE).await;
        v.ok().and_then(|v| v.get::<(Vec<String>,)>()).map(|(p,)| p).unwrap_or_default()
    }
    /// Synced entries directly inside `dir`: path, is_dir, files at or under it.
    pub async fn synced_children(&self, conn: &str, dir: &str) -> Result<Vec<(String, bool, u64)>, String> {
        let v = self.call("GetSyncedChildren", Some((conn, dir).to_variant()), gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        v.get::<(Vec<(String, bool, u64)>,)>().map(|(c,)| c).ok_or_else(|| "unexpected reply".into())
    }
    pub async fn conflict_sides(&self, conn: &str, path: &str) -> Result<ConflictSides, String> {
        let v = self.call("GetConflictSides", Some((conn, path).to_variant()), gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        let (text,) = v.get::<(String,)>().ok_or("unexpected reply")?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }
    pub async fn rename_local(&self, conn: &str, path: &str, new_name: &str) -> Result<Applied, String> {
        self.outcome("RenameLocal", (conn, path, new_name).to_variant()).await
    }
    pub async fn ignore_local(&self, conn: &str, path: &str) -> Result<Applied, String> {
        self.outcome("IgnoreLocal", (conn, path).to_variant()).await
    }
    pub async fn await_choice(&self, conn: &str, path: &str) -> Result<Applied, String> {
        self.outcome("AwaitChoice", (conn, path).to_variant()).await
    }
    pub async fn retry(&self, conn: &str, path: &str) -> Result<Applied, String> {
        self.outcome("Retry", (conn, path).to_variant()).await
    }
    pub async fn add_nextcloud_account(&self, server: &str, login: &str, app_password: &str) -> Result<String, String> {
        let v = self.call("AddNextcloudAccount", Some((server, login, app_password).to_variant()), gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        v.get::<(String,)>().map(|(s,)| s).ok_or_else(|| "unexpected reply".into())
    }
    pub async fn select_account(&self, id: &str) -> Result<(), String> {
        self.void("SelectAccount", Some((id,).to_variant())).await
    }
    pub async fn remove_account(&self, id: &str) -> Result<(), String> {
        self.void("RemoveAccount", Some((id,).to_variant())).await
    }
    pub async fn start_login(&self, server: &str, open_browser: bool) -> Result<String, String> {
        let v = self.call("StartLogin", Some((server, open_browser).to_variant()), gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        v.get::<(String,)>().map(|(s,)| s).ok_or_else(|| "unexpected reply".into())
    }
    pub async fn cancel_login(&self) -> Result<(), String> {
        self.void("CancelLogin", None).await
    }
    pub async fn remote_folders(&self, path: &str) -> Result<Vec<String>, String> {
        let v = self.call("ListRemoteFolders", Some((path,).to_variant()), gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        v.get::<(Vec<String>,)>().map(|(n,)| n).ok_or_else(|| "unexpected reply".into())
    }
    pub async fn create_remote_folder(&self, path: &str) -> Result<(), String> {
        self.void("CreateRemoteFolder", Some((path,).to_variant())).await
    }
    pub async fn log(&self, lines: u32) -> Result<Vec<String>, String> {
        let v = self.call("GetLog", Some((lines,).to_variant()), gio::DBusCallFlags::NONE).await.map_err(|e| message(&e))?;
        v.get::<(Vec<String>,)>().map(|(n,)| n).ok_or_else(|| "unexpected reply".into())
    }
    pub async fn quit(&self) -> Result<(), String> {
        self.call("Quit", None, gio::DBusCallFlags::NO_AUTO_START).await.map(|_| ()).map_err(|e| message(&e))
    }
}

fn spawn_service(args: &[&str]) -> Result<(), String> {
    let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("ripples-daemon")));
    let exe = exe.filter(|p| p.exists()).ok_or("the Ripples background service isn't installed")?;
    let mut argv = vec![exe.as_os_str()];
    argv.extend(args.iter().map(std::ffi::OsStr::new));
    let child = gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE).map_err(|e| e.to_string())?;
    glib::spawn_future_local(async move {
        let _ = child.wait_future().await;
    });
    Ok(())
}

fn parse_status(v: &glib::Variant) -> Result<Status, String> {
    let (text,) = v.get::<(String,)>().ok_or("unexpected reply")?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}
