//! StatusNotifierItem and com.canonical.dbusmenu on a bus connection of their own.
//!
//! One pre-drawn icon per state, sent as pixmaps at 16/24/32/48 px. Overlay icons didn't render
//! in GNOME Shell's AppIndicator extension, and a single 48 px pixmap downscaled poorly there.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use glib::variant::ToVariant;
use glib::Variant;

use crate::service::Status;

const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const ITEM_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";

const XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierItem">
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="WindowId" type="i" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="IconPixmap" type="a(iiay)" access="read"/>
    <property name="OverlayIconName" type="s" access="read"/>
    <property name="OverlayIconPixmap" type="a(iiay)" access="read"/>
    <property name="AttentionIconName" type="s" access="read"/>
    <property name="AttentionIconPixmap" type="a(iiay)" access="read"/>
    <property name="AttentionMovieName" type="s" access="read"/>
    <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
    <property name="Menu" type="o" access="read"/>
    <method name="ContextMenu"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
    <method name="Activate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
    <method name="SecondaryActivate"><arg name="x" type="i" direction="in"/><arg name="y" type="i" direction="in"/></method>
    <method name="Scroll"><arg name="delta" type="i" direction="in"/><arg name="orientation" type="s" direction="in"/></method>
    <signal name="NewTitle"/>
    <signal name="NewIcon"/>
    <signal name="NewAttentionIcon"/>
    <signal name="NewOverlayIcon"/>
    <signal name="NewToolTip"/>
    <signal name="NewStatus"><arg name="status" type="s"/></signal>
  </interface>
  <interface name="com.canonical.dbusmenu">
    <property name="Version" type="u" access="read"/>
    <property name="TextDirection" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconThemePath" type="as" access="read"/>
    <method name="GetLayout">
      <arg type="i" name="parentId" direction="in"/>
      <arg type="i" name="recursionDepth" direction="in"/>
      <arg type="as" name="propertyNames" direction="in"/>
      <arg type="u" name="revision" direction="out"/>
      <arg type="(ia{sv}av)" name="layout" direction="out"/>
    </method>
    <method name="GetGroupProperties">
      <arg type="ai" name="ids" direction="in"/>
      <arg type="as" name="propertyNames" direction="in"/>
      <arg type="a(ia{sv})" name="properties" direction="out"/>
    </method>
    <method name="GetProperty">
      <arg type="i" name="id" direction="in"/>
      <arg type="s" name="name" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <method name="Event">
      <arg type="i" name="id" direction="in"/>
      <arg type="s" name="eventId" direction="in"/>
      <arg type="v" name="data" direction="in"/>
      <arg type="u" name="timestamp" direction="in"/>
    </method>
    <method name="EventGroup">
      <arg type="a(isvu)" name="events" direction="in"/>
      <arg type="ai" name="idErrors" direction="out"/>
    </method>
    <method name="AboutToShow">
      <arg type="i" name="id" direction="in"/>
      <arg type="b" name="needUpdate" direction="out"/>
    </method>
    <method name="AboutToShowGroup">
      <arg type="ai" name="ids" direction="in"/>
      <arg type="ai" name="updatesNeeded" direction="out"/>
      <arg type="ai" name="idErrors" direction="out"/>
    </method>
    <signal name="ItemsPropertiesUpdated">
      <arg type="a(ia{sv})" name="updatedProps"/>
      <arg type="a(ias)" name="removedProps"/>
    </signal>
    <signal name="LayoutUpdated">
      <arg type="u" name="revision"/>
      <arg type="i" name="parent"/>
    </signal>
    <signal name="ItemActivationRequested">
      <arg type="i" name="id"/>
      <arg type="u" name="timestamp"/>
    </signal>
  </interface>
</node>
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    NoAccount,
    Attention,
    Paused,
    Disconnected,
    Monitoring,
    Syncing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    Hide,
    SyncNow,
    TogglePause,
    Quit,
}

/// Priority: no account, then attention, then paused, then connection and sync state.
pub fn select(status: &Status) -> TrayState {
    if status.state == "no-account" || (status.state != "error" && status.connections.is_empty()) {
        return TrayState::NoAccount;
    }
    let attention = status.state == "error" || status.connections.iter().any(|c| c.conflicts > 0 || !c.held.is_empty());
    if attention {
        return TrayState::Attention;
    }
    match status.state.as_str() {
        "paused" | "held" => TrayState::Paused,
        "offline" => TrayState::Disconnected,
        "syncing" if status.connections.iter().any(|c| c.changing) => TrayState::Syncing,
        _ => TrayState::Monitoring,
    }
}

macro_rules! icon_set {
    ($state:literal, $shade:literal) => {
        [
            (16, &include_bytes!(concat!("../../../assets/icons/tray/net.dunevent.Ripples-", $state, "-", $shade, "-16.png"))[..]),
            (24, &include_bytes!(concat!("../../../assets/icons/tray/net.dunevent.Ripples-", $state, "-", $shade, "-24.png"))[..]),
            (32, &include_bytes!(concat!("../../../assets/icons/tray/net.dunevent.Ripples-", $state, "-", $shade, "-32.png"))[..]),
            (48, &include_bytes!(concat!("../../../assets/icons/tray/net.dunevent.Ripples-", $state, "-", $shade, "-48.png"))[..]),
        ]
    };
}

fn icon_files(state: TrayState, dark: bool) -> [(i32, &'static [u8]); 4] {
    match (state, dark) {
        (TrayState::NoAccount, false) => icon_set!("no-account", "light"),
        (TrayState::NoAccount, true) => icon_set!("no-account", "dark"),
        (TrayState::Attention, false) => icon_set!("attention", "light"),
        (TrayState::Attention, true) => icon_set!("attention", "dark"),
        (TrayState::Paused, false) => icon_set!("paused", "light"),
        (TrayState::Paused, true) => icon_set!("paused", "dark"),
        (TrayState::Disconnected, false) => icon_set!("disconnected", "light"),
        (TrayState::Disconnected, true) => icon_set!("disconnected", "dark"),
        (TrayState::Monitoring, false) => icon_set!("monitoring", "light"),
        (TrayState::Monitoring, true) => icon_set!("monitoring", "dark"),
        (TrayState::Syncing, false) => icon_set!("syncing", "light"),
        (TrayState::Syncing, true) => icon_set!("syncing", "dark"),
    }
}

/// RGBA PNG to the ARGB32, network-byte-order pixels SNI expects.
fn decode_argb(png_bytes: &[u8]) -> Option<(i32, i32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let mut out = Vec::with_capacity(info.buffer_size());
    for &[r, g, b, a] in buf[..info.buffer_size()].as_chunks::<4>().0 {
        out.extend_from_slice(&[a, r, g, b]);
    }
    Some((info.width as i32, info.height as i32, out))
}

struct Inner {
    state: TrayState,
    dark: bool,
    user_paused: bool,
    can_sync: bool,
    /// The Ripples window is running.
    ui: bool,
    tooltip: String,
    revision: u32,
    pixmaps: Variant,
}

impl Inner {
    fn reload_pixmaps(&mut self) {
        let v: Vec<(i32, i32, Vec<u8>)> = icon_files(self.state, self.dark).iter().filter_map(|(_, b)| decode_argb(b)).collect();
        self.pixmaps = v.to_variant();
    }

    fn sni_status(&self) -> &'static str {
        if self.state == TrayState::Attention { "NeedsAttention" } else { "Active" }
    }

    fn item(&self, id: i32) -> Option<HashMap<String, Variant>> {
        let mut p = HashMap::new();
        let label = match id {
            1 => if self.ui { "Hide Ripples" } else { "Show Ripples" },
            2 => "Sync Now",
            3 => if self.user_paused { "Resume Syncing" } else { "Pause Syncing" },
            4 => {
                p.insert("type".to_string(), "separator".to_variant());
                return Some(p);
            }
            5 => "Quit Ripples",
            _ => return None,
        };
        p.insert("label".to_string(), label.to_variant());
        p.insert("enabled".to_string(), (id != 2 || self.can_sync).to_variant());
        p.insert("visible".to_string(), true.to_variant());
        Some(p)
    }

    fn layout(&self) -> Variant {
        // The av conversion boxes each child; boxing them here too breaks the AppIndicator extension.
        let children: Vec<Variant> = (1..=5).map(|id| (id, self.item(id).unwrap_or_default(), Vec::<Variant>::new()).to_variant()).collect();
        let mut root = HashMap::new();
        root.insert("children-display".to_string(), "submenu".to_variant());
        (0i32, root, children).to_variant()
    }
}

pub struct Tray {
    /// Hosts such as the AppIndicator extension track an item by its connection, so the item
    /// only goes away when this connection closes.
    bus: RefCell<Option<gio::DBusConnection>>,
    serial: std::cell::Cell<u32>,
    inner: Rc<RefCell<Inner>>,
    regs: RefCell<Vec<gio::RegistrationId>>,
    owner: RefCell<Option<gio::OwnerId>>,
    watcher: RefCell<Option<gio::WatcherId>>,
    on_action: Rc<dyn Fn(TrayAction)>,
}

fn emit(bus: &gio::DBusConnection, path: &str, iface: &str, name: &str, args: Option<&Variant>) {
    let _ = bus.emit_signal(None, path, iface, name, args);
}

impl Tray {
    pub fn new(dark: bool, on_action: impl Fn(TrayAction) + 'static) -> Tray {
        let mut inner = Inner {
            state: TrayState::NoAccount,
            dark,
            user_paused: false,
            can_sync: false,
            ui: false,
            tooltip: String::new(),
            revision: 1,
            pixmaps: Vec::<(i32, i32, Vec<u8>)>::new().to_variant(),
        };
        inner.reload_pixmaps();
        Tray {
            bus: RefCell::default(),
            serial: Default::default(),
            inner: Rc::new(RefCell::new(inner)),
            regs: RefCell::default(),
            owner: RefCell::default(),
            watcher: RefCell::default(),
            on_action: Rc::new(on_action),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.bus.borrow().is_some()
    }

    pub fn enable(&self) -> Result<(), glib::Error> {
        if self.is_enabled() {
            return Ok(());
        }
        let addr = gio::dbus_address_get_for_bus_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
        let bus = gio::DBusConnection::for_address_sync(
            &addr,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
            gio::Cancellable::NONE,
        )?;
        let node = gio::DBusNodeInfo::for_xml(XML)?;
        let item_iface = node.lookup_interface(ITEM_IFACE).expect("in XML");
        let menu_iface = node.lookup_interface(MENU_IFACE).expect("in XML");

        let inner = self.inner.clone();
        let act = self.on_action.clone();
        let item = bus
            .register_object(ITEM_PATH, &item_iface)
            .method_call(move |_, _, _, _, method, _params, inv| {
                match method {
                    "Activate" | "SecondaryActivate" => act(TrayAction::Open),
                    _ => {}
                }
                inv.return_value(None);
            })
            .property({
                let inner = inner.clone();
                move |_, _, _, _, prop| {
                    let i = inner.borrow();
                    let empty = Vec::<(i32, i32, Vec<u8>)>::new().to_variant();
                    match prop {
                        "Category" => "ApplicationStatus".to_variant(),
                        "Id" => "net.dunevent.Ripples".to_variant(),
                        "Title" => "Ripples".to_variant(),
                        "Status" => i.sni_status().to_variant(),
                        "WindowId" => 0i32.to_variant(),
                        "IconPixmap" | "AttentionIconPixmap" => i.pixmaps.clone(),
                        "OverlayIconPixmap" => empty,
                        "ToolTip" => ("", Vec::<(i32, i32, Vec<u8>)>::new(), "Ripples", i.tooltip.as_str()).to_variant(),
                        "ItemIsMenu" => false.to_variant(),
                        "Menu" => glib::variant::ObjectPath::try_from(MENU_PATH.to_string()).unwrap().to_variant(),
                        _ => "".to_variant(),
                    }
                }
            })
            .build()?;

        let act = self.on_action.clone();
        let menu = bus
            .register_object(MENU_PATH, &menu_iface)
            .method_call(move |_, _, _, _, method, params, inv| {
                let i = inner.borrow();
                match method {
                    "GetLayout" => inv.return_value(Some(&Variant::tuple_from_iter([i.revision.to_variant(), i.layout()]))),
                    "GetGroupProperties" => {
                        let ids: Vec<i32> = params.child_value(0).get().unwrap_or_default();
                        let ids = if ids.is_empty() { (1..=5).collect() } else { ids };
                        let props: Vec<(i32, HashMap<String, Variant>)> = ids.into_iter().filter_map(|id| i.item(id).map(|p| (id, p))).collect();
                        inv.return_value(Some(&(props,).to_variant()));
                    }
                    "GetProperty" => {
                        let (id, name) = params.get::<(i32, String)>().unwrap_or_default();
                        match i.item(id).and_then(|p| p.get(&name).cloned()) {
                            Some(v) => inv.return_value(Some(&Variant::tuple_from_iter([Variant::from_variant(&v)]))),
                            None => inv.return_dbus_error("com.canonical.dbusmenu.Error", "no such property"),
                        }
                    }
                    "Event" => {
                        let id: i32 = params.child_value(0).get().unwrap_or(0);
                        let event: String = params.child_value(1).get().unwrap_or_default();
                        let ui = i.ui;
                        drop(i);
                        inv.return_value(None);
                        if event == "clicked" {
                            fire(&act, id, ui);
                        }
                    }
                    "EventGroup" => {
                        let events: Vec<(i32, String, Variant, u32)> = params.child_value(0).get().unwrap_or_default();
                        let ui = i.ui;
                        drop(i);
                        inv.return_value(Some(&(Vec::<i32>::new(),).to_variant()));
                        for (id, ev, _, _) in events {
                            if ev == "clicked" {
                                fire(&act, id, ui);
                            }
                        }
                    }
                    "AboutToShow" => inv.return_value(Some(&(false,).to_variant())),
                    "AboutToShowGroup" => inv.return_value(Some(&(Vec::<i32>::new(), Vec::<i32>::new()).to_variant())),
                    _ => inv.return_dbus_error("com.canonical.dbusmenu.Error", "unknown method"),
                }
            })
            .property(|_, _, _, _, prop| match prop {
                "Version" => 3u32.to_variant(),
                "TextDirection" => "ltr".to_variant(),
                "Status" => "normal".to_variant(),
                _ => Vec::<String>::new().to_variant(),
            })
            .build()?;
        *self.regs.borrow_mut() = vec![item, menu];

        self.serial.set(self.serial.get() + 1);
        let name = format!("org.kde.StatusNotifierItem-{}-{}", std::process::id(), self.serial.get());
        *self.owner.borrow_mut() = Some(gio::bus_own_name_on_connection(&bus, &name, gio::BusNameOwnerFlags::NONE, |_, _| {}, |_, _| {}));
        let reg_bus = bus.clone();
        *self.watcher.borrow_mut() = Some(gio::bus_watch_name_on_connection(
            &bus,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            move |_, _, _| {
                let (bus, name) = (reg_bus.clone(), name.clone());
                glib::spawn_future_local(async move {
                    let _ = bus
                        .call_future(Some(WATCHER), WATCHER_PATH, WATCHER, "RegisterStatusNotifierItem", Some(&(name,).to_variant()), None, gio::DBusCallFlags::NONE, 5_000)
                        .await;
                });
            },
            |_, _| {},
        ));
        *self.bus.borrow_mut() = Some(bus);
        Ok(())
    }

    pub fn disable(&self) {
        if let Some(w) = self.watcher.borrow_mut().take() {
            gio::bus_unwatch_name(w);
        }
        if let Some(o) = self.owner.borrow_mut().take() {
            gio::bus_unown_name(o);
        }
        self.regs.borrow_mut().clear();
        if let Some(bus) = self.bus.borrow_mut().take() {
            glib::spawn_future_local(async move {
                let _ = bus.close_future().await;
            });
        }
    }

    pub fn set_ui_running(&self, running: bool) {
        let mut i = self.inner.borrow_mut();
        if i.ui == running {
            return;
        }
        i.ui = running;
        i.revision += 1;
        let revision = i.revision;
        drop(i);
        if let Some(bus) = self.bus.borrow().clone() {
            emit(&bus, MENU_PATH, MENU_IFACE, "LayoutUpdated", Some(&(revision, 0i32).to_variant()));
        }
    }

    pub fn update(&self, status: &Status, user_paused: bool, dark: bool) {
        let state = select(status);
        let can_sync = matches!(status.state.as_str(), "idle" | "syncing" | "held");
        let conflicts: usize = status.connections.iter().map(|c| c.conflicts).sum();
        let tooltip = if status.connections.iter().any(|c| !c.held.is_empty()) {
            "Deletions waiting for confirmation".to_string()
        } else if conflicts > 0 {
            format!("{conflicts} conflict{} need{} your decision", if conflicts == 1 { "" } else { "s" }, if conflicts == 1 { "s" } else { "" })
        } else {
            match (&status.reason, status.state.as_str()) {
                (Some(r), _) => {
                    let mut c = r.chars();
                    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
                }
                (None, "syncing") if status.connections.iter().any(|c| c.changing) => "Syncing".to_string(),
                (None, "syncing") => "Scanning".to_string(),
                (None, "idle") => "Up to date".to_string(),
                (None, "no-account") => "No account set up".to_string(),
                (None, s) => s.to_string(),
            }
        };
        let mut i = self.inner.borrow_mut();
        let icon_changed = i.state != state || i.dark != dark;
        let status_changed = i.sni_status() != (if state == TrayState::Attention { "NeedsAttention" } else { "Active" });
        let menu_changed = i.user_paused != user_paused || i.can_sync != can_sync;
        let tip_changed = i.tooltip != tooltip;
        i.state = state;
        i.dark = dark;
        i.user_paused = user_paused;
        i.can_sync = can_sync;
        i.tooltip = tooltip;
        if icon_changed {
            i.reload_pixmaps();
        }
        if menu_changed {
            i.revision += 1;
        }
        let (revision, sni) = (i.revision, i.sni_status());
        drop(i);
        let Some(bus) = self.bus.borrow().clone() else { return };
        if icon_changed {
            emit(&bus, ITEM_PATH, ITEM_IFACE, "NewIcon", None);
            emit(&bus, ITEM_PATH, ITEM_IFACE, "NewAttentionIcon", None);
        }
        if status_changed {
            emit(&bus, ITEM_PATH, ITEM_IFACE, "NewStatus", Some(&(sni,).to_variant()));
        }
        if tip_changed {
            emit(&bus, ITEM_PATH, ITEM_IFACE, "NewToolTip", None);
        }
        if menu_changed {
            emit(&bus, MENU_PATH, MENU_IFACE, "LayoutUpdated", Some(&(revision, 0i32).to_variant()));
        }
    }
}

fn fire(act: &Rc<dyn Fn(TrayAction)>, id: i32, ui: bool) {
    let a = match id {
        1 if ui => TrayAction::Hide,
        1 => TrayAction::Open,
        2 => TrayAction::SyncNow,
        3 => TrayAction::TogglePause,
        5 => TrayAction::Quit,
        _ => return,
    };
    let act = act.clone();
    glib::idle_add_local_once(move || act(a));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ConnStatus;

    #[test]
    fn every_icon_decodes() {
        for state in [TrayState::NoAccount, TrayState::Attention, TrayState::Paused, TrayState::Disconnected, TrayState::Monitoring, TrayState::Syncing] {
            for dark in [false, true] {
                for (size, bytes) in icon_files(state, dark) {
                    let (w, h, px) = decode_argb(bytes).unwrap_or_else(|| panic!("{state:?} {dark} {size}"));
                    assert_eq!((w, h), (size, size));
                    assert_eq!(px.len(), (size * size * 4) as usize);
                }
            }
        }
    }

    #[test]
    fn state_priority() {
        let conn = ConnStatus::default();
        let mut s = Status { state: "idle".into(), connections: vec![conn.clone()], ..Default::default() };
        assert_eq!(select(&s), TrayState::Monitoring);
        s.state = "syncing".into();
        assert_eq!(select(&s), TrayState::Monitoring);
        s.connections[0].changing = true;
        assert_eq!(select(&s), TrayState::Syncing);
        s.connections[0].changing = false;
        s.state = "offline".into();
        assert_eq!(select(&s), TrayState::Disconnected);
        s.state = "paused".into();
        assert_eq!(select(&s), TrayState::Paused);
        s.connections[0].conflicts = 1;
        assert_eq!(select(&s), TrayState::Attention);
        s.state = "no-account".into();
        assert_eq!(select(&s), TrayState::NoAccount);
        let e = Status { state: "error".into(), ..Default::default() };
        assert_eq!(select(&e), TrayState::Attention);
    }

    #[test]
    fn menu_labels_follow_pause_flag() {
        let mut i = Inner { state: TrayState::Attention, dark: false, user_paused: true, can_sync: false, ui: false, tooltip: String::new(), revision: 1, pixmaps: 0u8.to_variant() };
        assert_eq!(i.item(1).unwrap()["label"].get::<String>().unwrap(), "Show Ripples");
        assert_eq!(i.item(3).unwrap()["label"].get::<String>().unwrap(), "Resume Syncing");
        assert!(!i.item(2).unwrap()["enabled"].get::<bool>().unwrap());
        i.user_paused = false;
        assert_eq!(i.item(3).unwrap()["label"].get::<String>().unwrap(), "Pause Syncing");
        assert_eq!(i.layout().type_().as_str(), "(ia{sv}av)");
    }
}
