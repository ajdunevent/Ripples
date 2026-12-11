use std::rc::Rc;

use gio::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conditions {
    pub online: bool,
    pub metered: bool,
    pub power_saver: bool,
}

/// Network and power state from GIO's network and power-profile monitors.
pub struct Policy {
    network: gio::NetworkMonitor,
    power: gio::PowerProfileMonitor,
}

impl Policy {
    pub fn new(on_change: impl Fn(Conditions) + 'static) -> Self {
        let network = gio::NetworkMonitor::default();
        let power = gio::PowerProfileMonitor::get_default();
        let policy = Policy { network: network.clone(), power: power.clone() };
        let cb: Rc<dyn Fn(Conditions)> = Rc::new(on_change);
        let snapshot = {
            let network = network.clone();
            let power = power.clone();
            move || Conditions {
                online: network.is_network_available(),
                metered: network.is_network_metered(),
                power_saver: power.is_power_saver_enabled(),
            }
        };
        let snap = Rc::new(snapshot);
        {
            let (cb, snap) = (cb.clone(), snap.clone());
            network.connect_network_changed(move |_, _| cb(snap()));
        }
        {
            let (cb, snap) = (cb.clone(), snap.clone());
            network.connect_network_metered_notify(move |_| cb(snap()));
        }
        {
            let (cb, snap) = (cb.clone(), snap.clone());
            power.connect_power_saver_enabled_notify(move |_| cb(snap()));
        }
        policy
    }

    pub fn conditions(&self) -> Conditions {
        Conditions {
            online: self.network.is_network_available(),
            metered: self.network.is_network_metered(),
            power_saver: self.power.is_power_saver_enabled(),
        }
    }
}

/// UPower's OnBattery; stays quiet when UPower or the system bus isn't reachable.
pub fn watch_battery(on_change: impl Fn(bool) + 'static) {
    glib::spawn_future_local(async move {
        let proxy = match gio::DBusProxy::for_bus_future(
            gio::BusType::System,
            gio::DBusProxyFlags::DO_NOT_AUTO_START,
            None,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.UPower",
        )
        .await
        {
            Ok(p) => p,
            Err(_) => return,
        };
        let read = |p: &gio::DBusProxy| p.cached_property("OnBattery").and_then(|v| v.get::<bool>());
        if let Some(b) = read(&proxy) {
            on_change(b);
        }
        proxy.connect_local("g-properties-changed", false, move |args| {
            if let Some(b) = args[0].get::<gio::DBusProxy>().ok().as_ref().and_then(read) {
                on_change(b);
            }
            None
        });
        // Kept for the daemon's lifetime; dropping it disconnects the handler.
        std::mem::forget(proxy);
    });
}

/// Why automatic syncing should wait, if it should.
pub fn hold_reason(c: Conditions, pause_on_metered: bool, pause_on_power_saver: bool) -> Option<&'static str> {
    if !c.online {
        Some("offline")
    } else if pause_on_metered && c.metered {
        Some("paused on a metered network")
    } else if pause_on_power_saver && c.power_saver {
        Some("paused while power saver is on")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons() {
        let ok = Conditions { online: true, metered: false, power_saver: false };
        assert_eq!(hold_reason(ok, true, true), None);
        assert_eq!(hold_reason(Conditions { online: false, ..ok }, false, false), Some("offline"));
        assert_eq!(hold_reason(Conditions { metered: true, ..ok }, true, true), Some("paused on a metered network"));
        assert_eq!(hold_reason(Conditions { metered: true, ..ok }, false, true), None);
        assert_eq!(hold_reason(Conditions { power_saver: true, ..ok }, true, true), Some("paused while power saver is on"));
    }
}
