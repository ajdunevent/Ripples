use std::rc::Rc;

use glib::variant::ToVariant;
use glib::Variant;

use crate::config::AppConfig;
use crate::service::Service;

pub use ripples_ipc::{BUS_NAME, INTERFACE, OBJECT_PATH};

/// Structured payloads are JSON strings; the only client is the Ripples UI.
const XML: &str = r#"
<node>
  <interface name="net.dunevent.Ripples.Daemon1">
    <method name="GetStatus"><arg type="s" name="status_json" direction="out"/></method>
    <method name="SyncNow"/>
    <method name="SetPaused"><arg type="b" name="paused" direction="in"/></method>
    <method name="GetConflicts"><arg type="s" name="conflicts_json" direction="out"/></method>
    <method name="Resolve">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="s" name="resolution" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="DecideDeletes">
      <arg type="s" name="connection" direction="in"/>
      <arg type="as" name="delete" direction="in"/>
      <arg type="as" name="restore" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="DecideDeletesKeeping">
      <arg type="s" name="connection" direction="in"/>
      <arg type="as" name="delete" direction="in"/>
      <arg type="as" name="restore" direction="in"/>
      <arg type="as" name="delete_synced" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="GetExcludedUnder">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="as" name="paths" direction="out"/>
    </method>
    <method name="GetSyncedChildren">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="a(sbt)" name="children" direction="out"/>
    </method>
    <method name="GetConflictSides">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="s" name="sides_json" direction="out"/>
    </method>
    <method name="RenameLocal">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="s" name="new_name" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="IgnoreLocal">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="AwaitChoice">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="Retry">
      <arg type="s" name="connection" direction="in"/>
      <arg type="s" name="path" direction="in"/>
      <arg type="s" name="outcome" direction="out"/>
    </method>
    <method name="ListAccounts"><arg type="s" name="accounts_json" direction="out"/></method>
    <method name="SelectAccount"><arg type="s" name="account_id" direction="in"/></method>
    <method name="RemoveAccount"><arg type="s" name="account_id" direction="in"/></method>
    <method name="ListRemoteFolders">
      <arg type="s" name="path" direction="in"/>
      <arg type="as" name="names" direction="out"/>
    </method>
    <method name="CreateRemoteFolder"><arg type="s" name="path" direction="in"/></method>
    <method name="GetConfig"><arg type="s" name="config_json" direction="out"/></method>
    <method name="SetConfig"><arg type="s" name="config_json" direction="in"/></method>
    <method name="GetExcludePatterns"><arg type="s" name="patterns_json" direction="out"/></method>
    <method name="SetExcludePatterns"><arg type="s" name="patterns_json" direction="in"/></method>
    <method name="AddNextcloudAccount">
      <arg type="s" name="server" direction="in"/>
      <arg type="s" name="login" direction="in"/>
      <arg type="s" name="app_password" direction="in"/>
      <arg type="s" name="account_id" direction="out"/>
    </method>
    <method name="StartLogin">
      <arg type="s" name="server" direction="in"/>
      <arg type="b" name="open_browser" direction="in"/>
      <arg type="s" name="login_url" direction="out"/>
    </method>
    <method name="CancelLogin"/>
    <method name="GetLog">
      <arg type="u" name="lines" direction="in"/>
      <arg type="as" name="log" direction="out"/>
    </method>
    <method name="Reload"/>
    <method name="HandOver"><arg type="s" name="state" direction="out"/></method>
    <method name="Quit"/>
    <signal name="StatusChanged"><arg type="s" name="status_json"/></signal>
    <signal name="Progress">
      <arg type="s" name="connection"/>
      <arg type="s" name="path"/>
      <arg type="b" name="upload"/>
      <arg type="t" name="done"/>
      <arg type="t" name="total"/>
    </signal>
    <signal name="LogLine"><arg type="s" name="line"/></signal>
    <signal name="ConfigChanged"/>
    <signal name="Quitting"/>
    <signal name="LoginFinished">
      <arg type="b" name="ok"/>
      <arg type="s" name="account_id_or_error"/>
    </signal>
  </interface>
</node>
"#;

fn json<T: serde::Serialize>(v: &T) -> Variant {
    (serde_json::to_string(v).unwrap_or_else(|_| "null".into()),).to_variant()
}

fn fail(inv: gio::DBusMethodInvocation, msg: impl AsRef<str>) {
    inv.return_dbus_error("net.dunevent.Ripples.Error", msg.as_ref());
}

pub fn export(conn: &gio::DBusConnection, svc: Rc<Service>, main_loop: glib::MainLoop) -> Result<gio::RegistrationId, glib::Error> {
    let node = gio::DBusNodeInfo::for_xml(XML)?;
    let iface = node.lookup_interface(INTERFACE).expect("interface in XML");

    {
        let c = conn.clone();
        svc.set_status_handler(move |s| {
            let _ = c.emit_signal(None, OBJECT_PATH, INTERFACE, "StatusChanged", Some(&json(s)));
        });
    }
    {
        let c = conn.clone();
        svc.set_progress_handler(move |conn_id, p| {
            let args = (conn_id, p.path.as_str(), p.upload, p.done, p.total).to_variant();
            let _ = c.emit_signal(None, OBJECT_PATH, INTERFACE, "Progress", Some(&args));
        });
    }
    {
        let c = conn.clone();
        svc.log.set_listener(move |line| {
            let _ = c.emit_signal(None, OBJECT_PATH, INTERFACE, "LogLine", Some(&(line,).to_variant()));
        });
    }

    {
        let c = conn.clone();
        svc.set_config_handler(move || {
            let _ = c.emit_signal(None, OBJECT_PATH, INTERFACE, "ConfigChanged", None);
        });
    }
    {
        let c = conn.clone();
        svc.set_login_handler(move |r| {
            let args = match r {
                Ok(id) => (true, id),
                Err(e) => (false, e),
            };
            let _ = c.emit_signal(None, OBJECT_PATH, INTERFACE, "LoginFinished", Some(&args.to_variant()));
        });
    }

    conn.register_object(OBJECT_PATH, &iface)
        .method_call(move |conn, _sender, _path, _iface, method, params, inv| {
            let svc = svc.clone();
            if svc.frozen() && !method.starts_with("Get") && !matches!(method, "HandOver" | "Quit") {
                return fail(inv, "Ripples is restarting");
            }
            let busy = svc.busy();
            match method {
                "GetStatus" => inv.return_value(Some(&json(&svc.status()))),
                "SyncNow" => {
                    svc.sync_now();
                    inv.return_value(None);
                }
                "SetPaused" => {
                    let (paused,) = params.get::<(bool,)>().unwrap_or((false,));
                    svc.set_paused(paused);
                    inv.return_value(None);
                }
                "GetConflicts" => inv.return_value(Some(&json(&svc.conflicts()))),
                "Resolve" => {
                    let Some((conn_id, path, how)) = params.get::<(String, String, String)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.choose(&conn_id, vec![path.clone()], svc.clone().resolve(&conn_id, &path, &how)).await {
                            Ok(o) => inv.return_value(Some(&(o,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "DecideDeletes" | "DecideDeletesKeeping" => {
                    let args = params.get::<(String, Vec<String>, Vec<String>, Vec<String>)>().or_else(|| params.get::<(String, Vec<String>, Vec<String>)>().map(|(c, d, r)| (c, d, r, Vec::new())));
                    let Some((conn_id, approve, restore, keep)) = args else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.choose(&conn_id, approve.iter().chain(&restore).chain(&keep).cloned().collect(), svc.decide_deletes(&conn_id, approve.clone(), restore.clone(), keep.clone())).await {
                            Ok(o) => inv.return_value(Some(&(o,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "GetExcludedUnder" => {
                    let Some((conn_id, path)) = params.get::<(String, String)>() else { return fail(inv, "bad arguments") };
                    match svc.excluded_under(&conn_id, &path) {
                        Ok(v) => inv.return_value(Some(&(v,).to_variant())),
                        Err(e) => fail(inv, e),
                    }
                }
                "GetSyncedChildren" => {
                    let Some((conn_id, path)) = params.get::<(String, String)>() else { return fail(inv, "bad arguments") };
                    match svc.held_children(&conn_id, &path) {
                        Ok(v) => inv.return_value(Some(&(v,).to_variant())),
                        Err(e) => fail(inv, e),
                    }
                }
                "GetConflictSides" => {
                    let Some((conn_id, path)) = params.get::<(String, String)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.conflict_sides(&conn_id, &path).await {
                            Ok(v) => inv.return_value(Some(&json(&v))),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "RenameLocal" => {
                    let Some((conn_id, path, name)) = params.get::<(String, String, String)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.choose(&conn_id, vec![path.clone()], svc.rename_local(&conn_id, &path, &name)).await {
                            Ok(o) => inv.return_value(Some(&(o,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "IgnoreLocal" => {
                    let Some((conn_id, path)) = params.get::<(String, String)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.choose(&conn_id, vec![path.clone()], svc.ignore_local(&conn_id, &path)).await {
                            Ok(o) => inv.return_value(Some(&(o,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "AwaitChoice" => {
                    let Some((conn_id, path)) = params.get::<(String, String)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.await_choice(&conn_id, &path).await {
                            Ok(o) => inv.return_value(Some(&(o,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "Retry" => {
                    let Some((conn_id, path)) = params.get::<(String, String)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.choose(&conn_id, vec![path.clone()], svc.retry(&conn_id, &path)).await {
                            Ok(o) => inv.return_value(Some(&(o,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "ListAccounts" => {
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        inv.return_value(Some(&json(&svc.list_accounts().await)));
                    });
                }
                "SelectAccount" => {
                    let Some((id,)) = params.get::<(String,)>() else { return fail(inv, "bad arguments") };
                    match svc.select_account(&id) {
                        Ok(()) => inv.return_value(None),
                        Err(e) => fail(inv, e),
                    }
                }
                "RemoveAccount" => {
                    let Some((id,)) = params.get::<(String,)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.remove_account(&id).await {
                            Ok(()) => inv.return_value(None),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "ListRemoteFolders" => {
                    let Some((path,)) = params.get::<(String,)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.list_remote_folders(&path).await {
                            Ok(names) => inv.return_value(Some(&(names,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "CreateRemoteFolder" => {
                    let Some((path,)) = params.get::<(String,)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.create_remote_folder(&path).await {
                            Ok(()) => inv.return_value(None),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "GetConfig" => inv.return_value(Some(&json(&svc.config()))),
                "SetConfig" => {
                    let Some((text,)) = params.get::<(String,)>() else { return fail(inv, "bad arguments") };
                    match serde_json::from_str::<AppConfig>(&text).map_err(|e| e.to_string()).and_then(|c| svc.set_config(c)) {
                        Ok(()) => inv.return_value(None),
                        Err(e) => fail(inv, e),
                    }
                }
                "GetExcludePatterns" => inv.return_value(Some(&json(&svc.exclude_patterns()))),
                "SetExcludePatterns" => {
                    let Some((text,)) = params.get::<(String,)>() else { return fail(inv, "bad arguments") };
                    match serde_json::from_str(&text).map_err(|e| e.to_string()).and_then(|p| svc.set_exclude_patterns(p)) {
                        Ok(()) => inv.return_value(None),
                        Err(e) => fail(inv, e),
                    }
                }
                "AddNextcloudAccount" => {
                    let Some((server, login, pass)) = params.get::<(String, String, String)>() else { return fail(inv, "bad arguments") };
                    let pass = zeroize::Zeroizing::new(pass);
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.add_direct_account(&server, &login, &pass).await {
                            Ok(id) => inv.return_value(Some(&(id,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "StartLogin" => {
                    let Some((server, open)) = params.get::<(String, bool)>() else { return fail(inv, "bad arguments") };
                    glib::spawn_future_local(async move {
                        let _busy = busy;
                        match svc.start_login(&server, open).await {
                            Ok(url) => inv.return_value(Some(&(url,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "CancelLogin" => {
                    svc.cancel_login();
                    inv.return_value(None);
                }
                "GetLog" => {
                    let (n,) = params.get::<(u32,)>().unwrap_or((100,));
                    inv.return_value(Some(&(svc.log.tail(n as usize),).to_variant()));
                }
                "Reload" => {
                    svc.reload();
                    inv.return_value(None);
                }
                "HandOver" => {
                    glib::spawn_future_local(async move {
                        match svc.hand_over().await {
                            Ok(st) => inv.return_value(Some(&(st,).to_variant())),
                            Err(e) => fail(inv, e),
                        }
                    });
                }
                "Quit" => {
                    svc.freeze();
                    inv.return_value(None);
                    let _ = conn.emit_signal(None, OBJECT_PATH, INTERFACE, "Quitting", None);
                    let _ = conn.flush_sync(gio::Cancellable::NONE);
                    main_loop.quit();
                }
                _ => fail(inv, format!("unknown method {method}")),
            }
        })
        .build()
}
