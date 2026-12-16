//! Media over the real Tor network, with the app's real timing: Alice and Bob are friends, and both
//! also have a friend who is offline. How long does a post take? Opt-in (needs internet):
//!     cargo test -p reaper-tor --test live_media -- --ignored --nocapture
use reaper_node::social::{MediaInfo, MediaKind, SocialCfg};
use reaper_node::{FriendState, Node, NodeConfig};
use reaper_tor::TorTransport;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

static LAST: Mutex<Vec<(String, Weak<TorTransport>)>> = Mutex::new(vec![]);
/// Really off? (The old Tor address must be gone before the same one starts again.)
async fn gone(name: &str) {
    let t = Instant::now();
    while LAST.lock().unwrap().iter().any(|(n, w)| n == name && w.strong_count() > 0) && t.elapsed() < Duration::from_secs(60) { tokio::time::sleep(Duration::from_millis(200)).await; }
    eprintln!("  {name}'s Tor: still held by {} after {:?}", LAST.lock().unwrap().iter().filter(|(n, _)| n == name).map(|(_, w)| w.strong_count()).sum::<usize>(), t.elapsed());
}

async fn wait(what: &str, secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if f() { eprintln!("  ok after {:>4} s: {what}", t.elapsed().as_secs()); return true; }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!("  NOT within {secs} s: {what}");
    false
}
async fn start(dir: &std::path::Path, name: &str) -> Node {
    let (t, i) = TorTransport::start(dir).await.expect("tor");
    LAST.lock().unwrap().push((name.into(), Arc::downgrade(&t)));
    let (n, mut ev) = Node::open(dir, "pw-test-123", name, t, i, NodeConfig::default()).unwrap();
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    n
}
async fn friends(a: &Node, b: &Node) {
    let invite = a.create_invite(None, 3600).unwrap();
    let t = Instant::now();
    loop {
        match b.add_friend(&invite, None).await {
            Ok(_) => break,
            Err(e) if t.elapsed() < Duration::from_secs(300) => { eprintln!("  not yet: {e}"); tokio::time::sleep(Duration::from_secs(5)).await; }
            Err(e) => panic!("no friends: {e}"),
        }
    }
    assert!(wait("request", 300, || a.contacts().iter().any(|c| c.id == b.my_id())).await);
    a.accept_friend(b.my_id()).unwrap();
    assert!(wait("friends", 300, || b.contacts().iter().any(|c| c.id == a.my_id() && c.request == FriendState::Accepted)).await);
}
fn post(n: &Node, text: &str, kind: MediaKind) -> [u8; 16] {
    let (mut f, secs) = if kind == MediaKind::Picture { (vec![0xff, 0xd8], 0) } else { (b"\0\0\0\x18ftypmp42".to_vec(), 20) };
    let len = if secs == 0 { 300_000 } else { 5_000_000 };
    f.extend((0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 ^ text.len() as u8));
    n.social_post(text, MediaInfo { hash: [0; 32], size: 0, kind, w: 640, h: 480, secs, thumb: vec![] }, &f, false).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn posts_over_real_tor() {
    let _ = tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or("reaper_node=debug".into())).with_writer(std::io::stderr).try_init();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, b, c) = tokio::join!(start(d[0].path(), "Alice"), start(d[1].path(), "Bob"), start(d[2].path(), "Cleo"));
    friends(&a, &b).await;
    friends(&c, &a).await;
    friends(&c, &b).await;
    c.shutdown();
    // Alice only posts, Bob passes posts on.
    a.set_social_cfg(SocialCfg { on: true, share: false, ..Default::default() });
    b.set_social_cfg(SocialCfg { on: true, share: true, ..Default::default() });
    let has = |n: &Node, id| n.social_posts().into_iter().find(|p| p.id == id);
    let mut good = true;
    tokio::time::sleep(Duration::from_secs(20)).await;
    let all = std::env::var_os("ONLY_BACK").is_none();
    for (from, to, text, kind) in [(&a, &b, "a picture from Alice", MediaKind::Picture), (&b, &a, "a film from Bob", MediaKind::Mp4), (&a, &b, "one more", MediaKind::Picture), (&b, &a, "and back", MediaKind::Picture)] {
        if !all { continue; }
        let id = post(from, text, kind);
        good &= wait(text, 600, || has(to, id).is_some()).await;
        if let Some(p) = has(to, id) { to.social_get(&p.media); good &= wait("its file", 300, || to.social_path(&p.media).is_some()).await; }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    // Bob is gone for a while; Alice posts meanwhile.
    b.shutdown();
    drop(b);
    gone("Bob").await;
    let id = post(&a, "posted while Bob was away", MediaKind::Picture);
    tokio::time::sleep(Duration::from_secs(std::env::var("AWAY").ok().and_then(|v| v.parse().ok()).unwrap_or(150))).await;
    eprintln!("Bob comes back");
    let b = start(d[1].path(), "Bob").await;
    good &= wait("Bob gets what he missed", 600, || has(&b, id).is_some()).await;
    // And Bob posts: Alice couldn't reach him all that time.
    let id = post(&b, "Bob is back", MediaKind::Picture);
    good &= wait("Alice gets Bob's new one", 900, || has(&a, id).is_some()).await;
    a.shutdown(); b.shutdown();
    assert!(good);
}
