//! UI development helper: creates a profile with one friend (exchanged over the in-memory
//! network) and a short conversation, so the desktop app has something to show without Tor.
//!     cargo run -p reaper-node --example seed_demo -- <data-dir> <passphrase>
use reaper_node::mem::MemNet;
use reaper_node::{Node, NodeConfig};
use std::time::Duration;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (dir, pass) = (std::path::PathBuf::from(&args[1]), args[2].clone());
    let friend_dir = std::env::temp_dir().join(format!("reaper-seed-friend-{}", std::process::id()));
    let net = MemNet::new();
    let (ta, ra) = net.host("me.onion");
    let (tb, rb) = net.host("friend.onion");
    let (me, _e1) = Node::open(&dir, &pass, "Ray", ta, ra, NodeConfig::default()).unwrap();
    let (fr, _e2) = Node::open(&friend_dir, "x-demo-pass", "Kenan", tb, rb, NodeConfig::default()).unwrap();
    let inv = me.create_invite(None, 300).unwrap();
    fr.add_friend(&inv, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    me.accept_friend(fr.my_id()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fr.send_text(me.my_id(), "yo, is this really E2E over Tor?", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    me.send_text(fr.my_id(), "yep. no servers involved. https://example.com/clips/demo.mp4", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A shared image, a friend request waiting, and a small server.
    let png = std::fs::read(std::env::var("SEED_IMAGE").unwrap_or_default()).unwrap_or_else(|_| vec![]);
    if !png.is_empty() { fr.send_pasted_image(me.my_id(), &png).await.ok(); }
    fr.send_text(me.my_id(), "hey @Ray check this out", None).await.unwrap();
    let (tc, rc) = net.host("carol.onion");
    let carol_dir = std::env::temp_dir().join(format!("reaper-seed-carol-{}", std::process::id()));
    let (carol, _e3) = Node::open(&carol_dir, "x-demo-pass", "Carol", tc, rc, NodeConfig::default()).unwrap();
    let inv2 = me.create_invite(None, 300).unwrap();
    carol.add_friend(&inv2, None).await.unwrap();
    let sid = me.create_server("Night Owls", None, None).unwrap();
    let s = me.export_server_string(sid, None, false).unwrap();
    fr.import_server_string(&s, None).unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let ch = me.servers()[0].channels[0].0.id;
    fr.send_server_message(sid, ch, "first! anyone up for a game later?").unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    carol.shutdown();
    let _ = std::fs::remove_dir_all(carol_dir);
    fr.shutdown();
    net.take_offline("friend.onion");
    me.send_text(fr.my_id(), "this one waits until you're back", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    me.shutdown();
    let _ = std::fs::remove_dir_all(friend_dir);
    println!("seeded {}", dir.display());
}
