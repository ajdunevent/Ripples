use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};

const TAIL_LINES: usize = 300;
const KEEP_FILES: usize = 10;

type Listener = Box<dyn Fn(&str)>;

/// One file per daemon session under `logs/`, plus a short in-memory tail for the UI.
pub struct Log {
    file: RefCell<Option<std::fs::File>>,
    path: Option<PathBuf>,
    tail: RefCell<VecDeque<String>>,
    listener: RefCell<Option<Listener>>,
    debug: bool,
}

fn stamp(fmt: &str) -> String {
    glib::DateTime::now_local().and_then(|t| t.format(fmt)).map(|s| s.to_string()).unwrap_or_default()
}

impl Log {
    pub fn open(dir: &Path, debug: bool) -> Self {
        let path = dir.join(format!("daemon-{}.log", stamp("%Y%m%d-%H%M%S")));
        let file = std::fs::create_dir_all(dir)
            .and_then(|_| {
                prune(dir);
                // Append mode: the stall watchdog writes to the same file from another thread.
                std::fs::OpenOptions::new().create(true).append(true).open(&path)
            })
            .map_err(|e| eprintln!("log file unavailable: {e}"))
            .ok();
        let path = file.is_some().then_some(path);
        Log { file: RefCell::new(file), path, tail: RefCell::default(), listener: RefCell::default(), debug }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A timestamped line written to the file only.
    pub fn detail_line(&self, msg: impl AsRef<str>) {
        if let Some(f) = self.file.borrow_mut().as_mut() {
            let _ = writeln!(f, "[{}] {}", stamp("%H:%M:%S"), msg.as_ref());
        }
    }

    /// Written to the file only; the in-app log keeps to summaries.
    pub fn detail(&self, msg: impl AsRef<str>) {
        if let Some(f) = self.file.borrow_mut().as_mut() {
            let _ = writeln!(f, "    {}", msg.as_ref());
        }
    }

    pub fn set_listener(&self, f: impl Fn(&str) + 'static) {
        *self.listener.borrow_mut() = Some(Box::new(f));
    }

    pub fn info(&self, msg: impl AsRef<str>) {
        self.write(msg.as_ref());
    }

    pub fn debug(&self, msg: impl AsRef<str>) {
        if self.debug {
            self.write(&format!("[debug] {}", msg.as_ref()));
        }
    }

    fn write(&self, msg: &str) {
        let line = format!("[{}] {msg}", stamp("%H:%M:%S"));
        if let Some(f) = self.file.borrow_mut().as_mut() {
            let _ = writeln!(f, "{line}");
        }
        if self.debug {
            eprintln!("{line}");
        }
        {
            let mut t = self.tail.borrow_mut();
            if t.len() == TAIL_LINES {
                t.pop_front();
            }
            t.push_back(line.clone());
        }
        if let Some(l) = self.listener.borrow().as_ref() {
            l(&line);
        }
    }

    pub fn tail(&self, n: usize) -> Vec<String> {
        let t = self.tail.borrow();
        t.iter().skip(t.len().saturating_sub(n)).cloned().collect()
    }
}

fn prune(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("daemon-") && n.ends_with(".log")))
        .collect();
    logs.sort();
    // 0.1 logs shared this folder.
    for p in rd_names(dir).filter(|n| n.starts_with("ripples-") && n.ends_with(".log")) {
        let _ = std::fs::remove_file(dir.join(p));
    }
    let excess = (logs.len() + 1).saturating_sub(KEEP_FILES);
    for p in logs.into_iter().take(excess) {
        let _ = std::fs::remove_file(p);
    }
}

fn rd_names(dir: &Path) -> impl Iterator<Item = String> {
    std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok()?.file_name().into_string().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_and_rotation() {
        let dir = std::env::temp_dir().join(format!("ripples-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..12 {
            std::fs::write(dir.join(format!("daemon-2026010{i:02}-000000.log")), "").unwrap();
        }
        let log = Log::open(&dir, false);
        for i in 0..(TAIL_LINES + 5) {
            log.info(format!("line {i}"));
        }
        let t = log.tail(3);
        assert_eq!(t.len(), 3);
        assert!(t[2].ends_with(&format!("line {}", TAIL_LINES + 4)));
        assert_eq!(log.tail(10_000).len(), TAIL_LINES);
        let n = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(n, KEEP_FILES);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
