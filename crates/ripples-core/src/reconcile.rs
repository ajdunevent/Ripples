use std::collections::{BTreeMap, HashMap, HashSet};

use crate::dav::Precondition;
use crate::journal::ConflictKind;
use crate::model::{Direction, LocalState, RemoteState, Row};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Noop,
    /// Both sides agree; the journal row is refreshed from them.
    Record,
    Upload(Precondition),
    Download,
    MkdirRemote,
    MkdirLocal,
    DeleteRemote,
    /// Deletes what this device synced in a server folder and leaves its excluded entries.
    DeleteSynced,
    DeleteLocal,
    Forget,
    /// A folder deleted on the server that has to outlast the deletes inside it.
    KeepForNow,
    /// One-way connection: the surviving side changed after the other side deleted it.
    /// The row is dropped and the file left in place, untracked.
    Untrack,
    /// Same size on both sides; equal content is recorded, anything else becomes `conflict`.
    Compare { conflict: ConflictKind },
    Conflict(ConflictKind),
    /// Untracked on a one-way connection.
    LeaveAlone,
}

impl Decision {
    pub fn is_delete(&self) -> bool {
        matches!(self, Decision::DeleteRemote | Decision::DeleteLocal)
    }
}

fn upload_over(remote: Option<&RemoteState>) -> Decision {
    Decision::Upload(match remote.and_then(|r| r.etag.clone()) {
        Some(e) => Precondition::IfMatch(e),
        None => Precondition::IfNoneMatch,
    })
}

fn compare_or_conflict(l: &LocalState, r: &RemoteState, kind: ConflictKind) -> Decision {
    if l.size == r.size { Decision::Compare { conflict: kind } } else { Decision::Conflict(kind) }
}

pub fn decide(base: Option<&Row>, local: Option<&LocalState>, remote: Option<&RemoteState>, dir: Direction) -> Decision {
    use Decision::*;
    use Direction::*;

    // A type change on either side voids the base.
    let base = base.filter(|b| local.is_none_or(|l| l.is_dir == b.is_dir()) && remote.is_none_or(|r| r.is_dir == b.is_dir()));

    match (local, remote) {
        (Some(l), Some(r)) if l.is_dir != r.is_dir => return Conflict(ConflictKind::TypeMismatch),
        (None, None) => return if base.is_some() { Forget } else { Noop },
        _ => {}
    }

    let Some(b) = base else {
        return match (local, remote) {
            (Some(l), None) => match dir {
                Both | UploadOnly => if l.is_dir { MkdirRemote } else { Upload(Precondition::IfNoneMatch) },
                DownloadOnly => LeaveAlone,
            },
            (None, Some(r)) => match dir {
                Both | DownloadOnly => if r.is_dir { MkdirLocal } else { Download },
                UploadOnly => LeaveAlone,
            },
            (Some(l), Some(r)) => if l.is_dir { Record } else { compare_or_conflict(l, r, ConflictKind::BothNew) },
            (None, None) => unreachable!(),
        };
    };

    let lc = local.is_some_and(|l| !l.same_as(&b.local));
    let rc = remote.is_some_and(|r| !r.same_as(&b.remote));

    match (local, remote) {
        (Some(l), Some(r)) => {
            if l.is_dir {
                return Noop;
            }
            match (lc, rc, dir) {
                (false, false, _) => Noop,
                (true, false, Both | UploadOnly) => upload_over(remote),
                (true, false, DownloadOnly) => Download,
                (false, true, Both | DownloadOnly) => Download,
                (false, true, UploadOnly) => upload_over(remote),
                (true, true, Both) => compare_or_conflict(l, r, ConflictKind::BothChanged),
                (true, true, UploadOnly) => upload_over(remote),
                (true, true, DownloadOnly) => Download,
            }
        }
        (None, Some(r)) if dir != DownloadOnly && r.unedited_since(&b.remote) => DeleteRemote,
        (None, Some(r)) => match dir {
            Both if rc => if r.is_dir { MkdirLocal } else { Download },
            Both | UploadOnly if !rc => DeleteRemote,
            UploadOnly => Untrack,
            DownloadOnly => if r.is_dir { MkdirLocal } else { Download },
            Both => unreachable!(),
        },
        (Some(l), None) => match dir {
            Both if lc => if l.is_dir { MkdirRemote } else { Upload(Precondition::IfNoneMatch) },
            Both | DownloadOnly if !lc => DeleteLocal,
            DownloadOnly => Untrack,
            UploadOnly => if l.is_dir { MkdirRemote } else { Upload(Precondition::IfNoneMatch) },
            Both => unreachable!(),
        },
        (None, None) => unreachable!(),
    }
}

fn allows(perms: Option<&str>, flag: char) -> bool {
    perms.is_none_or(|p| p.contains(flag))
}

/// Applies Nextcloud's `oc:permissions` (W write, C create file, K create folder, D delete).
/// Unknown permissions allow everything. A local edit to a read-only file becomes a read-only
/// conflict; a refused remote delete restores the local copy; other refusals return `LeaveAlone`
/// with the reason.
pub fn apply_permissions(decision: Decision, own: Option<&str>, parent: Option<&str>, is_dir: bool) -> (Decision, Option<&'static str>) {
    match &decision {
        Decision::Upload(Precondition::IfMatch(_)) if !allows(own, 'W') => (Decision::Conflict(ConflictKind::ReadOnly), None),
        Decision::Compare { .. } if !allows(own, 'W') => (Decision::Compare { conflict: ConflictKind::ReadOnly }, None),
        Decision::Upload(Precondition::IfNoneMatch) if !allows(parent, 'C') => (Decision::LeaveAlone, Some("the server folder doesn't allow new files")),
        Decision::MkdirRemote if !allows(parent, 'K') => (Decision::LeaveAlone, Some("the server folder doesn't allow new folders")),
        Decision::DeleteRemote if !allows(own, 'D') => {
            (if is_dir { Decision::MkdirLocal } else { Decision::Download }, Some("can't be deleted on the server; restored"))
        }
        _ => (decision, None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub path: String,
    pub is_dir: bool,
    pub decision: Decision,
}

fn under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// Directory deletes stand only if every descendant is also deleted (or forgotten) and the
/// directory holds no excluded entries on this device; otherwise the directory is
/// restored, or untracked when restoring would write to a one-way connection's source side.
/// Standing directory deletes absorb their descendants' actions. A folder with nothing but
/// excluded entries stays on the side it is on without being created on the other.
pub fn rollup(plan: Vec<Planned>, keeps_remote: &HashSet<String>, keeps_local: &HashSet<String>, dir: Direction) -> Vec<Planned> {
    let mut map: BTreeMap<String, Planned> = plan.into_iter().map(|p| (p.path.clone(), p)).collect();
    let mut unseen: HashSet<String> = HashSet::new();
    for d in map.values().rev().filter(|p| p.is_dir && p.decision == Decision::MkdirLocal).map(|p| &p.path) {
        let mut inside = map.range(format!("{d}/")..format!("{d}0")).map(|(_, p)| &p.path).peekable();
        if (keeps_remote.contains(d) || inside.peek().is_some()) && inside.all(|p| unseen.contains(p)) {
            unseen.insert(d.clone());
        }
    }
    map.retain(|p, _| !unseen.contains(p));
    let mut dirs: Vec<String> = map.values().filter(|p| p.is_dir && p.decision.is_delete()).map(|p| p.path.clone()).collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.matches('/').count()));
    for d in dirs {
        let Some(me) = map.get(&d) else { continue };
        let remote_side = me.decision == Decision::DeleteRemote;
        let lo = format!("{d}/");
        let hi = format!("{d}0");
        let ok = map.range(lo.clone()..hi.clone()).all(|(_, p)| p.decision == me.decision || p.decision == Decision::Forget)
            && (remote_side || !keeps_local.contains(&d));
        if ok {
            let doomed: Vec<String> = map.range(lo..hi).map(|(k, _)| k.clone()).collect();
            for k in doomed {
                map.remove(&k);
            }
        } else {
            map.get_mut(&d).unwrap().decision = match (remote_side, dir) {
                (true, Direction::UploadOnly) | (false, Direction::DownloadOnly) => Decision::Untrack,
                (true, _) => Decision::MkdirLocal,
                (false, _) => Decision::MkdirRemote,
            };
        }
    }
    let mut dirs: Vec<String> = map.values().filter(|p| p.is_dir && p.decision == Decision::MkdirRemote).map(|p| p.path.clone()).collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.matches('/').count()));
    let mut stay: HashSet<String> = HashSet::new();
    for d in dirs {
        let inside: Vec<&Planned> = map.range(format!("{d}/")..format!("{d}0")).map(|(_, p)| p).collect();
        let only_excluded = (keeps_local.contains(&d) || inside.iter().any(|p| stay.contains(&p.path)))
            && inside.iter().all(|p| stay.contains(&p.path) || matches!(p.decision, Decision::DeleteLocal | Decision::Forget));
        if only_excluded {
            // Forgetting the folder would drop the rows its deletes still need.
            let deletes_left = inside.iter().any(|p| matches!(p.decision, Decision::DeleteLocal | Decision::KeepForNow));
            map.get_mut(&d).unwrap().decision = if deletes_left { Decision::KeepForNow } else { Decision::Forget };
            stay.insert(d);
        }
    }
    map.into_values().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    pub from: String,
    pub to: String,
    pub is_dir: bool,
}

/// Pairs local disappearances with local arrivals by inode. Files must also keep size and mtime.
/// `gone`: rows whose path vanished locally. `arrived`: local entries with no row.
pub fn pair_local_moves(gone: &[&Row], arrived: &[(&str, &LocalState)]) -> Vec<Move> {
    let mut by_inode: HashMap<u64, Vec<&Row>> = HashMap::new();
    for r in gone {
        by_inode.entry(r.local.inode).or_default().push(r);
    }
    let mut out = Vec::new();
    for (path, l) in arrived {
        let Some(cands) = by_inode.get_mut(&l.inode) else { continue };
        if let Some(i) = cands.iter().position(|r| r.local.is_dir == l.is_dir && (l.is_dir || r.local.same_as(l))) {
            let r = cands.swap_remove(i);
            out.push(Move { from: r.path.clone(), to: path.to_string(), is_dir: l.is_dir });
        }
    }
    drop_nested(out)
}

/// Pairs remote disappearances with remote arrivals by fileid. Files must also keep their ETag.
pub fn pair_remote_moves(gone: &[&Row], arrived: &[(&str, &RemoteState)]) -> Vec<Move> {
    let by_id: HashMap<&str, &Row> = gone.iter().filter_map(|r| r.remote.fileid.as_deref().map(|id| (id, *r))).collect();
    let mut out = Vec::new();
    for (path, r) in arrived {
        let Some(row) = r.fileid.as_deref().and_then(|id| by_id.get(id)) else { continue };
        if row.remote.is_dir == r.is_dir && (r.is_dir || row.remote.same_as(r)) {
            out.push(Move { from: row.path.clone(), to: path.to_string(), is_dir: r.is_dir });
        }
    }
    drop_nested(out)
}

/// A moved directory carries its descendants; their own pairings are implied.
fn drop_nested(mut moves: Vec<Move>) -> Vec<Move> {
    moves.sort_by(|a, b| a.from.cmp(&b.from));
    let mut out: Vec<Move> = Vec::new();
    for m in moves {
        if let Some(parent) = out.iter().find(|p| p.is_dir && under(&m.from, &p.from)) {
            let rel = &m.from[parent.from.len()..];
            if m.to == format!("{}{rel}", parent.to) {
                continue;
            }
        }
        out.push(m);
    }
    out
}

/// Files a plan would delete, counting directory deletes by their journal subtree.
pub fn deleted_file_count(plan: &[Planned], subtree_files: impl Fn(&str) -> u64) -> u64 {
    plan.iter().filter(|p| p.decision.is_delete()).map(|p| if p.is_dir { subtree_files(&p.path) } else { 1 }).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Decision::*;
    use Direction::*;

    fn lf(size: u64, mtime: i64) -> LocalState { LocalState { is_dir: false, size, mtime_ns: mtime, inode: 7 } }
    fn ld() -> LocalState { LocalState { is_dir: true, size: 0, mtime_ns: 1, inode: 9 } }
    fn rf(etag: &str, size: u64) -> RemoteState {
        RemoteState { is_dir: false, etag: Some(etag.into()), fileid: Some("f".into()), size, mtime: None, permissions: None }
    }
    fn rd(etag: &str) -> RemoteState { RemoteState { is_dir: true, etag: Some(etag.into()), fileid: Some("d".into()), size: 0, mtime: None, permissions: None } }
    fn base_file() -> Row { Row { path: "x".into(), local: lf(10, 100), remote: rf("e1", 10), hash: None } }
    fn base_dir() -> Row { Row { path: "d".into(), local: ld(), remote: rd("de"), hash: None } }
    fn im(e: &str) -> Decision { Upload(Precondition::IfMatch(e.into())) }
    fn inm() -> Decision { Upload(Precondition::IfNoneMatch) }

    #[test]
    fn untracked() {
        assert_eq!(decide(None, Some(&lf(1, 1)), None, Both), inm());
        assert_eq!(decide(None, Some(&lf(1, 1)), None, UploadOnly), inm());
        assert_eq!(decide(None, Some(&lf(1, 1)), None, DownloadOnly), LeaveAlone);
        assert_eq!(decide(None, None, Some(&rf("e", 1)), Both), Download);
        assert_eq!(decide(None, None, Some(&rf("e", 1)), UploadOnly), LeaveAlone);
        assert_eq!(decide(None, Some(&ld()), None, Both), MkdirRemote);
        assert_eq!(decide(None, Some(&ld()), None, DownloadOnly), LeaveAlone);
        assert_eq!(decide(None, None, Some(&rd("e")), Both), MkdirLocal);
        assert_eq!(decide(None, Some(&ld()), Some(&rd("e")), Both), Record);
        assert_eq!(decide(None, Some(&lf(5, 1)), Some(&rf("e", 5)), Both), Compare { conflict: ConflictKind::BothNew });
        assert_eq!(decide(None, Some(&lf(5, 1)), Some(&rf("e", 6)), UploadOnly), Conflict(ConflictKind::BothNew));
        assert_eq!(decide(None, Some(&lf(5, 1)), Some(&rd("e")), Both), Conflict(ConflictKind::TypeMismatch));
        assert_eq!(decide(None, None, None, Both), Noop);
    }

    #[test]
    fn tracked_files() {
        let b = base_file();
        let same_l = lf(10, 100);
        let new_l = lf(11, 200);
        let same_r = rf("e1", 10);
        let new_r = rf("e2", 12);
        assert_eq!(decide(Some(&b), Some(&same_l), Some(&same_r), Both), Noop);
        assert_eq!(decide(Some(&b), Some(&new_l), Some(&same_r), Both), im("e1"));
        assert_eq!(decide(Some(&b), Some(&new_l), Some(&same_r), DownloadOnly), Download);
        assert_eq!(decide(Some(&b), Some(&same_l), Some(&new_r), Both), Download);
        assert_eq!(decide(Some(&b), Some(&same_l), Some(&new_r), UploadOnly), im("e2"));
        assert_eq!(decide(Some(&b), Some(&new_l), Some(&new_r), Both), Conflict(ConflictKind::BothChanged));
        assert_eq!(decide(Some(&b), Some(&lf(12, 5)), Some(&new_r), Both), Compare { conflict: ConflictKind::BothChanged });
        assert_eq!(decide(Some(&b), Some(&new_l), Some(&new_r), UploadOnly), im("e2"));
        assert_eq!(decide(Some(&b), Some(&new_l), Some(&new_r), DownloadOnly), Download);
        let mut moved_inode = same_l.clone();
        moved_inode.inode = 8;
        assert_eq!(decide(Some(&b), Some(&moved_inode), Some(&same_r), Both), Noop);
    }

    #[test]
    fn deletes_and_restores() {
        let b = base_file();
        assert_eq!(decide(Some(&b), None, Some(&rf("e1", 10)), Both), DeleteRemote);
        assert_eq!(decide(Some(&b), None, Some(&rf("e2", 10)), Both), Download);
        assert_eq!(decide(Some(&b), None, Some(&rf("e1", 10)), UploadOnly), DeleteRemote);
        assert_eq!(decide(Some(&b), None, Some(&rf("e2", 10)), UploadOnly), Untrack);
        assert_eq!(decide(Some(&b), None, Some(&rf("e1", 10)), DownloadOnly), Download);
        assert_eq!(decide(Some(&b), Some(&lf(10, 100)), None, Both), DeleteLocal);
        assert_eq!(decide(Some(&b), Some(&lf(10, 101)), None, Both), inm());
        assert_eq!(decide(Some(&b), Some(&lf(10, 100)), None, DownloadOnly), DeleteLocal);
        assert_eq!(decide(Some(&b), Some(&lf(10, 101)), None, DownloadOnly), Untrack);
        assert_eq!(decide(Some(&b), Some(&lf(10, 100)), None, UploadOnly), inm());
        assert_eq!(decide(Some(&b), None, None, Both), Forget);
        let d = base_dir();
        assert_eq!(decide(Some(&d), None, Some(&rd("other")), Both), DeleteRemote);
        assert_eq!(decide(Some(&d), Some(&ld()), None, Both), DeleteLocal);
        assert_eq!(decide(Some(&d), None, Some(&rd("x")), DownloadOnly), MkdirLocal);
        assert_eq!(decide(Some(&d), Some(&ld()), None, UploadOnly), MkdirRemote);
        assert_eq!(decide(Some(&d), Some(&ld()), Some(&rd("x")), Both), Noop);
    }

    #[test]
    fn type_change_voids_base() {
        let b = base_file();
        assert_eq!(decide(Some(&b), Some(&ld()), None, Both), MkdirRemote);
        assert_eq!(decide(Some(&b), Some(&ld()), Some(&rf("e1", 10)), Both), Conflict(ConflictKind::TypeMismatch));
    }

    fn p(path: &str, is_dir: bool, d: Decision) -> Planned { Planned { path: path.into(), is_dir, decision: d } }

    #[test]
    fn rollup_collapses_and_restores() {
        let plan = vec![
            p("a", true, DeleteRemote),
            p("a/x", false, DeleteRemote),
            p("a/s", true, DeleteRemote),
            p("a/s/y", false, DeleteRemote),
            p("a/s/z", false, Forget),
            p("b", true, DeleteRemote),
            p("b/x", false, DeleteRemote),
            p("b/changed", false, Download),
            p("c", true, DeleteLocal),
            p("c/x", false, DeleteLocal),
            p("f", true, DeleteRemote),
            p("f/kept", false, Untrack),
            p("ab", false, Download),
        ];
        let out = rollup(plan, &HashSet::new(), &HashSet::new(), Both);
        assert_eq!(out, vec![
            p("a", true, DeleteRemote),
            p("ab", false, Download),
            p("b", true, MkdirLocal),
            p("b/changed", false, Download),
            p("b/x", false, DeleteRemote),
            p("c", true, DeleteLocal),
            p("f", true, MkdirLocal),
            p("f/kept", false, Untrack),
        ]);
    }

    #[test]
    fn deleting_beats_an_unedited_reupload() {
        let mut b = base_file();
        b.remote.mtime = Some(5);
        let again = RemoteState { etag: Some("e2".into()), ..b.remote.clone() };
        assert_eq!(decide(Some(&b), None, Some(&again), Both), DeleteRemote);
        assert_eq!(decide(Some(&b), None, Some(&RemoteState { mtime: Some(6), ..again.clone() }), Both), Download);
        assert_eq!(decide(Some(&b), None, Some(&RemoteState { size: 11, ..again.clone() }), Both), Download);
        assert_eq!(decide(Some(&b), None, Some(&again), DownloadOnly), Download);
    }

    #[test]
    fn folders_with_only_excluded_entries_stay_remote() {
        let keeps: HashSet<String> = ["a/s".to_string(), "b".to_string()].into();
        let plan = vec![p("a", true, MkdirLocal), p("a/s", true, MkdirLocal), p("b", true, MkdirLocal), p("b/x", false, Download), p("empty", true, MkdirLocal)];
        assert_eq!(rollup(plan, &keeps, &HashSet::new(), Both), vec![p("b", true, MkdirLocal), p("b/x", false, Download), p("empty", true, MkdirLocal)]);
        let out = rollup(vec![p("d", true, DeleteRemote), p("d/s", true, MkdirLocal), p("d/x", false, DeleteRemote)], &["d/s".to_string()].into(), &HashSet::new(), Both);
        assert_eq!(out, vec![p("d", true, DeleteRemote)]);
    }

    #[test]
    fn excluded_leftovers_stay_local() {
        let keeps: HashSet<String> = ["a/s".to_string(), "n".to_string()].into();
        let out = rollup(vec![p("a", true, DeleteLocal), p("a/x", false, DeleteLocal), p("a/s", true, DeleteLocal)], &HashSet::new(), &keeps, Both);
        assert_eq!(out, vec![p("a", true, KeepForNow), p("a/s", true, Forget), p("a/x", false, DeleteLocal)]);
        let out = rollup(vec![p("a", true, DeleteLocal), p("a/s", true, DeleteLocal), p("n", true, MkdirRemote)], &HashSet::new(), &keeps, Both);
        assert_eq!(out, vec![p("a", true, Forget), p("a/s", true, Forget), p("n", true, Forget)]);
        let out = rollup(vec![p("a", true, DeleteLocal), p("a/s", true, DeleteLocal), p("a/s/new", false, inm())], &HashSet::new(), &keeps, Both);
        assert_eq!(out, vec![p("a", true, MkdirRemote), p("a/s", true, MkdirRemote), p("a/s/new", false, inm())]);
    }

    #[test]
    fn nested_restore_propagates_up() {
        let plan = vec![
            p("a", true, DeleteRemote),
            p("a/s", true, DeleteRemote),
            p("a/s/new", false, Download),
        ];
        let out = rollup(plan.clone(), &HashSet::new(), &HashSet::new(), Both);
        assert_eq!(out[0], p("a", true, MkdirLocal));
        assert_eq!(out[1], p("a/s", true, MkdirLocal));
        let out = rollup(plan, &HashSet::new(), &HashSet::new(), UploadOnly);
        assert_eq!(out[0], p("a", true, Untrack));
        assert_eq!(out[1], p("a/s", true, Untrack));
    }

    #[test]
    fn local_moves() {
        let mut a = base_file();
        a.path = "dir/a.txt".into();
        a.local.inode = 50;
        let mut d = base_dir();
        d.path = "dir".into();
        d.local.inode = 60;
        let mut child = base_file();
        child.path = "dir/b.txt".into();
        child.local.inode = 61;
        let gone = vec![&a, &d, &child];
        let same_a = LocalState { inode: 50, ..a.local.clone() };
        let edited = LocalState { inode: 61, size: 99, ..child.local.clone() };
        let moved_dir = LocalState { inode: 60, ..d.local.clone() };
        let child_under = LocalState { inode: 61, ..child.local.clone() };
        let arrived = vec![("renamed.txt", &same_a), ("newdir", &moved_dir), ("newdir/b.txt", &child_under), ("other.txt", &edited)];
        let mv = pair_local_moves(&gone, &arrived);
        assert_eq!(mv, vec![
            Move { from: "dir".into(), to: "newdir".into(), is_dir: true },
            Move { from: "dir/a.txt".into(), to: "renamed.txt".into(), is_dir: false },
        ]);
    }

    #[test]
    fn remote_moves() {
        let mut a = base_file();
        a.path = "a.txt".into();
        a.remote.fileid = Some("11".into());
        let mut b = base_file();
        b.path = "b.txt".into();
        b.remote.fileid = Some("12".into());
        let gone = vec![&a, &b];
        let a2 = RemoteState { fileid: Some("11".into()), ..a.remote.clone() };
        let b2 = RemoteState { fileid: Some("12".into()), etag: Some("changed".into()), ..b.remote.clone() };
        let mv = pair_remote_moves(&gone, &[("sub/a.txt", &a2), ("b2.txt", &b2)]);
        assert_eq!(mv, vec![Move { from: "a.txt".into(), to: "sub/a.txt".into(), is_dir: false }]);
    }

    #[test]
    fn permissions() {
        let up = im("e");
        assert_eq!(apply_permissions(up.clone(), Some("RGDNV"), None, false), (Conflict(ConflictKind::ReadOnly), None));
        let cmp = Compare { conflict: ConflictKind::BothChanged };
        assert_eq!(apply_permissions(cmp.clone(), Some("RGDNV"), None, false).0, Compare { conflict: ConflictKind::ReadOnly });
        assert_eq!(apply_permissions(cmp.clone(), Some("RGDNVW"), None, false).0, cmp);
        assert_eq!(apply_permissions(up.clone(), Some("RGDNVW"), None, false).0, up);
        assert_eq!(apply_permissions(up.clone(), None, None, false).0, up);
        assert_eq!(apply_permissions(inm(), None, Some("RGDNVK"), false).0, LeaveAlone);
        assert_eq!(apply_permissions(inm(), None, Some("RGDNVCK"), false).0, inm());
        assert_eq!(apply_permissions(MkdirRemote, None, Some("RGDNVC"), true).0, LeaveAlone);
        assert_eq!(apply_permissions(DeleteRemote, Some("RGNVW"), None, false).0, Download);
        assert_eq!(apply_permissions(DeleteRemote, Some("RGNVCK"), None, true).0, MkdirLocal);
        assert_eq!(apply_permissions(DeleteRemote, Some("RGDNVW"), None, false).0, DeleteRemote);
        assert_eq!(apply_permissions(Download, Some(""), Some(""), false).0, Download);
    }

    #[test]
    fn delete_counting() {
        let plan = vec![p("a", true, DeleteRemote), p("b", false, DeleteLocal), p("c", false, Download)];
        assert_eq!(deleted_file_count(&plan, |d| if d == "a" { 40 } else { 0 }), 41);
    }
}
