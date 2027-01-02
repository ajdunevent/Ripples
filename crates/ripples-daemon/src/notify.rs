//! Desktop notifications: the notification portal inside Flatpak, org.freedesktop.Notifications
//! outside it. The portal can't tell which app an unsandboxed process belongs to.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use glib::variant::ToVariant;

const FDO_SERVICE: &str = "org.freedesktop.Notifications";
const FDO_PATH: &str = "/org/freedesktop/Notifications";
const FDO_IFACE: &str = "org.freedesktop.Notifications";
const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_IFACE: &str = "org.freedesktop.portal.Notification";
const APP_ID: &str = "net.dunevent.Ripples";

/// Portal actions with the `app.` prefix go to the D-Bus-activatable UI directly, so a click
/// works after the daemon restarted; without activation they arrive here as ActionInvoked.
fn portal_action(key: &str) -> &'static str {
    if key.starts_with("server:") {
        "open-link"
    } else if wants_issues(key) {
        "app.show-issues"
    } else {
        "app.open"
    }
}

fn wants_issues(key: &str) -> bool {
    key == "conflicts" || key.starts_with("mass-delete:")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Portal,
    Fdo,
}

impl Backend {
    /// `RIPPLES_NOTIFY=portal|fdo` overrides the sandbox check.
    pub fn detect() -> Backend {
        match std::env::var("RIPPLES_NOTIFY").as_deref() {
            Ok("portal") => Backend::Portal,
            Ok("fdo") => Backend::Fdo,
            _ if std::path::Path::new("/.flatpak-info").exists() => Backend::Portal,
            _ => Backend::Fdo,
        }
    }
}

/// Names of button actions, followed by the button's index.
const BUTTON: &str = "button-";

fn button_index(action: &str) -> Option<usize> {
    action.strip_prefix(BUTTON)?.parse().ok()
}

/// Notifications with the same key replace each other instead of stacking.
pub struct Notifier {
    log: Rc<crate::log::Log>,
    bus: gio::DBusConnection,
    backend: Backend,
    /// Keys currently shown, with the fdo server id (0 for the portal, which takes the key as id).
    ids: Rc<RefCell<HashMap<String, u32>>>,
    _sub: gio::SignalSubscription,
}

impl Notifier {
    /// `on_activate` gets the key of a clicked notification, and the index of the button if one was clicked.
    pub fn new(bus: &gio::DBusConnection, log: Rc<crate::log::Log>, on_activate: impl Fn(&str, Option<usize>) + 'static) -> Self {
        let backend = Backend::detect();
        let ids: Rc<RefCell<HashMap<String, u32>>> = Rc::default();
        let sub = match backend {
            Backend::Portal => {
                let map = ids.clone();
                bus.subscribe_to_signal(
                    Some(PORTAL_SERVICE),
                    Some(PORTAL_IFACE),
                    Some("ActionInvoked"),
                    Some(PORTAL_PATH),
                    None,
                    gio::DBusSignalFlags::NONE,
                    // The portal's signal also reaches other apps' clicks, so only keys shown here count.
                    move |sig| {
                        let key: Option<String> = sig.parameters.child_value(0).get();
                        if let Some(k) = key.filter(|k| map.borrow().contains_key(k)) {
                            on_activate(&k, sig.parameters.child_value(1).str().and_then(button_index));
                        }
                    },
                )
            }
            Backend::Fdo => {
                let map = ids.clone();
                bus.subscribe_to_signal(Some(FDO_SERVICE), Some(FDO_IFACE), Some("ActionInvoked"), Some(FDO_PATH), None, gio::DBusSignalFlags::NONE, move |sig| {
                    let Some((id, action)) = sig.parameters.get::<(u32, String)>() else { return };
                    let key = map.borrow().iter().find(|(_, v)| **v == id).map(|(k, _)| k.clone());
                    if let Some(k) = key {
                        on_activate(&k, button_index(&action));
                    }
                })
            }
        };
        log.debug(format!("notifications via {backend:?}"));
        Notifier { log, bus: bus.clone(), backend, ids, _sub: sub }
    }

    pub fn show(&self, key: &str, summary: &str, body: &str, buttons: &[&str], urgent: bool) {
        match self.backend {
            Backend::Portal => self.show_portal(key, summary, body, buttons, urgent),
            Backend::Fdo => self.show_fdo(key, summary, body, buttons, urgent),
        }
    }

    fn show_portal(&self, key: &str, summary: &str, body: &str, buttons: &[&str], urgent: bool) {
        let n = glib::VariantDict::new(None);
        n.insert_value("title", &summary.to_variant());
        n.insert_value("body", &body.to_variant());
        n.insert_value("default-action", &portal_action(key).to_variant());
        if urgent {
            n.insert_value("priority", &"urgent".to_variant());
        }
        if !buttons.is_empty() {
            let list: Vec<HashMap<&str, glib::Variant>> =
                buttons.iter().enumerate().map(|(i, label)| HashMap::from([("label", label.to_variant()), ("action", format!("{BUTTON}{i}").to_variant())])).collect();
            n.insert_value("buttons", &list.to_variant());
        }
        let args = glib::Variant::tuple_from_iter([key.to_variant(), n.end()]);
        self.ids.borrow_mut().insert(key.to_string(), 0);
        let (bus, log) = (self.bus.clone(), self.log.clone());
        glib::spawn_future_local(async move {
            if let Err(e) = bus.call_future(Some(PORTAL_SERVICE), PORTAL_PATH, PORTAL_IFACE, "AddNotification", Some(&args), None, gio::DBusCallFlags::NONE, 5_000).await {
                log.debug(format!("notification not shown: {e}"));
            }
        });
    }

    fn show_fdo(&self, key: &str, summary: &str, body: &str, buttons: &[&str], urgent: bool) {
        let replaces = *self.ids.borrow_mut().entry(key.to_string()).or_insert(0);
        let hints = glib::VariantDict::new(None);
        hints.insert_value("desktop-entry", &APP_ID.to_variant());
        if urgent {
            hints.insert_value("urgency", &2u8.to_variant());
        }
        let mut actions = vec!["default".to_string(), if key.starts_with("server:") { "Open" } else { "Open Ripples" }.to_string()];
        for (i, label) in buttons.iter().enumerate() {
            actions.extend([format!("{BUTTON}{i}"), label.to_string()]);
        }
        let args = glib::Variant::tuple_from_iter([
            "Ripples".to_variant(),
            replaces.to_variant(),
            APP_ID.to_variant(),
            summary.to_variant(),
            body.to_variant(),
            actions.to_variant(),
            hints.end(),
            (-1i32).to_variant(),
        ]);
        let (bus, ids, log) = (self.bus.clone(), self.ids.clone(), self.log.clone());
        let key = key.to_string();
        glib::spawn_future_local(async move {
            let r = bus
                .call_future(Some(FDO_SERVICE), FDO_PATH, FDO_IFACE, "Notify", Some(&args), Some(glib::VariantTy::new("(u)").unwrap()), gio::DBusCallFlags::NONE, 5_000)
                .await;
            match r.map(|v| v.get::<(u32,)>()) {
                Ok(Some((id,))) => {
                    ids.borrow_mut().insert(key, id);
                }
                Ok(None) => log.debug("notification server sent an unexpected reply"),
                Err(e) => log.debug(format!("notification not shown: {e}")),
            }
        });
    }

    pub fn is_shown(&self, key: &str) -> bool {
        self.ids.borrow().contains_key(key)
    }

    pub fn shown(&self) -> HashMap<String, u32> {
        self.ids.borrow().clone()
    }

    /// Counts notifications a replaced daemon left as shown by this one.
    pub fn adopt(&self, ids: HashMap<String, u32>) {
        *self.ids.borrow_mut() = ids;
    }

    pub fn withdraw(&self, key: &str) {
        let bus = self.bus.clone();
        let Some(id) = self.ids.borrow_mut().remove(key) else { return };
        match self.backend {
            Backend::Portal => {
                let key = key.to_string();
                glib::spawn_future_local(async move {
                    let _ = bus.call_future(Some(PORTAL_SERVICE), PORTAL_PATH, PORTAL_IFACE, "RemoveNotification", Some(&(key,).to_variant()), None, gio::DBusCallFlags::NONE, 5_000).await;
                });
            }
            Backend::Fdo => {
                glib::spawn_future_local(async move {
                    let _ = bus.call_future(Some(FDO_SERVICE), FDO_PATH, FDO_IFACE, "CloseNotification", Some(&(id,).to_variant()), None, gio::DBusCallFlags::NONE, 5_000).await;
                });
            }
        }
    }
}

/// Launches the UI binary installed beside the daemon, at the sync issues for `key`s that
/// are about them.
pub fn open_ui(log: &crate::log::Log, key: Option<&str>) {
    let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("ripples")));
    let Some(p) = exe.filter(|p| p.exists()) else {
        log.info("the Ripples window isn't installed beside the daemon");
        return;
    };
    let mut argv = vec![p.into_os_string()];
    if key.is_some_and(wants_issues) {
        argv.push("--issues".into());
    }
    let argv: Vec<&std::ffi::OsStr> = argv.iter().map(|a| a.as_os_str()).collect();
    match gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE) {
        Ok(child) => {
            glib::spawn_future_local(async move {
                let _ = child.wait_future().await;
            });
        }
        Err(e) => log.info(format!("couldn't start the Ripples window: {e}")),
    }
}
