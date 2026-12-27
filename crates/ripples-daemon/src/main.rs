mod accounts;
mod autostart;
mod config;
mod dbus;
mod handover;
mod log;
mod login;
mod notify;
mod policy;
mod push;
mod route;
mod service;
mod stall;
mod watch;

use std::rc::Rc;


fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("ripples-daemon [--replace | --takeover] [--debug]");
        return;
    }
    let debug = args.iter().any(|a| a == "--debug") || std::env::var_os("RIPPLES_DEBUG").is_some();
    let replace = args.iter().any(|a| a == "--replace");
    let takeover = args.iter().any(|a| a == "--takeover");

    let main_loop = glib::MainLoop::new(None, false);
    let ctx = glib::MainContext::default();
    let bus = match ctx.block_on(gio::bus_get_future(gio::BusType::Session)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("no session bus: {e}");
            std::process::exit(1);
        }
    };
    let carried = match takeover.then(|| ctx.block_on(handover::take(&bus))) {
        Some(Err(e)) => {
            eprintln!("not taking over: {e}");
            return;
        }
        Some(Ok(st)) => Some(st),
        None => None,
    };
    let log = Rc::new(log::Log::open(&config::data_dir().join("logs"), debug));
    log.info(concat!("ripples-daemon ", env!("CARGO_PKG_VERSION"), " starting"));
    stall::watch(&log);

    let svc = service::Service::new(bus.clone(), log.clone());
    let _registration = match dbus::export(&bus, svc.clone(), main_loop.clone()) {
        Ok(r) => r,
        Err(e) => {
            log.info(format!("D-Bus export failed: {e}"));
            std::process::exit(1);
        }
    };

    let mut switched = None;
    if let Some((st, from)) = carried {
        switched = Some(from);
        log.info("taking over from another version");
        svc.adopt(st);
        // It was quit in the meantime.
        if !ctx.block_on(handover::has_owner(&bus)) {
            log.info("nothing left to take over; exiting");
            return;
        }
    }

    let mut flags = gio::BusNameOwnerFlags::ALLOW_REPLACEMENT | gio::BusNameOwnerFlags::DO_NOT_QUEUE;
    if replace || takeover {
        flags |= gio::BusNameOwnerFlags::REPLACE;
    }
    let started = Rc::new(std::cell::Cell::new(false));
    let _owner = {
        let (svc, log, ml, started) = (svc.clone(), log.clone(), main_loop.clone(), started.clone());
        let (log2, ml2) = (log.clone(), main_loop.clone());
        gio::bus_own_name_on_connection(
            &bus,
            dbus::BUS_NAME,
            flags,
            move |_, _| {
                if !started.replace(true) {
                    log.info("bus name acquired");
                    match switched.as_deref() {
                        None => {}
                        Some("") => log.info(concat!("updated from an older version to ", env!("CARGO_PKG_VERSION"))),
                        Some(env!("CARGO_PKG_VERSION")) => log.info(concat!("updated to another build of ", env!("CARGO_PKG_VERSION"))),
                        Some(v) => log.info(format!("updated from {v} to {}", env!("CARGO_PKG_VERSION"))),
                    }
                    svc.restart();
                    svc.apply_autostart(false);
                }
                let _ = &ml;
            },
            move |_, _| {
                log2.info("another ripples-daemon owns the bus name; exiting");
                ml2.quit();
            },
        )
    };

    {
        let ml = main_loop.clone();
        glib_unix::unix_signal_add_local(15, move || {
            ml.quit();
            glib::ControlFlow::Break
        });
        let ml = main_loop.clone();
        glib_unix::unix_signal_add_local(2, move || {
            ml.quit();
            glib::ControlFlow::Break
        });
    }
    main_loop.run();
    log.info("ripples-daemon stopped");
}
