use std::collections::HashMap;

use gio::prelude::*;
use glib::Variant;
use zeroize::Zeroizing;

use crate::config::AppConfig;

const GOA_SERVICE: &str = "org.gnome.OnlineAccounts";
const GOA_PATH: &str = "/org/gnome/OnlineAccounts";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const ACCOUNT_IFACE: &str = "org.gnome.OnlineAccounts.Account";
const FILES_IFACE: &str = "org.gnome.OnlineAccounts.Files";
const PASSWORD_IFACE: &str = "org.gnome.OnlineAccounts.PasswordBased";
const KEYRING_SERVICE: &str = "net.dunevent.Ripples";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Nextcloud or ownCloud; `server` is the base URL.
    Nextcloud { server: String },
    /// Generic WebDAV; `files_url` is the collection to sync against.
    WebDav { files_url: String },
}

#[derive(Debug)]
pub struct AccountError {
    pub message: String,
    /// Retrying won't help until the user does something.
    pub needs_user: bool,
}

impl AccountError {
    pub fn user(m: impl Into<String>) -> Self {
        AccountError { message: m.into(), needs_user: true }
    }
    pub fn transient(m: impl Into<String>) -> Self {
        AccountError { message: m.into(), needs_user: false }
    }
}

impl std::fmt::Display for AccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub struct Credentials {
    pub kind: Kind,
    pub login: String,
    pub password: Zeroizing<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GoaAccount {
    pub id: String,
    pub object_path: String,
    pub provider: String,
    pub identity: String,
    pub files_uri: Option<String>,
    pub attention_needed: bool,
}

/// `davs://user@host/remote.php/dav/files/user/` → base URL; for webdav accounts, the full URL.
pub fn goa_kind(provider: &str, files_uri: &str) -> Option<Kind> {
    let (scheme, rest) = files_uri.split_once("://")?;
    let scheme = match scheme {
        "davs" => "https",
        "dav" => "http",
        _ => return None,
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.is_empty() {
        return None;
    }
    match provider {
        "owncloud" => {
            let base = path.find("/remote.php").map_or(path, |i| &path[..i]).trim_end_matches('/');
            Some(Kind::Nextcloud { server: format!("{scheme}://{host}{base}") })
        }
        "webdav" => Some(Kind::WebDav { files_url: format!("{scheme}://{host}{}", path.trim_end_matches('/')) }),
        _ => None,
    }
}

fn goa_user(files_uri: &str) -> Option<String> {
    let rest = files_uri.split_once("://")?.1;
    let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
    authority.rsplit_once('@').map(|(u, _)| glib::Uri::unescape_string(u, None::<&str>).map_or(u.to_string(), |s| s.to_string())).filter(|u| !u.is_empty())
}

fn account_id(object_path: &str) -> String {
    object_path.rsplit('/').next().unwrap_or(object_path).to_string()
}

pub async fn goa_accounts(bus: &gio::DBusConnection) -> Result<Vec<GoaAccount>, glib::Error> {
    let reply = bus
        .call_future(
            Some(GOA_SERVICE),
            GOA_PATH,
            OBJECT_MANAGER,
            "GetManagedObjects",
            None,
            Some(glib::VariantTy::new("(a{oa{sa{sv}}})").unwrap()),
            gio::DBusCallFlags::NONE,
            10_000,
        )
        .await?;
    let objects: HashMap<String, HashMap<String, HashMap<String, Variant>>> = reply
        .child_value(0)
        .get()
        .ok_or_else(|| glib::Error::new(gio::IOErrorEnum::InvalidData, "unexpected GetManagedObjects reply"))?;
    let mut out = Vec::new();
    for (path, ifaces) in objects {
        let Some(acc) = ifaces.get(ACCOUNT_IFACE) else { continue };
        let s = |k: &str| acc.get(k).and_then(|v| v.get::<String>()).unwrap_or_default();
        let provider = s("ProviderType");
        if provider != "owncloud" && provider != "webdav" {
            continue;
        }
        out.push(GoaAccount {
            id: account_id(&path),
            object_path: path.clone(),
            identity: s("Identity"),
            provider,
            attention_needed: acc.get("AttentionNeeded").and_then(|v| v.get::<bool>()).unwrap_or(false),
            files_uri: ifaces.get(FILES_IFACE).and_then(|f| f.get("Uri")).and_then(|v| v.get::<String>()),
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

async fn goa_password(bus: &gio::DBusConnection, object_path: &str) -> Result<Zeroizing<String>, glib::Error> {
    let reply = bus
        .call_future(
            Some(GOA_SERVICE),
            object_path,
            PASSWORD_IFACE,
            "GetPassword",
            Some(&(String::new(),).to_variant()),
            Some(glib::VariantTy::new("(s)").unwrap()),
            gio::DBusCallFlags::NONE,
            30_000,
        )
        .await?;
    let p: String = reply.child_value(0).get().ok_or_else(|| glib::Error::new(gio::IOErrorEnum::InvalidData, "unexpected GetPassword reply"))?;
    Ok(Zeroizing::new(p))
}

pub async fn keyring_password(account_id: &str) -> Result<Zeroizing<String>, String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    let attrs = [("service", KEYRING_SERVICE), ("account_id", account_id)];
    let items = keyring.search_items(&attrs).await.map_err(|e| e.to_string())?;
    let item = items.first().ok_or("no app password in the keyring for this account")?;
    let secret = item.secret().await.map_err(|e| e.to_string())?;
    String::from_utf8(secret.to_vec()).map(Zeroizing::new).map_err(|_| "keyring secret is not UTF-8".to_string())
}

pub async fn store_keyring_password(account_id: &str, password: &str) -> Result<(), String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    let attrs = [("service", KEYRING_SERVICE), ("account_id", account_id)];
    keyring
        .create_item("Ripples Nextcloud App Password", &attrs, Zeroizing::new(password.as_bytes().to_vec()), true)
        .await
        .map_err(|e| e.to_string())
}

pub async fn delete_keyring_password(account_id: &str) -> Result<(), String> {
    let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
    keyring.delete(&[("service", KEYRING_SERVICE), ("account_id", account_id)]).await.map_err(|e| e.to_string())
}

pub async fn resolve(config: &AppConfig, bus: &gio::DBusConnection) -> Result<Credentials, AccountError> {
    let id = config.active_account_id.clone().ok_or_else(|| AccountError::user("no active account"))?;
    if let Some(d) = config.direct_accounts.iter().find(|d| d.account_id == id) {
        let password = keyring_password(&id).await.map_err(|e| AccountError::user(format!("keyring: {e}")))?;
        return Ok(Credentials { kind: Kind::Nextcloud { server: d.server.trim_end_matches('/').to_string() }, login: d.login_name.clone(), password });
    }
    let accounts = goa_accounts(bus).await.map_err(|e| AccountError::transient(format!("GNOME Online Accounts: {e}")))?;
    let acc = accounts.into_iter().find(|a| a.id == id).ok_or_else(|| AccountError::user(format!("account {id} not found")))?;
    if acc.attention_needed {
        return Err(AccountError::user("the account needs attention in GNOME Online Accounts"));
    }
    let uri = acc.files_uri.clone().ok_or_else(|| AccountError::user("the account has Files turned off in GNOME Online Accounts"))?;
    let kind = goa_kind(&acc.provider, &uri).ok_or_else(|| AccountError::user(format!("unsupported Files URI {uri}")))?;
    let login = goa_user(&uri).unwrap_or(acc.identity.clone());
    let password = goa_password(bus, &acc.object_path).await.map_err(|e| AccountError::transient(format!("GNOME Online Accounts: {e}")))?;
    Ok(Credentials { kind, login, password })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goa_uris() {
        assert_eq!(
            goa_kind("owncloud", "davs://aj@cloud.example.net/remote.php/dav/files/aj/"),
            Some(Kind::Nextcloud { server: "https://cloud.example.net".into() })
        );
        assert_eq!(
            goa_kind("owncloud", "davs://aj@example.net/nextcloud/remote.php/webdav/"),
            Some(Kind::Nextcloud { server: "https://example.net/nextcloud".into() })
        );
        assert_eq!(goa_kind("webdav", "dav://u@host:8080/dav/"), Some(Kind::WebDav { files_url: "http://host:8080/dav".into() }));
        assert_eq!(goa_kind("owncloud", "ftp://x/"), None);
        assert_eq!(goa_kind("google", "davs://a@b/"), None);
        assert_eq!(goa_user("davs://a%40b.c@host/remote.php/"), Some("a@b.c".into()));
        assert_eq!(goa_user("davs://host/remote.php/"), None);
        assert_eq!(account_id("/org/gnome/OnlineAccounts/Accounts/account_1700_0"), "account_1700_0");
    }
}
