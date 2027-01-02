//! Live engine scenarios. Same environment as dav_live.rs; works under ripples-next-test/.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use ripples_core::account::NamePolicy;
use ripples_core::dav::{DavClient, Endpoint, Precondition};
use ripples_core::engine::{ConnectionSpec, DeletedOn, Engine, Resolution, RoundOptions, Tuning};
use ripples_core::exclude::{GlobalPattern, Rules};
use ripples_core::journal::{Journal, SkipKind};
use ripples_core::model::Direction;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn client() -> Option<Rc<DavClient>> {
    let (url, user, pass) = (env("RIPPLES_DAV_URL")?, env("RIPPLES_DAV_USER")?, env("RIPPLES_DAV_PASS")?);
    Some(Rc::new(DavClient::new(Endpoint { files_url: url, uploads_url: env("RIPPLES_DAV_UPLOADS"), login: user, password: pass.into() })))
}

struct Fixture {
    client: Rc<DavClient>,
    local: PathBuf,
    remote: String,
}

impl Fixture {
    async fn new(tag: &str) -> Self {
        let client = client().unwrap();
        client.mkcol("ripples-next-test").await.unwrap();
        let remote = format!("ripples-next-test/eng {tag} ü-{}-{}", std::process::id(), glib::real_time());
        let local = std::env::temp_dir().join(format!("ripples-eng-{tag}-{}-{}", std::process::id(), glib::real_time()));
        std::fs::create_dir_all(&local).unwrap();
        Fixture { client, local, remote }
    }

    fn engine(&self, direction: Direction, tuning: Tuning, rules: Rules) -> Engine {
        self.engine_with(Journal::open_in_memory().unwrap(), direction, tuning, rules)
    }

    fn engine_with(&self, journal: Journal, direction: Direction, tuning: Tuning, rules: Rules) -> Engine {
        let spec = ConnectionSpec {
            local_root: self.local.clone(),
            remote_root: self.remote.clone(),
            direction,
            rules,
            names: NamePolicy { extensions: vec![".part".into()], names: vec![".htaccess".into()], ..Default::default() },
            no_access: None,
            trash_local_deletes: false,
        };
        Engine::new(spec, journal, self.client.clone(), tuning)
    }

    fn lp(&self, rel: &str) -> PathBuf {
        self.local.join(rel)
    }

    fn rp(&self, rel: &str) -> String {
        format!("{}/{rel}", self.remote)
    }

    fn write(&self, rel: &str, data: &str) {
        let p = self.lp(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    async fn put(&self, rel: &str, data: &str) {
        let tmp = std::env::temp_dir().join(format!("ripples-put-{}", std::process::id()));
        std::fs::write(&tmp, data).unwrap();
        self.client.put(&self.rp(rel), &tmp, data.len() as u64, None, &Precondition::None, &|_| {}).await.unwrap();
    }

    async fn remote_tree(&self) -> BTreeMap<String, Option<String>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![self.remote.clone()];
        while let Some(dir) = stack.pop() {
            for e in self.client.list(&dir).await.unwrap() {
                if e.path == dir {
                    continue;
                }
                let rel = e.path[self.remote.len() + 1..].to_string();
                if e.is_dir {
                    stack.push(e.path.clone());
                    out.insert(rel, None);
                } else {
                    let b = self.client.get_bytes(&e.path, 1 << 20).await.unwrap();
                    out.insert(rel, Some(String::from_utf8(b).unwrap()));
                }
            }
        }
        out
    }

    fn local_tree(&self) -> BTreeMap<String, Option<String>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<String>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().into_owned();
                if e.file_type().unwrap().is_dir() {
                    out.insert(rel, None);
                    walk(root, &e.path(), out);
                } else {
                    out.insert(rel, Some(std::fs::read_to_string(e.path()).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.local, &self.local, &mut out);
        out
    }

    async fn assert_in_sync(&self, ignore: &[&str]) {
        let keep = |m: BTreeMap<String, Option<String>>| -> BTreeMap<String, Option<String>> {
            m.into_iter().filter(|(k, _)| !ignore.iter().any(|i| k == i || k.ends_with(&format!("/{i}")))).collect()
        };
        let l = keep(self.local_tree());
        let r = keep(self.remote_tree().await);
        assert_eq!(l, r, "local vs remote");
    }

    async fn cleanup(self) {
        self.client.delete(&self.remote, None).await.unwrap();
        std::fs::remove_dir_all(&self.local).unwrap();
    }
}

fn instant() -> Tuning {
    Tuning { upload_quiet: Duration::ZERO, delete_settle: Duration::ZERO, ..Tuning::default() }
}

fn full() -> RoundOptions {
    RoundOptions { full_local_scan: true, ..Default::default() }
}

fn dirty(dirs: &[&str]) -> RoundOptions {
    RoundOptions { dirty: dirs.iter().map(|s| s.to_string()).collect::<HashSet<_>>(), ..Default::default() }
}

fn run<F: std::future::Future<Output = ()>>(f: F) {
    if client().is_none() {
        eprintln!("skipped: RIPPLES_DAV_URL/USER/PASS not set");
        return;
    }
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| ctx.block_on(f)).unwrap();
}

#[test]
fn two_way_lifecycle() {
    run(async {
        let f = Fixture::new("life").await;
        f.client.mkcol(&f.remote).await.unwrap();
        f.write("a.txt", "alpha");
        f.write("sub/b.txt", "bravo");
        f.write("sub/deep/c.txt", "charlie");
        std::fs::create_dir_all(f.lp("empty")).unwrap();
        f.client.mkcol(&f.rp("rsub")).await.unwrap();
        f.put("r.txt", "romeo").await;
        f.put("rsub/x.txt", "xray").await;
        let e = f.engine(Direction::Both, instant(), Rules::default());

        let r = e.round(&full()).await.unwrap();
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!((r.uploads, r.downloads), (3, 2), "{r:?}");
        f.assert_in_sync(&[]).await;
        let r = e.round(&full()).await.unwrap();
        assert!(!r.changed_anything(), "{r:?}");
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert!(!r.changed_anything(), "{r:?}");

        f.write("a.txt", "alpha 2");
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.uploads, 1, "{r:?}");
        f.put("rsub/x.txt", "xray 2").await;
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(r.downloads, 1, "{r:?}");
        f.assert_in_sync(&[]).await;

        std::fs::remove_file(f.lp("sub/deep/c.txt")).unwrap();
        std::fs::remove_dir(f.lp("empty")).unwrap();
        let r = e.round(&dirty(&["", "sub/deep"])).await.unwrap();
        assert_eq!(r.remote_deletes, 2, "{r:?}");
        f.client.delete(&f.rp("rsub"), None).await.unwrap();
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(r.local_deletes, 1, "{r:?}");
        f.assert_in_sync(&[]).await;

        std::fs::rename(f.lp("sub"), f.lp("sub2")).unwrap();
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.moves.len(), 1, "{r:?}");
        assert_eq!((r.uploads, r.remote_deletes), (0, 0), "{r:?}");
        let has_fileids = f.client.stat(&f.rp("r.txt")).await.unwrap().unwrap().fileid.is_some();
        f.client.move_to(&f.rp("r.txt"), &f.rp("sub2/r2.txt"), false).await.unwrap();
        let r = e.round(&RoundOptions::default()).await.unwrap();
        if has_fileids {
            assert_eq!(r.moves.len(), 1, "{r:?}");
            assert_eq!((r.downloads, r.local_deletes), (0, 0), "{r:?}");
        } else {
            assert_eq!((r.downloads, r.local_deletes), (1, 1), "{r:?}");
        }
        f.assert_in_sync(&[]).await;
        let r = e.round(&full()).await.unwrap();
        assert!(!r.changed_anything(), "{r:?}");

        f.write("a.txt", "local edit");
        f.put("a.txt", "remote edit!").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.new_conflicts, ["a.txt"], "{r:?}");
        let r = e.round(&full()).await.unwrap();
        assert!(!r.changed_anything() && r.new_conflicts.is_empty(), "{r:?}");
        e.resolve("a.txt", Resolution::KeepBoth).await.unwrap();
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!((r.uploads, r.downloads), (1, 1), "{r:?}");
        assert!(e.journal().conflicts().unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(f.lp("a.txt")).unwrap(), "remote edit!");
        f.assert_in_sync(&[]).await;

        f.write("sub2/b.txt", "local wins");
        f.put("sub2/b.txt", "remote loses").await;
        e.round(&dirty(&["sub2"])).await.unwrap();
        e.resolve("sub2/b.txt", Resolution::KeepLocal).await.unwrap();
        let r = e.round(&dirty(&["sub2"])).await.unwrap();
        assert_eq!(r.uploads, 1, "{r:?}");
        f.write("sub2/r2.txt", "local loses");
        f.put("sub2/r2.txt", "remote wins").await;
        e.round(&dirty(&["sub2"])).await.unwrap();
        e.resolve("sub2/r2.txt", Resolution::KeepRemote).await.unwrap();
        let r = e.round(&dirty(&["sub2"])).await.unwrap();
        assert_eq!(r.downloads, 1, "{r:?}");
        f.assert_in_sync(&[]).await;
        assert_eq!(std::fs::read_to_string(f.lp("sub2/b.txt")).unwrap(), "local wins");
        assert_eq!(std::fs::read_to_string(f.lp("sub2/r2.txt")).unwrap(), "remote wins");

        f.write("sub2/rr.txt", "stays here");
        f.put("sub2/rr.txt", "moves aside").await;
        e.round(&dirty(&["sub2"])).await.unwrap();
        e.resolve("sub2/rr.txt", Resolution::KeepBothRenameRemote).await.unwrap();
        let r = e.round(&dirty(&["sub2"])).await.unwrap();
        assert_eq!((r.uploads, r.downloads), (1, 1), "{r:?}");
        f.assert_in_sync(&[]).await;
        assert_eq!(std::fs::read_to_string(f.lp("sub2/rr.txt")).unwrap(), "stays here");
        let aside: Vec<_> = std::fs::read_dir(f.lp("sub2")).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("rr (conflicted copy")).collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(std::fs::read_to_string(f.lp(&format!("sub2/{}", aside[0]))).unwrap(), "moves aside");

        f.write("c.txt", "aaaa");
        f.put("c.txt", "bbbb").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.new_conflicts, ["c.txt"], "{r:?}");
        f.write("c.txt", "bbbb");
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.resolved_conflicts, ["c.txt"], "identical sides end the conflict: {r:?}");
        f.write("d.txt", "local d");
        f.put("d.txt", "remote d!").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.new_conflicts, ["d.txt"], "{r:?}");
        let r = e.round(&full()).await.unwrap();
        assert!(r.resolved_conflicts.is_empty() && r.new_conflicts.is_empty(), "an unlisted side isn't a deletion: {r:?}");
        std::fs::remove_file(f.lp("d.txt")).unwrap();
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!((r.resolved_conflicts.as_slice(), r.downloads), (&["d.txt".to_string()][..], 1), "{r:?}");
        assert!(e.journal().conflicts().unwrap().is_empty());

        f.put("ro.txt", "v1").await;
        e.round(&dirty(&[""])).await.unwrap();
        let mut perm = std::fs::metadata(f.lp("ro.txt")).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(f.lp("ro.txt"), perm).unwrap();
        f.put("ro.txt", "v2 from server").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.new_conflicts, ["ro.txt"], "{r:?}");
        assert!(e.resolve("ro.txt", Resolution::KeepRemote).await.is_err());
        e.resolve("ro.txt", Resolution::KeepLocal).await.unwrap();
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.uploads, 1, "{r:?}");
        assert_eq!(std::fs::read_to_string(f.lp("ro.txt")).unwrap(), "v1");

        f.write("same.txt", "identical");
        f.put("same.txt", "identical").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert!(r.new_conflicts.is_empty() && r.recorded == 1, "{r:?}");

        std::fs::remove_file(f.lp("same.txt")).unwrap();
        f.put("same.txt", "edited remotely").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!((r.downloads, r.remote_deletes), (1, 0), "{r:?}");
        f.assert_in_sync(&[]).await;

        f.cleanup().await;
    });
}

#[test]
fn shared_no_sync_lines() {
    run(async {
        let a = Fixture::new("shared").await;
        let b = Fixture { client: a.client.clone(), local: a.local.with_extension("b"), remote: a.remote.clone() };
        std::fs::create_dir_all(&b.local).unwrap();
        let (ea, eb) = (a.engine(Direction::Both, instant(), Rules::default()), b.engine(Direction::DownloadOnly, instant(), Rules::default()));
        let list = |f: &Fixture, p: &str| std::fs::read_to_string(f.lp(p)).ok();
        let server = |t: &BTreeMap<String, Option<String>>, p: &str| t.get(p).cloned().flatten();
        // A new folder's lines reach the server once it exists, and so the other device's copy of it.
        a.write("p/.no-sync", "keys\n/ target\n");
        a.write("p/keys", "k");
        a.write("p/target/o", "o");
        a.write("p/src", "s");
        for i in 0..20 {
            a.write(&format!("other/{i}"), "o");
        }
        let r = ea.round(&full()).await.unwrap();
        assert!(r.dirty_again.contains("p"), "{r:?}");
        ea.round(&RoundOptions { dirty: r.dirty_again, ..Default::default() }).await.unwrap();
        let t = a.remote_tree().await;
        assert_eq!(server(&t, "p/.no-sync").as_deref(), Some("target\n"));
        assert!(!t.contains_key("p/target") && !t.contains_key("p/keys") && t.contains_key("p/src"), "{t:?}");
        let r = eb.round(&full()).await.unwrap();
        eb.round(&RoundOptions { dirty: r.dirty_again, ..Default::default() }).await.unwrap();
        assert_eq!(list(&b, "p/.no-sync").as_deref(), Some("/ target\n"));

        // A one-way device adds one and drops one.
        b.write("p/.no-sync", "# b\n/ out\nmine\n");
        b.write("p/out/x", "x");
        eb.round(&dirty(&["p"])).await.unwrap();
        assert_eq!(server(&a.remote_tree().await, "p/.no-sync").as_deref(), Some("out\n"));
        ea.round(&RoundOptions::default()).await.unwrap();
        ea.round(&full()).await.unwrap();
        assert_eq!(list(&a, "p/.no-sync").as_deref(), Some("keys\n/ out\n"));
        let t = a.remote_tree().await;
        assert!(t.contains_key("p/target/o") && !t.contains_key("p/out"), "{t:?}");

        // Taking the mark away keeps the name to this device.
        a.write("p/.no-sync", "keys\nout\n");
        ea.round(&dirty(&["p"])).await.unwrap();
        assert_eq!(server(&a.remote_tree().await, "p/.no-sync").as_deref(), Some(""));
        eb.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(list(&b, "p/.no-sync").as_deref(), Some("# b\nmine\n"));

        // A list deleted as a whole comes back, on either side.
        a.write("p/.no-sync", "/ log\n");
        ea.round(&dirty(&["p"])).await.unwrap();
        std::fs::remove_file(a.lp("p/.no-sync")).unwrap();
        ea.round(&dirty(&["p"])).await.unwrap();
        assert_eq!(list(&a, "p/.no-sync").as_deref(), Some("/ log\n"));
        a.client.delete(&a.rp("p/.no-sync"), None).await.unwrap();
        ea.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(server(&a.remote_tree().await, "p/.no-sync").as_deref(), Some("log\n"));

        // Lists go along with their folder, and stay while something they list is there.
        b.write("p/.no-sync", "# b\n/ log\nmine\n");
        b.write("p/mine", "m");
        let _ = std::fs::remove_dir_all(b.lp("p/out"));
        eb.round(&full()).await.unwrap();
        std::fs::remove_dir_all(a.lp("p")).unwrap();
        for _ in 0..2 { ea.round(&full()).await.unwrap(); }
        assert!(ea.held().is_empty(), "{:?}", ea.held());
        assert!(!a.remote_tree().await.contains_key("p"), "{:?}", a.remote_tree().await);
        for _ in 0..2 { eb.round(&full()).await.unwrap(); }
        assert_eq!(list(&b, "p/.no-sync").as_deref(), Some("# b\n/ log\nmine\n"), "{:?}", b.local_tree());
        assert!(b.lp("p/mine").exists() && !b.lp("p/src").exists(), "{:?}", b.local_tree());
        b.client.mkcol(&b.rp("z")).await.unwrap();
        b.put("z/f", "f").await;
        eb.round(&RoundOptions::default()).await.unwrap();
        b.write("z/.no-sync", "# b\nmine\n");
        eb.round(&full()).await.unwrap();
        b.client.delete(&b.rp("z"), None).await.unwrap();
        for _ in 0..2 {
            eb.round(&full()).await.unwrap();
        }
        assert!(!b.lp("z").exists(), "{:?}", b.local_tree());

        // A list made on the server by hand keeps its comments.
        a.client.mkcol(&a.rp("q")).await.unwrap();
        a.put("q/.no-sync", "# by hand\nx\n").await;
        let r = ea.round(&RoundOptions::default()).await.unwrap();
        ea.round(&RoundOptions { dirty: r.dirty_again, ..Default::default() }).await.unwrap();
        a.write("q/.no-sync", "/ x\n/ y\n");
        ea.round(&dirty(&["q"])).await.unwrap();
        assert_eq!(server(&a.remote_tree().await, "q/.no-sync").as_deref(), Some("# by hand\nx\ny\n"));
        std::fs::remove_dir_all(&b.local).unwrap();
        a.cleanup().await;
    });
}

#[test]
fn no_sync_survives_restart() {
    run(async {
        let f = Fixture::new("nosync").await;
        let db = f.local.with_extension("db");
        let engine = |f: &Fixture| f.engine_with(Journal::open(&db).unwrap(), Direction::Both, instant(), Rules::default());
        f.client.mkcol(&f.remote).await.unwrap();
        f.client.mkcol(&f.rp("srv")).await.unwrap();
        f.put("srv/.no-sync", "build\n").await;
        f.write("dev/.no-sync", "cache\n");
        let e = engine(&f);
        e.round(&full()).await.unwrap();
        drop(e);

        f.write("srv/build/x.txt", "local only");
        f.client.mkcol(&f.rp("dev")).await.ok();
        f.client.mkcol(&f.rp("dev/cache")).await.unwrap();
        f.put("dev/cache/y.txt", "remote only").await;
        let e = engine(&f);
        e.round(&full()).await.unwrap();
        e.round(&RoundOptions::default()).await.unwrap();
        let remote = f.remote_tree().await;
        assert!(!remote.contains_key("srv/build"), "{remote:?}");
        assert!(!f.lp("dev/cache").exists(), "{:?}", f.local_tree());

        f.write("dev/.no-sync", "other\n");
        e.round(&dirty(&["dev"])).await.unwrap();
        assert_eq!(std::fs::read_to_string(f.lp("dev/cache/y.txt")).ok().as_deref(), Some("remote only"), "{:?}", f.local_tree());
        f.put("srv/.no-sync", "other\n").await;
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert!(r.remote_no_sync.iter().any(|(d, n)| d == "srv" && n.contains("other")), "{:?}", r.remote_no_sync);
        e.round(&RoundOptions::default()).await.unwrap();
        let remote = f.remote_tree().await;
        assert_eq!(remote.get("srv/build/x.txt"), Some(&Some("local only".to_string())), "{remote:?}");
        drop(e);
        let _ = std::fs::remove_file(&db);
        f.cleanup().await;
    });
}

#[test]
fn guards_and_exclusions() {
    run(async {
        let f = Fixture::new("guard").await;
        for i in 0..5 {
            f.write(&format!("f{i}.txt"), &format!("file {i}"));
        }
        f.write(".no-sync", "secret.txt\n");
        f.write("secret.txt", "do not upload");
        f.write("scratch.tmp", "tmp");
        f.write("keep/.DS_Store", "junk");
        f.write("keep/k.txt", "k");
        let rules = Rules { global: vec![GlobalPattern { pattern: "*.tmp".into(), auto_removable: false }, GlobalPattern { pattern: ".DS_Store".into(), auto_removable: true }], ..Rules::default() };
        f.write("draft.PART", "refused by name");
        let e = f.engine(Direction::Both, Tuning { delete_settle: Duration::from_secs(2), ..instant() }, rules);
        let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let seen = seen.clone();
            e.set_progress_handler(move |p| seen.borrow_mut().push(p.clone()));
        }
        let r = e.round(&full()).await.unwrap();
        assert_eq!(r.uploads, 6, "{r:?}");
        assert_eq!(r.skipped.len(), 1, "{r:?}");
        assert_eq!((r.skipped[0].path.as_str(), r.skipped[0].kind), ("draft.PART", SkipKind::Name));
        f.put("remote-only.txt", "x").await;
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(r.skipped.len(), 1, "a round that doesn't scan locally keeps the skip: {r:?}");
        std::fs::remove_file(f.lp("draft.PART")).unwrap();
        std::fs::remove_file(f.lp("remote-only.txt")).unwrap();
        f.client.delete(&f.rp("remote-only.txt"), None).await.unwrap();
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert!(r.skipped.is_empty(), "{r:?}");
        let done: Vec<_> = seen.borrow().iter().filter(|p| p.upload && p.done == p.total).map(|p| p.path.clone()).collect();
        assert_eq!(done.len(), 6, "{:?}", seen.borrow());
        let remote = f.remote_tree().await;
        assert!(!remote.contains_key("secret.txt") && !remote.contains_key("scratch.tmp") && !remote.contains_key(".no-sync") && !remote.contains_key("keep/.DS_Store"), "{remote:?}");

        f.client.delete(&f.rp("keep"), None).await.unwrap();
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(r.local_deletes, 0, "settle gate: {r:?}");
        assert!(r.retry_after.is_some());
        glib::timeout_future(Duration::from_millis(2100)).await;
        let r = e.round(&RoundOptions::default()).await.unwrap();
        assert_eq!(r.local_deletes, 1, "{r:?}");
        assert!(!f.lp("keep").exists(), "auto-removable leftover kept the directory");

        for i in 0..5 {
            std::fs::remove_file(f.lp(&format!("f{i}.txt"))).unwrap();
        }
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.remote_deletes, 0);
        glib::timeout_future(Duration::from_millis(2100)).await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.held_deletes.iter().map(|h| h.files).sum::<u64>(), 5, "{r:?}");
        assert_eq!(r.remote_deletes, 0);
        let r = e.round(&RoundOptions { restore_deletes: vec!["f0.txt".into(), "f1.txt".into()], approve_deletes: vec!["f2.txt".into()], ..dirty(&[""]) }).await.unwrap();
        assert_eq!(r.remote_deletes, 1, "{r:?}");
        assert_eq!(r.held_deletes.len(), 2, "undecided deletes stay held below the threshold: {r:?}");
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.downloads, 2, "{r:?}");
        let r = e.round(&RoundOptions { restore_deletes: vec!["".into()], ..dirty(&[""]) }).await.unwrap();
        assert!(r.held_deletes.is_empty(), "{r:?}");
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.downloads, 2, "{r:?}");
        for i in [0, 1, 3, 4] {
            std::fs::remove_file(f.lp(&format!("f{i}.txt"))).unwrap();
        }
        e.round(&dirty(&[""])).await.unwrap();
        glib::timeout_future(Duration::from_millis(2100)).await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.held_deletes.iter().map(|h| h.files).sum::<u64>(), 4, "{r:?}");
        let r = e.round(&RoundOptions { approve_deletes: vec!["".into()], ..dirty(&[""]) }).await.unwrap();
        assert_eq!(r.remote_deletes, 4, "{r:?}");
        f.assert_in_sync(&[".no-sync", "secret.txt", "scratch.tmp", "draft.PART"]).await;

        f.write("big/keep/a.txt", "keep me");
        f.write("big/drop/b.txt", "drop me");
        e.round(&dirty(&["", "big", "big/keep", "big/drop"])).await.unwrap();
        std::fs::remove_dir_all(f.lp("big")).unwrap();
        e.round(&dirty(&[""])).await.unwrap();
        glib::timeout_future(Duration::from_millis(2100)).await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.held_deletes.len(), 1, "{r:?}");
        assert_eq!((r.held_deletes[0].path.as_str(), r.held_deletes[0].files, r.held_deletes[0].deleted_on), ("big", 2, DeletedOn::Local));
        let mut r = e.round(&RoundOptions { approve_deletes: vec!["big/drop".into()], restore_deletes: vec!["big/keep".into()], ..dirty(&[""]) }).await.unwrap();
        for _ in 0..4 {
            if r.held_deletes.is_empty() && r.retry_after.is_none() && f.lp("big/keep/a.txt").exists() {
                break;
            }
            glib::timeout_future(Duration::from_millis(1100)).await;
            r = e.round(&dirty(&["", "big"])).await.unwrap();
        }
        assert_eq!(std::fs::read_to_string(f.lp("big/keep/a.txt")).unwrap(), "keep me");
        assert!(r.held_deletes.is_empty(), "{r:?}");
        assert!(f.client.stat(&f.rp("big/drop")).await.unwrap().is_none(), "approved folder still on the server");

        f.write("slow.bin", &"z".repeat(256 * 1024));
        f.client.rate_limit().set_kib_per_sec(64);
        let t = std::time::Instant::now();
        let r = e.round(&dirty(&[""])).await.unwrap();
        f.client.rate_limit().set_kib_per_sec(0);
        assert_eq!(r.uploads, 1, "{r:?}");
        assert!(t.elapsed() >= Duration::from_millis(2500), "rate limit not applied: {:?}", t.elapsed());
        f.cleanup().await;
    });
}

#[test]
fn one_way() {
    run(async {
        let f = Fixture::new("oneway").await;
        f.client.mkcol(&f.remote).await.unwrap();
        f.put("server.txt", "from server").await;
        f.write("local.txt", "from laptop");
        let e = f.engine(Direction::DownloadOnly, instant(), Rules::default());
        let r = e.round(&full()).await.unwrap();
        assert_eq!((r.downloads, r.uploads, r.local_deletes), (1, 0, 0), "{r:?}");
        assert_eq!(r.skipped.iter().map(|s| (s.path.as_str(), s.kind)).collect::<Vec<_>>(), [("local.txt", SkipKind::OneWay)]);
        assert!(f.lp("local.txt").exists());
        f.write("server.txt", "local edit gets replaced");
        f.put("server.txt", "server v2").await;
        let r = e.round(&dirty(&[""])).await.unwrap();
        assert_eq!(r.downloads, 1, "{r:?}");
        assert_eq!(std::fs::read_to_string(f.lp("server.txt")).unwrap(), "server v2");
        f.cleanup().await;
    });
}
