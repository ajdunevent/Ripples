use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use ripples_core::exclude::{parse_no_sync, Rules, NO_SYNC_FILENAME, TEMP_FILE_PREFIX};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Connection-relative directory whose entries changed.
    Dir(String),
    /// Contents or attributes of a file, by its path.
    File(String),
    /// Events were lost; everything needs a full scan.
    Overflow,
}

type Handler = Rc<dyn Fn(&str, Change)>;

struct Root {
    path: PathBuf,
    rules: Rules,
    /// Names from server-side `.no-sync` files, by connection-relative folder.
    remote_no_sync: HashMap<String, HashSet<String>>,
}

impl Root {
    fn no_sync(&self, dir: &Path, rel: &str) -> HashSet<String> {
        let mut names = std::fs::read_to_string(dir.join(NO_SYNC_FILENAME)).map(|t| parse_no_sync(&t)).unwrap_or_default();
        names.extend(self.remote_no_sync.get(rel).into_iter().flatten().cloned());
        names
    }

    fn excluded(&self, parent: &Path, rel: &str) -> bool {
        let parent_rel = rel.rsplit_once('/').map_or("", |(p, _)| p);
        self.rules.reason(&self.no_sync(parent, parent_rel), rel, true).is_some()
    }
}

struct State {
    inotify: Inotify,
    roots: HashMap<String, Root>,
    by_wd: HashMap<WatchDescriptor, (String, PathBuf)>,
    by_path: HashMap<PathBuf, WatchDescriptor>,
}

/// One inotify instance for every connection, read on the main loop.
pub struct Watcher {
    state: Rc<RefCell<State>>,
    _source: glib::SourceId,
}

fn mask() -> WatchMask {
    WatchMask::CREATE
        | WatchMask::DELETE
        | WatchMask::MODIFY
        | WatchMask::CLOSE_WRITE
        | WatchMask::ATTRIB
        | WatchMask::MOVED_FROM
        | WatchMask::MOVED_TO
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF
        | WatchMask::DONT_FOLLOW
        | WatchMask::ONLYDIR
        | WatchMask::EXCL_UNLINK
}

fn rel_of(root: &Path, dir: &Path) -> Option<String> {
    dir.strip_prefix(root).ok().map(|p| p.to_string_lossy().into_owned())
}

/// `start` and the directories under it worth watching; excluded and temp names are skipped.
fn walk(root: &Root, start: &Path) -> Vec<PathBuf> {
    let mut out = vec![start.to_path_buf()];
    let mut i = 0;
    while i < out.len() {
        let dir = out[i].clone();
        i += 1;
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let no_sync = root.no_sync(&dir, &rel_of(&root.path, &dir).unwrap_or_default());
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let Ok(name) = e.file_name().into_string() else { continue };
            if name.starts_with(TEMP_FILE_PREFIX) {
                continue;
            }
            let p = e.path();
            let rel = rel_of(&root.path, &p).unwrap_or_default();
            if root.rules.reason(&no_sync, &rel, true).is_some() {
                continue;
            }
            out.push(p);
        }
    }
    out
}

impl Watcher {
    pub fn new(on_change: impl Fn(&str, Change) + 'static) -> std::io::Result<Self> {
        let inotify = Inotify::init()?;
        let fd = inotify.as_raw_fd();
        let state = Rc::new(RefCell::new(State { inotify, roots: HashMap::new(), by_wd: HashMap::new(), by_path: HashMap::new() }));
        let handler: Handler = Rc::new(on_change);
        let st = state.clone();
        let source = glib_unix::unix_fd_add_local(fd, glib::IOCondition::IN, move |_, _| {
            drain(&st, &handler);
            glib::ControlFlow::Continue
        });
        Ok(Watcher { state, _source: source })
    }

    /// Replaces the watches for `conn`. Returns how many directories are watched, or the error
    /// that stopped it (ENOSPC means fs.inotify.max_user_watches is too low).
    pub fn watch(&self, conn: &str, root: &Path, rules: Rules, remote_no_sync: HashMap<String, HashSet<String>>) -> std::io::Result<usize> {
        self.unwatch(conn);
        let r = Root { path: root.to_path_buf(), rules, remote_no_sync };
        let dirs = walk(&r, root);
        let mut st = self.state.borrow_mut();
        st.roots.insert(conn.to_string(), r);
        let total = dirs.len();
        for d in &dirs {
            if let Err(e) = add(&mut st, conn, d) {
                drop(st);
                self.unwatch(conn);
                return Err(if e.kind() == std::io::ErrorKind::StorageFull {
                    std::io::Error::other(format!("the system limit on watched folders (fs.inotify.max_user_watches) is too low for {} folders", grouped(total)))
                } else {
                    e
                });
            }
        }
        Ok(total)
    }

    pub fn unwatch(&self, conn: &str) {
        let mut st = self.state.borrow_mut();
        st.roots.remove(conn);
        let gone: Vec<WatchDescriptor> = st.by_wd.iter().filter(|(_, (c, _))| c == conn).map(|(w, _)| w.clone()).collect();
        for w in gone {
            if let Some((_, p)) = st.by_wd.remove(&w) {
                st.by_path.remove(&p);
            }
            let _ = st.inotify.watches().remove(w);
        }
    }

    /// New names from a server-side `.no-sync`; the watches under that folder follow them.
    pub fn set_remote_no_sync(&self, conn: &str, dir: &str, names: HashSet<String>) {
        let mut st = self.state.borrow_mut();
        let Some(root) = st.roots.get_mut(conn) else { return };
        if names.is_empty() {
            root.remote_no_sync.remove(dir);
        } else {
            root.remote_no_sync.insert(dir.to_string(), names);
        }
        let abs = root.path.join(dir);
        rewalk(&mut st, conn, &abs);
    }

    /// Watches the folder at `rel` anew, after something was mounted on it or unmounted.
    pub fn rewatch(&self, conn: &str, rel: &str) {
        let mut st = self.state.borrow_mut();
        let Some(dir) = st.roots.get(conn).map(|r| if rel.is_empty() { r.path.clone() } else { r.path.join(rel) }) else { return };
        if let Some(w) = st.by_path.remove(&dir) {
            st.by_wd.remove(&w);
            let _ = st.inotify.watches().remove(w);
        }
        rewalk(&mut st, conn, &dir);
    }

    #[cfg(test)]
    pub fn watched_dirs(&self) -> usize {
        self.state.borrow().by_wd.len()
    }
}

fn add(st: &mut State, conn: &str, dir: &Path) -> std::io::Result<()> {
    if st.by_path.contains_key(dir) {
        return Ok(());
    }
    let wd = st.inotify.watches().add(dir, mask())?;
    st.by_wd.insert(wd.clone(), (conn.to_string(), dir.to_path_buf()));
    st.by_path.insert(dir.to_path_buf(), wd);
    Ok(())
}

/// Drops the watches below `dir` and adds back the ones its current exclusions allow.
fn rewalk(st: &mut State, conn: &str, dir: &Path) {
    let below: Vec<PathBuf> = st.by_path.keys().filter(|p| p.starts_with(dir) && p.as_path() != dir).cloned().collect();
    for p in below {
        if let Some(w) = st.by_path.remove(&p) {
            st.by_wd.remove(&w);
            let _ = st.inotify.watches().remove(w);
        }
    }
    let Some(root) = st.roots.get(conn) else { return };
    let dirs = walk(root, dir);
    for d in dirs {
        let _ = add(st, conn, &d);
    }
}

fn drain(state: &Rc<RefCell<State>>, handler: &Handler) {
    ripples_core::activity::set("handling file change events");
    let mut buf = [0u8; 16 * 1024];
    let mut changes: Vec<(String, Change)> = Vec::new();
    let mut rewalks: Vec<(String, PathBuf)> = Vec::new();
    loop {
        let mut st = state.borrow_mut();
        let events: Vec<(Option<WatchDescriptor>, EventMask, Option<String>)> = match st.inotify.read_events(&mut buf) {
            Ok(evs) => evs.map(|e| (Some(e.wd.clone()), e.mask, e.name.and_then(|n| n.to_str().map(str::to_string)))).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        };
        if events.is_empty() {
            break;
        }
        for (wd, mask, name) in events {
            if mask.contains(EventMask::Q_OVERFLOW) {
                for c in st.roots.keys() {
                    changes.push((c.clone(), Change::Overflow));
                }
                continue;
            }
            let Some(wd) = wd else { continue };
            let Some((conn, dir)) = st.by_wd.get(&wd).cloned() else { continue };
            if mask.contains(EventMask::IGNORED) || mask.contains(EventMask::DELETE_SELF) || mask.contains(EventMask::MOVE_SELF) {
                st.by_wd.remove(&wd);
                st.by_path.remove(&dir);
                if let Some(parent) = dir.parent() {
                    if let Some(root) = st.roots.get(&conn) {
                        if let Some(rel) = rel_of(&root.path, parent) {
                            changes.push((conn.clone(), Change::Dir(rel)));
                        }
                    }
                }
                continue;
            }
            let Some(name) = name else { continue };
            if name.starts_with(TEMP_FILE_PREFIX) {
                continue;
            }
            let Some(root) = st.roots.get(&conn) else { continue };
            let Some(rel) = rel_of(&root.path, &dir) else { continue };
            if name == NO_SYNC_FILENAME && !mask.contains(EventMask::ISDIR) {
                rewalks.push((conn.clone(), dir.clone()));
            } else if mask.contains(EventMask::ISDIR) && (mask.contains(EventMask::CREATE) || mask.contains(EventMask::MOVED_TO)) {
                let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                if !root.excluded(&dir, &child_rel) {
                    let sub = walk(root, &dir.join(&name));
                    let root_path = root.path.clone();
                    for d in sub {
                        let r = rel_of(&root_path, &d).unwrap_or_default();
                        let _ = add(&mut st, &conn, &d);
                        changes.push((conn.clone(), Change::Dir(r)));
                    }
                }
            }
            // SQLite recreates these with every transaction.
            let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let removed = mask.intersects(EventMask::DELETE | EventMask::MOVED_FROM) && !ripples_core::churn::is_companion(&path);
            changes.push((conn, if removed || mask.contains(EventMask::ISDIR) { Change::Dir(rel) } else { Change::File(path) }));
        }
    }
    {
        let mut st = state.borrow_mut();
        for (c, d) in rewalks {
            rewalk(&mut st, &c, &d);
        }
    }
    changes.dedup();
    for (c, ch) in changes {
        handler(&c, ch);
    }
    ripples_core::activity::set("between tracked steps");
}

fn grouped(n: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reports_changed_dirs() {
        let ctx = glib::MainContext::default();
        let _guard = ctx.acquire().unwrap();
        {
            let root = std::env::temp_dir().join(format!("ripples-watch-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("a/b")).unwrap();
            std::fs::create_dir_all(root.join("node_modules")).unwrap();
            let seen: Rc<RefCell<Vec<(String, Change)>>> = Rc::default();
            let s = seen.clone();
            let w = Watcher::new(move |c, ch| s.borrow_mut().push((c.to_string(), ch))).unwrap();
            let rules = Rules { global: vec![ripples_core::exclude::GlobalPattern { pattern: "node_modules/".into(), auto_removable: false }], ..Rules::default() };
            assert_eq!(w.watch("c1", &root, rules, HashMap::new()).unwrap(), 3);
            let spin = |ms: u64| {
                let end = std::time::Instant::now() + Duration::from_millis(ms);
                while std::time::Instant::now() < end {
                    ctx.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            std::fs::write(root.join("a/b/f.txt"), "x").unwrap();
            std::fs::write(root.join("node_modules/ignored.js"), "x").unwrap();
            spin(200);
            assert!(seen.borrow().contains(&("c1".into(), Change::File("a/b/f.txt".into()))), "{:?}", seen.borrow());
            assert!(!seen.borrow().iter().any(|(_, c)| *c == Change::Dir("node_modules".into())));
            seen.borrow_mut().clear();
            std::fs::create_dir_all(root.join("a/new/deep")).unwrap();
            spin(200);
            std::fs::write(root.join("a/new/deep/g.txt"), "x").unwrap();
            spin(200);
            assert!(seen.borrow().contains(&("c1".into(), Change::File("a/new/deep/g.txt".into()))), "{:?}", seen.borrow());
            std::fs::remove_dir_all(root.join("a/new")).unwrap();
            spin(200);
            assert_eq!(w.watched_dirs(), 3);
            w.unwatch("c1");
            assert_eq!(w.watched_dirs(), 0);
            std::fs::remove_dir_all(&root).unwrap();

            // `.no-sync` names, local and from the server, keep folders unwatched.
            for d in ["p/target/debug/deps", "p/src", "q/cache/x"] {
                std::fs::create_dir_all(root.join(d)).unwrap();
            }
            std::fs::write(root.join("p/.no-sync"), "target\n").unwrap();
            let remote = HashMap::from([("q".to_string(), HashSet::from(["cache".to_string()]))]);
            assert_eq!(w.watch("c1", &root, Rules::default(), remote).unwrap(), 4);
            std::fs::create_dir_all(root.join("p/target/release/build")).unwrap();
            spin(200);
            assert_eq!(w.watched_dirs(), 4);
            std::fs::write(root.join("p/.no-sync"), "other\n").unwrap();
            spin(200);
            assert_eq!(w.watched_dirs(), 9);
            w.set_remote_no_sync("c1", "q", HashSet::new());
            assert_eq!(w.watched_dirs(), 11);
            w.set_remote_no_sync("c1", "q", HashSet::from(["cache".to_string()]));
            assert_eq!(w.watched_dirs(), 9);
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}
