use std::future::Future;
use std::path::Path;

use adw::prelude::*;

pub fn spawn(f: impl Future<Output = ()> + 'static) {
    glib::spawn_future_local(f);
}

pub fn tilde(path: &Path) -> String {
    let home = glib::home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~/".into(),
        Ok(rest) => format!("~/{}/", rest.display()),
        Err(_) => format!("{}/", path.display().to_string().trim_end_matches('/')),
    }
}

pub fn remote_display(subpath: &str) -> String {
    match subpath.trim_matches('/') {
        "" => "/".into(),
        s => format!("/{s}/"),
    }
}

pub fn bytes(n: u64) -> String {
    glib::format_size(n).to_string()
}

pub fn local_time(unix: i64) -> String {
    glib::DateTime::from_unix_local(unix).and_then(|t| t.format("%x %X")).map(|s| s.to_string()).unwrap_or_default()
}

pub fn row_suffix_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).valign(gtk::Align::Center).css_classes(["flat"]).build()
}

/// Capitalizes the first letter, for daemon messages shown on their own.
pub fn sentence(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub fn error(parent: &impl IsA<gtk::Widget>, heading: &str, body: &str) {
    let d = adw::AlertDialog::new(Some(heading), Some(&sentence(body)));
    d.add_response("ok", "OK");
    d.present(Some(parent));
}

/// "a", "a and b", or "a, b, and c".
pub fn list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// True when the user picks the destructive response.
pub async fn confirm(parent: &impl IsA<gtk::Widget>, heading: &str, body: &str, action: &str) -> bool {
    let d = adw::AlertDialog::new(Some(heading), Some(body));
    d.add_response("cancel", "Cancel");
    d.add_response("go", action);
    d.set_response_appearance("go", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    d.choose_future(Some(parent)).await == "go"
}

/// The picked response: "keep", "delete", or "cancel".
pub async fn keep_or_delete(parent: &impl IsA<gtk::Widget>, heading: &str, body: &str, keep: &str) -> glib::GString {
    let d = adw::AlertDialog::new(Some(heading), Some(body));
    d.set_heading_use_markup(false);
    d.set_body_use_markup(false);
    d.add_responses(&[("cancel", "Cancel"), ("delete", "Delete everything"), ("keep", keep)]);
    d.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    d.choose_future(Some(parent)).await
}

pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
