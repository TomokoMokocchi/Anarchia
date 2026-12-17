//! A friend's game reaches my world server as them, and only while I let them.
use reaper_node::mem::MemNet;
use reaper_node::{FriendState, Node, NodeConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn start(net: &Arc<MemNet>, dir: &Path, name: &str, onion: &str) -> Node {
    let (tr, incoming) = net.host(onion);
    let (node, mut ev) = Node::open(dir, "passphrase1", name, tr, incoming, NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() }).unwrap();
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    node
}
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1200 { if f() { return; } tokio::time::sleep(Duration::from_millis(50)).await; }
    panic!("timed out waiting for: {what}");
}
async fn friends(a: &Node, b: &Node) {
    let inv = a.create_invite(None, 300).unwrap();
    b.add_friend(&inv, None).await.unwrap();
    wait_until("request", || a.contacts().iter().any(|c| c.id == b.my_id())).await;
    a.accept_friend(b.my_id()).unwrap();
    wait_until("accepted", || b.contacts().iter().any(|c| c.id == a.my_id() && c.request == FriendState::Accepted)).await;
}
/// Handshake + login start claiming to be `name`.
fn login(name: &str) -> Vec<u8> {
    let mut l = vec![0u8, name.len() as u8]; l.extend(name.as_bytes()); l.extend([0u8; 16]);
    let hs = [0u8, 0x88, 0x06, 1, b'x', 0x63, 0xdd, 2];
    let mut o = vec![hs.len() as u8]; o.extend(hs); o.push(l.len() as u8); o.extend(l); o
}
/// A stand-in server: echoes back everything it's sent.
async fn echo_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { while let Ok((mut s, _)) = l.accept().await { tokio::spawn(async move { let (mut r, mut w) = s.split(); let _ = tokio::io::copy(&mut r, &mut w).await; }); } });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn friends_play_under_their_own_name() {
    let net = MemNet::new();
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, da.path(), "Tomoko", "a.onion");
    let b = start(&net, db.path(), "Ray", "b.onion");
    let c = start(&net, dc.path(), "ray", "c.onion");
    friends(&a, &b).await;
    friends(&a, &c).await;
    assert!(b.join_world(a.my_id()).await.is_err(), "no world yet");
    let port = echo_server().await;
    a.set_world(Some((port, "26.2")));
    wait_until("told it's open", || b.friend_world_open(a.my_id())).await;

    // The host joins too.
    let mut own = a.open_my_world().await.unwrap();
    own.write_all(&login("Whoever")).await.unwrap();
    let want = login("Tomoko"); let mut got = vec![0; want.len()];
    own.read_exact(&mut got).await.unwrap();
    assert_eq!(got, want);

    // Ray says he's Tomoko: the server sees Ray. Then plenty of bytes both ways, in order.
    let (mut s, name, version) = b.join_world(a.my_id()).await.unwrap();
    assert!(version == "26.2" && b.friend_world_version(a.my_id()).as_deref() == Some("26.2"));
    assert_eq!(name, "Ray");
    s.write_all(&login("Tomoko")).await.unwrap();
    let want = login("Ray"); let mut got = vec![0; want.len()];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(got, want);
    // (As packets of all sizes, like the game's: a length, then that many bytes.)
    let mut big: Vec<u8> = vec![];
    for size in [1u32, 9, 127, 128, 300, 16_383, 16_384, 900_000, 2_097_151] {
        let mut n = size;
        while n >= 0x80 { big.push(n as u8 | 0x80); n >>= 7; }
        big.push(n as u8);
        big.extend((0..size).map(|i| if i == 0 { 0x7f } else { (i % 251) as u8 }));
    }
    let (mut r, mut w) = tokio::io::split(s);
    let sent = big.clone();
    let wr = tokio::spawn(async move { w.write_all(&sent).await.unwrap(); w });
    let mut back = vec![0; big.len()];
    tokio::time::timeout(Duration::from_secs(60), r.read_exact(&mut back)).await.unwrap().unwrap();
    assert!(back == big);
    let _w = wr.await.unwrap();
    assert_eq!(a.world_players(), vec![b.my_id()]);

    // Another "ray" gets a number, not Ray's inventory.
    let (_s2, name, _) = c.join_world(a.my_id()).await.unwrap();
    assert_eq!(name, "ray2");

    // Kept out: thrown out, told so, and can't come back until allowed.
    a.set_world_allowed(b.my_id(), false);
    let mut one = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(20), r.read(&mut one)).await.unwrap().unwrap();
    assert_eq!(n, 0, "stream closed");
    wait_until("told it's closed", || !b.friend_world_open(a.my_id())).await;
    assert!(b.join_world(a.my_id()).await.is_err());
    a.set_world_allowed(b.my_id(), true);
    assert_eq!(b.join_world(a.my_id()).await.unwrap().1, "Ray");
    a.set_world(None);
    assert!(b.join_world(a.my_id()).await.is_err());
}
