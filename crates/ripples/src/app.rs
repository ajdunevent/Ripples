use std::cell::RefCell;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use ripples_ipc::config::AppConfig;
use ripples_ipc::Status;

use crate::daemon::{Daemon, Event};
use crate::util::spawn;

pub struct Ui {
    pub daemon: Rc<Daemon>,
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    banner: adw::Banner,
    toolbar: adw::ToolbarView,
    pub status: RefCell<Status>,
    pub config: RefCell<AppConfig>,
    pub session: crate::session::Page,
    pub connections: crate::account::Page,
    pub settings: crate::settings::Page,
    theme: crate::theme::Theme,
    /// Set once the daemon answered after `start`.
    ready: std::cell::Cell<bool>,
    quitting: std::cell::Cell<bool>,
    checked_version: std::cell::Cell<bool>,
    me: Weak<Ui>,
}

thread_local! {
    static UI: RefCell<Option<Rc<Ui>>> = const { RefCell::new(None) };
}

fn current() -> Option<Rc<Ui>> {
    UI.with(|u| u.borrow().clone())
}

/// The menus on deletion pages: a small box in a larger button. `var()` needs GTK 4.16.
const CSS: &str = "
.choice > button { background: none; box-shadow: none; min-width: 34px; min-height: 40px; padding: 0; margin: 0 -5px; }
.choice > button image { border: 2px solid alpha(currentColor, 0.25); border-radius: 6px; padding: 2px; color: alpha(currentColor, 0.6); }
.choice > button:hover image, .choice > button:checked image { background: alpha(currentColor, 0.1); }
.choice > button image.chosen { border-color: @accent_bg_color; background: @accent_bg_color; color: @accent_fg_color; }
.choice > button image.chosen { border-color: var(--accent-bg-color); background: var(--accent-bg-color); color: var(--accent-fg-color); }
.choice checkbutton { padding: 0; }
.choice check { min-width: 18px; min-height: 18px; -gtk-icon-size: 18px; margin: 0; }
";

pub fn startup(app: &adw::Application) {
    if let Some(display) = gtk::gdk::Display::default() {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
    let about = gio::SimpleAction::new("about", None);
    about.connect_activate(|_, _| {
        if let Some(ui) = current() {
            crate::session::about(&ui.window);
        }
    });
    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate(|_, _| {
        if let Some(ui) = current() {
            ui.quit_everything();
        }
    });
    let open = gio::SimpleAction::new("open", None);
    let a = app.clone();
    open.connect_activate(move |_, _| present(&a, false));
    let issues = gio::SimpleAction::new("show-issues", None);
    let a = app.clone();
    issues.connect_activate(move |_, _| present(&a, true));
    for action in [&about, &quit, &open, &issues] {
        app.add_action(action);
    }
    app.set_accels_for_action("window.close", &["<Control>w"]);
}

pub fn present(app: &adw::Application, issues: bool) {
    let ui = match current() {
        Some(ui) => ui,
        None => {
            let ui = Ui::build(app);
            UI.with(|u| *u.borrow_mut() = Some(ui.clone()));
            ui.window.connect_close_request(|_| {
                UI.with(|u| u.borrow_mut().take());
                glib::Propagation::Proceed
            });
            ui.wire();
            ui.start();
            ui
        }
    };
    ui.window.present();
    if let Some(surface) = ui.window.surface() {
        let w = Rc::downgrade(&ui);
        surface.connect_layout(move |_, _, _| {
            let w = w.clone();
            // The widgets get their sizes after this signal.
            glib::idle_add_local_once(move || {
                if let Some(ui) = w.upgrade() {
                    ui.session.check_title_room(&ui);
                }
            });
        });
    }
    if issues {
        let ui = ui.clone();
        spawn(async move { crate::issues::show(&ui).await });
    }
}

impl Ui {
    fn build(app: &adw::Application) -> Rc<Ui> {
        let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).expect("session bus");
        let daemon = Daemon::new(&bus);
        Rc::new_cyclic(|me: &Weak<Ui>| {
            let session = crate::session::Page::new(me.clone());
            let connections = crate::account::Page::new(me.clone());
            let settings = crate::settings::Page::new(me.clone());

            let stack = adw::ViewStack::new();
            let add = |w: &gtk::Widget, name: &str, title: &str, icon: &str| {
                stack.add_titled_with_icon(w, Some(name), title, icon);
            };
            add(session.widget.upcast_ref(), "session", "Session", "network-transmit-receive-symbolic");
            add(connections.widget.upcast_ref(), "connections", "Connections", "folder-symbolic");
            add(settings.widget.upcast_ref(), "settings", "Settings", "preferences-system-symbolic");

            let switcher = adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build();
            let switcher_bar = adw::ViewSwitcherBar::builder().stack(&stack).build();
            let header = adw::HeaderBar::builder().title_widget(&switcher).build();
            let menu = gio::Menu::new();
            menu.append(Some("About Ripples"), Some("app.about"));
            menu.append(Some("Quit"), Some("app.quit"));
            header.pack_end(&gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).tooltip_text("Main menu").primary(true).build());

            let banner = adw::Banner::new("");
            let toasts = adw::ToastOverlay::new();
            toasts.set_child(Some(&stack));
            let toolbar = adw::ToolbarView::builder().content(&toasts).build();
            toolbar.add_top_bar(&header);
            toolbar.add_top_bar(&banner);
            toolbar.add_bottom_bar(&switcher_bar);

            let window = adw::ApplicationWindow::builder().application(app).title("Ripples").default_width(400).default_height(640).width_request(360).height_request(294).content(&toolbar).build();
            window.set_widget_name(crate::theme::WINDOW_NAME);
            let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(adw::BreakpointConditionLengthType::MaxWidth, 550.0, adw::LengthUnit::Sp));
            bp.add_setter(&header, "title-widget", Some(&adw::WindowTitle::new("Ripples", "").to_value()));
            bp.add_setter(&switcher_bar, "reveal", Some(&true.to_value()));
            window.add_breakpoint(bp);

            // Read directly so the first frame has the right theme; the daemon's copy takes over once it answers.
            let config = AppConfig::load_from(&AppConfig::path());
            let theme = config.active_account_id.as_ref().and_then(|a| config.cached_server_themes.get(a)).cloned().filter(|_| config.apply_server_theming);
            Ui {
                daemon,
                window,
                toasts,
                banner,
                toolbar,
                status: RefCell::new(Status { theme, ..Default::default() }),
                config: RefCell::new(config),
                session,
                connections,
                settings,
                theme: crate::theme::Theme::new(),
                ready: Default::default(),
                quitting: Default::default(),
                checked_version: Default::default(),
                me: me.clone(),
            }
        })
    }

    pub fn me(&self) -> Rc<Ui> {
        self.me.upgrade().expect("ui alive")
    }

    fn wire(&self) {
        self.apply_theme();
        let w = self.me.clone();
        self.daemon.connect(move |e| {
            if let Some(ui) = w.upgrade() {
                ui.event(e);
            }
        });
        {
            let w = self.me.clone();
            adw::StyleManager::default().connect_dark_notify(move |_| {
                if let Some(ui) = w.upgrade() {
                    ui.apply_theme();
                }
            });
        }
    }

    fn start(&self) {
        let ui = self.me();
        ui.banner.set_title("Waiting for the background service\u{2026}");
        let reveal: Rc<std::cell::Cell<Option<glib::SourceId>>> = Rc::default();
        reveal.set(Some({
            let (ui, reveal) = (ui.clone(), reveal.clone());
            glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
                reveal.take();
                ui.banner.set_revealed(true);
            })
        }));
        spawn(async move {
            let mut result = Err(String::new());
            for wait in [0, 2, 5] {
                glib::timeout_future_seconds(wait).await;
                result = ui.daemon.ensure_running().await;
                if result.is_ok() {
                    break;
                }
            }
            if let Some(id) = reveal.take() {
                id.remove();
            }
            match result {
                Ok(s) => {
                    ui.ready.set(true);
                    if !ui.checked_version.replace(true) {
                        ui.daemon.replace_older(&s);
                    }
                    ui.banner.set_revealed(false);
                    ui.reload_config().await;
                    ui.set_status(s);
                    ui.session.load_log(&ui).await;
                }
                Err(e) => {
                    ui.banner.set_title(&format!("Ripples can't reach its background service: {e}"));
                    ui.banner.set_revealed(true);
                }
            }
        });
    }

    fn event(&self, e: &Event) {
        match e {
            Event::Status(s) => self.set_status((**s).clone()),
            Event::Progress { connection, path, upload, done, total } => self.session.progress(self, connection, path, *upload, *done, *total),
            Event::LogLine(l) => self.session.log_line(l),
            Event::LoginFinished(r) => crate::account::login_finished(&self.me(), r.clone()),
            Event::ConfigChanged => {
                let ui = self.me();
                spawn(async move { ui.reload_config().await });
            }
            Event::Quitting => {
                self.quitting.set(true);
                self.window.close();
            }
            Event::Gone if self.quitting.get() => {}
            Event::Gone => {
                self.ready.set(false);
                self.start();
            }
        }
    }

    pub async fn wait_ready(&self) -> bool {
        for _ in 0..100 {
            if self.ready.get() {
                return true;
            }
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    pub async fn reload_config(&self) {
        match self.daemon.config().await {
            Ok(c) => {
                if self.ready.get() {
                    self.banner.set_revealed(false);
                }
                *self.config.borrow_mut() = c;
                self.settings.refresh(self);
                self.connections.refresh(self);
                self.apply_theme();
            }
            Err(e) => {
                self.banner.set_title(&format!("Couldn't read settings: {e}"));
                self.banner.set_revealed(true);
            }
        }
    }

    fn set_status(&self, s: Status) {
        *self.status.borrow_mut() = s;
        self.session.refresh(self);
        self.connections.refresh_status(self);
        self.apply_theme();
    }

    fn apply_theme(&self) {
        let theme = self.status.borrow().theme.clone().filter(|_| self.config.borrow().apply_server_theming);
        self.toolbar.set_top_bar_style(if theme.is_some() { adw::ToolbarStyle::Raised } else { adw::ToolbarStyle::Flat });
        self.theme.apply(theme.as_ref());
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    pub fn save_config(&self, edit: impl FnOnce(&mut AppConfig)) {
        let mut c = self.config.borrow().clone();
        edit(&mut c);
        *self.config.borrow_mut() = c.clone();
        let ui = self.me();
        spawn(async move {
            if let Err(e) = ui.daemon.set_config(&c).await {
                crate::util::error(&ui.window, "Couldn't save settings", &e);
                ui.reload_config().await;
            } else {
                ui.connections.refresh(&ui);
            }
        });
    }

    fn quit_everything(&self) {
        self.quitting.set(true);
        let ui = self.me();
        spawn(async move {
            let _ = ui.daemon.quit().await;
            ui.window.close();
        });
    }
}
