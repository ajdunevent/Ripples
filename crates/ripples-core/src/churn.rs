//! Limits on uploading files that change all the time, such as databases and logs.

use std::borrow::Cow;

pub const KNOWN_INTERVAL: i64 = 3600;
pub const BUSY_INTERVAL: i64 = 900;
/// Uploads within `WINDOW` that make any other file count as busy.
pub const BUSY_UPLOADS: i64 = 6;
/// A file this long without an upload starts over.
pub const WINDOW: i64 = 3600;

const DB_ENDINGS: &[&str] = &[".db", ".sqlite", ".sqlite3"];
const DB_COMPANIONS: &[&str] = &["-wal", "-shm", "-journal"];

/// Recent uploads of one file, or of a database with its companion files. Times are Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Churn {
    pub first: i64,
    pub last: i64,
    pub count: i64,
    pub busy: bool,
}

fn database(path: &str) -> Option<&str> {
    let lower = path.to_ascii_lowercase();
    let main = DB_COMPANIONS.iter().find_map(|c| lower.strip_suffix(c)).unwrap_or(&lower).len();
    DB_ENDINGS.iter().any(|e| lower[..main].ends_with(e)).then(|| &path[..main])
}

/// Whether `path` is a file SQLite creates and deletes beside its database.
pub fn is_companion(path: &str) -> bool {
    database(path).is_some_and(|m| m.len() < path.len())
}

/// What `path` is counted under. A database and its companions belong together: their copies only
/// make sense if uploaded in the same round.
pub fn key(path: &str) -> Cow<'_, str> {
    Cow::Borrowed(database(path).unwrap_or(path))
}

fn is_known(path: &str) -> bool {
    database(path).is_some() || path.to_ascii_lowercase().ends_with(".log")
}

/// The time before which `path` isn't uploaded again.
pub fn not_before(path: &str, c: &Churn) -> Option<i64> {
    if is_known(path) {
        Some(c.last + KNOWN_INTERVAL)
    } else {
        c.busy.then_some(c.last + BUSY_INTERVAL)
    }
}

/// `was` after another upload at `now`.
pub fn uploaded(was: Option<Churn>, now: i64) -> Churn {
    match was.filter(|c| (0..WINDOW).contains(&(now - c.last))) {
        None => Churn { first: now, last: now, count: 1, busy: false },
        Some(c) if now - c.first >= WINDOW => Churn { first: now, last: now, count: 1, busy: c.busy },
        Some(c) => Churn { last: now, count: c.count + 1, busy: c.busy || c.count + 1 >= BUSY_UPLOADS, ..c },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_share_a_key() {
        for p in ["a/x.sqlite3", "a/x.sqlite3-wal", "a/x.sqlite3-shm", "a/x.sqlite3-journal"] {
            assert_eq!(key(p), "a/x.sqlite3");
        }
        assert_eq!(key("a/Data.DB-wal"), "a/Data.DB");
        assert_eq!(key("notes-journal"), "notes-journal");
        assert!(is_companion("x.db-wal") && !is_companion("x.db") && !is_companion("my-journal"));
    }

    #[test]
    fn known_files_wait_an_hour() {
        let c = uploaded(None, 1000);
        assert_eq!(not_before("a.log", &c), Some(4600));
        assert_eq!(not_before("x.db-wal", &c), Some(4600));
        assert_eq!(not_before("letter.odt", &c), None);
    }

    #[test]
    fn six_uploads_make_a_file_busy_until_a_quiet_hour() {
        let mut c = None;
        for i in 0..5 {
            c = Some(uploaded(c, i * 60));
        }
        assert_eq!(not_before("f", &c.unwrap()), None);
        let mut c = uploaded(c, 300);
        assert_eq!(not_before("f", &c), Some(300 + BUSY_INTERVAL));
        for i in 1..10 {
            c = uploaded(Some(c), 300 + i * BUSY_INTERVAL);
            assert!(c.busy);
        }
        assert!(!uploaded(Some(c), c.last + WINDOW).busy);
    }
}
