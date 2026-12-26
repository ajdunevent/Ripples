//! Headless harness: syncs one folder pair.
//!
//! RIPPLES_PASS=<app password> cargo run --release -p ripples-core --example sync_once -- \
//!     --server https://cloud.example.net --user aj --local ~/Sync --remote Sync --journal /tmp/j.sqlite [--loop 30]
//!
//! Other flags: --webdav <files URL> (instead of --server), --direction both|up|down, --limit <KiB/s>,
//! --trash, --allow-mass-delete, --progress.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ripples_core::account::{self, NamePolicy};
use ripples_core::dav::{DavClient, Endpoint};
use ripples_core::engine::{ConnectionSpec, Engine, RoundOptions, Tuning};
use ripples_core::exclude::Rules;
use ripples_core::journal::Journal;
use ripples_core::model::Direction;

fn usage() -> ! {
    eprintln!("usage: sync_once (--server URL | --webdav URL) --user NAME --local DIR --remote PATH --journal FILE");
    eprintln!("       [--direction both|up|down] [--limit KIB_PER_SEC] [--trash] [--allow-mass-delete] [--progress] [--loop SECONDS]");
    eprintln!("       password in RIPPLES_PASS");
    std::process::exit(2)
}

fn main() {
    let mut a = std::collections::HashMap::<String, String>::new();
    let mut flags = std::collections::HashSet::<String>::new();
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        match k.as_str() {
            "--trash" | "--allow-mass-delete" | "--progress" => {
                flags.insert(k);
            }
            _ if k.starts_with("--") => {
                a.insert(k, it.next().unwrap_or_else(|| usage()));
            }
            _ => usage(),
        }
    }
    let get = |k: &str| a.get(k).cloned().unwrap_or_else(|| usage());
    let user = get("--user");
    let password = std::env::var("RIPPLES_PASS").unwrap_or_else(|_| usage());
    let mut names = NamePolicy::default();
    let mut chunk_max = None;
    let endpoint = if let Some(server) = a.get("--server") {
        let info = glib::MainContext::default().block_on(account::probe_nextcloud(server, &user, &password)).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1)
        });
        println!("Nextcloud {} as user id {}", info.version, info.user_id);
        names = info.names.clone();
        chunk_max = info.chunk_max_size;
        account::nextcloud_endpoint(server, &info, &user, &password)
    } else {
        Endpoint { files_url: get("--webdav"), uploads_url: None, login: user, password: password.into() }
    };
    let direction = match a.get("--direction").map(String::as_str) {
        None | Some("both") => Direction::Both,
        Some("up") => Direction::UploadOnly,
        Some("down") => Direction::DownloadOnly,
        _ => usage(),
    };
    let spec = ConnectionSpec {
        local_root: PathBuf::from(get("--local")),
        remote_root: get("--remote").trim_matches('/').to_string(),
        direction,
        rules: Rules::default(),
        names,
        no_access: None,
        trash_local_deletes: flags.contains("--trash"),
    };
    let journal = Journal::open(&PathBuf::from(get("--journal"))).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    let interval = a.get("--loop").map(|s| Duration::from_secs(s.parse().unwrap_or_else(|_| usage())));
    // A single run never sees a path twice, so the time gates would hold back every upload and delete.
    let mut tuning = if interval.is_some() {
        Tuning::default()
    } else {
        Tuning { upload_quiet: Duration::ZERO, delete_settle: Duration::ZERO, ..Tuning::default() }
    };
    if let Some(max) = chunk_max {
        tuning.chunk_size = tuning.chunk_size.min(max);
    }
    let client = Rc::new(DavClient::new(endpoint));
    if let Some(l) = a.get("--limit") {
        client.rate_limit().set_kib_per_sec(l.parse().unwrap_or_else(|_| usage()));
    }
    let engine = Engine::new(spec, journal, client, tuning);
    if flags.contains("--progress") {
        engine.set_progress_handler(|p| {
            println!("  {} {} {}/{}", if p.upload { "up" } else { "down" }, p.path, p.done, p.total);
        });
    }
    let opts = RoundOptions { full_local_scan: true, approve_deletes: if flags.contains("--allow-mass-delete") { vec![String::new()] } else { Vec::new() }, ..Default::default() };

    glib::MainContext::default().block_on(async {
        loop {
            let t = Instant::now();
            let wait = match engine.round(&opts).await {
                Ok(r) => {
                    println!(
                        "round {:.1}s: up {} down {} mkdir r/l {}/{} del r/l {}/{} recorded {} moves {} conflicts {:?} not synced {}",
                        t.elapsed().as_secs_f64(),
                        r.uploads, r.downloads, r.remote_mkdirs, r.local_mkdirs, r.remote_deletes, r.local_deletes,
                        r.recorded, r.moves.len(), r.new_conflicts, r.skipped.len()
                    );
                    for m in &r.moves {
                        println!("  moved {} -> {}", m.from, m.to);
                    }
                    for s in &r.skipped {
                        println!("  not synced {} ({}): {}", s.path, s.kind.as_str(), s.detail);
                    }
                    for (p, e) in &r.errors {
                        println!("  error {p}: {e}");
                    }
                    if let n @ 1.. = r.held_deletes.iter().map(|h| h.files).sum::<u64>() {
                        println!("  {n} deletions held back; rerun with --allow-mass-delete to apply them");
                    }
                    r.retry_after
                }
                Err(e) => {
                    println!("round failed: {e}");
                    None
                }
            };
            let Some(every) = interval else { break };
            let pause = wait.map_or(every, |w| w.min(every));
            glib::timeout_future(pause).await;
        }
    });
}
