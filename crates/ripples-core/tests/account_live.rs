//! Skipped unless RIPPLES_NC_SERVER, RIPPLES_DAV_USER, and RIPPLES_DAV_PASS are set.

#[test]
fn probe() {
    let (Ok(server), Ok(user), Ok(pass)) = (std::env::var("RIPPLES_NC_SERVER"), std::env::var("RIPPLES_DAV_USER"), std::env::var("RIPPLES_DAV_PASS")) else {
        eprintln!("skipped: RIPPLES_NC_SERVER/RIPPLES_DAV_USER/RIPPLES_DAV_PASS not set");
        return;
    };
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| {
        ctx.block_on(async {
            let info = ripples_core::account::probe_nextcloud(&server, &user, &pass).await.unwrap();
            println!("{info:?}");
            assert!(!info.version.is_empty() && !info.user_id.is_empty());
            assert!(info.names.violation("x.part").is_some());
            let bad = ripples_core::account::probe_nextcloud(&server, &user, "wrong").await;
            assert!(matches!(bad, Err(ripples_core::account::ProbeError::Auth)), "{bad:?}");
        })
    })
    .unwrap();
}
