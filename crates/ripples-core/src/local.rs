use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::exclude::TEMP_FILE_PREFIX;
use crate::model::LocalState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEntry {
    Item(LocalState),
    /// Symlinks, sockets, devices, and the like.
    Unsupported,
}

#[derive(Debug, Default)]
pub struct DirScan {
    pub entries: BTreeMap<String, LocalEntry>,
    /// Names that aren't valid UTF-8.
    pub bad_names: Vec<PathBuf>,
    pub partials: Vec<String>,
}

const STALE_PARTIAL: Duration = Duration::from_secs(7 * 24 * 3600);

pub fn state_of(md: &std::fs::Metadata) -> Option<LocalState> {
    let ft = md.file_type();
    if !ft.is_file() && !ft.is_dir() {
        return None;
    }
    Some(LocalState {
        is_dir: ft.is_dir(),
        size: if ft.is_dir() { 0 } else { md.len() },
        mtime_ns: md.mtime() * 1_000_000_000 + md.mtime_nsec(),
        inode: md.ino(),
    })
}

/// `Ok(None)` if `path` doesn't exist.
pub fn stat(path: &Path) -> std::io::Result<Option<LocalEntry>> {
    match std::fs::symlink_metadata(path) {
        Ok(md) => Ok(Some(state_of(&md).map_or(LocalEntry::Unsupported, LocalEntry::Item))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `Ok(None)` if `dir` doesn't exist or isn't a directory. Partial-download files older
/// than a week are removed on the way.
pub fn scan_dir(dir: &Path) -> std::io::Result<Option<DirScan>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut out = DirScan::default();
    for ent in rd {
        let ent = ent?;
        let Ok(name) = ent.file_name().into_string() else {
            out.bad_names.push(ent.path());
            continue;
        };
        let md = match ent.path().symlink_metadata() {
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if name.starts_with(TEMP_FILE_PREFIX) {
            let stale = md.modified().ok().and_then(|m| SystemTime::now().duration_since(m).ok()).is_some_and(|age| age > STALE_PARTIAL);
            if stale && md.is_file() {
                let _ = std::fs::remove_file(ent.path());
            } else {
                out.partials.push(name);
            }
            continue;
        }
        out.entries.insert(name, state_of(&md).map_or(LocalEntry::Unsupported, LocalEntry::Item));
    }
    Ok(Some(out))
}

/// How much longer until nothing has been added to or removed from `dir` and the folders in it
/// for `settle`; None once that is so.
pub fn unsettled(dir: &Path, settle: Duration) -> Option<Duration> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let age = std::fs::symlink_metadata(&d).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).unwrap_or_default();
        if age < settle {
            return Some(settle - age);
        }
        let inside = std::fs::read_dir(&d).into_iter().flatten().flatten();
        stack.extend(inside.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
    }
    None
}

pub fn hash_file(path: &Path) -> std::io::Result<u64> {
    hash_file_until(path, &AtomicBool::new(false))
}

/// Fails once `stop` is set.
pub fn hash_file_until(path: &Path, stop: &AtomicBool) -> std::io::Result<u64> {
    let mut f = std::fs::File::open(path)?;
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.digest());
        }
        h.update(&buf[..n]);
    }
}

pub fn set_mtime(path: &Path, unix_secs: i64) -> std::io::Result<()> {
    let t = if unix_secs >= 0 {
        SystemTime::UNIX_EPOCH + Duration::from_secs(unix_secs as u64)
    } else {
        SystemTime::UNIX_EPOCH - Duration::from_secs(unix_secs.unsigned_abs())
    };
    std::fs::File::options().write(true).open(path)?.set_modified(t)
}

/// `name (conflicted copy 2026-11-19 183012).ext`, beside `path`.
pub fn conflicted_copy_path(path: &Path, stamp: &str) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], Some(&name[i + 1..])),
        _ => (name.as_str(), None),
    };
    let new = match ext {
        Some(e) => format!("{stem} (conflicted copy {stamp}).{e}"),
        None => format!("{stem} (conflicted copy {stamp})"),
    };
    path.with_file_name(new)
}

/// Runs blocking filesystem work off the main loop.
pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    gio::spawn_blocking(f).await.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_classifies() {
        let d = std::env::temp_dir().join(format!("ripples-local-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("f.txt"), b"hello").unwrap();
        std::fs::write(d.join(format!("{TEMP_FILE_PREFIX}abc")), b"x").unwrap();
        std::os::unix::fs::symlink("f.txt", d.join("link")).unwrap();
        let s = scan_dir(&d).unwrap().unwrap();
        assert_eq!(s.entries.len(), 3);
        assert!(matches!(&s.entries["f.txt"], LocalEntry::Item(l) if !l.is_dir && l.size == 5));
        assert!(matches!(&s.entries["sub"], LocalEntry::Item(l) if l.is_dir));
        assert_eq!(s.entries["link"], LocalEntry::Unsupported);
        assert_eq!(s.partials, [format!("{TEMP_FILE_PREFIX}abc")]);
        assert!(scan_dir(&d.join("missing")).unwrap().is_none());
        assert!(scan_dir(&d.join("f.txt")).unwrap().is_none());
        set_mtime(&d.join("f.txt"), 1_700_000_000).unwrap();
        assert!(matches!(stat(&d.join("f.txt")).unwrap(), Some(LocalEntry::Item(l)) if l.mtime_ns == 1_700_000_000_000_000_000));
        assert_eq!(hash_file(&d.join("f.txt")).unwrap(), xxhash_rust::xxh3::xxh3_64(b"hello"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn conflict_names() {
        let p = Path::new("/a/report.final.pdf");
        assert_eq!(conflicted_copy_path(p, "2026-11-19 183012"), Path::new("/a/report.final (conflicted copy 2026-11-19 183012).pdf"));
        assert_eq!(conflicted_copy_path(Path::new("/a/Makefile"), "S"), Path::new("/a/Makefile (conflicted copy S)"));
        assert_eq!(conflicted_copy_path(Path::new("/a/.bashrc"), "S"), Path::new("/a/.bashrc (conflicted copy S)"));
    }
}
