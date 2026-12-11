//! Nextcloud Login Flow v2.

use std::time::{Duration, Instant};

use serde::Deserialize;
use soup::prelude::*;
use zeroize::Zeroizing;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// The server's token lifetime.
const TOKEN_LIFETIME: Duration = Duration::from_secs(20 * 60);

pub struct Started {
    pub login_url: String,
    token: Zeroizing<String>,
    endpoint: String,
}

pub struct Granted {
    pub server: String,
    pub login_name: String,
    pub app_password: Zeroizing<String>,
}

#[derive(Deserialize)]
struct StartResponse {
    poll: Poll,
    login: String,
}

#[derive(Deserialize)]
struct Poll {
    token: String,
    endpoint: String,
}

#[derive(Deserialize)]
struct PollResponse {
    server: String,
    #[serde(rename = "loginName")]
    login_name: String,
    #[serde(rename = "appPassword")]
    app_password: String,
}

/// Adds `https://` when no scheme was typed and drops trailing slashes.
pub fn normalize_server(input: &str) -> String {
    let t = input.trim();
    let lower = t.to_ascii_lowercase();
    let with = if lower.starts_with("http://") || lower.starts_with("https://") { t.to_string() } else { format!("https://{t}") };
    with.trim_end_matches('/').to_string()
}

fn session() -> soup::Session {
    // The consent page names the requesting app from the User-Agent.
    let s = soup::Session::builder().user_agent("Ripples").build();
    s.set_timeout(30);
    s
}

async fn post(session: &soup::Session, url: &str, form: Option<&str>) -> Result<(u32, Vec<u8>), String> {
    let m = soup::Message::new("POST", url).map_err(|e| e.to_string())?;
    if let Some(body) = form {
        m.set_request_body_from_bytes(Some("application/x-www-form-urlencoded"), Some(&glib::Bytes::from(body.as_bytes())));
    }
    let bytes = session.send_and_read_future(&m, glib::Priority::DEFAULT).await.map_err(|e| e.to_string())?;
    use glib::translate::IntoGlib;
    Ok((m.status().into_glib() as u32, bytes.to_vec()))
}

pub async fn start(server: &str) -> Result<Started, String> {
    let base = normalize_server(server);
    let (code, body) = post(&session(), &format!("{base}/index.php/login/v2"), None).await?;
    if code != 200 {
        return Err(format!("{base} answered HTTP {code}; is this a Nextcloud server?"));
    }
    let r: StartResponse = serde_json::from_slice(&body).map_err(|e| format!("unexpected login response: {e}"))?;
    Ok(Started { login_url: r.login, token: Zeroizing::new(r.poll.token), endpoint: r.poll.endpoint })
}

/// Polls until the user grants access, the token expires, or `cancelled` returns true.
/// Network errors while polling count as "not yet".
pub async fn wait(started: &Started, cancelled: impl Fn() -> bool) -> Result<Granted, String> {
    let s = session();
    let deadline = Instant::now() + TOKEN_LIFETIME;
    let form = Zeroizing::new(format!("token={}", glib::Uri::escape_string(&started.token, None, false)));
    loop {
        if cancelled() {
            return Err("cancelled".into());
        }
        if Instant::now() >= deadline {
            return Err("the login link expired".into());
        }
        if let Ok((200, body)) = post(&s, &started.endpoint, Some(&form)).await {
            let r: PollResponse = serde_json::from_slice(&body).map_err(|e| format!("unexpected login result: {e}"))?;
            return Ok(Granted { server: normalize_server(&r.server), login_name: r.login_name, app_password: Zeroizing::new(r.app_password) });
        }
        glib::timeout_future(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_input() {
        assert_eq!(normalize_server(" cloud.example.net/ "), "https://cloud.example.net");
        assert_eq!(normalize_server("HTTP://lan:8080/nc//"), "HTTP://lan:8080/nc");
        assert_eq!(normalize_server("https://x"), "https://x");
    }
}
