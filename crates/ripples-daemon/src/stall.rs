use std::cell::Cell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::log::Log;

const BEAT: Duration = Duration::from_millis(500);
const STALLED: Duration = Duration::from_secs(5);
const REPEAT: Duration = Duration::from_secs(30);

/// Logs when the main loop stops turning for a while, and what it was doing.
pub fn watch(log: &Rc<Log>) {
    let start = Instant::now();
    let beat = Arc::new(AtomicU64::new(0));
    {
        let (beat, log, last) = (beat.clone(), log.clone(), Cell::new(Instant::now()));
        glib::timeout_add_local(BEAT, move || {
            let gap = last.replace(Instant::now()).elapsed();
            beat.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            if gap > STALLED {
                log.info(format!("main loop resumed after being blocked for {:.0} s", gap.as_secs_f64()));
            }
            glib::ControlFlow::Continue
        });
    }
    // The main thread is the one blocked, so the file is written from here directly.
    let Some(path) = log.path().map(Path::to_path_buf) else { return };
    std::thread::spawn(move || {
        let mut reported: Option<Duration> = None;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let since = start.elapsed().saturating_sub(Duration::from_millis(beat.load(Ordering::Relaxed)));
            if since <= STALLED {
                reported = None;
                continue;
            }
            if reported.is_some_and(|r| since < r + REPEAT) {
                continue;
            }
            reported = Some(since);
            let stamp = glib::DateTime::now_local().and_then(|t| t.format("%H:%M:%S")).map(|s| s.to_string()).unwrap_or_default();
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&path) {
                let _ = writeln!(f, "[{stamp}] main loop blocked for {:.0} s so far, currently {}", since.as_secs_f64(), ripples_core::activity::get());
            }
        }
    });
}

