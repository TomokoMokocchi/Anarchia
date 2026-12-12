use reaper_node::mem::MemNet;
use reaper_node::{Event, FriendState, MsgState, Node, NodeConfig, NodeError, VaultError};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

type Events = UnboundedReceiver<Event>;

fn start(net: &Arc<MemNet>, dir: &Path, name: &str, onion: &str) -> (Node, Events) {
    let (tr, incoming) = net.host(onion);
    Node::open(dir, "pw", name, tr, incoming, NodeConfig::default()).unwrap()
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..300 {
        if f() { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn befriend(a: &Node, b: &Node) {
    let invite = a.create_invite(None, 300).unwrap();
    assert_eq!(b.add_friend(&invite, None).await.unwrap(), a.my_id());
    wait_until("A sees B's request", || a.contacts().iter().any(|c| c.id == b.my_id() && c.request == FriendState::Incoming)).await;
    a.accept_friend(b.my_id()).unwrap();
    wait_until("B sees acceptance", || b.contacts().iter().any(|c| c.id == a.my_id() && c.request == FriendState::Accepted)).await;
}

#[tokio::test]
async fn handshake_chat_receipts() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "alice.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bob.onion");
    befriend(&a, &b).await;
    wait_until("names exchanged", || {
        a.contacts().iter().any(|c| c.name == "Bob") && b.contacts().iter().any(|c| c.name == "Alice")
    }).await;
    assert_eq!(a.safety_number(b.my_id()), b.safety_number(a.my_id()));

    let m1 = b.send_text(a.my_id(), "hello alice", None).await.unwrap();
    wait_until("A got message", || a.messages(b.my_id()).iter().any(|m| m.id == m1 && m.body == "hello alice")).await;
    wait_until("B sees Delivered", || b.messages(a.my_id()).iter().any(|m| m.id == m1 && m.state == MsgState::Delivered)).await;
    assert_eq!(a.contacts()[0].unread, 1);

    let m2 = a.send_text(b.my_id(), "hi bob", Some(m1)).await.unwrap();
    wait_until("B got reply", || b.messages(a.my_id()).iter().any(|m| m.id == m2 && m.reply_to == Some(m1))).await;

    a.mark_read(b.my_id()).await;
    wait_until("B sees Read", || b.messages(a.my_id()).iter().any(|m| m.id == m1 && m.state == MsgState::Read)).await;
    assert_eq!(a.contacts()[0].unread, 0);
    assert!(a.contacts()[0].online && b.contacts()[0].online);
    a.shutdown(); b.shutdown();
}

#[tokio::test]
async fn offline_queue_survives_restart_and_delivers_once() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "alice.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bob.onion");
    befriend(&a, &b).await;
    let b_id = b.my_id();

    b.shutdown();
    net.take_offline("bob.onion");
    wait_until("A notices B gone", || !a.contacts()[0].online).await;

    let m = a.send_text(b_id, "are you there?", None).await.unwrap();
    a.send_text(b_id, "second one", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.messages(b_id).iter().find(|x| x.id == m).unwrap().state, MsgState::Queued);
    assert_eq!(a.contacts()[0].queued, 2);

    // Bob restarts from his encrypted data file (sessions persisted) and is reachable again.
    let (b2, _eb2) = start(&net, db.path(), "ignored-on-reopen", "bob.onion");
    assert_eq!(b2.my_id(), b_id, "identity must survive restart");
    for _ in 0..200 {
        a.nudge();
        if b2.messages(a.my_id()).len() >= 2 { break; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let got: Vec<String> = b2.messages(a.my_id()).into_iter().map(|m| m.body).collect();
    assert_eq!(got, vec!["are you there?", "second one"], "delivered in order, exactly once");
    wait_until("A sees both Delivered", || a.messages(b_id).iter().all(|x| x.state == MsgState::Delivered)).await;
    wait_until("queue drained", || a.contacts()[0].queued == 0).await;
    a.shutdown(); b2.shutdown();
}

#[tokio::test]
async fn invite_is_single_use_and_passphrases() {
    let net = MemNet::new();
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "alice.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bob.onion");
    let (c, _ec) = start(&net, dc.path(), "Carol", "carol.onion");

    let invite = a.create_invite(None, 300).unwrap();
    b.add_friend(&invite, None).await.unwrap();
    assert!(matches!(c.add_friend(&invite, None).await, Err(NodeError::Refused(_))), "reused invite must be refused");
    assert!(c.contacts().is_empty(), "a refused handshake must not leave a contact behind");

    let locked = a.create_invite(Some("open sesame"), 300).unwrap();
    assert!(c.add_friend(&locked, Some("nope")).await.is_err());
    c.add_friend(&locked, Some("open sesame")).await.unwrap();
    assert!(matches!(c.add_friend(&locked, Some("open sesame")).await, Err(NodeError::AlreadyFriends)));

    let mine = a.create_invite(None, 300).unwrap();
    assert!(matches!(a.add_friend(&mine, None).await, Err(NodeError::SelfInvite)));
    a.shutdown(); b.shutdown(); c.shutdown();
}

#[tokio::test]
async fn unreachable_inviter_and_blocking() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "alice.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bob.onion");

    // Inviter offline: the request is kept as a waiting request (sent when she's back).
    let invite = a.create_invite(None, 300).unwrap();
    net.take_offline("alice.onion");
    let aid = b.add_friend(&invite, None).await.unwrap();
    assert!(b.request_waiting(aid));
    assert!(b.contacts().iter().any(|c| c.id == aid && c.request == FriendState::Outgoing));
    a.shutdown(); b.shutdown();

    let (dc, dd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, dc.path(), "Alice", "alice2.onion");
    let (b, _eb) = start(&net, dd.path(), "Bob", "bob2.onion");
    befriend(&a, &b).await;
    a.set_blocked(b.my_id(), true);
    assert!(a.send_text(b.my_id(), "x", None).await.is_err());
    let m = b.send_text(a.my_id(), "can you see this", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(a.messages(b.my_id()).iter().all(|x| x.id != m), "blocked contact's messages are dropped");
    a.shutdown(); b.shutdown();
}

#[test]
fn vault_rejects_wrong_passphrase_and_stays_encrypted() {
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let net = MemNet::new();
        let (tr, rx) = net.host("x.onion");
        let (n, _e) = Node::open(dir.path(), "right", "Zed", tr, rx, NodeConfig::default()).unwrap();
        n.shutdown();
    });
    let raw = std::fs::read(dir.path().join("anarchia.vault")).unwrap();
    assert!(!raw.windows(3).any(|w| w == b"Zed"), "username must not appear in the clear");
    rt.block_on(async {
        let net = MemNet::new();
        let (tr, rx) = net.host("x.onion");
        match Node::open(dir.path(), "wrong", "Zed", tr, rx, NodeConfig::default()) {
            Err(NodeError::Vault(VaultError::BadPassphrase)) => {}
            other => panic!("expected BadPassphrase, got {:?}", other.map(|_| ())),
        }
    });
}
