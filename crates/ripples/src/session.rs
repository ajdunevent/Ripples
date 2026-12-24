use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Weak;

use adw::prelude::*;
use ripples_ipc::{ConnStatus, Status};

use crate::app::Ui;
use crate::util::spawn;

const LOG_LINES: usize = 250;

struct Transfer {
    connection: String,
    name: String,
    path: String,
    upload: bool,
    done: u64,
    total: u64,
}

pub struct Page {
    pub widget: gtk::ScrolledWindow,
    /// One connection shows as a plain row; more than one as an expander with a row each.
    status_row: adw::ActionRow,
    status_expander: adw::ExpanderRow,
    buttons: gtk::Box,
    connection_rows: RefCell<Vec<adw::ActionRow>>,
    sync_button: gtk::Button,
    pause_button: gtk::Button,
    /// Opens the Not Synced summary when one connection is shown as the status row.
    not_synced_button: gtk::Button,
    issues_row: adw::ActionRow,
    issues_icon: gtk::Image,
    transfers_row: adw::ExpanderRow,
    transfers: RefCell<BTreeMap<String, Transfer>>,
    transfer_rows: RefCell<Vec<adw::ActionRow>>,
    log_view: gtk::TextView,
    log_len: Cell<usize>,
}

fn hms(unix: i64) -> String {
    glib::DateTime::from_unix_local(unix).and_then(|t| t.format("%H:%M:%S")).map(|s| s.to_string()).unwrap_or_default()
}

fn last_checked(conns: &[ConnStatus]) -> Option<String> {
    conns.iter().filter_map(|c| c.last_sync).max().map(|t| format!("Last checked {}", hms(t)))
}

/// Title and subtitle for the overall status.
fn overall(s: &Status, transfers: &BTreeMap<String, Transfer>) -> (String, String) {
    let reason = s.reason.as_deref();
    match s.state.as_str() {
        "no-account" => ("No account selected".into(), "Add one from the Connections tab.".into()),
        "error" => ("Account not ready".into(), "See Connections tab for details.".into()),
        _ if s.account.is_none() => ("Starting\u{2026}".into(), String::new()),
        _ if s.connections.is_empty() => ("No connections configured".into(), "Add one from the Connections tab.".into()),
        "paused" => ("Paused".into(), "Paused by you".into()),
        "held" if reason.is_some_and(|r| r.contains("metered")) => match reason.and_then(|r| r.strip_suffix(')')?.rsplit_once(" (")) {
            Some((_, n)) => ("Paused".into(), format!("Metered connection detected: {n}")),
            None => ("Paused".into(), "Metered connection detected".into()),
        },
        "held" if reason.is_some_and(|r| r.contains("power saver")) => ("Paused".into(), "Power Save Mode is active".into()),
        "offline" | "held" => ("Disconnected".into(), String::new()),
        "syncing" => {
            let busy: Vec<&ConnStatus> = s.connections.iter().filter(|c| c.syncing).collect();
            let sub = match busy.as_slice() {
                [c] => format!("{}: {}", c.name, activity(c, transfers)),
                many => combined_activity(many, transfers),
            };
            ("Syncing\u{2026}".into(), sub)
        }
        _ => ("Idle".into(), last_checked(&s.connections).unwrap_or_default()),
    }
}

fn connections(n: usize) -> String {
    format!("{n} Connection{}", if n == 1 { "" } else { "s" })
}

/// Busy connections grouped by what they're doing.
fn combined_activity(busy: &[&ConnStatus], transfers: &BTreeMap<String, Transfer>) -> String {
    let counts: Vec<usize> = busy.iter().map(|c| transfers.values().filter(|t| t.connection == c.id).count()).collect();
    let moving = counts.iter().filter(|n| **n > 0).count();
    let total: usize = counts.iter().sum();
    let applying = busy.iter().zip(&counts).filter(|(c, n)| **n == 0 && c.changing).count();
    let scanning = busy.len() - moving - applying;
    let mut parts = Vec::new();
    if moving > 0 {
        parts.push(format!("{}: {total} transfer{}", connections(moving), if total == 1 { "" } else { "s" }));
    }
    if applying > 0 {
        parts.push(format!("{}: Applying changes\u{2026}", connections(applying)));
    }
    if scanning > 0 {
        parts.push(format!("{}: Scanning\u{2026}", connections(scanning)));
    }
    parts.join("; ")
}

fn activity(c: &ConnStatus, transfers: &BTreeMap<String, Transfer>) -> String {
    let mine: Vec<&Transfer> = transfers.values().filter(|t| t.connection == c.id).collect();
    match mine.as_slice() {
        [] if c.changing => "Applying changes\u{2026}".into(),
        [] => "Scanning\u{2026}".into(),
        [t] => format!("{} {}", if t.upload { "Uploading" } else { "Downloading" }, t.path),
        many => format!("{} transfers", many.len()),
    }
}

fn connection_subtitle(c: &ConnStatus, transfers: &BTreeMap<String, Transfer>) -> String {
    if c.syncing {
        activity(c, transfers)
    } else if let Some(e) = &c.last_error {
        e.clone()
    } else {
        c.last_sync.map(|t| format!("Last checked {}", hms(t))).unwrap_or_default()
    }
}

impl Page {
    pub fn new(ui: Weak<Ui>) -> Self {
        let status_row = adw::ActionRow::builder().title("Starting\u{2026}").build();
        let status_expander = adw::ExpanderRow::builder().title("Starting\u{2026}").visible(false).build();
        let sync_button = gtk::Button::builder().icon_name("view-refresh-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Sync now").build();
        let pause_button = gtk::Button::builder().icon_name("media-playback-pause-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Pause syncing").build();
        let not_synced_button = not_synced_button();
        let buttons = gtk::Box::builder().spacing(6).valign(gtk::Align::Center).build();
        buttons.append(&not_synced_button);
        buttons.append(&sync_button);
        buttons.append(&pause_button);
        status_row.add_suffix(&buttons);
        let issues_row = adw::ActionRow::builder().title("Sync Issues").build();
        let issues_icon = gtk::Image::new();
        issues_icon.set_tooltip_text(Some("Resolve"));
        issues_row.add_suffix(&issues_icon);
        let transfers_row = adw::ExpanderRow::builder().title("Active File Transfers").subtitle("None").build();
        let status_group = adw::PreferencesGroup::builder().title("Status").build();
        status_group.add(&status_row);
        status_group.add(&status_expander);
        status_group.add(&issues_row);
        status_group.add(&transfers_row);

        let log_view = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::None)
            .editable(false)
            .cursor_visible(false)
            .left_margin(12)
            .right_margin(12)
            .top_margin(6)
            .bottom_margin(6)
            .build();
        let log_scroller = gtk::ScrolledWindow::builder()
            .child(&log_view)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::External)
            .min_content_height(72)
            .vexpand(true)
            .build();
        let adj = log_scroller.vadjustment();
        let pin = |a: &gtk::Adjustment| {
            let bottom = a.upper() - a.page_size();
            if (a.value() - bottom).abs() > 0.5 {
                a.set_value(bottom);
            }
        };
        adj.connect_changed(pin);
        adj.connect_value_changed(pin);
        let open_log = adw::ActionRow::builder().title("View Full Log").activatable(true).build();
        open_log.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
        // A list box gives its rows no extra height, so the log lives in a card that does.
        let open_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        open_list.append(&open_log);
        let log_card = gtk::Box::builder().orientation(gtk::Orientation::Vertical).css_classes(["card"]).overflow(gtk::Overflow::Hidden).vexpand(true).build();
        log_card.append(&log_scroller);
        log_card.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        log_card.append(&open_list);
        let log_section = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).vexpand(true).build();
        log_section.append(&gtk::Label::builder().label("Log").xalign(0.0).css_classes(["heading"]).build());
        log_section.append(&log_card);

        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(24).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).vexpand(true).build();
        content.append(&status_group);
        content.append(&log_section);
        let clamp = adw::Clamp::builder().maximum_size(600).tightening_threshold(400).child(&content).build();
        let widget = gtk::ScrolledWindow::builder().child(&clamp).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).build();

        {
            let ui = ui.clone();
            sync_button.connect_clicked(move |_| {
                let Some(ui) = ui.upgrade() else { return };
                spawn(async move {
                    if let Err(e) = ui.daemon.sync_now().await {
                        ui.toast(&e);
                    }
                });
            });
        }
        {
            let ui = ui.clone();
            pause_button.connect_clicked(move |_| {
                let Some(ui) = ui.upgrade() else { return };
                let paused = ui.status.borrow().state == "paused";
                spawn(async move {
                    if let Err(e) = ui.daemon.set_paused(!paused).await {
                        ui.toast(&e);
                    }
                });
            });
        }
        {
            let ui = ui.clone();
            not_synced_button.connect_clicked(move |_| {
                let Some(ui) = ui.upgrade() else { return };
                let id = ui.status.borrow().connections.first().map(|c| c.id.clone());
                if let Some(id) = id {
                    show_not_synced(&ui, &id);
                }
            });
        }
        {
            let ui = ui.clone();
            issues_row.connect_activated(move |_| {
                let Some(ui) = ui.upgrade() else { return };
                spawn(async move { crate::issues::show(&ui).await });
            });
        }
        {
            let ui = ui.clone();
            open_log.connect_activated(move |r| {
                let Some(ui) = ui.upgrade() else { return };
                let Some(path) = ui.status.borrow().log_file.clone() else { return };
                let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(path)));
                let win = r.root().and_downcast::<gtk::Window>();
                spawn(async move {
                    if let Err(e) = launcher.launch_future(win.as_ref()).await {
                        if !e.matches(gtk::DialogError::Dismissed) {
                            ui.toast(e.message());
                        }
                    }
                });
            });
        }

        let page = Page {
            widget,
            status_row,
            status_expander,
            buttons,
            connection_rows: RefCell::default(),
            not_synced_button,
            sync_button,
            pause_button,
            issues_row,
            issues_icon,
            transfers_row,
            transfers: RefCell::default(),
            transfer_rows: RefCell::default(),
            log_view,
            log_len: Cell::new(0),
        };
        page.set_issues(false);
        page
    }

    fn set_issues(&self, has: bool) {
        self.issues_row.set_activatable(has);
        self.issues_icon.set_icon_name(Some(if has { "dialog-warning-symbolic" } else { "object-select-symbolic" }));
        self.issues_icon.set_opacity(if has { 1.0 } else { 0.3 });
    }

    pub fn refresh(&self, ui: &Ui) {
        let s = ui.status.borrow();
        let transfers = self.transfers.borrow();
        let (title, subtitle) = overall(&s, &transfers);
        let many = s.connections.len() > 1;
        // The buttons follow whichever row is showing.
        if many != self.status_expander.is_visible() {
            if many {
                self.status_row.remove(&self.buttons);
                self.status_expander.add_suffix(&self.buttons);
            } else {
                self.status_expander.remove(&self.buttons);
                self.status_row.add_suffix(&self.buttons);
            }
            self.status_row.set_visible(!many);
            self.status_expander.set_visible(many);
        }
        for r in [self.status_row.upcast_ref::<adw::PreferencesRow>(), self.status_expander.upcast_ref()] {
            r.set_title(&glib::markup_escape_text(&title));
        }
        self.status_row.set_subtitle(&glib::markup_escape_text(&subtitle));
        self.status_expander.set_subtitle(&glib::markup_escape_text(&subtitle));
        let mut rows = self.connection_rows.borrow_mut();
        for r in rows.drain(..) {
            self.status_expander.remove(&r);
        }
        if many {
            for c in &s.connections {
                let row = adw::ActionRow::builder().title(c.name.as_str()).use_markup(false).subtitle(glib::markup_escape_text(&connection_subtitle(c, &transfers)).as_str()).build();
                if has_not_synced(c) {
                    let b = not_synced_button();
                    b.set_visible(true);
                    let (w, id) = (ui.me(), c.id.clone());
                    b.connect_clicked(move |_| show_not_synced(&w, &id));
                    row.add_suffix(&b);
                }
                self.status_expander.add_row(&row);
                rows.push(row);
            }
        }
        self.not_synced_button.set_visible(!many && s.connections.first().is_some_and(has_not_synced));

        let paused = s.state == "paused";
        let ready = s.account.is_some();
        self.pause_button.set_icon_name(if paused { "media-playback-start-symbolic" } else { "media-playback-pause-symbolic" });
        self.pause_button.set_tooltip_text(Some(if paused { "Resume syncing" } else { "Pause syncing" }));
        self.pause_button.set_sensitive(ready);
        self.sync_button.set_sensitive(ready && s.state == "idle");
        let issues = s.connections.iter().any(|c| c.conflicts > 0 || !c.errors.is_empty() || !c.held.is_empty() || c.skipped.iter().any(|k| k.kind == "name"));
        self.set_issues(issues);
        drop(transfers);
        if !s.connections.iter().any(|c| c.syncing) {
            self.transfers.borrow_mut().clear();
            self.render_transfers();
        }
    }

    fn render_transfers(&self) {
        for r in self.transfer_rows.borrow_mut().drain(..) {
            self.transfers_row.remove(&r);
        }
        let t = self.transfers.borrow();
        self.transfers_row.set_subtitle(&if t.is_empty() { "None".to_string() } else { t.len().to_string() });
        for x in t.values() {
            let dir = if x.upload { "Uploading" } else { "Downloading" };
            let pct = if x.total == 0 { 0 } else { (x.done as f64 / x.total as f64 * 100.0).min(100.0) as u32 };
            let sub = if pct >= 100 { format!("{dir} (Finalizing\u{2026})") } else { format!("{dir} ({pct}%)") };
            let row = adw::ActionRow::builder().title(format!("{}: {}", x.name, x.path)).subtitle(sub).use_markup(false).build();
            self.transfers_row.add_row(&row);
            self.transfer_rows.borrow_mut().push(row);
        }
    }

    pub fn progress(&self, ui: &Ui, conn: &str, path: &str, upload: bool, done: u64, total: u64) {
        let key = format!("{conn}:{path}");
        {
            let mut t = self.transfers.borrow_mut();
            if done >= total {
                t.remove(&key);
            } else {
                let name = ui.status.borrow().connections.iter().find(|c| c.id == conn).map(|c| c.name.clone()).unwrap_or_default();
                t.insert(key, Transfer { connection: conn.to_string(), name, path: path.to_string(), upload, done, total });
            }
        }
        self.render_transfers();
        self.refresh(ui);
    }

    pub async fn load_log(&self, ui: &Ui) {
        if let Ok(lines) = ui.daemon.log(LOG_LINES as u32).await {
            self.log_view.buffer().set_text("");
            self.log_len.set(0);
            for l in lines {
                self.log_line(&l);
            }
        }
    }

    pub fn log_line(&self, line: &str) {
        let buf = self.log_view.buffer();
        let mut end = buf.end_iter();
        if self.log_len.get() > 0 {
            buf.insert(&mut end, "\n");
        }
        buf.insert(&mut end, line);
        self.log_len.set(self.log_len.get() + 1);
        if self.log_len.get() > LOG_LINES {
            let mut start = buf.start_iter();
            let mut second = buf.iter_at_line(1).unwrap_or_else(|| buf.end_iter());
            buf.delete(&mut start, &mut second);
            self.log_len.set(LOG_LINES);
        }
    }
}

fn not_synced_button() -> gtk::Button {
    gtk::Button::builder().icon_name("help-about-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Not Synced").visible(false).build()
}

fn has_not_synced(c: &ConnStatus) -> bool {
    c.skipped.iter().any(|k| k.kind != "name")
}

/// Files a connection leaves out by design, grouped by why.
fn show_not_synced(ui: &Ui, conn: &str) {
    let status = ui.status.borrow();
    let Some(c) = status.connections.iter().find(|c| c.id == conn) else { return };
    let direction = ui.config.borrow().connections.iter().find(|x| x.id == conn).map(|x| x.direction);
    let page = adw::PreferencesPage::new();
    let mut groups: BTreeMap<(u8, String), Vec<&str>> = BTreeMap::new();
    for k in c.skipped.iter().filter(|k| k.kind != "name") {
        let (order, desc) = match k.kind.as_str() {
            "too-large" => (0, format!("Larger than the {} size limit set in Settings.", k.detail)),
            "one-way" => match direction {
                Some(ripples_ipc::config::SyncDirection::UploadOnly) => (1, "Only on the server. This connection only uploads.".to_string()),
                _ => (1, "Only on this device. This connection only downloads.".to_string()),
            },
            _ => (2, crate::util::sentence(&k.detail) + "."),
        };
        groups.entry((order, desc)).or_default().push(k.path.as_str());
    }
    for ((_, desc), paths) in groups {
        let g = adw::PreferencesGroup::builder().description(glib::markup_escape_text(&desc).as_str()).build();
        for p in paths.into_iter().take(500) {
            g.add(&adw::ActionRow::builder().title(p).use_markup(false).build());
        }
        page.add(&g);
    }
    let tv = adw::ToolbarView::builder().content(&page).build();
    tv.add_top_bar(&adw::HeaderBar::builder().title_widget(&adw::WindowTitle::new("Not Synced", &c.name)).build());
    let dialog = adw::Dialog::builder().title("Not Synced").content_width(420).content_height(520).child(&tv).build();
    dialog.present(Some(&ui.window));
}

pub fn about(parent: &impl IsA<gtk::Widget>) {
    let about = adw::AboutDialog::builder()
        .application_name("Ripples")
        .application_icon(crate::APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .comments("An adaptive Nextcloud sync client built for GNOME Shell and Phosh")
        .developer_name("Ripples contributors")
        .website("https://dev.dunevent.net/aj/Ripples")
        .issue_url("https://dev.dunevent.net/aj/Ripples/issues")
        .license_type(gtk::License::Gpl30)
        .content_height(480)
        .build();
    about.add_link("Donate", "https://dunevent.net/donate");
    about.add_credit_section(Some("Credits"), &["Tray status icons from the MoreWaita icon theme, licensed under GPLv3 https://github.com/somepaulo/MoreWaita"]);
    about.add_acknowledgement_section(None, &["Several design decisions were informed by studying the Nextcloud desktop client's own open-source implementation."]);
    about.present(Some(parent));
}
