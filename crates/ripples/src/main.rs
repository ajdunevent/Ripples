mod account;
mod app;
mod daemon;
mod folder;
mod held;
mod issues;
mod picker;
mod session;
mod settings;
mod theme;
mod util;

use adw::prelude::*;

pub const APP_ID: &str = "net.dunevent.Ripples";

fn main() -> glib::ExitCode {
    gio::resources_register_include!("icons.gresource").expect("bundled icons");
    // 0.1 autostart entries run `ripples --hidden`.
    if std::env::args().skip(1).any(|a| a == "--hidden") {
        return start_daemon_only();
    }
    let app = adw::Application::builder().application_id(APP_ID).flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE).build();
    app.add_main_option("issues", glib::Char::from(b'i'), glib::OptionFlags::NONE, glib::OptionArg::None, "Show sync issues", None);
    app.connect_startup(app::startup);
    app.connect_activate(|a| app::present(a, false));
    app.connect_command_line(|a, cl| {
        app::present(a, cl.options_dict().contains("issues"));
        glib::ExitCode::SUCCESS
    });
    app.run()
}

fn start_daemon_only() -> glib::ExitCode {
    let ctx = glib::MainContext::default();
    ctx.block_on(async {
        let bus = match gio::bus_get_future(gio::BusType::Session).await {
            Ok(b) => b,
            Err(e) => {
                eprintln!("no session bus: {e}");
                return glib::ExitCode::FAILURE;
            }
        };
        match daemon::Daemon::new(&bus).ensure_running().await {
            Ok(_) => glib::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                glib::ExitCode::FAILURE
            }
        }
    })
}
