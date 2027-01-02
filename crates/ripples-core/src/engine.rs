use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::stream::{self, FuturesUnordered, StreamExt};
use gio::prelude::*;

use crate::access;
use crate::activity;
use crate::account::NamePolicy;
use crate::dav::{self, pace::MAX as MAX_REQUESTS, path, DavClient, DavError, Mkcol, Precondition, RangeHash, RemoteEntry};
use crate::exclude::{self, Rules, NO_SYNC_FILENAME, TEMP_FILE_PREFIX};
use crate::shared::{self, LocalList};
use crate::journal::{ConflictKind, Journal, JournalError, Skip, SkipKind, UploadInfo};
use crate::local::{self, LocalEntry};
use crate::model::{Direction, LocalState, RemoteState, Row};
use crate::mounts::{self, Away};
use crate::reconcile::{self, Decision, Move, Planned};

pub struct ConnectionSpec {
    pub local_root: PathBuf,
    /// Relative to the account's files root; "" for the whole account.
    pub remote_root: String,
    pub direction: Direction,
    pub rules: Rules,
    pub names: NamePolicy,
    pub trash_local_deletes: bool,
    /// Folder in `local_root` whose contents Flatpak hides.
    pub no_access: Option<String>,
}

type CountHandler = Rc<dyn Fn(u64, u64, u64)>;
type ProgressHandler = Rc<dyn Fn(&TransferProgress)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    pub path: String,
    pub upload: bool,
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct Tuning {
    /// A file must sit unchanged this long before it is uploaded.
    pub upload_quiet: Duration,
    /// A synced path must stay missing this long before the deletion is propagated.
    pub delete_settle: Duration,
    pub mass_delete_threshold: u64,
    pub parallel_transfers: usize,
    pub chunked_upload_threshold: u64,
    pub chunk_size: u64,
    /// Files larger than this aren't transferred; 0 means no limit.
    pub max_file_size: u64,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            upload_quiet: Duration::from_secs(5),
            delete_settle: Duration::from_secs(30),
            mass_delete_threshold: 100,
            parallel_transfers: 3,
            chunked_upload_threshold: 10 * 1024 * 1024,
            chunk_size: 10 * 1024 * 1024,
            max_file_size: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RoundOptions {
    pub full_local_scan: bool,
    /// Holds back files that change all the time.
    pub limit_busy: bool,
    /// Local directories (connection-relative) known to have changed.
    pub dirty: HashSet<String>,
    /// Held deletes at or under these paths go ahead.
    pub approve_deletes: Vec<String>,
    /// Like `approve_deletes`, but entries excluded on this device stay on the server.
    pub keep_excluded: Vec<String>,
    /// Held deletes at or under these paths are undone instead.
    pub restore_deletes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletedOn {
    Local,
    Remote,
}

/// A delete waiting for the user. `path` is the highest deleted path; `files` counts the
/// synced files under it.
#[derive(Debug, Clone)]
pub struct HeldDelete {
    pub path: String,
    pub is_dir: bool,
    pub deleted_on: DeletedOn,
    pub files: u64,
    /// Some of the excluded server entries that would be deleted along with it, and how many there are.
    pub excluded: Vec<String>,
    pub excluded_total: u64,
    /// Set when `path` may not be deleted at all.
    pub away: Option<Away>,
    pub stuck: Option<Stuck>,
}

/// Why an item deleted on the server is still here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stuck {
    /// Only the trash refused it.
    pub deletable: bool,
    pub readable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldGroupKind {
    /// `path` itself was deleted.
    Path,
    /// Everything synced inside `path` was deleted, but the folder remains.
    Contents,
    /// Some of the files directly inside `path`.
    Files,
    /// Everything synced in the connection.
    Everything,
}

/// Held deletes as presented for a decision.
#[derive(Debug, Clone)]
pub struct HeldGroup {
    pub kind: HeldGroupKind,
    pub path: String,
    pub deleted_on: DeletedOn,
    pub files: u64,
    pub members: Vec<HeldDelete>,
    pub away: Option<Away>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub uploads: u32,
    pub downloads: u32,
    pub remote_mkdirs: u32,
    pub local_mkdirs: u32,
    pub remote_deletes: u32,
    /// Synced files removed by `remote_deletes`.
    pub remote_deleted_files: u32,
    pub local_deletes: u32,
    pub local_deleted_files: u32,
    pub recorded: u32,
    pub moves: Vec<Move>,
    pub new_conflicts: Vec<String>,
    /// Conflicts that went away because the two sides came to agree or one side was deleted.
    pub resolved_conflicts: Vec<String>,
    /// Every path currently left out of sync, not only those seen this round.
    pub skipped: Vec<Skip>,
    /// Worth logging, but needs nothing from the user.
    pub notes: Vec<(String, String)>,
    pub errors: Vec<(String, String)>,
    /// Deletes held back by the mass-delete guard until approved or restored.
    pub held_deletes: Vec<HeldDelete>,
    /// Gated work is waiting; the next round is due after this long.
    pub retry_after: Option<Duration>,
    /// Paths whose work waits for a later round.
    pub deferred: Vec<String>,
    /// Local directories that need rescanning next round.
    pub dirty_again: HashSet<String>,
    /// Newly held back uploads and when they may go ahead (Unix seconds).
    pub held_back: Vec<(String, i64)>,
    /// Server file ids this round created, changed, moved, or deleted.
    pub written_fileids: Vec<String>,
    /// Every completed action with its path, in the order done.
    pub done: Vec<(Done, String)>,
    pub timing: Timing,
    /// Folders whose server-side `.no-sync` names changed, with the new names.
    pub remote_no_sync: Vec<(String, HashSet<String>)>,
}

#[derive(Debug, Clone, Default)]
pub struct Timing {
    pub scan: Duration,
    pub plan: Duration,
    pub apply: Duration,
    pub finish: Duration,
    pub folders: usize,
    pub items: usize,
    pub at_once: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    Uploaded,
    Downloaded,
    CreatedRemote,
    CreatedLocal,
    DeletedRemote { dir: bool },
    DeletedLocal { dir: bool },
}

impl Report {
    pub fn changed_anything(&self) -> bool {
        self.uploads + self.downloads + self.remote_mkdirs + self.local_mkdirs + self.remote_deletes + self.local_deletes > 0
            || !self.moves.is_empty()
    }

    fn retry_in(&mut self, d: Duration) {
        self.retry_after = Some(self.retry_after.map_or(d, |r| r.min(d)));
    }
}

#[derive(Debug)]
pub enum RoundError {
    LocalRootMissing(PathBuf),
    /// Its disk or access is missing.
    Away(String),
    RemoteRootMissing(String),
    Remote(DavError),
    Journal(JournalError),
    Local(std::io::Error),
    /// The item changed while being synced; the next round picks it up.
    Changed,
    /// The chosen resolution can't be carried out because one side is read-only.
    ReadOnly(String),
    NoTrash(String),
}

impl std::fmt::Display for RoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoundError::Away(p) => write!(f, "{} isn't available", if p.is_empty() { "the folder" } else { p }),
            RoundError::LocalRootMissing(p) => write!(f, "local folder {} is missing", p.display()),
            RoundError::RemoteRootMissing(p) => write!(f, "remote folder /{p} is missing"),
            RoundError::Remote(e) => write!(f, "{e}"),
            RoundError::Journal(e) => write!(f, "{e}"),
            RoundError::Local(e) => write!(f, "local I/O: {e}"),
            RoundError::NoTrash(e) => write!(f, "couldn't be moved to the trash: {e}"),
            RoundError::Changed => write!(f, "changed during sync"),
            RoundError::ReadOnly(p) => write!(f, "{p} is read-only, so that choice isn't available"),
        }
    }
}

impl std::error::Error for RoundError {}

impl From<DavError> for RoundError {
    fn from(e: DavError) -> Self { RoundError::Remote(e) }
}
impl From<JournalError> for RoundError {
    fn from(e: JournalError) -> Self { RoundError::Journal(e) }
}
impl From<std::io::Error> for RoundError {
    fn from(e: std::io::Error) -> Self { RoundError::Local(e) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    KeepLocal,
    KeepRemote,
    /// The local copy is renamed aside.
    KeepBoth,
    /// The remote copy is renamed aside.
    KeepBothRenameRemote,
}

impl Resolution {
    pub fn allowed_for(kind: ConflictKind) -> &'static [Resolution] {
        match kind {
            ConflictKind::ReadOnly => &[Resolution::KeepRemote, Resolution::KeepBoth],
            ConflictKind::LocalReadOnly => &[Resolution::KeepLocal, Resolution::KeepBothRenameRemote],
            _ => &[Resolution::KeepLocal, Resolution::KeepRemote, Resolution::KeepBoth, Resolution::KeepBothRenameRemote],
        }
    }
}

/// Replaces a `.no-sync` that is still as it was read.
fn write_list(p: &Path, was: &LocalList, text: &str) -> std::io::Result<()> {
    if shared::read_list(p) != *was {
        return Err(std::io::Error::other("changed during sync"));
    }
    let tmp = p.with_file_name(format!("{TEMP_FILE_PREFIX}no-sync"));
    std::fs::write(&tmp, text)?;
    let done = match std::fs::metadata(p) {
        Ok(md) => std::fs::set_permissions(&tmp, md.permissions()),
        Err(_) => Ok(()),
    };
    done.and_then(|()| std::fs::rename(&tmp, p)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Listed or scanned live.
    Live,
    /// Unchanged since the last sync; children come from the journal.
    Journal,
    Absent,
}

#[derive(Debug, Clone)]
struct Item {
    path: String,
    base: Option<Row>,
    local: Option<LocalState>,
    remote: Option<RemoteState>,
    parent_perms: Option<String>,
}

#[derive(Default)]
struct Discovery {
    examined: usize,
    remote_no_sync: Vec<(String, HashSet<String>)>,
    notes: Vec<(String, String)>,
    /// Folders to look at again after this long.
    again: Vec<(String, Duration)>,
    items: Vec<Item>,
    keeps_local: HashSet<String>,
    /// Excluded server entries in directories deleted on this device.
    excluded_remote: Vec<String>,
    /// Remote directories listed this round, with the ETag seen.
    listed: Vec<(String, Option<String>)>,
    excluded_rows: Vec<String>,
    refused: Vec<(String, String)>,
    live_local: HashSet<String>,
    live_remote: HashSet<String>,
    /// Directories whose subtree couldn't be examined.
    failed: Vec<(String, String)>,
    partials: HashMap<String, Vec<String>>,
}

const TRASH_RETRY: Duration = Duration::from_secs(3600);
/// Files up to this size count as small requests; see `Pace`.
const SMALL_FILE: u64 = 1024 * 1024;

fn by_depth(plan: Vec<Planned>) -> Vec<Vec<Planned>> {
    let mut levels: BTreeMap<usize, Vec<Planned>> = BTreeMap::new();
    for p in plan {
        levels.entry(p.path.matches('/').count()).or_default().push(p);
    }
    levels.into_values().collect()
}

struct GoneDir {
    etag: Option<String>,
    excluded: Vec<String>,
}

const EXCLUDED_SHOWN: usize = 3;

fn under_or_at(p: &str, dir: &str) -> bool {
    dir.is_empty() || p == dir || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

fn now_unix() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn partial_prefix(name: &str) -> String {
    format!("{TEMP_FILE_PREFIX}{:016x}-", xxhash_rust::xxh3::xxh3_64(name.as_bytes()))
}

fn partial_name(name: &str, etag: &str) -> String {
    format!("{}{:08x}", partial_prefix(name), xxhash_rust::xxh3::xxh3_64(etag.as_bytes()) as u32)
}

type SidesSeen = (u64, i64, Option<String>);

pub struct Engine {
    spec: RefCell<ConnectionSpec>,
    journal: Journal,
    client: Rc<DavClient>,
    tuning: Tuning,
    /// Folders whose disk or access is missing; nothing in them is synced.
    away: RefCell<BTreeMap<String, Away>>,
    /// Folders found to hold their synced files, with what was mounted there.
    checked: RefCell<HashMap<String, Option<String>>>,
    disks_seen: RefCell<BTreeMap<String, String>>,
    /// The last file `hash_next` went past, and the ones it takes next.
    unhashed: RefCell<(String, VecDeque<(String, LocalState)>)>,
    /// Files changed since an upload that `churn` limits, and when they may go again.
    held_back: RefCell<HashMap<String, i64>>,
    upload_seen: RefCell<HashMap<String, (u64, i64, Instant)>>,
    missing_seen: RefCell<HashMap<String, Instant>>,
    /// Once the guard trips, deletes stay held until decided, even when fewer remain.
    holding: std::cell::Cell<bool>,
    held: RefCell<Vec<HeldDelete>>,
    /// Server directories listed since they were deleted here.
    gone_dirs: RefCell<HashMap<String, GoneDir>>,
    progress: RefCell<Option<ProgressHandler>>,
    on_changes: RefCell<Option<Rc<dyn Fn()>>>,
    on_transferred: RefCell<Option<CountHandler>>,
    written: RefCell<Vec<String>>,
    root_ids: RefCell<Option<HashSet<String>>>,
    /// Conflicted files last compared in this state (local size and mtime, remote ETag).
    rechecked: RefCell<HashMap<String, SidesSeen>>,
    /// Local deletes the trash refused, with the item's change time then.
    trash_refused: RefCell<HashMap<String, (access::ChangeTime, Instant)>>,
    /// Local deletes to carry out without the trash.
    past_trash: RefCell<HashSet<String>>,
}

impl Engine {
    pub fn new(spec: ConnectionSpec, journal: Journal, client: Rc<DavClient>, tuning: Tuning) -> Self {
        Engine {
            spec: RefCell::new(spec),
            journal,
            client,
            tuning,
            away: RefCell::default(),
            checked: RefCell::default(),
            disks_seen: RefCell::default(),
            unhashed: RefCell::default(),
            held_back: RefCell::default(),
            upload_seen: RefCell::default(),
            missing_seen: RefCell::default(),
            holding: Default::default(),
            gone_dirs: RefCell::default(),
            held: RefCell::default(),
            written: RefCell::default(),
            root_ids: RefCell::default(),
            rechecked: RefCell::default(),
            trash_refused: RefCell::default(),
            past_trash: RefCell::default(),
            on_changes: RefCell::default(),
            on_transferred: RefCell::default(),
            progress: RefCell::default(),
        }
    }

    /// Called when a round has finished comparing and starts changing either side.
    pub fn set_changes_handler(&self, f: impl Fn() + 'static) {
        *self.on_changes.borrow_mut() = Some(Rc::new(f));
    }

    /// Called with a round's number of uploads and downloads before the first and after each.
    pub fn set_count_handler(&self, f: impl Fn(u64, u64, u64) + 'static) {
        *self.on_transferred.borrow_mut() = Some(Rc::new(f));
    }

    /// Called at most every 250 ms per transfer, and once when it finishes.
    pub fn set_progress_handler(&self, f: impl Fn(&TransferProgress) + 'static) {
        *self.progress.borrow_mut() = Some(Rc::new(f));
    }

    fn progress_for(&self, rel: &str, upload: bool, total: u64) -> impl Fn(u64) + use<> {
        let sink = self.progress.borrow().clone();
        let path = rel.to_string();
        move |done| {
            if let Some(f) = &sink {
                f(&TransferProgress { path: path.clone(), upload, done, total });
            }
        }
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// Connection exclusion patterns, rewritten as directories move.
    pub fn connection_patterns(&self) -> Vec<String> {
        self.spec.borrow().rules.connection.clone()
    }

    fn local_path(&self, rel: &str) -> PathBuf {
        let root = self.spec.borrow().local_root.clone();
        if rel.is_empty() { root } else { root.join(rel) }
    }

    fn remote_path(&self, rel: &str) -> String {
        let spec = self.spec.borrow();
        if rel.is_empty() { spec.remote_root.clone() } else { path::join(&spec.remote_root, rel) }
    }

    fn strip_remote(&self, remote: &str) -> Option<String> {
        let spec = self.spec.borrow();
        if spec.remote_root.is_empty() {
            return Some(remote.to_string());
        }
        if remote == spec.remote_root {
            return Some(String::new());
        }
        remote.strip_prefix(&spec.remote_root).and_then(|r| r.strip_prefix('/')).map(str::to_string)
    }

    pub async fn round(&self, opts: &RoundOptions) -> Result<Report, RoundError> {
        let mut report = Report::default();
        let root = self.spec.borrow().local_root.clone();
        match local::stat(&root)? {
            Some(LocalEntry::Item(l)) if l.is_dir => {}
            _ => return Err(RoundError::LocalRootMissing(root)),
        }

        let mut opts = opts.clone();
        opts.full_local_scan |= self.check_disks(&mut opts).await?;
        let opts = &opts;
        for (p, why) in self.away.borrow().iter() {
            let files = self.journal.file_count(p)?;
            if files > 0 {
                report.held_deletes.push(HeldDelete { path: p.clone(), is_dir: true, deleted_on: DeletedOn::Local, files, excluded: Vec::new(), excluded_total: 0, away: Some(*why), stuck: None });
            }
        }
        if self.away.borrow().contains_key("") {
            *self.held.borrow_mut() = report.held_deletes.clone();
            return Ok(report);
        }

        let mut dirty = opts.dirty.clone();
        dirty.extend(self.away.borrow().keys().map(|p| path::parent(p).to_string()));
        // Held deletes are planned again every round, so their parents are examined every round.
        dirty.extend(self.held.borrow().iter().filter(|h| h.deleted_on == DeletedOn::Local).map(|h| path::parent(&h.path).to_string()));
        let started = std::time::Instant::now();
        let mut d = self.discover(opts.full_local_scan, &dirty).await?;
        let Some(first) = d.as_mut() else { return Ok(report) };

        activity::set("replaying moves");
        report.remote_no_sync = std::mem::take(&mut first.remote_no_sync);
        report.notes.append(&mut first.notes);
        let moves = self.apply_moves(first, &mut report).await?;
        if !moves.is_empty() {
            for m in &moves {
                dirty.insert(path::parent(&m.from).to_string());
                dirty.insert(path::parent(&m.to).to_string());
            }
            d = self.discover(opts.full_local_scan, &dirty).await?;
        }
        let Some(mut d) = d else { return Ok(report) };
        self.ignore_new_dates(&mut d).await?;
        report.timing.scan = started.elapsed();
        report.timing.folders = d.examined;
        report.timing.items = d.items.len();
        report.remote_no_sync.extend(d.remote_no_sync.iter().cloned());
        report.notes.append(&mut d.notes);
        for (p, wait) in &d.again {
            report.retry_in(*wait);
            report.dirty_again.insert(p.clone());
        }
        activity::set("removing excluded entries from the journal");
        for (p, e) in &d.failed {
            report.errors.push((p.clone(), e.clone()));
        }
        for p in &d.excluded_rows {
            self.journal.delete_subtree(p)?;
        }
        report.skipped.extend(d.refused.iter().map(|(p, why)| Skip { path: p.clone(), kind: SkipKind::Name, detail: why.clone(), local_side: true }));

        let mut deferred = Vec::new();
        activity::set("planning");
        let t = std::time::Instant::now();
        let plan = self.plan(&d, opts, &mut report, &mut deferred)?;
        report.timing.plan = t.elapsed();
        report.deferred.extend(deferred.iter().cloned());
        if plan.iter().any(|p| {
            matches!(p.decision, Decision::Upload(_) | Decision::Download | Decision::MkdirRemote | Decision::MkdirLocal | Decision::DeleteRemote | Decision::DeleteLocal)
        }) {
            let f = self.on_changes.borrow().clone();
            if let Some(f) = f {
                f();
            }
        }
        let t = std::time::Instant::now();
        let failed = self.execute(plan, &d, &mut report).await;
        report.timing.apply = t.elapsed();
        // Shared `.no-sync` names can only be passed on once both sides have the folder.
        for (_, p) in report.done.iter().filter(|(d, _)| matches!(d, Done::CreatedRemote | Done::CreatedLocal)) {
            let here = if self.journal.no_sync(p, true)?.is_empty() { HashSet::new() } else { self.local_shared(p).await.unwrap_or_default() };
            if !here.is_empty() || !self.journal.no_sync(p, false)?.is_empty() {
                report.dirty_again.insert(p.clone());
            }
        }
        activity::set("recording folder states");
        let t = std::time::Instant::now();

        let mut blocked: Vec<String> = failed;
        blocked.extend(deferred);
        blocked.extend(d.failed.iter().map(|(p, _)| p.clone()));
        blocked.extend(self.away.borrow().keys().cloned());
        blocked.extend(report.dirty_again.iter().cloned());
        // A conflicted file may have no journal row, so its folder is listed every round for the recheck.
        blocked.extend(self.journal.conflicts()?.into_iter().map(|c| c.path));
        for (dir, etag) in &d.listed {
            if blocked.iter().any(|p| under_or_at(p, dir)) {
                continue;
            }
            if dir.is_empty() && self.journal.get("")?.is_none() {
                let local = match local::stat(&self.local_path(""))? {
                    Some(LocalEntry::Item(l)) => l,
                    _ => return Err(RoundError::LocalRootMissing(self.local_path(""))),
                };
                let remote = RemoteState { is_dir: true, etag: etag.clone(), fileid: None, size: 0, mtime: None, permissions: None };
                self.journal.upsert(&Row { path: String::new(), local, remote, hash: None })?;
            } else {
                self.journal.set_dir_etag(dir, etag.as_deref())?;
            }
        }
        activity::set("updating skipped items");
        self.update_skips(&d, &mut report)?;
        self.journal.prune_churn(now_unix())?;
        report.written_fileids = std::mem::take(&mut *self.written.borrow_mut());
        self.learn_root_ids().await;
        report.timing.finish = t.elapsed();
        report.timing.at_once = self.client.pace().limit();
        activity::set("between tracked steps");
        Ok(report)
    }

    /// Where a disk was mounted or unmounted in this connection since the last call.
    pub fn disks_changed(&self) -> Vec<String> {
        let now = mounts::separate_disks(&self.spec.borrow().local_root);
        let before = self.disks_seen.replace(now.clone());
        let paths: BTreeSet<&String> = before.keys().chain(now.keys()).collect();
        paths.into_iter().filter(|p| before.get(*p) != now.get(*p)).cloned().collect()
    }

    fn is_excluded(&self, rel: &str) -> Result<bool, RoundError> {
        let rules = self.spec.borrow().rules.clone();
        let mut p = rel;
        while !p.is_empty() {
            let parent = path::parent(p);
            let mut no_sync = self.journal.no_sync(parent, true)?;
            no_sync.extend(self.journal.no_sync(parent, false)?);
            if rules.reason(&no_sync, p, true).is_some() {
                return Ok(true);
            }
            p = parent;
        }
        Ok(false)
    }

    /// Whether at least half of the synced files under `dir` are there and unchanged.
    async fn holds_synced_files(&self, dir: &str) -> Result<bool, RoundError> {
        let files: Vec<(PathBuf, LocalState)> = self.journal.subtree(dir)?.into_iter().filter(|r| !r.is_dir()).map(|r| (self.local_path(&r.path), r.local)).collect();
        let needed = files.len().div_ceil(2);
        let same = |(p, was): &&(PathBuf, LocalState)| matches!(local::stat(p), Ok(Some(LocalEntry::Item(l))) if l.same_as(was));
        Ok(local::blocking(move || files.iter().filter(same).take(needed).count() >= needed).await)
    }

    /// Finds the folders whose disk or access is missing, and prepares `opts` for what was decided
    /// about them. True when a disk came or went, which no change event reports.
    async fn check_disks(&self, opts: &mut RoundOptions) -> Result<bool, RoundError> {
        let (root, no_access) = {
            let s = self.spec.borrow();
            (s.local_root.clone(), s.no_access.clone())
        };
        let now = mounts::separate_disks(&root);
        let mut away = BTreeMap::new();
        let mut deleting = Vec::new();
        let mut rescan = false;
        let approved = |p: &str| opts.approve_deletes.iter().chain(&opts.keep_excluded).any(|a| a == p);
        if let Some(p) = no_access {
            if !self.is_excluded(&p)? {
                if approved(&p) && self.journal.file_count(&p)? > 0 {
                    deleting.push(p);
                } else {
                    away.insert(p, Away::NoAccess);
                }
            }
        }
        let known: BTreeSet<String> = self.journal.disks()?.into_iter().chain(now.keys().cloned()).collect();
        for p in known {
            if away.keys().chain(&deleting).any(|a| under_or_at(&p, a)) || self.is_excluded(&p)? {
                continue;
            }
            let id = now.get(&p).cloned();
            if self.checked.borrow().get(&p) == Some(&id) {
                continue;
            }
            let restore = opts.restore_deletes.contains(&p);
            if !self.holds_synced_files(&p).await? && !restore {
                self.journal.set_disk(&p, true)?;
                self.checked.borrow_mut().remove(&p);
                if approved(&p) {
                    deleting.push(p);
                } else {
                    away.insert(p, if id.is_some() { Away::DifferentDisk } else { Away::NotMounted });
                }
                continue;
            }
            if restore {
                // Without rows its files are copied back like new ones.
                self.journal.delete_subtree(&p)?;
                self.journal.invalidate_dir(path::parent(&p))?;
            }
            self.journal.set_disk(&p, id.is_some())?;
            self.checked.borrow_mut().insert(p, id);
            rescan = true;
        }
        rescan |= !deleting.is_empty();
        // What this device excludes there isn't known, so it stays on the server.
        opts.keep_excluded.extend(deleting);
        opts.restore_deletes.retain(|p| !away.contains_key(p));
        *self.away.borrow_mut() = away;
        Ok(rescan)
    }

    /// Merges this round's skips into the stored ones. A stored skip lapses once the side it
    /// was seen on is listed again without it.
    fn update_skips(&self, d: &Discovery, report: &mut Report) -> Result<(), RoundError> {
        let found: HashMap<String, Skip> = report.skipped.drain(..).map(|s| (s.path.clone(), s)).collect();
        let seen: HashSet<&str> = d.items.iter().map(|i| i.path.as_str()).chain(d.refused.iter().map(|(p, _)| p.as_str())).collect();
        for old in self.journal.skipped()? {
            if found.contains_key(&old.path) {
                continue;
            }
            let live = if old.local_side { &d.live_local } else { &d.live_remote };
            let mut child = old.path.as_str();
            let lapsed = loop {
                let parent = path::parent(child);
                if live.contains(parent) {
                    break child == old.path || !seen.contains(child);
                }
                if parent.is_empty() {
                    break false;
                }
                child = parent;
            };
            if lapsed || (old.local_side && self.local_path(&old.path).symlink_metadata().is_err()) {
                self.journal.remove_skip(&old.path)?;
            }
        }
        for s in found.values() {
            self.journal.set_skip(s)?;
        }
        report.skipped = self.journal.skipped()?;
        Ok(())
    }

    pub fn skipped(&self) -> Vec<Skip> {
        self.journal.skipped().unwrap_or_default()
    }

    pub fn held(&self) -> Vec<HeldDelete> {
        self.held.borrow().clone()
    }

    /// Goes on holding deletes another engine for this connection held.
    pub fn resume_held(&self, held: Vec<HeldDelete>) {
        let now = Instant::now();
        let settled = now.checked_sub(self.tuning.delete_settle).unwrap_or(now);
        self.missing_seen.borrow_mut().extend(held.iter().map(|h| (h.path.clone(), settled)));
        self.holding.set(held.iter().any(|h| h.excluded_total == 0 && h.away.is_none() && h.stuck.is_none()));
        *self.held.borrow_mut() = held;
    }

    /// Excluded server entries under a folder deleted on this device.
    pub fn excluded_under(&self, dir: &str) -> Vec<String> {
        let mut out: Vec<String> = self.gone_dirs.borrow().values().flat_map(|g| g.excluded.iter().filter(|x| under_or_at(x, dir)).cloned()).collect();
        out.sort();
        out
    }

    /// Whether a change to `rel` can wait for `take_due`.
    pub fn is_held_back(&self, rel: &str) -> bool {
        let held = self.held_back.borrow();
        held.contains_key(rel) || (crate::churn::is_companion(rel) && held.contains_key(&*crate::churn::key(rel)))
    }

    /// How long until the next held back upload may go ahead.
    pub fn next_due(&self) -> Option<Duration> {
        let t = *self.held_back.borrow().values().min()?;
        Some(Duration::from_secs((t - now_unix()).max(0) as u64))
    }

    /// Folders of the uploads that may go ahead now, which are no longer held back.
    pub fn take_due(&self) -> Vec<String> {
        let now = now_unix();
        let mut dirs = Vec::new();
        self.held_back.borrow_mut().retain(|p, t| {
            if *t <= now {
                dirs.push(path::parent(p).to_string());
            }
            *t > now
        });
        dirs
    }

    pub fn take_all_held_back(&self) -> Vec<String> {
        self.held_back.borrow_mut().drain().map(|(p, _)| path::parent(&p).to_string()).collect()
    }

    pub fn is_synced(&self, rel: &str) -> bool {
        self.journal.get(rel).ok().flatten().is_some()
    }

    /// Both sides of `rel` as they are now.
    pub async fn sides(&self, rel: &str) -> Result<(Option<LocalState>, Option<RemoteState>), RoundError> {
        let local = match local::stat(&self.local_path(rel))? {
            Some(LocalEntry::Item(l)) => Some(l),
            _ => None,
        };
        let remote = self.client.stat(&self.remote_path(rel)).await?.map(|r| RemoteState::from(&r));
        Ok((local, remote))
    }

    /// Groups held deletes by what happened to their folders.
    pub fn held_groups(&self) -> Vec<HeldGroup> {
        let held = self.held.borrow().clone();
        let mut by_parent: BTreeMap<(String, bool), Vec<HeldDelete>> = BTreeMap::new();
        let mut out = Vec::new();
        for h in held {
            if h.away.is_some() {
                let kind = if h.path.is_empty() { HeldGroupKind::Everything } else { HeldGroupKind::Path };
                out.push(HeldGroup { kind, path: h.path.clone(), deleted_on: h.deleted_on, files: h.files, away: h.away, members: vec![h] });
                continue;
            }
            if h.stuck.is_some() {
                out.push(HeldGroup { kind: HeldGroupKind::Path, path: h.path.clone(), deleted_on: h.deleted_on, files: h.files, away: None, members: vec![h] });
                continue;
            }
            by_parent.entry((path::parent(&h.path).to_string(), h.deleted_on == DeletedOn::Local)).or_default().push(h);
        }
        for ((parent, _), members) in by_parent {
            let deleted_on = members[0].deleted_on;
            let children = self.journal.children(&parent).map(|c| c.len()).unwrap_or(usize::MAX);
            if members.len() >= children {
                out.push(HeldGroup {
                    kind: if parent.is_empty() { HeldGroupKind::Everything } else { HeldGroupKind::Contents },
                    path: parent,
                    deleted_on,
                    files: members.iter().map(|m| m.files).sum(),
                    members,
                    away: None,
                });
                continue;
            }
            let (dirs, files): (Vec<HeldDelete>, Vec<HeldDelete>) = members.into_iter().partition(|m| m.is_dir);
            for m in dirs {
                out.push(HeldGroup { kind: HeldGroupKind::Path, path: m.path.clone(), deleted_on, files: m.files, members: vec![m], away: None });
            }
            match files.len() {
                0 => {}
                1 => out.push(HeldGroup { kind: HeldGroupKind::Path, path: files[0].path.clone(), deleted_on, files: 1, members: files, away: None }),
                n => out.push(HeldGroup { kind: HeldGroupKind::Files, path: parent, deleted_on, files: n as u64, members: files, away: None }),
            }
        }
        out
    }

    /// `None` when nothing could have changed.
    async fn discover(&self, full: bool, dirty: &HashSet<String>) -> Result<Option<Discovery>, RoundError> {
        let root_row = self.journal.get("")?;
        let remote_root = self.remote_path("");
        let root_remote = match self.client.stat(&remote_root).await? {
            Some(r) if r.is_dir => r,
            Some(_) => return Err(RoundError::RemoteRootMissing(remote_root)),
            None if root_row.is_some() => return Err(RoundError::RemoteRootMissing(remote_root)),
            None => {
                let mut prefix = String::new();
                for seg in remote_root.split('/').filter(|s| !s.is_empty()) {
                    prefix = path::join(&prefix, seg);
                    self.client.mkcol(&prefix).await?;
                }
                self.root_ids.borrow_mut().take();
                self.learn_root_ids().await;
                let ids: Vec<String> = self.root_ids.borrow().iter().flatten().cloned().collect();
                self.written.borrow_mut().extend(ids);
                self.client.stat(&remote_root).await?.ok_or_else(|| RoundError::RemoteRootMissing(remote_root.clone()))?
            }
        };
        let remote_side = match &root_row {
            Some(r) if r.remote.etag.is_some() && r.remote.etag == root_remote.etag => Side::Journal,
            _ => Side::Live,
        };
        let local_side = if full || root_row.is_none() || dirty.contains("") { Side::Live } else { Side::Journal };
        if remote_side == Side::Journal && local_side == Side::Journal && dirty.is_empty() {
            return Ok(None);
        }

        let mut d = Discovery::default();
        let mut stack = vec![(String::new(), local_side, remote_side)];
        let mut listings = FuturesUnordered::new();
        loop {
            while listings.len() < MAX_REQUESTS {
                let Some((dir, ls, rs)) = stack.pop() else { break };
                listings.push(async move {
                    let _slot = if rs == Side::Live { Some(self.client.pace().slot().await) } else { None };
                    let listing = if rs == Side::Live { Some(self.client.list(&self.remote_path(&dir)).await) } else { None };
                    (dir, ls, rs, listing)
                });
            }
            let Some((dir, ls, rs, listing)) = listings.next().await else { break };
            if let Err(e) = self.discover_dir(&dir, ls, rs, listing, full, dirty, &mut d, &mut stack).await {
                d.failed.push((dir, e.to_string()));
            }
        }
        d.items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Some(d))
    }

    #[allow(clippy::too_many_arguments)]
    async fn discover_dir(
        &self,
        dir: &str,
        ls: Side,
        rs: Side,
        listing: Option<Result<Vec<RemoteEntry>, DavError>>,
        full: bool,
        dirty: &HashSet<String>,
        d: &mut Discovery,
        stack: &mut Vec<(String, Side, Side)>,
    ) -> Result<(), RoundError> {
        activity::set(format!("examining {}", if dir.is_empty() { "/" } else { dir }));
        d.examined += 1;
        let base: BTreeMap<String, Row> =
            self.journal.children(dir)?.into_iter().map(|r| (path::file_name(&r.path).to_string(), r)).collect();

        // Names a changed `.no-sync` stops excluding were never recorded, so the other side is listed too.
        let (mut ls, mut rs) = (ls, rs);
        // A change inside a folder without a row, such as one holding only excluded entries.
        let untracked_child = |p: &String| {
            let rest = if dir.is_empty() { Some(p.as_str()) } else { p.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) };
            rest.and_then(|r| r.split('/').next()).is_some_and(|n| !n.is_empty() && !base.contains_key(n))
        };
        if ls == Side::Journal && dirty.iter().any(untracked_child) {
            ls = Side::Live;
        }
        if ls == Side::Live && rs == Side::Journal {
            let shared = self.journal.shared_names(dir)?;
            let (names, here) = match self.local_list(dir).await {
                LocalList::Text(t) => (exclude::parse_no_sync(&t), shared::shared_names(&t)),
                LocalList::Missing => (HashSet::new(), HashSet::new()),
                LocalList::Unusable => (HashSet::new(), shared.clone()),
            };
            if names != self.journal.no_sync(dir, true)? || here != shared || self.journal.no_sync(dir, false)? != shared {
                rs = Side::Live;
            }
        }
        let mut remote: BTreeMap<String, RemoteState> = BTreeMap::new();
        let mut dir_perms = match rs {
            Side::Journal => self.journal.get(dir)?.and_then(|r| r.remote.permissions),
            _ => None,
        };
        if rs == Side::Live {
            d.live_remote.insert(dir.to_string());
        }
        let listing = match listing {
            None if rs == Side::Live => Some(self.client.list(&self.remote_path(dir)).await),
            l => l,
        };
        match rs {
            Side::Live => match listing.expect("listed above") {
                Ok(entries) => {
                    let mut list: Option<&RemoteEntry> = None;
                    for e in &entries {
                        let Some(rel) = self.strip_remote(&e.path) else { continue };
                        if rel == dir {
                            d.listed.push((dir.to_string(), e.etag.clone()));
                            dir_perms = e.permissions.clone();
                            continue;
                        }
                        let name = path::file_name(&rel).to_string();
                        if name == NO_SYNC_FILENAME && !e.is_dir {
                            list = Some(e);
                        }
                        remote.insert(name, RemoteState::from(e));
                    }
                    let text = match list {
                        Some(_) => {
                            let b = self.client.get_bytes(&self.remote_path(&path::join(dir, NO_SYNC_FILENAME)), 64 * 1024).await?;
                            String::from_utf8_lossy(&b).into_owned()
                        }
                        None => String::new(),
                    };
                    let mut names = exclude::parse_no_sync(&text);
                    if ls != Side::Absent {
                        names = self.share_names(dir, list, dir_perms.as_deref(), &text, names, d).await?;
                    }
                    if names != self.journal.no_sync(dir, false)? {
                        if ls == Side::Journal {
                            ls = Side::Live;
                        }
                        d.remote_no_sync.push((dir.to_string(), names.clone()));
                    }
                    self.journal.set_no_sync(dir, false, &names)?;
                }
                Err(e) if e.is_not_found() => {
                    if !self.journal.no_sync(dir, false)?.is_empty() {
                        d.remote_no_sync.push((dir.to_string(), HashSet::new()));
                    }
                    self.journal.set_no_sync(dir, false, &HashSet::new())?;
                }
                Err(e) => return Err(e.into()),
            },
            Side::Journal => {
                for (n, r) in &base {
                    remote.insert(n.clone(), r.remote.clone());
                }
            }
            Side::Absent => {}
        }

        let mut localm: BTreeMap<String, LocalEntry> = BTreeMap::new();
        let mut no_sync = self.journal.no_sync(dir, false)?;
        if ls == Side::Live {
            d.live_local.insert(dir.to_string());
        }
        match ls {
            Side::Live => {
                let p = self.local_path(dir);
                let scan = local::blocking(move || local::scan_dir(&p)).await?;
                if let Some(scan) = scan {
                    let mut names = HashSet::new();
                    if matches!(scan.entries.get(NO_SYNC_FILENAME), Some(LocalEntry::Item(l)) if !l.is_dir) {
                        let p = self.local_path(&path::join(dir, NO_SYNC_FILENAME));
                        if let Ok(text) = std::fs::read_to_string(p) {
                            names = exclude::parse_no_sync(&text);
                        }
                    }
                    self.journal.set_no_sync(dir, true, &names)?;
                    no_sync.extend(names);
                    for b in scan.bad_names {
                        d.failed.push((dir.to_string(), format!("name is not valid UTF-8: {}", b.display())));
                    }
                    if !scan.partials.is_empty() {
                        d.partials.insert(dir.to_string(), scan.partials);
                    }
                    localm = scan.entries;
                }
            }
            Side::Journal => {
                no_sync.extend(self.journal.no_sync(dir, true)?);
                for (n, r) in &base {
                    localm.insert(n.clone(), LocalEntry::Item(r.local.clone()));
                }
            }
            Side::Absent => no_sync.extend(self.journal.no_sync(dir, true)?),
        }

        let mut excluded_here = Vec::new();
        let mut untracked_here = false;
        let names: BTreeSet<&String> = base.keys().chain(remote.keys()).chain(localm.keys()).collect();
        let rules = self.spec.borrow().rules.clone();
        for name in names {
            let rel = path::join(dir, name);
            let b = base.get(name);
            let r = remote.get(name);
            let l = localm.get(name);
            if l == Some(&LocalEntry::Unsupported) {
                d.keeps_local.insert(dir.to_string());
                if b.is_some() {
                    d.excluded_rows.push(rel);
                }
                continue;
            }
            let l = l.map(|e| match e {
                LocalEntry::Item(s) => s.clone(),
                LocalEntry::Unsupported => unreachable!(),
            });
            let is_dir = l.as_ref().is_some_and(|s| s.is_dir) || r.is_some_and(|s| s.is_dir) || b.is_some_and(|s| s.is_dir());
            if let Some(reason) = rules.reason(&no_sync, &rel, is_dir) {
                // A list only matters to the folder it's in.
                if !reason.auto_removable() && (is_dir || name != NO_SYNC_FILENAME) {
                    if l.is_some() {
                        d.keeps_local.insert(dir.to_string());
                    }
                    if r.is_some() {
                        excluded_here.push(rel.clone());
                    }
                }
                if b.is_some() {
                    d.excluded_rows.push(rel);
                }
                continue;
            }

            if self.away.borrow().contains_key(&rel) {
                d.keeps_local.insert(dir.to_string());
                if r.is_some() {
                    excluded_here.push(rel);
                }
                continue;
            }

            if b.is_none() && r.is_none() && l.is_some() {
                if let Some(why) = self.spec.borrow().names.violation(name) {
                    d.keeps_local.insert(dir.to_string());
                    d.refused.push((rel, why));
                    continue;
                }
            }

            if is_dir {
                let child_rs = match r {
                    // Its excluded entries aren't in the journal, and deleting it would take them along.
                    Some(rr) if rr.is_dir && l.is_none() && b.is_some() => match self.gone_dirs.borrow().get(&rel) {
                        Some(g) if g.etag == rr.etag || (rr.etag.is_none() && rs == Side::Journal) => {
                            d.excluded_remote.extend(g.excluded.iter().cloned());
                            Side::Journal
                        }
                        _ => Side::Live,
                    },
                    Some(rr) if rr.is_dir => match rs {
                        Side::Live if b.is_none_or(|b| !b.is_dir() || b.remote.etag.is_none() || b.remote.etag != rr.etag) => Side::Live,
                        _ => Side::Journal,
                    },
                    _ => Side::Absent,
                };
                let dirty_here = dirty.iter().any(|p| under_or_at(p, &rel));
                let child_ls = match &l {
                    Some(ll) if ll.is_dir => {
                        // A folder about to be deleted is read, since excluded and new files aren't in the journal.
                        if r.is_none() || dirty.contains(&rel) || (ls == Side::Live && (full || b.is_none_or(|b| !b.is_dir()))) {
                            Side::Live
                        } else {
                            Side::Journal
                        }
                    }
                    _ => Side::Absent,
                };
                let gone_both = child_rs == Side::Absent && child_ls == Side::Absent;
                let unchanged = child_rs == Side::Journal && child_ls == Side::Journal && !dirty_here;
                if !gone_both && !unchanged {
                    stack.push((rel.clone(), child_ls, child_rs));
                }
            }
            untracked_here |= b.is_none() && r.is_some();
            d.items.push(Item { path: rel, base: b.cloned(), local: l, remote: r.cloned(), parent_perms: dir_perms.clone() });
        }
        if ls != Side::Absent {
            self.gone_dirs.borrow_mut().remove(dir);
        } else if rs == Side::Live {
            if !untracked_here {
                let etag = d.listed.iter().rev().find(|(p, _)| p == dir).and_then(|(_, e)| e.clone());
                self.gone_dirs.borrow_mut().insert(dir.to_string(), GoneDir { etag, excluded: excluded_here.clone() });
            }
            d.excluded_remote.append(&mut excluded_here);
        }
        Ok(())
    }

    async fn local_list(&self, dir: &str) -> LocalList {
        let p = self.local_path(&path::join(dir, NO_SYNC_FILENAME));
        local::blocking(move || shared::read_list(&p)).await
    }

    async fn local_shared(&self, dir: &str) -> Option<HashSet<String>> {
        match self.local_list(dir).await {
            LocalList::Text(t) => Some(shared::shared_names(&t)),
            _ => None,
        }
    }

    /// Brings the shared names in `dir` together: the server's `.no-sync` lists them, and this
    /// device's has a marked line for each. Returns the server's names.
    async fn share_names(
        &self,
        dir: &str,
        entry: Option<&RemoteEntry>,
        dir_perms: Option<&str>,
        server_text: &str,
        server: HashSet<String>,
        d: &mut Discovery,
    ) -> Result<HashSet<String>, RoundError> {
        let base = self.journal.shared_names(dir)?;
        let list = self.local_list(dir).await;
        // A list that went away as a whole drops nothing; only a deleted line does.
        let (text, here) = match &list {
            LocalList::Unusable => return Ok(server),
            LocalList::Missing => ("", base.clone()),
            LocalList::Text(t) => (t.as_str(), shared::shared_names(t)),
        };
        if list == LocalList::Missing && !base.is_empty() {
            // The folder may be on its way out.
            let (p, settle) = (self.local_path(dir), self.tuning.delete_settle);
            if let Some(wait) = local::blocking(move || local::unsettled(&p, settle)).await {
                d.again.push((dir.to_string(), wait));
                return Ok(server);
            }
        }
        let there = if entry.is_none() { base.clone() } else { server.clone() };
        let mut names = shared::merge(&base, &here, &there);
        let rel = path::join(dir, NO_SYNC_FILENAME);
        let mut on_server = names.clone();
        if names != server {
            let writable = match entry {
                Some(e) => e.permissions.as_deref().is_none_or(|p| p.contains('W')),
                None => dir_perms.is_none_or(|p| p.contains('C')),
            };
            let accepted = match writable {
                true => self.put_list(&rel, entry, &shared::edit_server(server_text, &names)).await,
                false => Ok(false),
            };
            if matches!(accepted, Err(RoundError::Changed)) {
                d.again.push((dir.to_string(), Duration::from_secs(1)));
                return Ok(server);
            }
            if !accepted? {
                // Names added here still work on this device.
                names = server.union(&here).filter(|n| server.contains(*n) || !base.contains(*n)).cloned().collect();
                on_server = server;
            }
        }
        let new = shared::edit_local(text, &names);
        if new != text {
            let (p, was) = (self.local_path(&rel), list.clone());
            if let Err(e) = local::blocking(move || write_list(&p, &was, &new)).await {
                d.notes.push((rel, format!("couldn't be updated: {e}")));
                return Ok(on_server);
            }
        }
        if on_server != base {
            let named = |a: &HashSet<String>, b: &HashSet<String>| {
                let mut v: Vec<&str> = a.difference(b).map(String::as_str).collect();
                v.sort_unstable();
                v.join(", ")
            };
            for (what, l) in [("now shared", named(&on_server, &base)), ("no longer shared", named(&base, &on_server))] {
                if !l.is_empty() {
                    d.notes.push((rel.clone(), format!("{what}: {l}")));
                }
            }
            self.journal.set_shared_names(dir, &on_server)?;
        }
        Ok(on_server)
    }

    /// False if the server refuses the change.
    async fn put_list(&self, rel: &str, entry: Option<&RemoteEntry>, text: &str) -> Result<bool, RoundError> {
        let cond = match entry {
            Some(e) => e.etag.clone().map_or(Precondition::None, Precondition::IfMatch),
            None => Precondition::IfNoneMatch,
        };
        let tmp = glib::tmp_dir().join(format!("{TEMP_FILE_PREFIX}{:016x}", xxhash_rust::xxh3::xxh3_64(format!("{rel}{}", glib::real_time()).as_bytes())));
        std::fs::write(&tmp, text)?;
        let r = self.client.put(&self.remote_path(rel), &tmp, text.len() as u64, None, &cond, &|_| {}).await;
        let _ = std::fs::remove_file(&tmp);
        match r {
            Ok(put) => {
                self.wrote(put.fileid.as_deref());
                Ok(true)
            }
            Err(e) if matches!(e.status(), Some(400 | 403 | 404 | 405 | 409 | 415)) => Ok(false),
            Err(e) if e.is_precondition_failed() => Err(RoundError::Changed),
            Err(e) => Err(e.into()),
        }
    }

    /// Replays detected moves on the other side. Returns the moves applied.
    async fn apply_moves(&self, d: &Discovery, report: &mut Report) -> Result<Vec<Move>, RoundError> {
        let by_path: HashMap<&str, &Item> = d.items.iter().map(|i| (i.path.as_str(), i)).collect();
        let local_gone: Vec<&Row> = d.items.iter().filter(|i| i.local.is_none()).filter_map(|i| i.base.as_ref()).collect();
        let local_new: Vec<(&str, &LocalState)> =
            d.items.iter().filter(|i| i.base.is_none()).filter_map(|i| i.local.as_ref().map(|l| (i.path.as_str(), l))).collect();
        let remote_gone: Vec<&Row> = d.items.iter().filter(|i| i.remote.is_none()).filter_map(|i| i.base.as_ref()).collect();
        let remote_new: Vec<(&str, &RemoteState)> =
            d.items.iter().filter(|i| i.base.is_none()).filter_map(|i| i.remote.as_ref().map(|r| (i.path.as_str(), r))).collect();

        let mut applied = Vec::new();
        let mut lm = reconcile::pair_local_moves(&local_gone, &local_new);
        lm.sort_by_key(|m| std::cmp::Reverse(m.from.matches('/').count()));
        for m in lm {
            let (Some(from), Some(to)) = (by_path.get(m.from.as_str()), by_path.get(m.to.as_str())) else { continue };
            let base = from.base.as_ref().unwrap();
            let remote_intact = from.remote.as_ref().is_some_and(|r| r.unedited_since(&base.remote));
            if !remote_intact || to.remote.is_some() || self.journal.conflict(&m.from)?.is_some() {
                continue;
            }
            match self.client.move_to(&self.remote_path(&m.from), &self.remote_path(&m.to), false).await {
                Ok(()) => {
                    self.journal.rename_subtree(&m.from, &m.to)?;
                    let remote = self.client.stat(&self.remote_path(&m.to)).await?;
                    self.wrote(remote.as_ref().and_then(|r| r.fileid.as_deref()));
                    if let (Some(mut row), Some(r), Some(l)) = (self.journal.get(&m.to)?, remote, to.local.clone()) {
                        row.local = l;
                        row.remote = RemoteState { etag: if r.is_dir { None } else { r.etag.clone() }, ..RemoteState::from(&r) };
                        self.journal.upsert(&row)?;
                    }
                    self.after_move(&m)?;
                    applied.push(m);
                }
                Err(e) => report.errors.push((m.to.clone(), format!("move from {}: {e}", m.from))),
            }
        }

        let mut rm = reconcile::pair_remote_moves(&remote_gone, &remote_new);
        rm.sort_by_key(|m| std::cmp::Reverse(m.from.matches('/').count()));
        for m in rm {
            let (Some(from), Some(to)) = (by_path.get(m.from.as_str()), by_path.get(m.to.as_str())) else { continue };
            let base = from.base.as_ref().unwrap();
            let local_intact = from.local.as_ref().is_some_and(|l| l.same_as(&base.local));
            if !local_intact || to.local.is_some() || self.journal.conflict(&m.from)?.is_some() {
                continue;
            }
            let src = self.local_path(&m.from);
            let dst = self.local_path(&m.to);
            if !dst.parent().is_some_and(|p| p.is_dir()) || dst.symlink_metadata().is_ok() {
                continue;
            }
            match std::fs::rename(&src, &dst) {
                Ok(()) => {
                    self.journal.rename_subtree(&m.from, &m.to)?;
                    if let (Some(mut row), Some(LocalEntry::Item(l)), Some(r)) = (self.journal.get(&m.to)?, local::stat(&dst)?, to.remote.clone()) {
                        row.local = l;
                        row.remote = RemoteState { etag: if r.is_dir { None } else { r.etag.clone() }, ..r };
                        self.journal.upsert(&row)?;
                    }
                    self.after_move(&m)?;
                    applied.push(m);
                }
                Err(e) => report.errors.push((m.to.clone(), format!("rename from {}: {e}", m.from))),
            }
        }
        report.moves.extend(applied.iter().cloned());
        Ok(applied)
    }

    /// Synced entries directly inside `dir`, with the number of files at or under each.
    pub fn synced_children(&self, dir: &str) -> Vec<(String, bool, u64)> {
        let dir = dir.trim_matches('/');
        let rows = self.journal.subtree(dir).unwrap_or_default();
        rows.iter()
            .filter(|r| r.path != dir && path::parent(&r.path) == dir)
            .map(|r| (r.path.clone(), r.is_dir(), if r.is_dir() { rows.iter().filter(|x| !x.is_dir() && under_or_at(&x.path, &r.path)).count() as u64 } else { 1 }))
            .collect()
    }

    /// File ids of synced directories, the connection root, and its ancestors; notify_push
    /// lists these alongside the file that changed.
    pub fn directory_fileids(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = self.root_ids.borrow().clone().unwrap_or_default();
        if let Ok(rows) = self.journal.subtree("") {
            ids.extend(rows.into_iter().filter(|r| r.is_dir()).filter_map(|r| r.remote.fileid));
        }
        ids
    }

    async fn learn_root_ids(&self) {
        if self.root_ids.borrow().is_some() {
            return;
        }
        let root = self.remote_path("");
        let mut ids = HashSet::new();
        let mut prefix = String::new();
        let mut paths = vec![String::new()];
        for seg in root.split('/').filter(|s| !s.is_empty()) {
            prefix = path::join(&prefix, seg);
            paths.push(prefix.clone());
        }
        for p in paths {
            if let Ok(Some(e)) = self.client.stat(&p).await {
                ids.extend(e.fileid);
            }
        }
        *self.root_ids.borrow_mut() = Some(ids);
    }

    fn wrote(&self, fileid: Option<&str>) {
        if let Some(id) = fileid {
            self.written.borrow_mut().push(id.to_string());
        }
    }

    fn after_move(&self, m: &Move) -> Result<(), RoundError> {
        self.journal.invalidate_dir(path::parent(&m.from))?;
        self.journal.invalidate_dir(path::parent(&m.to))?;
        if m.is_dir {
            exclude::rewrite_prefix(&mut self.spec.borrow_mut().rules.connection, &m.from, &m.to);
        }
        Ok(())
    }

    /// Why the local delete `p` can't be carried out as usual, if so.
    fn stuck(&self, p: &Planned) -> Result<Option<Stuck>, RoundError> {
        let at = self.local_path(&p.path);
        let readable = access::readable(&at, p.is_dir);
        let mut removable = access::removable(&at, p.is_dir);
        if removable && p.is_dir && !self.spec.borrow().trash_local_deletes {
            removable = self.journal.subtree(&p.path)?.iter().filter(|r| r.is_dir()).map(|r| self.local_path(&r.path)).all(|d| !d.exists() || access::changeable(&d) || access::is_empty(&d));
        }
        if !removable {
            return Ok(Some(Stuck { deletable: false, readable }));
        }
        let mut refused = self.trash_refused.borrow_mut();
        let Some((was, when)) = refused.get(&p.path) else { return Ok(None) };
        let same = access::changed_at(&at) == Some(*was);
        if same && when.elapsed() < TRASH_RETRY && self.spec.borrow().trash_local_deletes {
            return Ok(Some(Stuck { deletable: true, readable }));
        }
        refused.remove(&p.path);
        Ok(None)
    }

    /// Gated paths go to `deferred`; their directories are listed again next round.
    fn plan(&self, d: &Discovery, opts: &RoundOptions, report: &mut Report, deferred: &mut Vec<String>) -> Result<Vec<Planned>, RoundError> {
        let direction = self.spec.borrow().direction;
        let conflicts: HashMap<String, ConflictKind> = self.journal.conflicts()?.into_iter().map(|c| (c.path, c.kind)).collect();
        let mut plan = Vec::new();
        let mut rechecked = self.rechecked.borrow_mut();
        rechecked.retain(|p, _| conflicts.contains_key(p));
        for i in &d.items {
            if conflicts.keys().any(|c| *c != i.path && under_or_at(&i.path, c)) {
                continue;
            }
            if let Some(kind) = conflicts.get(&i.path) {
                match (&i.local, &i.remote) {
                    (Some(l), Some(r)) => {
                        let state = (l.size, l.mtime_ns, r.etag.clone());
                        if l.is_dir || r.is_dir || l.size != r.size || rechecked.get(&i.path) == Some(&state) {
                            continue;
                        }
                        rechecked.insert(i.path.clone(), state);
                        plan.push(Planned { path: i.path.clone(), is_dir: false, decision: Decision::Compare { conflict: *kind } });
                        continue;
                    }
                    // A deletion on one side ends the conflict; the surviving side is synced as usual.
                    (l, r) => {
                        let parent = path::parent(&i.path);
                        let seen_gone = (l.is_none() && d.live_local.contains(parent)) || (r.is_none() && d.live_remote.contains(parent));
                        if !seen_gone {
                            continue;
                        }
                        self.journal.remove_conflict(&i.path)?;
                        report.resolved_conflicts.push(i.path.clone());
                    }
                }
            }
            let decision = reconcile::decide(i.base.as_ref(), i.local.as_ref(), i.remote.as_ref(), direction);
            if decision == Decision::Noop {
                // Moves are recognized by the recorded inode.
                if let (Some(b), Some(l)) = (&i.base, &i.local) {
                    if l.inode != b.local.inode {
                        self.journal.upsert(&Row { local: l.clone(), ..b.clone() })?;
                    }
                }
                continue;
            }
            let is_dir = i.local.as_ref().is_some_and(|l| l.is_dir) || i.remote.as_ref().is_some_and(|r| r.is_dir) || i.base.as_ref().is_some_and(|b| b.is_dir());
            let limit = self.tuning.max_file_size;
            let (size, local_side) = match &decision {
                Decision::Upload(_) | Decision::Compare { .. } => (i.local.as_ref().map(|l| l.size), true),
                Decision::Download => (i.remote.as_ref().map(|r| r.size), false),
                _ => (None, false),
            };
            if limit > 0 && size.is_some_and(|s| s > limit) {
                report.skipped.push(Skip {
                    path: i.path.clone(),
                    kind: SkipKind::TooLarge,
                    detail: format!("{} MB", limit / 1_000_000),
                    local_side,
                });
                continue;
            }
            let own = i.remote.as_ref().and_then(|r| r.permissions.as_deref());
            let (mut decision, why) = reconcile::apply_permissions(decision, own, i.parent_perms.as_deref(), is_dir);
            if let Some(why) = why {
                if decision == Decision::LeaveAlone {
                    report.skipped.push(Skip { path: i.path.clone(), kind: SkipKind::Permission, detail: why.to_string(), local_side: true });
                    continue;
                }
                report.notes.push((i.path.clone(), why.to_string()));
            }
            if decision == Decision::Download && i.local.as_ref().is_some_and(|l| !l.is_dir) {
                let read_only = std::fs::metadata(self.local_path(&i.path)).is_ok_and(|m| m.permissions().readonly());
                if read_only {
                    decision = Decision::Conflict(ConflictKind::LocalReadOnly);
                }
            }
            plan.push(Planned { path: i.path.clone(), is_dir, decision });
        }
        drop(rechecked);
        let keeps_remote: HashSet<String> = d.excluded_remote.iter().map(|x| path::parent(x).to_string()).collect();
        let mut plan = reconcile::rollup(plan, &keeps_remote, &d.keeps_local, direction);

        let now = Instant::now();
        let mut kept = Vec::with_capacity(plan.len());
        let mut still_missing = HashSet::new();
        let by_path: HashMap<&str, &Item> = d.items.iter().map(|i| (i.path.as_str(), i)).collect();
        for p in plan.drain(..) {
            match &p.decision {
                // What it holds isn't known.
                Decision::DeleteRemote | Decision::DeleteLocal if d.failed.iter().any(|(f, _)| under_or_at(f, &p.path)) => {
                    still_missing.insert(p.path.clone());
                    deferred.push(p.path.clone());
                    continue;
                }
                Decision::DeleteRemote | Decision::DeleteLocal => {
                    still_missing.insert(p.path.clone());
                    let first = *self.missing_seen.borrow_mut().entry(p.path.clone()).or_insert(now);
                    let waited = now.duration_since(first);
                    if waited < self.tuning.delete_settle {
                        report.retry_in(self.tuning.delete_settle - waited);
                        deferred.push(p.path.clone());
                        if p.decision == Decision::DeleteRemote {
                            report.dirty_again.insert(path::parent(&p.path).to_string());
                        }
                        continue;
                    }
                }
                Decision::Upload(_) => {
                    let l = by_path[p.path.as_str()].local.as_ref().unwrap();
                    let mut seen = self.upload_seen.borrow_mut();
                    let e = seen.entry(p.path.clone()).or_insert((l.size, l.mtime_ns, now));
                    if e.0 != l.size || e.1 != l.mtime_ns {
                        *e = (l.size, l.mtime_ns, now);
                    }
                    let since_seen = now.duration_since(e.2);
                    let age_ns = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |t| t.as_nanos() as i64) - l.mtime_ns;
                    let age = Duration::from_nanos(age_ns.max(0) as u64);
                    let wait = self.tuning.upload_quiet.saturating_sub(since_seen.min(age));
                    let key = crate::churn::key(&p.path);
                    let until = self.journal.churn(&key)?.and_then(|c| crate::churn::not_before(&p.path, &c)).filter(|t| opts.limit_busy && *t > now_unix());
                    if let Some(t) = until {
                        if self.held_back.borrow_mut().insert(p.path.clone(), t) != Some(t) {
                            report.held_back.push((p.path.clone(), t));
                        }
                        continue;
                    }
                    if !wait.is_zero() {
                        report.retry_in(wait);
                        deferred.push(p.path.clone());
                        report.dirty_again.insert(path::parent(&p.path).to_string());
                        continue;
                    }
                }
                Decision::KeepForNow => {
                    deferred.push(p.path.clone());
                    continue;
                }
                _ => {}
            }
            kept.push(p);
        }
        self.missing_seen.borrow_mut().retain(|k, _| still_missing.contains(k) || !by_path.contains_key(k.as_str()));

        let covered = |p: &str, list: &[String]| list.iter().any(|a| under_or_at(p, a.trim_matches('/')));
        let approved: Vec<String> = opts.approve_deletes.iter().chain(&opts.keep_excluded).cloned().collect();
        let mut extra = Vec::new();
        for p in kept.iter().filter(|p| p.decision.is_delete()) {
            // Decisions finer than a held folder delete apply to that part of it now.
            for r in opts.restore_deletes.iter().map(|r| r.trim_matches('/')).filter(|r| under_or_at(r, &p.path) || under_or_at(&p.path, r)) {
                let at = if r.len() > p.path.len() { r } else { p.path.as_str() };
                // Without rows the next round sees one-sided items and copies them back.
                self.journal.delete_subtree(at)?;
                self.journal.invalidate_dir(path::parent(at))?;
                report.dirty_again.insert(path::parent(at).to_string());
                deferred.push(at.to_string());
            }
            if p.is_dir && !covered(&p.path, &approved) {
                for a in approved.iter().map(|a| a.trim_matches('/')).filter(|a| under_or_at(a, &p.path) && *a != p.path) {
                    match self.journal.get(a)? {
                        Some(row) if by_path.contains_key(a) => extra.push(Planned { path: a.to_string(), is_dir: row.is_dir(), decision: p.decision.clone() }),
                        // Not examined this round; listing it next round makes it plannable.
                        Some(_) => {
                            self.journal.invalidate_dir(a)?;
                            report.dirty_again.insert(a.to_string());
                            report.dirty_again.insert(path::parent(a).to_string());
                            report.retry_in(Duration::from_secs(1));
                        }
                        None => {}
                    }
                }
            }
        }
        kept.retain(|p| !(p.decision.is_delete() && covered(&p.path, &opts.restore_deletes)));
        let mut stuck_paths = HashSet::new();
        for p in kept.iter().filter(|p| p.decision == Decision::DeleteLocal) {
            let Some(stuck) = self.stuck(p)? else { continue };
            if stuck.deletable && opts.approve_deletes.iter().any(|a| a.trim_matches('/') == p.path) {
                self.past_trash.borrow_mut().insert(p.path.clone());
                continue;
            }
            report.held_deletes.push(HeldDelete {
                path: p.path.clone(),
                is_dir: p.is_dir,
                deleted_on: DeletedOn::Remote,
                files: if p.is_dir { self.journal.file_count(&p.path)? } else { 1 },
                excluded: Vec::new(),
                excluded_total: 0,
                away: None,
                stuck: Some(stuck),
            });
            deferred.push(p.path.clone());
            stuck_paths.insert(p.path.clone());
        }
        kept.retain(|p| !stuck_paths.contains(&p.path));
        let open: Vec<&Planned> = kept.iter().filter(|p| p.decision.is_delete() && !covered(&p.path, &approved)).collect();
        let open_files = open.iter().map(|p| if p.is_dir { self.journal.file_count(&p.path).unwrap_or(0) } else { 1 }).sum::<u64>();
        let total = self.journal.file_count("")?;
        let hold = open_files > 0 && (self.holding.get() || open_files >= total || open_files > self.tuning.mass_delete_threshold);
        let excluded_in = |p: &Planned| d.excluded_remote.iter().filter(|x| p.is_dir && p.decision == Decision::DeleteRemote && under_or_at(x, &p.path)).cloned().collect::<Vec<_>>();
        let open: Vec<(&Planned, Vec<String>)> = open.into_iter().map(|p| (p, excluded_in(p))).filter(|(_, x)| hold || !x.is_empty()).collect();
        if !open.is_empty() {
            for (p, excluded) in &open {
                report.held_deletes.push(HeldDelete {
                    path: p.path.clone(),
                    is_dir: p.is_dir,
                    deleted_on: if matches!(p.decision, Decision::DeleteRemote) { DeletedOn::Local } else { DeletedOn::Remote },
                    files: if p.is_dir { self.journal.file_count(&p.path).unwrap_or(0) } else { 1 },
                    excluded: excluded.iter().take(EXCLUDED_SHOWN).cloned().collect(),
                    excluded_total: excluded.len() as u64,
                    away: None,
                    stuck: None,
                });
                deferred.push(p.path.clone());
            }
            let held: HashSet<String> = open.iter().map(|(p, _)| p.path.clone()).collect();
            kept.retain(|p| !held.contains(&p.path));
        }
        self.holding.set(hold);
        *self.held.borrow_mut() = report.held_deletes.clone();
        kept.extend(extra);
        for p in kept.iter_mut().filter(|p| p.is_dir && p.decision == Decision::DeleteRemote && covered(&p.path, &opts.keep_excluded)) {
            if d.excluded_remote.iter().any(|x| under_or_at(x, &p.path)) {
                p.decision = Decision::DeleteSynced;
            }
        }
        Ok(kept)
    }

    /// Returns paths that failed.
    async fn execute(&self, plan: Vec<Planned>, d: &Discovery, report: &mut Report) -> Vec<String> {
        let by_path: HashMap<&str, &Item> = d.items.iter().map(|i| (i.path.as_str(), i)).collect();
        let mut failed: Vec<String> = Vec::new();
        let report_cell = RefCell::new(std::mem::take(report));
        let fail = |p: &str, e: String, failed: &mut Vec<String>| {
            report_cell.borrow_mut().errors.push((p.to_string(), e));
            failed.push(p.to_string());
        };

        let mut transfers = Vec::new();
        let mut deletes = Vec::new();
        let mut new_dirs = Vec::new();
        for p in plan {
            activity::set(format!("{} {}", format!("{:?}", p.decision).split('(').next().unwrap_or_default(), p.path));
            let item = by_path[p.path.as_str()];
            match &p.decision {
                Decision::MkdirRemote => new_dirs.push(p),
                Decision::MkdirLocal | Decision::Record => {
                    if failed.iter().any(|f| under_or_at(&p.path, f)) {
                        continue;
                    }
                    match self.make_dir(item, &p.decision).await {
                        Ok(()) => {
                            let mut r = report_cell.borrow_mut();
                            match p.decision {
                                Decision::MkdirLocal => {
                                    r.local_mkdirs += 1;
                                    r.done.push((Done::CreatedLocal, p.path.clone()));
                                }
                                _ => r.recorded += 1,
                            }
                        }
                        Err(e) => fail(&p.path, e.to_string(), &mut failed),
                    }
                }
                Decision::Upload(_) | Decision::Download | Decision::Compare { .. } => transfers.push(p),
                Decision::DeleteRemote | Decision::DeleteSynced | Decision::DeleteLocal => deletes.push(p),
                Decision::Forget => {
                    if let Err(e) = self.journal.delete_subtree(&p.path) {
                        fail(&p.path, e.to_string(), &mut failed);
                    }
                }
                Decision::Untrack | Decision::LeaveAlone => {
                    if p.decision == Decision::Untrack {
                        if let Err(e) = self.journal.delete_subtree(&p.path) {
                            fail(&p.path, e.to_string(), &mut failed);
                        }
                    }
                    let local_side = item.local.is_some();
                    report_cell.borrow_mut().skipped.push(Skip { path: p.path.clone(), kind: SkipKind::OneWay, detail: String::new(), local_side });
                }
                Decision::Conflict(kind) => {
                    if let Err(e) = self.journal.add_conflict(&p.path, *kind, now_unix()) {
                        fail(&p.path, e.to_string(), &mut failed);
                    } else {
                        report_cell.borrow_mut().new_conflicts.push(p.path.clone());
                    }
                }
                Decision::Noop | Decision::KeepForNow => {}
            }
        }

        // Parents first.
        for level in by_depth(new_dirs) {
            let failed_dirs = RefCell::new(Vec::new());
            stream::iter(level)
                .for_each_concurrent(MAX_REQUESTS, |p| {
                    let (failed, failed_dirs, report_cell) = (&failed, &failed_dirs, &report_cell);
                    let item = by_path[p.path.as_str()];
                    async move {
                        if failed.iter().any(|f| under_or_at(&p.path, f)) {
                            return;
                        }
                        let _slot = self.client.pace().slot().await;
                        activity::set(format!("creating {}", p.path));
                        match self.make_dir(item, &p.decision).await {
                            Ok(()) => {
                                let mut r = report_cell.borrow_mut();
                                r.remote_mkdirs += 1;
                                r.done.push((Done::CreatedRemote, p.path));
                            }
                            Err(e) => failed_dirs.borrow_mut().push((p.path, e.to_string())),
                        }
                    }
                })
                .await;
            for (p, e) in failed_dirs.into_inner() {
                fail(&p, e, &mut failed);
            }
        }

        let blocked = failed.clone();
        let failed_cell = RefCell::new(failed);
        let uploads = transfers.iter().filter(|p| matches!(p.decision, Decision::Upload(_))).count() as u64;
        let downloads = transfers.iter().filter(|p| p.decision == Decision::Download).count() as u64;
        let finished = Cell::new(0);
        let on_transferred = self.on_transferred.borrow().clone();
        let count = || {
            if let Some(f) = &on_transferred {
                f(uploads, downloads, finished.get());
            }
        };
        count();
        let small = |p: &Planned| {
            let i = by_path[p.path.as_str()];
            let size = if p.decision == Decision::Download { i.remote.as_ref().map(|r| r.size) } else { i.local.as_ref().map(|l| l.size) };
            size.is_some_and(|s| s <= SMALL_FILE)
        };
        let (small, large): (Vec<_>, Vec<_>) = transfers.into_iter().partition(small);
        for (is_small, at_once, part) in [(true, MAX_REQUESTS, small), (false, self.tuning.parallel_transfers, large)] {
            stream::iter(part)
                .for_each_concurrent(at_once.max(1), |p| {
                    let item = by_path[p.path.as_str()];
                    let blocked = &blocked;
                    let report_cell = &report_cell;
                    let failed_cell = &failed_cell;
                    let (count, finished) = (&count, &finished);
                    async move {
                        if blocked.iter().any(|f| under_or_at(&p.path, f)) {
                            return;
                        }
                        let _slot = if is_small { Some(self.client.pace().slot().await) } else { None };
                        let r = match &p.decision {
                            Decision::Upload(cond) => self.upload(item, cond).await.map(|_| {
                                self.held_back.borrow_mut().remove(&p.path);
                                let _ = self.journal.record_upload(&crate::churn::key(&p.path), now_unix());
                                let mut rc = report_cell.borrow_mut();
                                rc.uploads += 1;
                                rc.done.push((Done::Uploaded, p.path.clone()));
                            }),
                            Decision::Download => self.download(item, d).await.map(|_| {
                                let mut rc = report_cell.borrow_mut();
                                rc.downloads += 1;
                                rc.done.push((Done::Downloaded, p.path.clone()));
                            }),
                            Decision::Compare { conflict } => {
                                let was = self.journal.conflict(&p.path).ok().flatten().is_some();
                                match self.compare(item).await {
                                    Ok(true) => {
                                        let mut rc = report_cell.borrow_mut();
                                        rc.recorded += 1;
                                        if was {
                                            rc.resolved_conflicts.push(p.path.clone());
                                        }
                                        Ok(())
                                    }
                                    Ok(false) if was => Ok(()),
                                    Ok(false) => self.journal.add_conflict(&p.path, *conflict, now_unix()).map_err(RoundError::from).map(|_| {
                                        report_cell.borrow_mut().new_conflicts.push(p.path.clone());
                                    }),
                                    Err(e) => Err(e),
                                }
                            }
                            _ => unreachable!(),
                        };
                        match r {
                            Ok(()) => {}
                            Err(RoundError::Changed) => {
                                let mut rc = report_cell.borrow_mut();
                                rc.retry_in(Duration::from_secs(1));
                                rc.dirty_again.insert(path::parent(&p.path).to_string());
                                rc.deferred.push(p.path.clone());
                                failed_cell.borrow_mut().push(p.path.clone());
                            }
                            Err(e) => {
                                report_cell.borrow_mut().errors.push((p.path.clone(), e.to_string()));
                                failed_cell.borrow_mut().push(p.path.clone());
                            }
                        }
                        if !matches!(p.decision, Decision::Compare { .. }) {
                            finished.set(finished.get() + 1);
                            count();
                        }
                    }
                })
                .await;
        }
        // Contents before the folders holding them. Local ones go one at a time, for the trash.
        for level in by_depth(deletes).into_iter().rev() {
            let (remote, local): (Vec<_>, Vec<_>) = level.into_iter().partition(|p| p.decision == Decision::DeleteRemote);
            for (at_once, part) in [(MAX_REQUESTS, remote), (1, local)] {
                stream::iter(part).for_each_concurrent(at_once, |p| {
                    let (by_path, report_cell, failed_cell) = (&by_path, &report_cell, &failed_cell);
                    async move {
                    let item = by_path[p.path.as_str()];
                    let files = self.journal.subtree(&p.path).map(|rows| rows.iter().filter(|r| !r.is_dir()).count() as u32).unwrap_or(0);
                    let r = match p.decision {
                        Decision::DeleteRemote => {
                            let _slot = self.client.pace().slot().await;
                            self.delete_remote(item).await
                        }
                        Decision::DeleteSynced => self.delete_synced(&p.path, d, by_path, report_cell).await,
                        _ => self.delete_local(item).await,
                    };
                    match r {
                        Ok(()) => {
                            let mut rc = report_cell.borrow_mut();
                            let dir = item.base.as_ref().is_some_and(|b| b.is_dir());
                            if p.decision == Decision::DeleteSynced {
                                // Counted item by item.
                            } else if p.decision == Decision::DeleteRemote {
                                rc.remote_deletes += 1;
                                rc.remote_deleted_files += files;
                                rc.done.push((Done::DeletedRemote { dir }, p.path.clone()));
                            } else {
                                rc.local_deletes += 1;
                                rc.local_deleted_files += files;
                                rc.done.push((Done::DeletedLocal { dir }, p.path.clone()));
                            }
                            drop(rc);
                            self.missing_seen.borrow_mut().remove(&p.path);
                        }
                        Err(e @ (RoundError::Changed | RoundError::NoTrash(_))) => {
                            let mut rc = report_cell.borrow_mut();
                            if matches!(e, RoundError::NoTrash(_)) {
                                rc.notes.push((p.path.clone(), e.to_string()));
                            }
                            rc.dirty_again.insert(path::parent(&p.path).to_string());
                            rc.deferred.push(p.path.clone());
                            drop(rc);
                            failed_cell.borrow_mut().push(p.path.clone());
                        }
                        Err(e) => {
                            report_cell.borrow_mut().errors.push((p.path.clone(), e.to_string()));
                            failed_cell.borrow_mut().push(p.path.clone());
                        }
                    }
                    }
                }).await;
            }
        }
        let failed = failed_cell.into_inner();
        *report = report_cell.into_inner();
        failed
    }

    async fn make_dir(&self, item: &Item, decision: &Decision) -> Result<(), RoundError> {
        let local = match decision {
            Decision::MkdirLocal => {
                let p = self.local_path(&item.path);
                match std::fs::create_dir(&p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && p.is_dir() => {}
                    Err(e) => return Err(e.into()),
                }
                match local::stat(&p)? {
                    Some(LocalEntry::Item(l)) if l.is_dir => l,
                    _ => return Err(RoundError::Changed),
                }
            }
            _ => item.local.clone().ok_or_else(|| RoundError::Changed)?,
        };
        let remote = match decision {
            Decision::MkdirRemote => {
                match self.client.mkcol(&self.remote_path(&item.path)).await? {
                    // The next listing fills in the rest.
                    Mkcol::Created(Some(id)) => RemoteState { is_dir: true, etag: None, fileid: Some(id), size: 0, mtime: None, permissions: None },
                    _ => match self.client.stat(&self.remote_path(&item.path)).await? {
                        Some(r) if r.is_dir => RemoteState::from(&r),
                        _ => return Err(RoundError::Changed),
                    },
                }
            }
            _ => item.remote.clone().ok_or_else(|| RoundError::Changed)?,
        };
        if *decision == Decision::MkdirRemote {
            self.wrote(remote.fileid.as_deref());
        }
        let remote = RemoteState { etag: None, ..remote };
        self.journal.upsert(&Row { path: item.path.clone(), local, remote, hash: None })?;
        Ok(())
    }

    async fn upload(&self, item: &Item, cond: &Precondition) -> Result<(), RoundError> {
        let src = self.local_path(&item.path);
        let before = match local::stat(&src)? {
            Some(LocalEntry::Item(l)) if Some(&l) == item.local.as_ref() => l,
            _ => return Err(RoundError::Changed),
        };
        let remote = self.remote_path(&item.path);
        let mtime = Some(before.mtime_ns.div_euclid(1_000_000_000));
        let progress = self.progress_for(&item.path, true, before.size);
        let res = if self.client.supports_chunking() && before.size > self.tuning.chunked_upload_threshold {
            let info = match self.journal.upload(&item.path)? {
                Some(i) if i.size == before.size && i.mtime_ns == before.mtime_ns => i,
                stale => {
                    if let Some(old) = stale {
                        let _ = self.client.discard_chunks(&old.transfer_id).await;
                    }
                    let i = UploadInfo {
                        transfer_id: format!("ripples-{:016x}", xxhash_rust::xxh3::xxh3_64(format!("{}{}", item.path, glib::real_time()).as_bytes())),
                        size: before.size,
                        mtime_ns: before.mtime_ns,
                    };
                    self.journal.set_upload(&item.path, &i)?;
                    i
                }
            };
            let r = self.client.put_chunked(&remote, &src, before.size, mtime, cond, &info.transfer_id, self.tuning.chunk_size, &progress).await;
            if r.is_ok() || r.as_ref().is_err_and(|e| e.is_precondition_failed()) {
                self.journal.clear_upload(&item.path)?;
            }
            r
        } else {
            self.client.put(&remote, &src, before.size, mtime, cond, &progress).await
        };
        let put = match res {
            Ok(p) => p,
            Err(e) if e.is_precondition_failed() => {
                self.journal.invalidate_dir(path::parent(&item.path))?;
                return Err(RoundError::Changed);
            }
            Err(e) => return Err(e.into()),
        };
        let remote_state = match (&put.etag, &put.fileid) {
            (Some(etag), Some(fileid)) => RemoteState {
                is_dir: false,
                etag: Some(etag.clone()),
                fileid: Some(fileid.clone()),
                size: before.size,
                mtime: if put.mtime_accepted { mtime } else { None },
                permissions: item.remote.as_ref().and_then(|r| r.permissions.clone()),
            },
            _ => match self.client.stat(&remote).await? {
                Some(r) if !r.is_dir => RemoteState::from(&r),
                _ => return Err(RoundError::Changed),
            },
        };
        self.wrote(remote_state.fileid.as_deref());
        let hash = self.hash_of(&item.path, &before).await;
        self.journal.upsert(&Row { path: item.path.clone(), local: before, remote: remote_state, hash })?;
        Ok(())
    }

    async fn download(&self, item: &Item, d: &Discovery) -> Result<(), RoundError> {
        self.fetch(item, d, true).await
    }

    /// `check_local`: abort if the local file changed since discovery.
    async fn fetch(&self, item: &Item, d: &Discovery, check_local: bool) -> Result<(), RoundError> {
        let remote = item.remote.as_ref().expect("download has a remote side");
        let target = self.local_path(&item.path);
        let parent_rel = path::parent(&item.path).to_string();
        let name = path::file_name(&item.path).to_string();
        let etag = remote.etag.clone().unwrap_or_default();
        let tmp_name = partial_name(&name, &etag);
        let prefix = partial_prefix(&name);
        if let Some(ps) = d.partials.get(&parent_rel) {
            for p in ps.iter().filter(|p| p.starts_with(&prefix) && **p != tmp_name) {
                let _ = std::fs::remove_file(self.local_path(&path::join(&parent_rel, p)));
            }
        }
        let tmp = self.local_path(&path::join(&parent_rel, &tmp_name));
        let dest = gio::File::for_path(&tmp);
        let resume = (!etag.is_empty()).then_some(etag.as_str());
        let progress = self.progress_for(&item.path, false, remote.size);
        let got = match self.client.get(&self.remote_path(&item.path), &dest, resume, &progress).await {
            Err(DavError::Changed { .. }) => {
                let _ = std::fs::remove_file(&tmp);
                self.client.get(&self.remote_path(&item.path), &dest, None, &progress).await?
            }
            r => r?,
        };
        let mtime = got.mtime.or(remote.mtime);
        if let Some(t) = mtime {
            local::set_mtime(&tmp, t)?;
        }
        let current = local::stat(&target)?;
        let unchanged = match (&current, &item.local) {
            (None, None) => true,
            (Some(LocalEntry::Item(c)), Some(l)) => c == l,
            _ => false,
        };
        if check_local && !unchanged {
            return Err(RoundError::Changed);
        }
        // Mode bits don't travel over WebDAV; a replaced file keeps the old ones.
        if let Ok(md) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, md.permissions())?;
        }
        std::fs::rename(&tmp, &target)?;
        let local = match local::stat(&target)? {
            Some(LocalEntry::Item(l)) => l,
            _ => return Err(RoundError::Changed),
        };
        let remote_state = RemoteState {
            etag: got.etag.or_else(|| remote.etag.clone()),
            size: got.total_len,
            mtime,
            ..remote.clone()
        };
        let hash = self.hash_of(&item.path, &local).await;
        self.journal.upsert(&Row { path: item.path.clone(), local, remote: remote_state, hash })?;
        Ok(())
    }

    /// Hashes the next file synced before hashes were recorded, if it is still as it was synced.
    /// False when there are none left.
    pub async fn hash_next(&self, stop: &Arc<AtomicBool>) -> Result<bool, RoundError> {
        if self.unhashed.borrow().1.is_empty() {
            let after = self.unhashed.borrow().0.clone();
            self.unhashed.borrow_mut().1 = self.journal.unhashed(&after, 100)?.into();
        }
        let Some((rel, was)) = self.unhashed.borrow_mut().1.pop_front() else {
            // Past every path, so later calls don't search the journal again.
            self.unhashed.borrow_mut().0 = char::MAX.to_string();
            return Ok(false);
        };
        let (p, flag, expected) = (self.local_path(&rel), stop.clone(), was.clone());
        let hash = local::blocking(move || {
            let same = || matches!(local::stat(&p), Ok(Some(LocalEntry::Item(l))) if l.same_as(&expected));
            if !same() {
                return None;
            }
            local::hash_file_until(&p, &flag).ok().filter(|_| same())
        })
        .await;
        match hash {
            Some(h) => self.journal.set_hash(&rel, &was, h)?,
            None if stop.load(Ordering::Relaxed) => {
                self.unhashed.borrow_mut().1.push_front((rel, was));
                return Ok(true);
            }
            None => {}
        }
        self.unhashed.borrow_mut().0 = rel;
        Ok(true)
    }

    /// Hash of the contents of `rel`, unless it no longer is as `expected`.
    async fn hash_of(&self, rel: &str, expected: &LocalState) -> Option<u64> {
        let p = self.local_path(rel);
        let q = p.clone();
        let hash = local::blocking(move || local::hash_file(&p)).await.ok()?;
        matches!(local::stat(&q), Ok(Some(LocalEntry::Item(l))) if l == *expected).then_some(hash)
    }

    /// Deleted files whose other copy only got a new date are treated as unchanged there, so the
    /// deletion isn't undone.
    async fn ignore_new_dates(&self, d: &mut Discovery) -> Result<(), RoundError> {
        if self.spec.borrow().direction != Direction::Both {
            return Ok(());
        }
        let limit = self.tuning.max_file_size;
        for i in &mut d.items {
            let Some(b) = i.base.as_mut().filter(|b| !b.is_dir()) else { continue };
            let Some(hash) = b.hash else { continue };
            match (&i.local, &i.remote) {
                (Some(l), None) if !l.is_dir && l.size == b.local.size && !l.same_as(&b.local) => {
                    if self.hash_of(&i.path, l).await != Some(hash) {
                        continue;
                    }
                    b.local = l.clone();
                }
                (None, Some(r)) if !r.is_dir && r.size == b.remote.size && !r.unedited_since(&b.remote) && (limit == 0 || r.size <= limit) => {
                    // Costs what copying the file back would.
                    let same = r.size == 0 || matches!(self.client.hash_range(&self.remote_path(&i.path), 0, r.size - 1).await, Ok(RangeHash::Hashed(h)) if h == hash);
                    if !same {
                        continue;
                    }
                    b.remote = r.clone();
                }
                _ => continue,
            }
            self.journal.upsert(b)?;
        }
        Ok(())
    }

    /// True if both sides hold identical bytes; the row is then recorded.
    async fn compare(&self, item: &Item) -> Result<bool, RoundError> {
        let (Some(l), Some(r)) = (&item.local, &item.remote) else { return Ok(false) };
        let src = self.local_path(&item.path);
        let local_hash = local::blocking(move || local::hash_file(&src)).await?;
        let equal = if l.size == 0 {
            r.size == 0
        } else {
            match self.client.hash_range(&self.remote_path(&item.path), 0, l.size - 1).await? {
                RangeHash::Hashed(h) => h == local_hash,
                RangeHash::RangeIgnored => false,
            }
        };
        if equal {
            self.journal.upsert(&Row { path: item.path.clone(), local: l.clone(), remote: r.clone(), hash: Some(local_hash) })?;
            self.journal.remove_conflict(&item.path)?;
        }
        Ok(equal)
    }

    async fn delete_remote(&self, item: &Item) -> Result<(), RoundError> {
        let r = item.remote.as_ref().expect("remote delete has a remote side");
        // Nextcloud 35 answers 412 to If-Match on a collection DELETE, even with its current ETag.
        let if_match = if r.is_dir { None } else { r.etag.as_deref() };
        match self.client.delete(&self.remote_path(&item.path), if_match).await {
            Ok(_) => {}
            Err(e) if e.is_precondition_failed() => {
                self.journal.invalidate_dir(path::parent(&item.path))?;
                return Err(RoundError::Changed);
            }
            Err(e) => return Err(e.into()),
        }
        self.wrote(r.fileid.as_deref());
        self.gone_dirs.borrow_mut().retain(|p, _| !under_or_at(p, &item.path));
        self.journal.delete_subtree(&item.path)?;
        Ok(())
    }

    /// Deletes the synced entries in `dir` on the server. Folders holding excluded entries stay
    /// there and are forgotten here.
    async fn delete_synced(&self, dir: &str, d: &Discovery, by_path: &HashMap<&str, &Item>, report: &RefCell<Report>) -> Result<(), RoundError> {
        let mut gone: Option<String> = None;
        for r in self.journal.subtree(dir)? {
            if gone.as_ref().is_some_and(|g| under_or_at(&r.path, g)) || (r.is_dir() && d.excluded_remote.iter().any(|x| under_or_at(x, &r.path))) {
                continue;
            }
            let files = if r.is_dir() { self.journal.file_count(&r.path)? as u32 } else { 1 };
            self.delete_remote(by_path.get(r.path.as_str()).ok_or(RoundError::Changed)?).await?;
            let mut rc = report.borrow_mut();
            rc.remote_deletes += 1;
            rc.remote_deleted_files += files;
            rc.done.push((Done::DeletedRemote { dir: r.is_dir() }, r.path.clone()));
            gone = Some(r.path);
        }
        self.gone_dirs.borrow_mut().retain(|p, _| !under_or_at(p, dir));
        self.journal.delete_subtree(dir)?;
        self.journal.invalidate_dir(path::parent(dir))?;
        Ok(())
    }

    async fn trash(&self, rel: &str, p: &Path, is_dir: bool) -> Result<(), RoundError> {
        let file = gio::File::for_path(p);
        let Err(first) = file.trash_future(glib::Priority::DEFAULT).await else { return Ok(()) };
        if is_dir && access::is_empty(p) {
            return Ok(std::fs::remove_dir(p)?);
        }
        // The trash portal only takes files that can be opened for writing.
        let q = p.to_path_buf();
        let why = match local::blocking(move || access::make_writable(&q, is_dir)).await {
            Ok(true) => match file.trash_future(glib::Priority::DEFAULT).await {
                Ok(()) => return Ok(()),
                Err(e) => e.to_string(),
            },
            Ok(false) => first.to_string(),
            Err(e) => format!("{first} ({e})"),
        };
        if let Some(t) = access::changed_at(p) {
            self.trash_refused.borrow_mut().insert(rel.to_string(), (t, Instant::now()));
        }
        Err(RoundError::NoTrash(why))
    }

    async fn delete_local(&self, item: &Item) -> Result<(), RoundError> {
        let p = self.local_path(&item.path);
        let l = item.local.as_ref().expect("local delete has a local side");
        let trash = self.spec.borrow().trash_local_deletes && !self.past_trash.borrow_mut().remove(&item.path);
        if l.is_dir {
            let rows = self.journal.subtree(&item.path)?;
            if trash {
                if !self.subtree_unchanged(&rows)? {
                    return Err(RoundError::Changed);
                }
                self.trash(&item.path, &p, true).await?;
            } else {
                for r in rows.iter().rev() {
                    let rp = self.local_path(&r.path);
                    if r.is_dir() {
                        match std::fs::remove_dir(&rp) {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => {
                                self.clear_auto_removable(&rp, &r.path)?;
                                std::fs::remove_dir(&rp).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
                            }
                        }
                    } else {
                        match local::stat(&rp)? {
                            Some(LocalEntry::Item(c)) if c.same_as(&r.local) => std::fs::remove_file(&rp)?,
                            None => {}
                            _ => return Err(RoundError::Changed),
                        }
                    }
                }
            }
        } else {
            match local::stat(&p)? {
                Some(LocalEntry::Item(c)) if c.same_as(l) => {}
                None => {
                    self.journal.delete_subtree(&item.path)?;
                    return Ok(());
                }
                _ => return Err(RoundError::Changed),
            }
            if trash {
                self.trash(&item.path, &p, false).await?;
            } else {
                std::fs::remove_file(&p)?;
            }
        }
        self.journal.delete_subtree(&item.path)?;
        Ok(())
    }

    fn subtree_unchanged(&self, rows: &[Row]) -> Result<bool, RoundError> {
        for r in rows.iter().filter(|r| !r.is_dir()) {
            match local::stat(&self.local_path(&r.path))? {
                Some(LocalEntry::Item(c)) if c.same_as(&r.local) => {}
                None => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Removes leftovers that don't keep a deleted directory alive (temp files, auto-removable patterns).
    fn clear_auto_removable(&self, dir: &Path, rel: &str) -> Result<(), RoundError> {
        let Some(scan) = local::scan_dir(dir)? else { return Ok(()) };
        let rules = self.spec.borrow().rules.clone();
        for p in scan.partials {
            let _ = std::fs::remove_file(dir.join(p));
        }
        for (name, e) in scan.entries {
            let is_dir = matches!(&e, LocalEntry::Item(l) if l.is_dir);
            let reason = rules.reason(&HashSet::new(), &path::join(rel, &name), is_dir);
            if reason.is_some_and(|r| r.auto_removable()) {
                if is_dir { std::fs::remove_dir_all(dir.join(&name))? } else { std::fs::remove_file(dir.join(&name))? }
            }
        }
        // Last, and only when alone: anything left may be there because of it.
        let list = dir.join(NO_SYNC_FILENAME);
        if std::fs::read_dir(dir)?.count() == 1 && std::fs::symlink_metadata(&list).is_ok_and(|m| !m.is_dir()) {
            std::fs::remove_file(list)?;
        }
        Ok(())
    }

    /// Clears a conflict so the next round carries out the choice.
    pub async fn resolve(&self, rel: &str, how: Resolution) -> Result<(), RoundError> {
        let Some(c) = self.journal.conflict(rel)? else { return Ok(()) };
        if !Resolution::allowed_for(c.kind).contains(&how) {
            return Err(RoundError::ReadOnly(rel.to_string()));
        }
        if let Some(p) = self.away.borrow().keys().find(|p| under_or_at(rel, p)) {
            return Err(RoundError::Away(p.clone()));
        }
        let direction = self.spec.borrow().direction;
        let lp = self.local_path(rel);
        let local = match local::stat(&lp)? {
            Some(LocalEntry::Item(l)) => Some(l),
            _ => None,
        };
        let remote = self.client.stat(&self.remote_path(rel)).await?.map(|r| RemoteState::from(&r));
        let parent = path::parent(rel).to_string();

        if c.kind == ConflictKind::TypeMismatch || matches!(how, Resolution::KeepBoth | Resolution::KeepBothRenameRemote) {
            let stamp = || glib::DateTime::now_local().and_then(|t| t.format("%Y-%m-%d %H%M%S")).map(|s| s.to_string()).unwrap_or_default();
            match how {
                Resolution::KeepLocal => {
                    if let Some(r) = &remote {
                        self.client.delete(&self.remote_path(rel), if r.is_dir { None } else { r.etag.as_deref() }).await?;
                    }
                }
                Resolution::KeepRemote => {
                    if local.is_some() {
                        gio::File::for_path(&lp).trash_future(glib::Priority::DEFAULT).await.map_err(|e| std::io::Error::other(e.to_string()))?;
                    }
                }
                Resolution::KeepBoth => {
                    if local.is_some() {
                        std::fs::rename(&lp, local::conflicted_copy_path(&lp, &stamp()))?;
                    }
                }
                Resolution::KeepBothRenameRemote => {
                    if remote.is_some() {
                        let aside = local::conflicted_copy_path(std::path::Path::new(rel), &stamp());
                        let aside = aside.to_string_lossy();
                        self.client.move_to(&self.remote_path(rel), &self.remote_path(&aside), false).await?;
                    }
                }
            }
            self.journal.delete_subtree(rel)?;
        } else {
            let (Some(l), Some(r)) = (local, remote) else {
                self.journal.remove_conflict(rel)?;
                self.journal.invalidate_dir(&parent)?;
                return Ok(());
            };
            // The base is set so the next round sees exactly one side as changed. Keeping the
            // copy a one-way connection writes to records both sides as they are.
            let row = match (how, direction) {
                (Resolution::KeepLocal, Direction::DownloadOnly) | (Resolution::KeepRemote, Direction::UploadOnly) => {
                    Row { path: rel.into(), local: l, remote: r, hash: None }
                }
                (Resolution::KeepLocal, _) => Row { path: rel.into(), local: LocalState { mtime_ns: l.mtime_ns.wrapping_sub(1), ..l }, remote: r, hash: None },
                _ => Row { path: rel.into(), local: l, remote: RemoteState { etag: Some(String::new()), ..r }, hash: None },
            };
            self.journal.upsert(&row)?;
            self.journal.remove_conflict(rel)?;
        }
        self.journal.invalidate_dir(&parent)?;
        Ok(())
    }
}

pub use dav::Endpoint;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_conflict_refuses_keep_local() {
        let journal = Journal::open_in_memory().unwrap();
        journal.add_conflict("doc.txt", ConflictKind::ReadOnly, 1).unwrap();
        let client = Rc::new(DavClient::new(dav::Endpoint {
            files_url: "http://127.0.0.1:9/dav".into(),
            uploads_url: None,
            login: "x".into(),
            password: String::new().into(),
        }));
        let spec = ConnectionSpec {
            local_root: std::env::temp_dir(),
            remote_root: String::new(),
            direction: Direction::Both,
            rules: Rules::default(),
            names: NamePolicy::default(),
            no_access: None,
            trash_local_deletes: false,
        };
        let e = Engine::new(spec, journal, client, Tuning::default());
        let r = glib::MainContext::new().block_on(e.resolve("doc.txt", Resolution::KeepLocal));
        assert!(matches!(r, Err(RoundError::ReadOnly(_))), "{r:?}");
        assert!(e.journal().conflict("doc.txt").unwrap().is_some());
        assert_eq!(Resolution::allowed_for(ConflictKind::ReadOnly), [Resolution::KeepRemote, Resolution::KeepBoth]);
    }
}

