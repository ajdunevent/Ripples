use std::cell::RefCell;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use glib::variant::ToVariant;
use ripples_ipc::config::SyncDirection;

use crate::app::Ui;
use crate::util::{self, spawn};

struct Capability {
    row: adw::ActionRow,
    indicator: gtk::Stack,
}

impl Capability {
    fn new(title: &str) -> Self {
        let row = adw::ActionRow::builder().title(title).build();
        let spinner = gtk::Spinner::builder().spinning(true).build();
        let available = gtk::Image::from_icon_name("object-select-symbolic");
        available.add_css_class("success");
        let unavailable = gtk::Image::from_icon_name("process-stop-symbolic");
        unavailable.add_css_class("dim-label");
        let indicator = gtk::Stack::builder().valign(gtk::Align::Center).build();
        indicator.add_named(&spinner, Some("checking"));
        indicator.add_named(&available, Some("available"));
        indicator.add_named(&unavailable, Some("unavailable"));
        row.add_suffix(&indicator);
        Capability { row, indicator }
    }

    fn set(&self, state: Option<bool>) {
        self.indicator.set_visible_child_name(match state {
            None => "checking",
            Some(true) => "available",
            Some(false) => "unavailable",
        });
    }
}

pub struct Page {
    pub widget: adw::PreferencesPage,
    account_list: gtk::ListBox,
    connections_group: adw::PreferencesGroup,
    connections_list: gtk::ListBox,
    capabilities: adw::ExpanderRow,
    version: adw::ActionRow,
    push: Capability,
    theming: Capability,
    ui: Weak<Ui>,
    /// The open Add Account dialog, for LoginFinished.
    dialog: RefCell<Option<LoginDialog>>,
}

fn arrow(d: SyncDirection) -> char {
    match d {
        SyncDirection::Bidirectional => '\u{2194}',
        SyncDirection::UploadOnly => '\u{2192}',
        SyncDirection::DownloadOnly => '\u{2190}',
    }
}

impl Page {
    pub fn new(ui: Weak<Ui>) -> Self {
        let account_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let version = adw::ActionRow::builder().title("Server Version").subtitle_selectable(true).build();
        version.add_css_class("property");
        let (push, theming) = (Capability::new("notify_push"), Capability::new("Theming"));
        let capabilities = adw::ExpanderRow::builder().title("Details").expanded(false).build();
        capabilities.add_row(&version);
        capabilities.add_row(&push.row);
        capabilities.add_row(&theming.row);
        let account_group = adw::PreferencesGroup::builder().title("Account").build();
        account_group.add(&account_list);
        let connections_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let connections_group = adw::PreferencesGroup::builder().title("Sync Connections").build();
        connections_group.add(&connections_list);
        let widget = adw::PreferencesPage::new();
        widget.add(&account_group);
        widget.add(&connections_group);
        Page { widget, account_list, connections_group, connections_list, capabilities, version, push, theming, ui, dialog: RefCell::default() }
    }

    pub fn refresh_status(&self, ui: &Ui) {
        let s = ui.status.borrow();
        let ready = s.account.is_some();
        let state = |v: bool| if ready { Some(v) } else { None };
        self.version.set_subtitle(&match (&s.server_version, ready) {
            (Some(v), _) => glib::markup_escape_text(v).to_string(),
            (None, true) => "Unknown".into(),
            (None, false) => "\u{2026}".into(),
        });
        self.push.set(state(s.push));
        self.theming.set(state(s.server_theming));
        drop(s);
        self.refresh_account(ui);
    }

    pub fn refresh(&self, ui: &Ui) {
        self.refresh_account(ui);
        self.refresh_folders(ui);
    }

    fn refresh_account(&self, ui: &Ui) {
        let cfg = ui.config.borrow();
        let s = ui.status.borrow();
        self.account_list.remove_all();
        match &cfg.active_account_id {
            Some(id) => {
                let direct = cfg.direct_accounts.iter().find(|d| &d.account_id == id).cloned();
                let identity = s.account.clone().or_else(|| direct.as_ref().map(|d| format!("{}@{}", d.login_name, d.server.split("://").nth(1).unwrap_or(&d.server)))).unwrap_or_default();
                let title = if direct.is_some() { identity.clone() } else { format!("GOA: {identity}") };
                let sub = match (s.state.as_str(), s.reason.as_deref()) {
                    ("error", Some(r)) if r.contains("Files") => "Enable Files access in Online Accounts",
                    ("error", Some(r)) if r.contains("attention") => "Needs attention in Online Accounts",
                    _ => "",
                };
                let row = adw::ActionRow::builder().title(title.as_str()).use_markup(false).subtitle(sub).build();
                let disconnect = gtk::Button::builder().icon_name("user-trash-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Disconnect Account").build();
                let (w, id, is_direct) = (self.ui.clone(), id.clone(), direct.is_some());
                disconnect.connect_clicked(move |b| {
                    let Some(ui) = w.upgrade() else { return };
                    let (id, b, identity) = (id.clone(), b.clone(), identity.clone());
                    spawn(async move {
                        let body = if is_direct {
                            "Syncing stops. Its sync connections resume if you add this account again."
                        } else {
                            "Syncing stops. The account stays in Online Accounts, and its sync connections resume if you choose it again."
                        };
                        let d = adw::AlertDialog::new(Some(&format!("Disconnect \u{201c}{identity}\u{201d}?")), Some(body));
                        d.add_response("cancel", "Cancel");
                        d.add_response("disconnect", "Disconnect");
                        d.set_response_appearance("disconnect", adw::ResponseAppearance::Destructive);
                        d.set_close_response("cancel");
                        if d.choose_future(Some(&b)).await != "disconnect" {
                            return;
                        }
                        let r = ui.daemon.remove_account(&id).await;
                        if let Err(e) = r {
                            util::error(&ui.window, "Couldn't Disconnect", &e);
                        }
                    });
                });
                row.add_suffix(&disconnect);
                self.account_list.append(&row);
            }
            None => {
                let row = adw::ActionRow::builder().title("Add Account").activatable(true).build();
                row.add_suffix(&gtk::Image::from_icon_name("list-add-symbolic"));
                let w = self.ui.clone();
                row.connect_activated(move |_| {
                    if let Some(ui) = w.upgrade() {
                        show_dialog(&ui);
                    }
                });
                self.account_list.append(&row);
            }
        }
        self.account_list.append(&self.capabilities);
    }

    fn refresh_folders(&self, ui: &Ui) {
        let cfg = ui.config.borrow();
        self.connections_list.remove_all();
        let Some(active) = cfg.active_account_id.clone() else {
            self.connections_group.set_visible(false);
            return;
        };
        self.connections_group.set_visible(true);
        for c in cfg.connections.iter().filter(|c| c.account_id == active) {
            let sub = format!("{} {} {}", util::tilde(&c.local_path), arrow(c.direction), util::remote_display(&c.remote_subpath));
            let row = adw::ActionRow::builder().title(c.name.as_str()).use_markup(false).subtitle(glib::markup_escape_text(&sub).as_str()).build();
            let switch = gtk::Switch::builder().active(c.enabled).valign(gtk::Align::Center).build();
            row.add_prefix(&switch);
            let edit = gtk::Button::builder().icon_name("document-edit-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Edit excluded folders").build();
            let remove = gtk::Button::builder().icon_name("user-trash-symbolic").valign(gtk::Align::Center).css_classes(["flat"]).tooltip_text("Remove this Sync Connection").build();
            row.add_suffix(&edit);
            row.add_suffix(&remove);
            let (id, w) = (c.id.clone(), self.ui.clone());
            switch.connect_active_notify(move |s| {
                let Some(ui) = w.upgrade() else { return };
                let on = s.is_active();
                ui.save_config(|cfg| {
                    if let Some(c) = cfg.connections.iter_mut().find(|c| c.id == id) {
                        c.enabled = on;
                    }
                });
            });
            let (conn, w) = (c.clone(), self.ui.clone());
            edit.connect_clicked(move |_| {
                if let Some(ui) = w.upgrade() {
                    crate::folder::show(&ui, Some(conn.clone()));
                }
            });
            let (id, name, w) = (c.id.clone(), c.name.clone(), self.ui.clone());
            remove.connect_clicked(move |b| {
                let Some(ui) = w.upgrade() else { return };
                let (id, name, b) = (id.clone(), name.clone(), b.clone());
                spawn(async move {
                    let d = adw::AlertDialog::new(
                        Some(&format!("Remove \u{201c}{name}\u{201d}?")),
                        Some("This will remove the Sync Connection and its settings from Ripples. The contents will no longer be synced."),
                    );
                    d.add_response("cancel", "Cancel");
                    d.add_response("remove", "Remove");
                    d.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
                    d.set_close_response("cancel");
                    if d.choose_future(Some(&b)).await == "remove" {
                        ui.save_config(|cfg| cfg.connections.retain(|c| c.id != id));
                    }
                });
            });
            self.connections_list.append(&row);
        }
        let add = adw::ActionRow::builder().title("Add folder to sync").activatable(true).build();
        add.add_suffix(&gtk::Image::from_icon_name("list-add-symbolic"));
        let w = self.ui.clone();
        add.connect_activated(move |_| {
            if let Some(ui) = w.upgrade() {
                crate::folder::show(&ui, None);
            }
        });
        self.connections_list.append(&add);
    }
}

struct LoginDialog {
    dialog: adw::Dialog,
    stack: gtk::Stack,
    error: gtk::Label,
}

pub fn login_finished(ui: &Rc<Ui>, r: Result<String, String>) {
    let Some((dialog, stack, error)) = ui.connections.dialog.borrow().as_ref().map(|d| (d.dialog.clone(), d.stack.clone(), d.error.clone())) else { return };
    match r {
        Ok(_) => {
            dialog.close();
        }
        Err(e) => {
            error.set_label(&e);
            error.set_visible(true);
            stack.set_visible_child_name("input");
        }
    }
}

fn show_dialog(ui: &Rc<Ui>) {
    let server = adw::EntryRow::builder().title("Server Address").input_purpose(gtk::InputPurpose::Url).build();
    let server_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    server_list.append(&server);
    let error = gtk::Label::builder().css_classes(["error"]).wrap(true).xalign(0.0).visible(false).build();
    let login = gtk::Button::builder().label("Log In").css_classes(["suggested-action"]).halign(gtk::Align::End).sensitive(false).build();
    let input = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
    input.append(&server_list);
    input.append(&login);
    input.append(&error);
    let waiting = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
    waiting.append(&gtk::Spinner::builder().spinning(true).halign(gtk::Align::Center).build());
    waiting.append(&gtk::Label::builder().label("Continue in your browser to finish logging in.").wrap(true).build());
    let again = gtk::Button::builder().label("Open Browser Again").halign(gtk::Align::Center).build();
    waiting.append(&again);
    let login_stack = gtk::Stack::builder().vhomogeneous(false).build();
    login_stack.add_named(&input, Some("input"));
    login_stack.add_named(&waiting, Some("waiting"));
    let nextcloud = adw::PreferencesGroup::builder().title("Nextcloud Account").description("Log in directly with your server.").build();
    nextcloud.add(&login_stack);
    let alternative = adw::ActionRow::builder().title("Alternative Method").activatable(true).build();
    alternative.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let app_password = adw::ActionRow::builder().title("App Password").subtitle("Log in with an app password created on the server").activatable(true).build();
    app_password.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let alternative_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    alternative_list.append(&alternative);
    alternative_list.append(&app_password);
    let main_page = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(24).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).build();
    main_page.append(&nextcloud);
    main_page.append(&alternative_list);

    let accounts_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    let goa_group = adw::PreferencesGroup::builder().title("GNOME Online Accounts").description("Select a compatible account. Files access must be configured.").build();
    goa_group.add(&accounts_list);
    let manage = gtk::Button::builder().label("Manage Online Accounts").halign(gtk::Align::Center).build();
    let goa_page = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(24).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).build();
    goa_page.append(&goa_group);
    goa_page.append(&manage);

    let ap_server = adw::EntryRow::builder().title("Server Address").input_purpose(gtk::InputPurpose::Url).build();
    let ap_login = adw::EntryRow::builder().title("Login Name").build();
    let ap_password = adw::PasswordEntryRow::builder().title("App Password").build();
    let ap_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    ap_list.append(&ap_server);
    ap_list.append(&ap_login);
    ap_list.append(&ap_password);
    let ap_group = adw::PreferencesGroup::builder().title("App Password").description("Create an app password in your server's security settings.").build();
    ap_group.add(&ap_list);
    let ap_add = gtk::Button::builder().label("Add").css_classes(["suggested-action"]).halign(gtk::Align::End).sensitive(false).build();
    let ap_error = gtk::Label::builder().css_classes(["error"]).wrap(true).xalign(0.0).visible(false).build();
    let ap_page = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(24).margin_bottom(24).margin_start(12).margin_end(12).build();
    ap_page.append(&ap_group);
    ap_page.append(&ap_add);
    ap_page.append(&ap_error);

    let pages = gtk::Stack::builder().transition_type(gtk::StackTransitionType::SlideLeftRight).vhomogeneous(false).hhomogeneous(false).build();
    pages.add_named(&main_page, Some("main"));
    pages.add_named(&goa_page, Some("goa"));
    pages.add_named(&ap_page, Some("app-password"));
    let cancel = gtk::Button::builder().label("Cancel").build();
    let back = gtk::Button::builder().icon_name("go-previous-symbolic").tooltip_text("Back").visible(false).build();
    let header = adw::HeaderBar::builder().title_widget(&adw::WindowTitle::new("Add Account", "")).show_start_title_buttons(false).show_end_title_buttons(false).build();
    header.pack_start(&back);
    header.pack_start(&cancel);
    let tv = adw::ToolbarView::builder().content(&gtk::ScrolledWindow::builder().child(&adw::Clamp::builder().child(&pages).build()).hscrollbar_policy(gtk::PolicyType::Never).propagate_natural_height(true).build()).build();
    tv.add_top_bar(&header);
    let dialog = adw::Dialog::builder().title("Add Account").content_width(420).child(&tv).build();
    let url = Rc::new(RefCell::new(String::new()));

    {
        let pages = pages.clone();
        alternative.connect_activated(move |_| pages.set_visible_child_name("goa"));
    }
    {
        let pages = pages.clone();
        app_password.connect_activated(move |_| pages.set_visible_child_name("app-password"));
    }
    {
        let filled = {
            let (s, l, p, add) = (ap_server.clone(), ap_login.clone(), ap_password.clone(), ap_add.clone());
            move || add.set_sensitive([s.text(), l.text(), p.text()].iter().all(|t| !t.trim().is_empty()))
        };
        for e in [ap_server.upcast_ref::<adw::EntryRow>(), ap_login.upcast_ref(), ap_password.upcast_ref()] {
            let filled = filled.clone();
            e.connect_changed(move |_| filled());
        }
        let (ui, dialog, err) = (ui.clone(), dialog.clone(), ap_error.clone());
        let (s, l, p) = (ap_server.clone(), ap_login.clone(), ap_password.clone());
        ap_add.connect_clicked(move |b| {
            let (ui, dialog, err, b) = (ui.clone(), dialog.clone(), err.clone(), b.clone());
            let (server, login, pass) = (s.text().trim().to_string(), l.text().trim().to_string(), p.text().to_string());
            b.set_sensitive(false);
            err.set_visible(false);
            spawn(async move {
                match ui.daemon.add_nextcloud_account(&server, &login, &pass).await {
                    Ok(_) => {
                        dialog.close();
                    }
                    Err(e) => {
                        err.set_label(&util::sentence(&e));
                        err.set_visible(true);
                        b.set_sensitive(true);
                    }
                }
            });
        });
    }
    {
        let pages = pages.clone();
        back.connect_clicked(move |_| pages.set_visible_child_name("main"));
    }
    {
        let (back, cancel) = (back.clone(), cancel.clone());
        pages.connect_visible_child_name_notify(move |p| {
            let main = p.visible_child_name().as_deref() == Some("main");
            back.set_visible(!main);
            cancel.set_visible(main);
        });
    }
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }
    server.connect_changed({
        let login = login.clone();
        move |e| login.set_sensitive(!e.text().trim().is_empty())
    });
    server.connect_entry_activated({
        let login = login.clone();
        move |_| {
            if login.is_sensitive() {
                login.emit_clicked();
            }
        }
    });
    {
        let (ui, server, error, login_stack, url) = (ui.clone(), server.clone(), error.clone(), login_stack.clone(), url.clone());
        login.connect_clicked(move |b| {
            let (ui, server, error, login_stack, url, b) = (ui.clone(), server.text().to_string(), error.clone(), login_stack.clone(), url.clone(), b.clone());
            b.set_sensitive(false);
            error.set_visible(false);
            spawn(async move {
                match ui.daemon.start_login(server.trim(), true).await {
                    Ok(u) => {
                        *url.borrow_mut() = u;
                        login_stack.set_visible_child_name("waiting");
                    }
                    Err(e) => {
                        error.set_label(&e);
                        error.set_visible(true);
                    }
                }
                b.set_sensitive(true);
            });
        });
    }
    {
        let url = url.clone();
        again.connect_clicked(move |b| {
            let launcher = gtk::UriLauncher::new(&url.borrow());
            let win = b.root().and_downcast::<gtk::Window>();
            spawn(async move {
                let _ = launcher.launch_future(win.as_ref()).await;
            });
        });
    }
    manage.connect_clicked(|_| spawn(open_online_accounts()));

    let fill = {
        let (ui, accounts_list, dialog) = (ui.clone(), accounts_list.clone(), dialog.clone());
        Rc::new(move || {
            let (ui, accounts_list, dialog) = (ui.clone(), accounts_list.clone(), dialog.clone());
            spawn(async move {
                let Ok(list) = ui.daemon.accounts().await else { return };
                accounts_list.remove_all();
                for a in list.accounts.iter().filter(|a| a.source == "goa") {
                    let row = adw::ActionRow::builder().title(a.label.as_str()).use_markup(false).subtitle(a.problem.as_deref().unwrap_or("")).activatable(a.problem.is_none()).sensitive(a.problem.is_none()).build();
                    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                    let (ui, dialog, id) = (ui.clone(), dialog.clone(), a.id.clone());
                    row.connect_activated(move |_| {
                        let (ui, dialog, id) = (ui.clone(), dialog.clone(), id.clone());
                        spawn(async move {
                            match ui.daemon.select_account(&id).await {
                                Ok(()) => {
                                    dialog.close();
                                }
                                Err(e) => util::error(&dialog, "Couldn't Use This Account", &e),
                            }
                        });
                    });
                    accounts_list.append(&row);
                }
            });
        })
    };
    fill();
    let focus_handler = {
        let fill = fill.clone();
        ui.window.connect_is_active_notify(move |w| {
            if w.is_active() {
                fill();
            }
        })
    };
    let focus_handler = RefCell::new(Some(focus_handler));

    *ui.connections.dialog.borrow_mut() = Some(LoginDialog { dialog: dialog.clone(), stack: login_stack.clone(), error });
    {
        let ui = ui.clone();
        dialog.connect_closed(move |_| {
            ui.connections.dialog.borrow_mut().take();
            if let Some(h) = focus_handler.borrow_mut().take() {
                ui.window.disconnect(h);
            }
            let ui = ui.clone();
            spawn(async move {
                let _ = ui.daemon.cancel_login().await;
            });
        });
    }
    dialog.present(Some(&ui.window));
}

async fn open_online_accounts() {
    let param = glib::Variant::tuple_from_iter(["online-accounts".to_variant(), Vec::<glib::Variant>::new().to_variant()]);
    let args = glib::Variant::tuple_from_iter([
        "launch-panel".to_variant(),
        vec![glib::Variant::from_variant(&param)].to_variant(),
        glib::VariantDict::new(None).end(),
    ]);
    let activated = match gio::bus_get_future(gio::BusType::Session).await {
        Ok(bus) => bus
            .call_future(Some("org.gnome.Settings"), "/org/gnome/Settings", "org.freedesktop.Application", "ActivateAction", Some(&args), None, gio::DBusCallFlags::NONE, 10_000)
            .await
            .is_ok(),
        Err(_) => false,
    };
    if !activated {
        let _ = gio::Subprocess::newv(&["gnome-control-center".as_ref(), "online-accounts".as_ref()], gio::SubprocessFlags::NONE);
    }
}
