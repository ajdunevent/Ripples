//! Live WebDAV scenario. Skipped unless RIPPLES_DAV_URL, RIPPLES_DAV_USER, and RIPPLES_DAV_PASS
//! are set. RIPPLES_DAV_UPLOADS enables the chunking v2 part. Works under ripples-next-test/.

use std::cell::Cell;
use std::future::Future;

use gio::prelude::*;
use std::path::PathBuf;
use std::rc::Rc;

use ripples_core::dav::{DavClient, DavError, Endpoint, Mkcol, Precondition, RangeHash};

fn env(k: &str) -> Option<String> { std::env::var(k).ok().filter(|v| !v.is_empty()) }

fn tmpdir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("ripples-dav-test-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn pattern(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2654435761) | 1;
    (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect()
}

#[test]
fn live_scenario() {
    let (Some(url), Some(user), Some(pass)) = (env("RIPPLES_DAV_URL"), env("RIPPLES_DAV_USER"), env("RIPPLES_DAV_PASS")) else {
        eprintln!("skipped: RIPPLES_DAV_URL/USER/PASS not set");
        return;
    };
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| ctx.block_on(run(url, user, pass, env("RIPPLES_DAV_UPLOADS")))).unwrap();
}

async fn run(url: String, user: String, pass: String, uploads: Option<String>) {
    let c = DavClient::new(Endpoint { files_url: url, uploads_url: uploads, login: user, password: pass.into() });
    let tmp = tmpdir();
    let base = "ripples-next-test".to_string();
    c.mkcol(&base).await.unwrap();
    let dir = format!("{base}/run-{}-{}", std::process::id(), glib::real_time());
    let p = |n: &str| format!("{dir}/{n}");

    assert!(matches!(c.mkcol(&dir).await.unwrap(), Mkcol::Created(_)));
    assert_eq!(c.mkcol(&dir).await.unwrap(), Mkcol::Exists);
    let l = c.list(&dir).await.unwrap();
    assert_eq!(l.len(), 1, "{l:?}");
    assert!(l[0].is_dir && l[0].path == dir);

    let data = pattern(300_000, 1);
    let src = tmp.join("a.bin");
    std::fs::write(&src, &data).unwrap();
    let calls = Rc::new(Cell::new(0u64));
    let cb = { let c = calls.clone(); move |n: u64| c.set(n) };
    let r1 = c.put(&p("a b&c.bin"), &src, data.len() as u64, Some(1_700_000_000), &Precondition::IfNoneMatch, &cb).await.unwrap();
    assert_eq!(calls.get(), data.len() as u64);
    println!("put: {r1:?}");
    let e = c.put(&p("a b&c.bin"), &src, data.len() as u64, None, &Precondition::IfNoneMatch, &|_| {}).await.unwrap_err();
    assert!(e.is_precondition_failed(), "{e}");
    let e = c.put(&p("a b&c.bin"), &src, data.len() as u64, None, &Precondition::IfMatch("nope".into()), &|_| {}).await.unwrap_err();
    assert!(e.is_precondition_failed(), "{e}");

    let st = c.stat(&p("a b&c.bin")).await.unwrap().unwrap();
    assert_eq!(st.size, data.len() as u64);
    assert!(!st.is_dir);
    if let Some(t) = &r1.etag { assert_eq!(st.etag.as_ref(), Some(t)); }
    if r1.mtime_accepted { assert_eq!(st.mtime, Some(1_700_000_000)); }
    let etag = st.etag.clone().unwrap();

    let data2 = pattern(400_000, 2);
    std::fs::write(&src, &data2).unwrap();
    c.put(&p("a b&c.bin"), &src, data2.len() as u64, None, &Precondition::IfMatch(etag.clone()), &|_| {}).await.unwrap();
    let st = c.stat(&p("a b&c.bin")).await.unwrap().unwrap();
    assert_ne!(st.etag.as_deref(), Some(etag.as_str()));
    let etag = st.etag.unwrap();

    let dest = gio::File::for_path(tmp.join("down.bin"));
    let g = c.get(&p("a b&c.bin"), &dest, None, &|_| {}).await.unwrap();
    assert_eq!(std::fs::read(dest.path().unwrap()).unwrap(), data2);
    assert!(!g.resumed);
    assert_eq!(g.etag.as_deref(), Some(etag.as_str()));

    std::fs::write(dest.path().unwrap(), &data2[..123_456]).unwrap();
    let g = c.get(&p("a b&c.bin"), &dest, Some(&etag), &|_| {}).await.unwrap();
    assert!(g.resumed, "server did not honor Range/If-Range");
    assert_eq!(std::fs::read(dest.path().unwrap()).unwrap(), data2);

    std::fs::write(dest.path().unwrap(), &data[..123_456]).unwrap();
    match c.get(&p("a b&c.bin"), &dest, Some("stale"), &|_| {}).await {
        Ok(g) => { assert!(!g.resumed); assert_eq!(std::fs::read(dest.path().unwrap()).unwrap(), data2); }
        Err(DavError::Changed { .. }) => {}
        Err(e) => panic!("{e}"),
    }

    let h = c.hash_range(&p("a b&c.bin"), 1000, 99_999).await.unwrap();
    assert_eq!(h, RangeHash::Hashed(xxhash_rust::xxh3::xxh3_64(&data2[1000..100_000])));

    c.move_to(&p("a b&c.bin"), &p("moved ü.bin"), false).await.unwrap();
    assert!(c.stat(&p("a b&c.bin")).await.unwrap().is_none());
    c.mkcol(&p("sub")).await.unwrap();
    let names: Vec<_> = c.list(&dir).await.unwrap().into_iter().map(|e| (e.path, e.is_dir)).collect();
    assert!(names.contains(&(p("moved ü.bin"), false)) && names.contains(&(p("sub"), true)), "{names:?}");

    if c.supports_chunking() {
        let big = pattern(12 * 1024 * 1024 + 777, 3);
        let bsrc = tmp.join("big.bin");
        std::fs::write(&bsrc, &big).unwrap();
        let tid = format!("ripples-test-{}", glib::real_time());
        let chunk = 5 * 1024 * 1024;
        let seen = Rc::new(Cell::new(0u64));
        {
            let s = seen.clone();
            let cb = move |n: u64| s.set(n);
            let target = p("big.bin");
            let fut = c.put_chunked(&target, &bsrc, big.len() as u64, None, &Precondition::IfNoneMatch, &tid, chunk, &cb);
            let watch = async { while seen.get() <= chunk { glib::timeout_future(std::time::Duration::from_millis(20)).await; } };
            let mut fut = std::pin::pin!(fut);
            let mut watch = std::pin::pin!(watch);
            std::future::poll_fn(|cx| {
                if let std::task::Poll::Ready(r) = fut.as_mut().poll(cx) { panic!("finished before interrupt: {r:?}"); }
                watch.as_mut().poll(cx)
            }).await;
        }
        let first = Rc::new(Cell::new(None::<u64>));
        let cb = { let f = first.clone(); move |n: u64| if f.get().is_none() { f.set(Some(n)) } };
        let r = c.put_chunked(&p("big.bin"), &bsrc, big.len() as u64, Some(1_700_000_000), &Precondition::IfNoneMatch, &tid, chunk, &cb).await.unwrap();
        println!("chunked: {r:?}, resumed from {:?}", first.get());
        assert!(first.get().unwrap() >= chunk, "did not resume");
        let st = c.stat(&p("big.bin")).await.unwrap().unwrap();
        assert_eq!(st.size, big.len() as u64);
        let h = c.hash_range(&p("big.bin"), 0, big.len() as u64 - 1).await.unwrap();
        assert_eq!(h, RangeHash::Hashed(xxhash_rust::xxh3::xxh3_64(&big)));
        let e = c.put_chunked(&p("big.bin"), &bsrc, big.len() as u64, None, &Precondition::IfMatch("nope".into()), &format!("{tid}-b"), chunk, &|_| {}).await.unwrap_err();
        assert!(e.is_precondition_failed(), "{e}");
        c.discard_chunks(&format!("{tid}-b")).await.unwrap();
    }

    assert!(c.delete(&dir, None).await.unwrap());
    assert!(!c.delete(&dir, None).await.unwrap());
    std::fs::remove_dir_all(&tmp).unwrap();
    println!("live scenario passed");
}
