use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use glib::variant::ToVariant;
use ripples_ipc::config::{
    AppConfig, CustomExcludePatterns, ExcludePattern, DEFAULT_EXCLUDE_PATTERNS, MAX_REMOTE_POLL_INTERVAL_MINUTES, MIN_REMOTE_POLL_INTERVAL_MINUTES,
};

use crate::app::Ui;
use crate::util::{self, spawn};


pub struct Page {
    pub widget: adw::PreferencesPage,
    /// Set while controls are being filled from config, so they don't write it back.
    loading: Rc<Cell<bool>>,
    login: adw::SwitchRow,
    tray: adw::SwitchRow,
    tray_dark: adw::SwitchRow,
    notifications: adw::ExpanderRow,
    notify_server: adw::SwitchRow,
    notify_conflicts: adw::SwitchRow,
    notify_deletions: adw::SwitchRow,
    notify_sign_in: adw::SwitchRow,
    notify_connection: adw::SwitchRow,
    metered: adw::SwitchRow,
    power: adw::SwitchRow,
    trash: adw::SwitchRow,
    theming: adw::SwitchRow,
    max_size: adw::SpinRow,
    bandwidth: adw::SpinRow,
    poll: adw::SpinRow,
}

fn switch(title: &str) -> adw::SwitchRow {
    adw::SwitchRow::builder().title(title).build()
}

fn spin(title: &str, subtitle: &str, lower: f64, upper: f64, step: f64) -> adw::SpinRow {
    adw::SpinRow::builder().title(title).subtitle(subtitle).adjustment(&gtk::Adjustment::new(lower, lower, upper, step, step * 10.0, 0.0)).build()
}

impl Page {
    pub fn new(ui: Weak<Ui>) -> Self {
        let login = switch("Launch on system startup");
        let tray = switch("Use system tray");
        let tray_dark = switch("Dark icon");
        let notifications = adw::ExpanderRow::builder().title("Notifications").subtitle("Conflicts, deletion concerns, & sign-in issues").use_markup(false).show_enable_switch(true).build();
        let notify_server = adw::SwitchRow::builder().title("Server notifications").subtitle("When available on compatible servers").build();
        let notify_conflicts = switch("Conflicts");
        let notify_deletions = switch("Deletion concerns");
        let notify_sign_in = switch("Sign-in issues");
        let notify_connection = switch("Connection issues");
        for r in [&notify_server, &notify_conflicts, &notify_deletions, &notify_sign_in, &notify_connection] {
            notifications.add_row(r);
        }
        let metered = switch("Pause on metered connections");
        let power = switch("Pause on Power Save Mode");
        let trash = switch("Move removed files to Trash");
        let theming = switch("Apply server theming");
        let max_size = spin("Skip files larger than (MB)", "", 1.0, 100_000.0, 10.0);
        let bandwidth = spin("Bandwidth limit (KB\u{2060}/\u{2060}s)", "Set to 0 for no restriction", 0.0, 1_000_000.0, 64.0);
        let poll = spin(
            "Server check interval (minutes)",
            "Used when notify_push is not available",
            MIN_REMOTE_POLL_INTERVAL_MINUTES as f64,
            MAX_REMOTE_POLL_INTERVAL_MINUTES as f64,
            1.0,
        );

        let general = adw::PreferencesGroup::builder().title("General").build();
        general.add(&login);
        general.add(&tray);
        general.add(&tray_dark);
        general.add(&theming);
        general.add(&notifications);
        let network = adw::PreferencesGroup::builder().title("Network").build();
        network.add(&bandwidth);
        network.add(&poll);
        network.add(&metered);
        network.add(&power);
        let storage = adw::PreferencesGroup::builder().title("Storage").build();
        storage.add(&max_size);
        storage.add(&trash);
        let ignored = adw::ActionRow::builder().title("Ignored filename patterns").activatable(true).build();
        ignored.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        storage.add(&ignored);

        let widget = adw::PreferencesPage::new();
        widget.add(&general);
        widget.add(&network);
        widget.add(&storage);

        let loading = Rc::new(Cell::new(true));
        let bind = |row: &adw::SwitchRow, set: fn(&mut AppConfig, bool)| {
            let (ui, loading) = (ui.clone(), loading.clone());
            row.connect_active_notify(move |r| {
                if loading.get() {
                    return;
                }
                if let Some(ui) = ui.upgrade() {
                    let v = r.is_active();
                    ui.save_config(|c| set(c, v));
                }
            });
        };
        bind(&login, |c, v| c.launch_on_startup = v);
        bind(&tray, |c, v| c.tray_enabled = v);
        bind(&tray_dark, |c, v| c.tray_icon_dark = v);
        {
            let (ui, loading) = (ui.clone(), loading.clone());
            notifications.connect_enable_expansion_notify(move |r| {
                if loading.get() {
                    return;
                }
                if let Some(ui) = ui.upgrade() {
                    let v = r.enables_expansion();
                    ui.save_config(|c| c.notifications_enabled = v);
                }
            });
        }
        bind(&notify_server, |c, v| c.notify_server = v);
        bind(&notify_conflicts, |c, v| c.notify_conflicts = v);
        bind(&notify_deletions, |c, v| c.notify_deletions = v);
        bind(&notify_sign_in, |c, v| c.notify_sign_in = v);
        bind(&notify_connection, |c, v| c.notify_connection = v);
        bind(&metered, |c, v| c.pause_on_metered = v);
        bind(&power, |c, v| c.pause_on_power_save_mode = v);
        bind(&trash, |c, v| c.move_deleted_to_trash = v);
        bind(&theming, |c, v| c.apply_server_theming = v);
        tray.bind_property("active", &tray_dark, "sensitive").sync_create().build();

        let bind_spin = |row: &adw::SpinRow, set: fn(&mut AppConfig, f64)| {
            let (ui, loading) = (ui.clone(), loading.clone());
            let pending: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
            row.connect_value_notify(move |r| {
                if loading.get() {
                    return;
                }
                if let Some(t) = pending.borrow_mut().take() {
                    t.remove();
                }
                let (ui, v, p2) = (ui.clone(), r.value(), pending.clone());
                *pending.borrow_mut() = Some(glib::timeout_add_local_once(Duration::from_millis(700), move || {
                    p2.borrow_mut().take();
                    if let Some(ui) = ui.upgrade() {
                        ui.save_config(|c| set(c, v));
                    }
                }));
            });
        };
        bind_spin(&max_size, |c, v| c.max_file_size_bytes = v as u64 * ripples_ipc::config::MB);
        bind_spin(&bandwidth, |c, v| c.bandwidth_limit_kbps = v as u32);
        bind_spin(&poll, |c, v| c.remote_poll_interval_minutes = v as u32);

        {
            let ui = ui.clone();
            ignored.connect_activated(move |_| {
                if let Some(ui) = ui.upgrade() {
                    show_patterns(&ui);
                }
            });
        }

        {
            let tray = tray.clone();
            spawn(async move {
                let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else { return };
                let has = bus
                    .call_future(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", Some(&("org.kde.StatusNotifierWatcher",).to_variant()), None, gio::DBusCallFlags::NONE, 5_000)
                    .await
                    .ok()
                    .and_then(|v| v.get::<(bool,)>())
                    .is_some_and(|(b,)| b);
                if !has {
                    tray.set_sensitive(false);
                    tray.set_subtitle("No system tray detected on this desktop");
                }
            });
        }

        Page {
            widget,
            loading,
            login,
            tray,
            tray_dark,
            notifications,
            notify_server,
            notify_conflicts,
            notify_deletions,
            notify_sign_in,
            notify_connection,
            metered,
            power,
            trash,
            theming,
            max_size,
            bandwidth,
            poll,
        }
    }

    pub fn refresh(&self, ui: &Ui) {
        let c = ui.config.borrow();
        self.loading.set(true);
        self.login.set_active(c.launch_on_startup);
        self.tray.set_active(c.tray_enabled);
        self.tray_dark.set_active(c.tray_icon_dark);
        self.notifications.set_enable_expansion(c.notifications_enabled);
        self.notify_server.set_active(c.notify_server);
        self.notify_conflicts.set_active(c.notify_conflicts);
        self.notify_deletions.set_active(c.notify_deletions);
        self.notify_sign_in.set_active(c.notify_sign_in);
        self.notify_connection.set_active(c.notify_connection);
        self.metered.set_active(c.pause_on_metered);
        self.power.set_active(c.pause_on_power_save_mode);
        self.trash.set_active(c.move_deleted_to_trash);
        self.theming.set_active(c.apply_server_theming);
        self.max_size.set_value((c.max_file_size_bytes / ripples_ipc::config::MB).max(1) as f64);
        self.bandwidth.set_value(c.bandwidth_limit_kbps as f64);
        self.poll.set_value(c.remote_poll_interval_minutes.clamp(MIN_REMOTE_POLL_INTERVAL_MINUTES, MAX_REMOTE_POLL_INTERVAL_MINUTES) as f64);
        self.loading.set(false);
    }
}

#[derive(Clone)]
struct Entry {
    pattern: String,
    auto_removable: bool,
    builtin: bool,
    disabled: bool,
}

fn entries(p: &CustomExcludePatterns) -> Vec<Entry> {
    let mut v: Vec<Entry> = DEFAULT_EXCLUDE_PATTERNS
        .iter()
        .map(|(pat, auto)| Entry { pattern: pat.to_string(), auto_removable: *auto, builtin: true, disabled: p.removed_defaults.iter().any(|r| r == pat) })
        .collect();
    v.extend(p.added.iter().map(|a| Entry { pattern: a.pattern.clone(), auto_removable: a.auto_removable, builtin: false, disabled: false }));
    v.sort_by(|a, b| a.pattern.to_lowercase().cmp(&b.pattern.to_lowercase()).then(a.pattern.cmp(&b.pattern)));
    v
}

fn shown(pattern: &str) -> String {
    pattern.replace('\r', "\\r")
}

type Save = Rc<dyn Fn(CustomExcludePatterns)>;
type Render = Box<dyn Fn()>;

fn show_patterns(ui: &Rc<Ui>) {
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).valign(gtk::Align::Start).build();
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).build();
    content.append(&list);
    let scroller = gtk::ScrolledWindow::builder().child(&adw::Clamp::builder().child(&content).build()).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).build();
    let add = gtk::Button::builder().icon_name("list-add-symbolic").tooltip_text("Add Pattern").build();
    let header = adw::HeaderBar::new();
    header.pack_start(&add);
    let tv = adw::ToolbarView::builder().content(&scroller).build();
    tv.add_top_bar(&header);
    let dialog = adw::Dialog::builder().title("Ignored Filename Patterns").content_width(420).content_height(640).child(&tv).build();

    let state: Rc<RefCell<CustomExcludePatterns>> = Rc::default();
    let render: Rc<RefCell<Option<Render>>> = Rc::default();
    let save: Save = {
        let (ui, state, dialog, render) = (ui.clone(), state.clone(), dialog.clone(), render.clone());
        Rc::new(move |p: CustomExcludePatterns| {
            let (ui, dialog, render, state) = (ui.clone(), dialog.clone(), render.clone(), state.clone());
            spawn(async move {
                match ui.daemon.set_exclude_patterns(&p).await {
                    Ok(()) => *state.borrow_mut() = p,
                    Err(e) => util::error(&dialog, "Couldn't Save Patterns", &e),
                }
                if let Some(r) = render.borrow().as_ref() {
                    r();
                }
            });
        })
    };
    {
        let (state, list, save, dialog) = (state.clone(), list.clone(), save.clone(), dialog.clone());
        *render.borrow_mut() = Some(Box::new(move || {
            list.remove_all();
            for e in entries(&state.borrow()) {
                let title = glib::markup_escape_text(&shown(&e.pattern)).to_string();
                let subtitle = match (e.builtin, e.disabled, e.auto_removable) {
                    (true, true, _) => "Built-in, disabled",
                    (true, false, true) => "Built-in, auto-removable",
                    (true, false, false) => "Built-in",
                    (false, _, true) => "Auto-removable",
                    (false, _, false) => "",
                };
                let row = adw::ActionRow::builder()
                    .title(if e.disabled { format!("<span alpha=\"55%\"><s>{title}</s></span>") } else { title })
                    .subtitle(if e.disabled { format!("<span alpha=\"55%\">{subtitle}</span>") } else { subtitle.to_string() })
                    .build();
                let edit = util::row_suffix_button("document-edit-symbolic", "Edit Pattern");
                let (state, save, dialog) = (state.clone(), save.clone(), dialog.clone());
                edit.connect_clicked(move |_| edit_pattern(&dialog, &state, &save, Some(e.clone())));
                row.add_suffix(&edit);
                list.append(&row);
            }
        }));
    }
    {
        let (state, save, dialog) = (state.clone(), save.clone(), dialog.clone());
        add.connect_clicked(move |_| edit_pattern(&dialog, &state, &save, None));
    }
    {
        let (ui, state, render) = (ui.clone(), state.clone(), render.clone());
        spawn(async move {
            match ui.daemon.exclude_patterns().await {
                Ok(p) => *state.borrow_mut() = p,
                Err(e) => ui.toast(&format!("Couldn't read patterns: {e}")),
            }
            if let Some(r) = render.borrow().as_ref() {
                r();
            }
        });
    }
    dialog.connect_closed(move |_| {
        render.borrow_mut().take();
    });
    dialog.present(Some(&ui.window));
}

/// Adds a pattern (`editing` is None) or edits one.
fn edit_pattern(parent: &adw::Dialog, state: &Rc<RefCell<CustomExcludePatterns>>, save: &Save, editing: Option<Entry>) {
    let builtin = editing.as_ref().is_some_and(|e| e.builtin);
    let entry = gtk::Entry::builder().placeholder_text("*.tmp, node_modules/, \u{2026}").text(editing.as_ref().map(|e| shown(&e.pattern)).unwrap_or_default()).editable(!builtin).build();
    let error = gtk::Label::builder().css_classes(["error"]).wrap(true).xalign(0.0).visible(false).build();
    let auto = adw::SwitchRow::builder()
        .title("Auto-removable")
        .subtitle("Allow matching files to be automatically removed if their containing folder is removed from the other side")
        .active(editing.as_ref().is_some_and(|e| e.auto_removable))
        .sensitive(!builtin)
        .build();
    let auto_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    auto_list.append(&auto);
    let rules = gtk::Label::builder()
        .label("Supports \u{201c}*\u{201d} and \u{201c}?\u{201d} wildcards. A trailing \u{201c}/\u{201d} matches folders only. A leading \u{201c}/\u{201d} matches from the top of each sync connection.")
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(12).margin_bottom(24).margin_start(12).margin_end(12).build();
    content.append(&entry);
    content.append(&error);
    content.append(&auto_list);
    content.append(&rules);

    let cancel = gtk::Button::builder().label("Cancel").build();
    let confirm = gtk::Button::builder().label(if editing.is_some() { "Save" } else { "Add" }).css_classes(["suggested-action"]).sensitive(false).build();
    let title = if editing.is_some() { "Edit Pattern" } else { "Add Pattern" };
    let header = adw::HeaderBar::builder().title_widget(&adw::WindowTitle::new(title, "")).show_start_title_buttons(false).show_end_title_buttons(false).build();
    header.pack_start(&cancel);
    if !builtin {
        header.pack_end(&confirm);
    }
    let tv = adw::ToolbarView::builder().content(&content).build();
    tv.add_top_bar(&header);
    let dialog = adw::Dialog::builder().title(title).content_width(360).child(&tv).build();

    let original = editing.as_ref().map(|e| e.pattern.clone());
    let problem = {
        let (state, original) = (state.clone(), original.clone());
        move |text: &str| -> Option<String> {
            if text.is_empty() {
                return None;
            }
            if Some(text) != original.as_deref() && entries(&state.borrow()).iter().any(|e| e.pattern == text) {
                return Some("Already in the list.".into());
            }
            ripples_ipc::pattern::validate_pattern(text).err().map(str::to_string)
        }
    };
    let update = {
        let (entry, confirm, error, problem) = (entry.clone(), confirm.clone(), error.clone(), problem.clone());
        move || {
            let text = entry.text().trim().to_string();
            match problem(&text) {
                None => {
                    confirm.set_sensitive(!text.is_empty());
                    error.set_visible(false);
                }
                Some(msg) => {
                    confirm.set_sensitive(false);
                    error.set_label(&msg);
                    error.set_visible(true);
                }
            }
        }
    };
    {
        let update = update.clone();
        entry.connect_changed(move |_| update());
    }
    {
        let update = update.clone();
        auto.connect_active_notify(move |_| update());
    }
    let commit = {
        let (entry, auto, state, save, dialog, problem, original) = (entry.clone(), auto.clone(), state.clone(), save.clone(), dialog.clone(), problem.clone(), original.clone());
        Rc::new(move || {
            let text = entry.text().trim().to_string();
            if text.is_empty() || problem(&text).is_some() {
                return;
            }
            let mut p = state.borrow().clone();
            let new = ExcludePattern { pattern: text, auto_removable: auto.is_active() };
            match p.added.iter_mut().find(|a| Some(&a.pattern) == original.as_ref()) {
                Some(a) => *a = new,
                None => p.added.push(new),
            }
            save(p);
            dialog.close();
        })
    };
    {
        let commit = commit.clone();
        confirm.connect_clicked(move |_| commit());
    }
    if !builtin {
        entry.connect_activate(move |_| commit());
    }
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }
    if let Some(e) = editing {
        let (label, destructive) = match (e.builtin, e.disabled) {
            (true, false) => ("Disable This Pattern", true),
            (true, true) => ("Enable This Pattern", false),
            (false, _) => ("Remove This Pattern", true),
        };
        let b = gtk::Button::builder().label(label).halign(gtk::Align::Center).css_classes(["pill", if destructive { "destructive-action" } else { "suggested-action" }]).margin_top(12).build();
        content.append(&b);
        if builtin {
            cancel.set_label("Close");
        }
        let (state, save, dialog) = (state.clone(), save.clone(), dialog.clone());
        b.connect_clicked(move |_| {
            let mut p = state.borrow().clone();
            if e.builtin {
                p.removed_defaults.retain(|r| *r != e.pattern);
                if !e.disabled {
                    p.removed_defaults.push(e.pattern.clone());
                }
            } else {
                p.added.retain(|a| a.pattern != e.pattern);
            }
            save(p);
            dialog.close();
        });
    }
    dialog.present(Some(parent));
    update();
    entry.grab_focus();
}
