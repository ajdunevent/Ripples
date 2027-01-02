use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::churn::{self, Churn};
use crate::model::{LocalState, RemoteState, Row};

const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS items (
    path TEXT PRIMARY KEY,
    parent TEXT NOT NULL,
    is_dir INTEGER NOT NULL,
    l_size INTEGER NOT NULL,
    l_mtime_ns INTEGER NOT NULL,
    l_inode INTEGER NOT NULL,
    r_etag TEXT,
    r_fileid TEXT,
    r_size INTEGER NOT NULL,
    r_mtime INTEGER,
    r_perms TEXT,
    hash INTEGER
);
CREATE INDEX IF NOT EXISTS items_parent ON items(parent);
CREATE INDEX IF NOT EXISTS items_inode ON items(l_inode);
CREATE INDEX IF NOT EXISTS items_fileid ON items(r_fileid) WHERE r_fileid IS NOT NULL;
CREATE TABLE IF NOT EXISTS uploads (
    path TEXT PRIMARY KEY,
    transfer_id TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS conflicts (
    path TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    detected_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS skipped (
    path TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    detail TEXT NOT NULL,
    local_side INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS no_sync (
    path TEXT NOT NULL,
    local_side INTEGER NOT NULL,
    names TEXT NOT NULL,
    PRIMARY KEY (path, local_side)
);
CREATE TABLE IF NOT EXISTS churn (
    path TEXT PRIMARY KEY,
    first INTEGER NOT NULL,
    last INTEGER NOT NULL,
    count INTEGER NOT NULL,
    busy INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS disks (path TEXT PRIMARY KEY);
";

/// In the `local_side` column of `no_sync`.
const SHARED: i64 = 2;

const COLS: &str = "path, is_dir, l_size, l_mtime_ns, l_inode, r_etag, r_fileid, r_size, r_mtime, r_perms, hash";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadInfo {
    pub transfer_id: String,
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    BothChanged,
    BothNew,
    TypeMismatch,
    /// Edited locally, but the server copy is read-only; only keep-remote and keep-both apply.
    ReadOnly,
    /// Changed on the server, but the local file is read-only.
    LocalReadOnly,
}

impl ConflictKind {
    fn as_str(self) -> &'static str {
        match self {
            ConflictKind::BothChanged => "both-changed",
            ConflictKind::BothNew => "both-new",
            ConflictKind::TypeMismatch => "type-mismatch",
            ConflictKind::ReadOnly => "read-only",
            ConflictKind::LocalReadOnly => "local-read-only",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "both-new" => ConflictKind::BothNew,
            "type-mismatch" => ConflictKind::TypeMismatch,
            "read-only" => ConflictKind::ReadOnly,
            "local-read-only" => ConflictKind::LocalReadOnly,
            _ => ConflictKind::BothChanged,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    /// The server would refuse the name.
    Name,
    TooLarge,
    /// Exists only on the side a one-way connection doesn't copy from.
    OneWay,
    Permission,
}

impl SkipKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipKind::Name => "name",
            SkipKind::TooLarge => "too-large",
            SkipKind::OneWay => "one-way",
            SkipKind::Permission => "permission",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "name" => SkipKind::Name,
            "too-large" => SkipKind::TooLarge,
            "one-way" => SkipKind::OneWay,
            _ => SkipKind::Permission,
        }
    }
}

/// A path left out of sync. `local_side` tells which side's listing confirms it still applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub path: String,
    pub kind: SkipKind,
    pub detail: String,
    pub local_side: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: String,
    pub kind: ConflictKind,
    pub detected_at: i64,
}

#[derive(Debug)]
pub enum JournalError {
    Sqlite(rusqlite::Error),
    NewerSchema(i64),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JournalError::Sqlite(e) => write!(f, "journal: {e}"),
            JournalError::NewerSchema(v) => write!(f, "journal schema {v} is newer than this build supports ({SCHEMA_VERSION})"),
        }
    }
}

impl std::error::Error for JournalError {}

impl From<rusqlite::Error> for JournalError {
    fn from(e: rusqlite::Error) -> Self {
        JournalError::Sqlite(e)
    }
}

pub type Result<T> = std::result::Result<T, JournalError>;

/// Upper bound for a range scan over `prefix/...`; '0' is the byte after '/'.
fn subtree_end(prefix: &str) -> String {
    format!("{prefix}0")
}

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let is_dir: bool = r.get(1)?;
    Ok(Row {
        path: r.get(0)?,
        local: LocalState { is_dir, size: r.get::<_, i64>(2)? as u64, mtime_ns: r.get(3)?, inode: r.get::<_, i64>(4)? as u64 },
        remote: RemoteState {
            is_dir,
            etag: r.get(5)?,
            fileid: r.get(6)?,
            size: r.get::<_, i64>(7)? as u64,
            mtime: r.get(8)?,
            permissions: r.get(9)?,
        },
        hash: r.get::<_, Option<i64>>(10)?.map(|h| h as u64),
    })
}

pub struct Journal {
    db: Connection,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> Result<Self> {
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-512;")?;
        db.execute_batch(SCHEMA)?;
        let v: Option<String> = db.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0)).optional()?;
        match v.and_then(|v| v.parse::<i64>().ok()) {
            Some(v) if v > SCHEMA_VERSION => return Err(JournalError::NewerSchema(v)),
            Some(_) => {}
            None => {
                db.execute("INSERT INTO meta(key, value) VALUES ('schema_version', ?1)", params![SCHEMA_VERSION.to_string()])?;
            }
        }
        Ok(Self { db })
    }

    pub fn transaction<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.db.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn get(&self, path: &str) -> Result<Option<Row>> {
        let mut st = self.db.prepare_cached(&format!("SELECT {COLS} FROM items WHERE path = ?1"))?;
        Ok(st.query_row(params![path], row_from).optional()?)
    }

    pub fn children(&self, parent: &str) -> Result<Vec<Row>> {
        let mut st = self.db.prepare_cached(&format!("SELECT {COLS} FROM items WHERE parent = ?1 AND path != '' ORDER BY path"))?;
        let rows = st.query_map(params![parent], row_from)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// `path` and everything under it; the root ("") yields every row.
    pub fn subtree(&self, path: &str) -> Result<Vec<Row>> {
        if path.is_empty() {
            let mut st = self.db.prepare_cached(&format!("SELECT {COLS} FROM items ORDER BY path"))?;
            return Ok(st.query_map([], row_from)?.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {COLS} FROM items WHERE path = ?1 OR (path > ?2 AND path < ?3) ORDER BY path"
        ))?;
        let rows = st
            .query_map(params![path, format!("{path}/"), subtree_end(path)], row_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn file_count(&self, path: &str) -> Result<u64> {
        let n: i64 = if path.is_empty() {
            self.db.query_row("SELECT COUNT(*) FROM items WHERE is_dir = 0", [], |r| r.get(0))?
        } else {
            self.db.query_row(
                "SELECT COUNT(*) FROM items WHERE is_dir = 0 AND (path = ?1 OR (path > ?2 AND path < ?3))",
                params![path, format!("{path}/"), subtree_end(path)],
                |r| r.get(0),
            )?
        };
        Ok(n as u64)
    }

    pub fn by_inode(&self, inode: u64) -> Result<Vec<Row>> {
        let mut st = self.db.prepare_cached(&format!("SELECT {COLS} FROM items WHERE l_inode = ?1"))?;
        let rows = st.query_map(params![inode as i64], row_from)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn by_fileid(&self, fileid: &str) -> Result<Option<Row>> {
        let mut st = self.db.prepare_cached(&format!("SELECT {COLS} FROM items WHERE r_fileid = ?1"))?;
        Ok(st.query_row(params![fileid], row_from).optional()?)
    }

    pub fn upsert(&self, row: &Row) -> Result<()> {
        let mut st = self.db.prepare_cached(
            "INSERT INTO items (path, parent, is_dir, l_size, l_mtime_ns, l_inode, r_etag, r_fileid, r_size, r_mtime, r_perms, hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(path) DO UPDATE SET parent=excluded.parent, is_dir=excluded.is_dir, l_size=excluded.l_size,
                l_mtime_ns=excluded.l_mtime_ns, l_inode=excluded.l_inode, r_etag=excluded.r_etag, r_fileid=excluded.r_fileid,
                r_size=excluded.r_size, r_mtime=excluded.r_mtime, r_perms=excluded.r_perms, hash=excluded.hash",
        )?;
        let parent = if row.path.is_empty() { "" } else { crate::dav::path::parent(&row.path) };
        st.execute(params![
            row.path,
            parent,
            row.local.is_dir,
            row.local.size as i64,
            row.local.mtime_ns,
            row.local.inode as i64,
            row.remote.etag,
            row.remote.fileid,
            row.remote.size as i64,
            row.remote.mtime,
            row.remote.permissions,
            row.hash.map(|h| h as i64),
        ])?;
        Ok(())
    }

    pub fn set_dir_etag(&self, path: &str, etag: Option<&str>) -> Result<()> {
        self.db.prepare_cached("UPDATE items SET r_etag = ?2 WHERE path = ?1")?.execute(params![path, etag])?;
        Ok(())
    }

    /// Clears the stored ETags of `dir` and its ancestors so the next round lists down to it.
    pub fn invalidate_dir(&self, dir: &str) -> Result<()> {
        let mut p = dir;
        loop {
            self.set_dir_etag(p, None)?;
            if p.is_empty() {
                return Ok(());
            }
            p = crate::dav::path::parent(p);
        }
    }

    pub fn delete_subtree(&self, path: &str) -> Result<()> {
        if path.is_empty() {
            self.db.execute_batch("DELETE FROM items; DELETE FROM uploads; DELETE FROM conflicts; DELETE FROM no_sync; DELETE FROM churn;")?;
            return Ok(());
        }
        let lo = format!("{path}/");
        let hi = subtree_end(path);
        for t in ["items", "uploads", "conflicts", "no_sync"] {
            self.db
                .prepare_cached(&format!("DELETE FROM {t} WHERE path = ?1 OR (path > ?2 AND path < ?3)"))?
                .execute(params![path, lo, hi])?;
        }
        Ok(())
    }

    /// Moves `from` and its descendants to `to`. Existing rows at the destination are replaced.
    pub fn rename_subtree(&self, from: &str, to: &str) -> Result<()> {
        self.transaction(|j| {
            j.delete_subtree(to)?;
            let lo = format!("{from}/");
            let hi = subtree_end(from);
            let n = from.len() as i64;
            for t in ["items", "uploads", "conflicts", "no_sync"] {
                j.db.prepare_cached(&format!(
                    "UPDATE {t} SET path = ?4 || substr(path, ?5 + 1) WHERE path = ?1 OR (path > ?2 AND path < ?3)"
                ))?
                .execute(params![from, lo, hi, to, n])?;
            }
            let moved: Vec<String> = j.subtree(to)?.into_iter().map(|r| r.path).collect();
            let mut st = j.db.prepare_cached("UPDATE items SET parent = ?2 WHERE path = ?1")?;
            for p in &moved {
                st.execute(params![p, crate::dav::path::parent(p)])?;
            }
            Ok(())
        })
    }

    /// Recent uploads counted under `key` (see `churn::key`).
    pub fn churn(&self, key: &str) -> Result<Option<Churn>> {
        Ok(self.db
            .prepare_cached("SELECT first, last, count, busy FROM churn WHERE path = ?1")?
            .query_row(params![key], |r| Ok(Churn { first: r.get(0)?, last: r.get(1)?, count: r.get(2)?, busy: r.get(3)? }))
            .optional()?)
    }

    pub fn record_upload(&self, key: &str, now: i64) -> Result<()> {
        let c = churn::uploaded(self.churn(key)?, now);
        self.db
            .prepare_cached("INSERT OR REPLACE INTO churn (path, first, last, count, busy) VALUES (?1, ?2, ?3, ?4, ?5)")?
            .execute(params![key, c.first, c.last, c.count, c.busy])?;
        Ok(())
    }

    /// Files without a hash, in path order after `after`.
    pub fn unhashed(&self, after: &str, limit: u32) -> Result<Vec<(String, LocalState)>> {
        let mut st = self.db.prepare_cached(&format!("SELECT {COLS} FROM items WHERE hash IS NULL AND is_dir = 0 AND path > ?1 ORDER BY path LIMIT ?2"))?;
        let rows = st.query_map(params![after, limit], row_from)?.map(|r| r.map(|r| (r.path, r.local))).collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Records the hash of a file last synced as `local`.
    pub fn set_hash(&self, path: &str, local: &LocalState, hash: u64) -> Result<()> {
        self.db
            .prepare_cached("UPDATE items SET hash = ?4 WHERE path = ?1 AND l_size = ?2 AND l_mtime_ns = ?3")?
            .execute(params![path, local.size as i64, local.mtime_ns, hash as i64])?;
        Ok(())
    }

    /// Folders last seen as separate disks.
    pub fn disks(&self) -> Result<Vec<String>> {
        let mut st = self.db.prepare_cached("SELECT path FROM disks")?;
        let rows = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_disk(&self, path: &str, is_disk: bool) -> Result<()> {
        let sql = if is_disk { "INSERT OR IGNORE INTO disks (path) VALUES (?1)" } else { "DELETE FROM disks WHERE path = ?1" };
        self.db.prepare_cached(sql)?.execute(params![path])?;
        Ok(())
    }

    pub fn prune_churn(&self, now: i64) -> Result<()> {
        self.db.prepare_cached("DELETE FROM churn WHERE last <= ?1 OR last > ?2")?.execute(params![now - churn::WINDOW, now])?;
        Ok(())
    }

    pub fn upload(&self, path: &str) -> Result<Option<UploadInfo>> {
        let mut st = self.db.prepare_cached("SELECT transfer_id, size, mtime_ns FROM uploads WHERE path = ?1")?;
        Ok(st
            .query_row(params![path], |r| Ok(UploadInfo { transfer_id: r.get(0)?, size: r.get::<_, i64>(1)? as u64, mtime_ns: r.get(2)? }))
            .optional()?)
    }

    pub fn set_upload(&self, path: &str, info: &UploadInfo) -> Result<()> {
        self.db
            .prepare_cached("INSERT OR REPLACE INTO uploads (path, transfer_id, size, mtime_ns) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![path, info.transfer_id, info.size as i64, info.mtime_ns])?;
        Ok(())
    }

    pub fn clear_upload(&self, path: &str) -> Result<()> {
        self.db.prepare_cached("DELETE FROM uploads WHERE path = ?1")?.execute(params![path])?;
        Ok(())
    }

    pub fn conflicts(&self) -> Result<Vec<Conflict>> {
        let mut st = self.db.prepare_cached("SELECT path, kind, detected_at FROM conflicts ORDER BY path")?;
        let rows = st
            .query_map([], |r| Ok(Conflict { path: r.get(0)?, kind: ConflictKind::parse(&r.get::<_, String>(1)?), detected_at: r.get(2)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn conflict(&self, path: &str) -> Result<Option<Conflict>> {
        let mut st = self.db.prepare_cached("SELECT path, kind, detected_at FROM conflicts WHERE path = ?1")?;
        Ok(st
            .query_row(params![path], |r| Ok(Conflict { path: r.get(0)?, kind: ConflictKind::parse(&r.get::<_, String>(1)?), detected_at: r.get(2)? }))
            .optional()?)
    }

    pub fn add_conflict(&self, path: &str, kind: ConflictKind, now: i64) -> Result<()> {
        self.db
            .prepare_cached("INSERT INTO conflicts (path, kind, detected_at) VALUES (?1, ?2, ?3) ON CONFLICT(path) DO UPDATE SET kind = excluded.kind")?
            .execute(params![path, kind.as_str(), now])?;
        Ok(())
    }

    pub fn remove_conflict(&self, path: &str) -> Result<()> {
        self.db.prepare_cached("DELETE FROM conflicts WHERE path = ?1")?.execute(params![path])?;
        Ok(())
    }

    pub fn skipped(&self) -> Result<Vec<Skip>> {
        let mut st = self.db.prepare_cached("SELECT path, kind, detail, local_side FROM skipped ORDER BY path")?;
        let rows = st
            .query_map([], |r| {
                Ok(Skip { path: r.get(0)?, kind: SkipKind::parse(&r.get::<_, String>(1)?), detail: r.get(2)?, local_side: r.get(3)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_skip(&self, s: &Skip) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO skipped (path, kind, detail, local_side) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(path) DO UPDATE SET kind = excluded.kind, detail = excluded.detail, local_side = excluded.local_side",
            )?
            .execute(params![s.path, s.kind.as_str(), s.detail, s.local_side])?;
        Ok(())
    }

    /// Names listed by the `.no-sync` in `dir` on one side, as last read.
    pub fn no_sync(&self, dir: &str, local_side: bool) -> Result<std::collections::HashSet<String>> {
        self.names(dir, local_side as i64)
    }

    /// Names both sides of `dir` shared when last compared.
    pub fn shared_names(&self, dir: &str) -> Result<std::collections::HashSet<String>> {
        self.names(dir, SHARED)
    }

    fn names(&self, dir: &str, side: i64) -> Result<std::collections::HashSet<String>> {
        let names: Option<String> = self
            .db
            .prepare_cached("SELECT names FROM no_sync WHERE path = ?1 AND local_side = ?2")?
            .query_row(params![dir, side], |r| r.get(0))
            .optional()?;
        Ok(names.map(|n| n.split('\n').map(str::to_string).collect()).unwrap_or_default())
    }

    /// Every stored `.no-sync` name set for one side, by folder.
    pub fn all_no_sync(&self, local_side: bool) -> Result<std::collections::HashMap<String, std::collections::HashSet<String>>> {
        let mut st = self.db.prepare_cached("SELECT path, names FROM no_sync WHERE local_side = ?1")?;
        let rows = st.query_map(params![local_side], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = std::collections::HashMap::new();
        for r in rows {
            let (p, n) = r?;
            out.insert(p, n.split('\n').map(str::to_string).collect());
        }
        Ok(out)
    }

    pub fn set_no_sync(&self, dir: &str, local_side: bool, names: &std::collections::HashSet<String>) -> Result<()> {
        self.set_names(dir, local_side as i64, names)
    }

    pub fn set_shared_names(&self, dir: &str, names: &std::collections::HashSet<String>) -> Result<()> {
        self.set_names(dir, SHARED, names)
    }

    fn set_names(&self, dir: &str, side: i64, names: &std::collections::HashSet<String>) -> Result<()> {
        if names.is_empty() {
            self.db.prepare_cached("DELETE FROM no_sync WHERE path = ?1 AND local_side = ?2")?.execute(params![dir, side])?;
        } else {
            let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
            sorted.sort_unstable();
            self.db
                .prepare_cached(
                    "INSERT INTO no_sync (path, local_side, names) VALUES (?1, ?2, ?3)
                     ON CONFLICT(path, local_side) DO UPDATE SET names = excluded.names",
                )?
                .execute(params![dir, side, sorted.join("\n")])?;
        }
        Ok(())
    }

    pub fn remove_skip(&self, path: &str) -> Result<()> {
        self.db.prepare_cached("DELETE FROM skipped WHERE path = ?1")?.execute(params![path])?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportStats {
    pub rows: u64,
    /// Rows whose local file no longer matches the 0.1 record; the next round treats them as changed.
    pub stale: u64,
    pub conflicts: u64,
}

/// Copies one connection's synced rows from a 0.1.x `journal.sqlite3` into `into`.
/// Directory ETags aren't carried over, so the first round lists every directory once.
pub fn import_v1(old: &Path, connection_id: &str, local_root: &Path, into: &Journal) -> Result<ImportStats> {
    let src = Connection::open_with_flags(old, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut st = src.prepare(
        "SELECT relative_path, is_directory, last_synced_mtime, last_synced_size, last_synced_etag, last_synced_inode, last_synced_fileid, status
         FROM sync_items WHERE connection_id = ?1 AND last_synced_mtime IS NOT NULL AND status IN ('synced', 'pending_verification', 'conflict')",
    )?;
    let rows = st
        .query_map(params![connection_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stats = ImportStats::default();
    into.transaction(|j| {
        for (path, is_dir, mtime, size, etag, inode, fileid, status) in rows {
            let path = path.trim_matches('/').to_string();
            if path.is_empty() {
                continue;
            }
            let size = size.unwrap_or(0).max(0) as u64;
            let recorded = LocalState { is_dir, size: if is_dir { 0 } else { size }, mtime_ns: mtime * 1_000_000_000, inode: inode.unwrap_or(0) as u64 };
            let current = match crate::local::stat(&local_root.join(&path)) {
                Ok(Some(crate::local::LocalEntry::Item(l))) => Some(l),
                _ => None,
            };
            let local = match current {
                Some(c) if c.is_dir == is_dir
                    && (is_dir || (c.size == size && c.mtime_ns.div_euclid(1_000_000_000) == mtime && inode.is_none_or(|i| i as u64 == c.inode))) => c,
                _ => {
                    stats.stale += 1;
                    recorded
                }
            };
            let remote = RemoteState {
                is_dir,
                etag: if is_dir { None } else { etag.as_deref().and_then(crate::dav::normalize_etag) },
                fileid,
                size: if is_dir { 0 } else { size },
                mtime: None,
                permissions: None,
            };
            j.upsert(&Row { path: path.clone(), local, remote, hash: None })?;
            if status == "conflict" {
                j.add_conflict(&path, ConflictKind::BothChanged, 0)?;
                stats.conflicts += 1;
            }
            stats.rows += 1;
        }
        Ok(())
    })?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, is_dir: bool, inode: u64, etag: &str) -> Row {
        Row {
            path: path.into(),
            local: LocalState { is_dir, size: 1, mtime_ns: 2, inode },
            remote: RemoteState { is_dir, etag: Some(etag.into()), fileid: Some(format!("id-{inode}")), size: 1, mtime: Some(3), permissions: None },
            hash: None,
        }
    }

    fn paths(v: Vec<Row>) -> Vec<String> {
        v.into_iter().map(|r| r.path).collect()
    }

    #[test]
    fn subtrees_and_children() {
        let j = Journal::open_in_memory().unwrap();
        for (p, d, i) in [("", true, 1), ("a", true, 2), ("a/b", false, 3), ("a/c", true, 4), ("a/c/d", false, 5), ("a b", false, 6), ("a.txt", false, 7), ("ab", false, 8)] {
            j.upsert(&row(p, d, i, "e")).unwrap();
        }
        assert_eq!(paths(j.children("").unwrap()), ["a", "a b", "a.txt", "ab"]);
        assert_eq!(paths(j.children("a").unwrap()).len(), 2);
        assert_eq!(paths(j.subtree("a").unwrap()), ["a", "a/b", "a/c", "a/c/d"]);
        assert_eq!(j.file_count("a").unwrap(), 2);
        assert_eq!(j.file_count("").unwrap(), 5);
        assert_eq!(j.subtree("").unwrap().len(), 8);
        assert_eq!(j.by_inode(5).unwrap()[0].path, "a/c/d");
        assert_eq!(j.by_fileid("id-3").unwrap().unwrap().path, "a/b");
    }

    #[test]
    fn rename_moves_subtree_and_parents() {
        let j = Journal::open_in_memory().unwrap();
        for (p, d, i) in [("a", true, 2), ("a/b", false, 3), ("a/c", true, 4), ("a/c/d", false, 5), ("ab", false, 8), ("x", true, 9), ("x/old", false, 10)] {
            j.upsert(&row(p, d, i, "e")).unwrap();
        }
        j.set_upload("a/c/d", &UploadInfo { transfer_id: "t".into(), size: 1, mtime_ns: 2 }).unwrap();
        j.add_conflict("a/b", ConflictKind::BothChanged, 1).unwrap();
        j.rename_subtree("a", "x/y").unwrap();
        assert_eq!(paths(j.subtree("x").unwrap()), ["x", "x/old", "x/y", "x/y/b", "x/y/c", "x/y/c/d"]);
        assert_eq!(paths(j.children("x/y/c").unwrap()), ["x/y/c/d"]);
        assert_eq!(paths(j.children("x/y").unwrap()).len(), 2);
        assert_eq!(paths(j.children("x").unwrap()).len(), 2);
        assert!(j.get("ab").unwrap().is_some());
        assert!(j.get("a").unwrap().is_none());
        assert_eq!(j.upload("x/y/c/d").unwrap().unwrap().transfer_id, "t");
        assert_eq!(j.conflicts().unwrap()[0].path, "x/y/b");

        j.rename_subtree("x/y/c/d", "top").unwrap();
        assert_eq!(paths(j.children("").unwrap()), ["ab", "top", "x"]);
    }

    #[test]
    fn delete_and_dir_etag() {
        let j = Journal::open_in_memory().unwrap();
        for (p, d, i) in [("a", true, 2), ("a/b", false, 3), ("ab", false, 8)] {
            j.upsert(&row(p, d, i, "e")).unwrap();
        }
        j.set_dir_etag("a", Some("new")).unwrap();
        assert_eq!(j.get("a").unwrap().unwrap().remote.etag.as_deref(), Some("new"));
        j.upsert(&row("", true, 1, "root")).unwrap();
        j.invalidate_dir("a").unwrap();
        assert_eq!(j.get("a").unwrap().unwrap().remote.etag, None);
        assert_eq!(j.get("").unwrap().unwrap().remote.etag, None);
        j.delete_subtree("a").unwrap();
        assert_eq!(paths(j.subtree("").unwrap()), ["", "ab"]);
    }

    #[test]
    fn imports_v1_rows() {
        let dir = std::env::temp_dir().join(format!("ripples-import-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("root/sub")).unwrap();
        std::fs::write(dir.join("root/sub/same.txt"), "12345").unwrap();
        std::fs::write(dir.join("root/edited.txt"), "abc").unwrap();
        let md = std::fs::metadata(dir.join("root/sub/same.txt")).unwrap();
        use std::os::unix::fs::MetadataExt;
        let old = dir.join("journal.sqlite3");
        let c = Connection::open(&old).unwrap();
        c.execute_batch(
            "CREATE TABLE sync_items (id INTEGER PRIMARY KEY, connection_id TEXT, relative_path TEXT, is_directory INTEGER,
             local_mtime INTEGER, local_size INTEGER, remote_etag TEXT, last_synced_mtime INTEGER, last_synced_size INTEGER,
             last_synced_etag TEXT, last_synced_inode INTEGER, last_synced_fileid TEXT, permission_error INTEGER, permission_error_message TEXT,
             status TEXT, updated_at INTEGER);",
        )
        .unwrap();
        let ins = "INSERT INTO sync_items (connection_id, relative_path, is_directory, last_synced_mtime, last_synced_size, last_synced_etag, last_synced_inode, last_synced_fileid, status, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,0)";
        c.execute(ins, params!["c1", "sub", true, 1, 0, "dE", Option::<i64>::None, "5", "synced"]).unwrap();
        c.execute(ins, params!["c1", "sub/same.txt", false, md.mtime(), 5, "e1", md.ino() as i64, "6", "synced"]).unwrap();
        c.execute(ins, params!["c1", "edited.txt", false, 1_600_000_000, 2, "e2", 1, "7", "conflict"]).unwrap();
        c.execute(ins, params!["c1", "never.txt", false, Option::<i64>::None, 2, "e3", 1, "8", "pending"]).unwrap();
        c.execute(ins, params!["c2", "other.txt", false, 1, 2, "e4", 1, "9", "synced"]).unwrap();
        drop(c);

        let j = Journal::open_in_memory().unwrap();
        let s = import_v1(&old, "c1", &dir.join("root"), &j).unwrap();
        assert_eq!(s, ImportStats { rows: 3, stale: 1, conflicts: 1 });
        let same = j.get("sub/same.txt").unwrap().unwrap();
        assert_eq!(same.local.mtime_ns, md.mtime() * 1_000_000_000 + md.mtime_nsec());
        assert_eq!(same.remote.etag.as_deref(), Some("e1"));
        assert_eq!(same.remote.fileid.as_deref(), Some("6"));
        assert_eq!(j.get("sub").unwrap().unwrap().remote.etag, None);
        assert_eq!(j.get("edited.txt").unwrap().unwrap().local.mtime_ns, 1_600_000_000_000_000_000);
        assert!(j.get("never.txt").unwrap().is_none());
        assert_eq!(j.conflicts().unwrap()[0].path, "edited.txt");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn schema_version_guard() {
        let dir = std::env::temp_dir().join(format!("ripples-journal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("j.sqlite");
        drop(Journal::open(&p).unwrap());
        let c = Connection::open(&p).unwrap();
        c.execute("UPDATE meta SET value = '99' WHERE key = 'schema_version'", []).unwrap();
        drop(c);
        assert!(matches!(Journal::open(&p), Err(JournalError::NewerSchema(99))));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
