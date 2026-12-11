//! Starting the daemon at login: the Background portal inside Flatpak, an XDG autostart
//! entry outside it.

use std::collections::HashMap;
use std::path::PathBuf;

use futures_channel::oneshot;
use glib::variant::ToVariant;
use glib::Variant;

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

pub fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

/// Shared with 0.1, whose entry ran `ripples --hidden`; writing here replaces it.
fn entry_path() -> PathBuf {
    glib::user_config_dir().join("autostart").join("net.dunevent.Ripples.desktop")
}

/// `user_initiated` is false for the check at startup. The portal asks the user on the
/// first request, so a startup with autostart off doesn't call it.
pub async fn apply(bus: &gio::DBusConnection, enabled: bool, user_initiated: bool) -> Result<(), String> {
    if in_flatpak() {
        if !enabled && !user_initiated {
            return Ok(());
        }
        return request_background(bus, enabled).await;
    }
    let path = entry_path();
    if !enabled {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("removing {}: {e}", path.display())),
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe().map_err(|e| format!("own executable: {e}"))?;
    let contents = format!(
        "[Desktop Entry]\nType=Application\nName=Ripples\nComment=Keeps folders in sync in the background\nExec={}\nIcon=net.dunevent.Ripples\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\nTerminal=false\n",
        exe.display()
    );
    if std::fs::read_to_string(&path).is_ok_and(|c| c == contents) {
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&path, contents).map_err(|e| format!("writing {}: {e}", path.display()))
}

async fn request_background(bus: &gio::DBusConnection, enabled: bool) -> Result<(), String> {
    let token = format!("ripples{}", glib::random_int());
    let sender = bus.unique_name().ok_or("no unique bus name")?;
    let handle = format!("{PORTAL_PATH}/request/{}/{token}", sender.trim_start_matches(':').replace('.', "_"));
    let (tx, rx) = oneshot::channel::<(u32, HashMap<String, Variant>)>();
    let tx = std::cell::Cell::new(Some(tx));
    // Subscribed before the call so a fast reply isn't missed.
    let _sub = bus.subscribe_to_signal(
        Some(PORTAL_SERVICE),
        Some("org.freedesktop.portal.Request"),
        Some("Response"),
        Some(&handle),
        None,
        gio::DBusSignalFlags::NONE,
        move |sig| {
            if let (Some(tx), Some(v)) = (tx.take(), sig.parameters.get::<(u32, HashMap<String, Variant>)>()) {
                let _ = tx.send(v);
            }
        },
    );
    let opts: HashMap<&str, Variant> = HashMap::from([
        ("handle_token", token.to_variant()),
        ("reason", "Keep folders in sync after login".to_variant()),
        ("autostart", enabled.to_variant()),
        ("commandline", vec!["ripples-daemon"].to_variant()),
        ("dbus-activatable", false.to_variant()),
    ]);
    bus.call_future(
        Some(PORTAL_SERVICE),
        PORTAL_PATH,
        "org.freedesktop.portal.Background",
        "RequestBackground",
        Some(&("", opts).to_variant()),
        Some(glib::VariantTy::new("(o)").unwrap()),
        gio::DBusCallFlags::NONE,
        -1,
    )
    .await
    .map_err(|e| e.to_string())?;
    let (code, results) = rx.await.map_err(|_| "no response from the Background portal")?;
    if code != 0 {
        return Err("the request was declined".into());
    }
    match results.get("autostart").and_then(|v| v.get::<bool>()) {
        Some(a) if a == enabled => Ok(()),
        _ => Err("the request was declined".into()),
    }
}

/// The line the desktop shows for Ripples among background apps.
pub fn set_status(bus: &gio::DBusConnection, message: &str) {
    let opts: HashMap<&str, Variant> = HashMap::from([("message", message.to_variant())]);
    bus.call(
        Some(PORTAL_SERVICE),
        PORTAL_PATH,
        "org.freedesktop.portal.Background",
        "SetStatus",
        Some(&(opts,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
        |_| {},
    );
}
