//! Real-network test: two Reaper nodes, each with its own Tor client + onion service,
//! become friends and exchange messages over Tor. Needs internet access and takes
//! 1-3 minutes (directory download + onion service publication), so it's opt-in:
//!     cargo test -p reaper-tor --test live_tor -- --ignored --nocapture
use reaper_node::{MsgState, Node, NodeConfig};
use reaper_tor::TorTransport;
use std::time::{Duration, Instant};

async fn wait(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if f() { eprintln!("  ok: {what} ({:.0?})", t.elapsed()); return; }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("timed out after {secs}s: {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn two_nodes_chat_over_real_tor() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    eprintln!("bootstrapping two Tor clients…");
    let (ta, ia) = TorTransport::start(da.path()).await.expect("tor A");
    let (tb, ib) = TorTransport::start(db.path()).await.expect("tor B");
    let (a, _ea) = Node::open(da.path(), "pw-a-123", "Alice", ta.clone(), ia, NodeConfig::default()).unwrap();
    let (b, _eb) = Node::open(db.path(), "pw-b-123", "Bob", tb.clone(), ib, NodeConfig::default()).unwrap();
    eprintln!("A = {}\nB = {}", a.onion(), b.onion());

    // A fresh onion service needs a little while before its descriptor is reachable; retry the handshake.
    let invite = a.create_invite(None, 600).unwrap();
    let t = Instant::now();
    let a_id = loop {
        match b.add_friend(&invite, None).await {
            Ok(id) => break id,
            Err(e) if t.elapsed() < Duration::from_secs(240) => { eprintln!("  handshake not yet: {e}"); tokio::time::sleep(Duration::from_secs(5)).await; }
            Err(e) => panic!("handshake failed: {e}"),
        }
    };
    wait("A sees B", 60, || a.contacts().iter().any(|c| c.id == b.my_id())).await;

    let m = b.send_text(a_id, "hello over tor", None).await.unwrap();
    wait("A receives", 120, || a.messages(b.my_id()).iter().any(|x| x.body == "hello over tor")).await;
    wait("B sees Delivered", 60, || b.messages(a_id).iter().any(|x| x.id == m && x.state == MsgState::Delivered)).await;
    let r = a.send_text(b.my_id(), "and back", None).await.unwrap();
    wait("B receives reply", 120, || b.messages(a_id).iter().any(|x| x.body == "and back")).await;
    wait("A sees Delivered", 60, || a.messages(b.my_id()).iter().any(|x| x.id == r && x.state == MsgState::Delivered)).await;
    a.shutdown(); b.shutdown();
}
