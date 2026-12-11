use serde_json::Value;

use crate::dav::{DavClient, DavError, Endpoint};

/// Names the server refuses, from the `files` capabilities (Nextcloud 30+).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamePolicy {
    pub names: Vec<String>,
    pub basenames: Vec<String>,
    pub characters: Vec<String>,
    pub extensions: Vec<String>,
}

impl NamePolicy {
    /// Mirrors Nextcloud's FilenameValidator. Returns why `name` would be refused.
    pub fn violation(&self, name: &str) -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            return Some("this name isn't valid".into());
        }
        if name.len() > 250 {
            return Some("names can be at most 250 bytes long".into());
        }
        if name.chars().any(|c| (c as u32) < 32) {
            return Some("names can't contain control characters".into());
        }
        let lower = name.to_lowercase();
        if self.names.contains(&lower) {
            return Some(format!("\u{201c}{name}\u{201d} is a reserved name on the server"));
        }
        // Up to the first dot, except a leading one.
        let basename = lower.char_indices().skip(1).find(|(_, c)| *c == '.').map_or(lower.as_str(), |(i, _)| &lower[..i]);
        if self.basenames.iter().any(|b| b == basename) {
            return Some(format!("names starting with \u{201c}{basename}\u{201d} are reserved on the server"));
        }
        if let Some(e) = self.extensions.iter().find(|e| lower.ends_with(e.as_str())) {
            let e = if e.trim().is_empty() { "a space".to_string() } else { format!("\u{201c}{e}\u{201d}") };
            return Some(format!("names ending in {e} aren't allowed on the server"));
        }
        if let Some(c) = self.characters.iter().find(|c| name.contains(c.as_str())) {
            let shown = if c.chars().all(char::is_control) { c.escape_debug().to_string() } else { c.clone() };
            return Some(format!("\u{201c}{shown}\u{201d} isn't allowed in names on the server"));
        }
        None
    }

    /// A close name the server accepts, if one is easy to find.
    pub fn suggestion(&self, name: &str) -> Option<String> {
        let mut s: String = name.chars().map(|c| if (c as u32) < 32 { '_' } else { c }).collect();
        for c in &self.characters {
            s = s.replace(c.as_str(), "_");
        }
        for _ in 0..4 {
            let lower = s.to_lowercase();
            let Some(e) = self.extensions.iter().find(|e| lower.ends_with(e.as_str())) else { break };
            let cut = s.len() - e.len();
            if e.trim().is_empty() {
                s.truncate(cut);
                s = s.trim_end().to_string();
            } else {
                let tail = s[cut..].replacen('.', "_", 1);
                s = format!("{}{}", &s[..cut], if tail == s[cut..] { format!("{tail}_") } else { tail });
            }
        }
        let lower = s.to_lowercase();
        if self.names.contains(&lower) {
            s.push('_');
        } else {
            let end = lower.char_indices().skip(1).find(|(_, c)| *c == '.').map_or(lower.len(), |(i, _)| i);
            if self.basenames.iter().any(|b| *b == lower[..end]) {
                s.insert(end, '_');
            }
        }
        if s.len() > 250 {
            let ext = s.rfind('.').filter(|&i| i > 0 && s.len() - i < 20).map(|i| s[i..].to_string()).unwrap_or_default();
            let mut stem = s[..s.len() - ext.len()].to_string();
            while stem.len() + ext.len() > 250 {
                stem.pop();
            }
            s = stem + &ext;
        }
        (s != name && self.violation(&s).is_none()).then_some(s)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    pub version: String,
    pub user_id: String,
    pub display_name: Option<String>,
    pub chunking: bool,
    pub chunk_max_size: Option<u64>,
    pub push_websocket: Option<String>,
    pub names: NamePolicy,
    pub quota_free: Option<i64>,
    /// The notifications app answers OCS requests.
    pub notifications: bool,
    /// From the theming app, when the server has it.
    pub theme: Option<Theme>,
}

/// `#rrggbb` colors; each text color contrasts with its background.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Theme {
    pub background: String,
    pub background_text: String,
    pub primary: String,
    pub primary_text: String,
}

fn hex_color(s: Option<&str>) -> Option<&str> {
    s.filter(|s| s.len() == 7 && s.starts_with('#') && s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit))
}

fn brightness(hex: &str) -> i32 {
    let c = |i: usize| i32::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
    (c(1) * 299 + c(3) * 587 + c(5) * 114) / 1000
}

/// Falls back to the default pair unless both are valid and differ in brightness by 125 (W3C).
fn color_pair(bg: Option<&str>, fg: Option<&str>, default: (&str, &str)) -> (String, String) {
    match (hex_color(bg), hex_color(fg)) {
        (Some(b), Some(f)) if (brightness(b) - brightness(f)).abs() >= 125 => (b.to_string(), f.to_string()),
        _ => (default.0.to_string(), default.1.to_string()),
    }
}

fn parse_theme(t: &Value) -> Option<Theme> {
    if !t.is_object() {
        return None;
    }
    let (primary, primary_text) = color_pair(t["color"].as_str(), t["color-text"].as_str(), ("#0082c9", "#ffffff"));
    let (background, background_text) = color_pair(t["background"].as_str(), t["background-text"].as_str(), (&primary, &primary_text));
    Some(Theme { background, background_text, primary, primary_text })
}

#[derive(Debug)]
pub enum ProbeError {
    Dav(DavError),
    Auth,
    NotNextcloud(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::Dav(e) => write!(f, "{e}"),
            ProbeError::Auth => write!(f, "the server rejected the credentials"),
            ProbeError::NotNextcloud(d) => write!(f, "not a Nextcloud/ownCloud server: {d}"),
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<DavError> for ProbeError {
    fn from(e: DavError) -> Self {
        ProbeError::Dav(e)
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_lowercase)).collect()).unwrap_or_default()
}

async fn ocs(client: &DavClient, url: &str) -> Result<Value, ProbeError> {
    let (code, body) = client.get_url(url, &[("OCS-APIRequest", "true"), ("Accept", "application/json")]).await?;
    match code {
        200 => {}
        401 => return Err(ProbeError::Auth),
        c => return Err(ProbeError::NotNextcloud(format!("{url}: HTTP {c}"))),
    }
    let v: Value = serde_json::from_slice(&body).map_err(|e| ProbeError::NotNextcloud(format!("{url}: {e}")))?;
    Ok(v["ocs"]["data"].clone())
}

pub fn parse_capabilities(data: &Value, info: &mut ServerInfo) {
    info.version = data["version"]["string"].as_str().unwrap_or_default().to_string();
    let caps = &data["capabilities"];
    let files = &caps["files"];
    info.chunking = caps["dav"]["chunking"].as_str().is_some_and(|v| v == "1.0") || files["bigfilechunking"].as_bool() == Some(true);
    info.chunk_max_size = files["chunked_upload"]["max_size"].as_u64().filter(|n| *n > 0);
    info.push_websocket = caps["notify_push"]["endpoints"]["websocket"].as_str().map(str::to_string);
    info.theme = parse_theme(&caps["theming"]);
    info.notifications = caps["notifications"]["ocs-endpoints"].is_array();
    let mut names = strings(&files["forbidden_filenames"]);
    if names.is_empty() {
        names = strings(&files["blacklisted_files"]);
    }
    info.names = NamePolicy {
        names,
        basenames: strings(&files["forbidden_filename_basenames"]),
        characters: files["forbidden_filename_characters"]
            .as_array()
            .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        extensions: strings(&files["forbidden_filename_extensions"]),
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerNotification {
    pub id: i64,
    pub subject: String,
    pub message: String,
    pub link: Option<String>,
}

/// The user's current notifications from the server's notifications app, oldest first.
pub async fn notifications(server: &str, login: &str, password: &str) -> Result<Vec<ServerNotification>, ProbeError> {
    let server = server.trim_end_matches('/');
    let client = DavClient::new(Endpoint { files_url: server.to_string(), uploads_url: None, login: login.to_string(), password: password.to_string().into() });
    let data = ocs(&client, &format!("{server}/ocs/v2.php/apps/notifications/api/v2/notifications?format=json")).await?;
    let mut out: Vec<ServerNotification> = data
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|n| {
                    Some(ServerNotification {
                        id: n["notification_id"].as_i64()?,
                        subject: n["subject"].as_str().unwrap_or_default().to_string(),
                        message: n["message"].as_str().unwrap_or_default().to_string(),
                        link: n["link"].as_str().filter(|l| !l.is_empty()).map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|n| n.id);
    Ok(out)
}

/// Deletes the app password on the server; it stops working for every client.
pub async fn revoke_app_password(server: &str, login: &str, password: &str) -> Result<(), ProbeError> {
    let server = server.trim_end_matches('/');
    let client = DavClient::new(Endpoint { files_url: server.to_string(), uploads_url: None, login: login.to_string(), password: password.to_string().into() });
    let (code, _) = client.request_url("DELETE", &format!("{server}/ocs/v2.php/core/apppassword"), &[("OCS-APIRequest", "true")]).await?;
    match code {
        200 => Ok(()),
        401 => Err(ProbeError::Auth),
        c => Err(ProbeError::NotNextcloud(format!("revoking the app password: HTTP {c}"))),
    }
}

/// Reads capabilities and the account's user id, which the DAV paths use and which can
/// differ from the login name.
pub async fn probe_nextcloud(server: &str, login: &str, password: &str) -> Result<ServerInfo, ProbeError> {
    let server = server.trim_end_matches('/');
    let client = DavClient::new(Endpoint {
        files_url: format!("{server}/remote.php/dav/files/{}", crate::dav::path::encode_segment(login)),
        uploads_url: None,
        login: login.to_string(),
        password: password.to_string().into(),
    });
    let mut info = ServerInfo::default();
    let caps = ocs(&client, &format!("{server}/ocs/v2.php/cloud/capabilities?format=json")).await?;
    parse_capabilities(&caps, &mut info);
    let user = ocs(&client, &format!("{server}/ocs/v2.php/cloud/user?format=json")).await?;
    info.user_id = user["id"].as_str().ok_or_else(|| ProbeError::NotNextcloud("user id missing".into()))?.to_string();
    info.display_name = user["display-name"].as_str().map(str::to_string);
    info.quota_free = user["quota"]["free"].as_i64();
    Ok(info)
}

pub fn nextcloud_endpoint(server: &str, info: &ServerInfo, login: &str, password: &str) -> Endpoint {
    let server = server.trim_end_matches('/');
    let id = crate::dav::path::encode_segment(&info.user_id);
    Endpoint {
        files_url: format!("{server}/remote.php/dav/files/{id}"),
        uploads_url: info.chunking.then(|| format!("{server}/remote.php/dav/uploads/{id}")),
        login: login.to_string(),
        password: password.to_string().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> NamePolicy {
        NamePolicy {
            names: vec![".htaccess".into()],
            basenames: vec!["con".into(), "aux".into()],
            characters: vec!["\\".into(), "/".into(), "\n".into()],
            extensions: vec![".part".into(), ".filepart".into(), " ".into()],
        }
    }

    #[test]
    fn validator() {
        let p = policy();
        assert!(p.violation("notes.txt").is_none());
        assert!(p.violation(".htACCESS").is_some());
        assert!(p.violation("CON.txt").is_some());
        assert!(p.violation("con").is_some());
        assert!(p.violation("console.txt").is_none());
        assert!(p.violation(".con").is_none());
        assert!(p.violation("a.PART").is_some());
        assert!(p.violation("trailing ").is_some());
        assert!(p.violation("back\\slash").is_some());
        assert!(p.violation("tab\there").is_some());
        assert!(p.violation("..").is_some());
        assert!(p.violation(&"x".repeat(251)).is_some());
        assert!(NamePolicy::default().violation("a.part").is_none());
    }

    #[test]
    fn suggestions() {
        let p = policy();
        assert_eq!(p.suggestion("back\\slash").as_deref(), Some("back_slash"));
        assert_eq!(p.suggestion("CON.txt").as_deref(), Some("CON_.txt"));
        assert_eq!(p.suggestion("a.part").as_deref(), Some("a_part"));
        assert_eq!(p.suggestion("trailing ").as_deref(), Some("trailing"));
        assert_eq!(p.suggestion(".htaccess").as_deref(), Some(".htaccess_"));
        assert_eq!(p.suggestion("tab\there").as_deref(), Some("tab_here"));
        assert!(p.suggestion(&"x".repeat(300)).is_some_and(|s| s.len() == 250));
        assert_eq!(p.suggestion("fine.txt"), None);
    }

    #[test]
    fn theme() {
        let t: Value = serde_json::from_str(r##"{"color":"#00679e","color-text":"#ffffff","background":"#eeeeee","background-text":"#dddddd"}"##).unwrap();
        let th = parse_theme(&t).unwrap();
        assert_eq!((th.primary.as_str(), th.primary_text.as_str()), ("#00679e", "#ffffff"));
        assert_eq!((th.background.as_str(), th.background_text.as_str()), ("#00679e", "#ffffff"), "low contrast falls back to primary");
        assert!(parse_theme(&Value::Null).is_none());
    }

    #[test]
    fn capabilities() {
        let v: Value = serde_json::from_str(r#"{"version":{"string":"35.0.2"},"capabilities":{
            "dav":{"chunking":"1.0"},
            "files":{"blacklisted_files":[".htaccess"],"forbidden_filenames":[".HTACCESS"],"forbidden_filename_characters":["\\","/"],
                     "forbidden_filename_extensions":[".part"],"chunked_upload":{"max_size":104857600}},
            "notify_push":{"endpoints":{"websocket":"wss://h/push/ws"}}}}"#).unwrap();
        let mut i = ServerInfo::default();
        parse_capabilities(&v, &mut i);
        assert_eq!(i.version, "35.0.2");
        assert!(i.chunking);
        assert_eq!(i.chunk_max_size, Some(104857600));
        assert_eq!(i.push_websocket.as_deref(), Some("wss://h/push/ws"));
        assert!(i.theme.is_none());
        assert_eq!(i.names.names, [".htaccess"]);
        assert_eq!(i.names.characters, ["\\", "/"]);
        let old: Value = serde_json::from_str(r#"{"version":{"string":"25.0.0"},"capabilities":{"files":{"blacklisted_files":[".htaccess"],"bigfilechunking":true}}}"#).unwrap();
        parse_capabilities(&old, &mut i);
        assert!(i.chunking && i.push_websocket.is_none());
        assert_eq!(i.names.names, [".htaccess"]);
    }
}
