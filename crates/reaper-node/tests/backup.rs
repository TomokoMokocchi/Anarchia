//! Per-friend cloud backup: independent toggles, offline delivery, dedupe, pruning, revoke.
use reaper_node::backup::{mem::MemCloud, open_container};
use reaper_node::mem::MemNet;
use reaper_node::{Event, MsgState, Node, NodeConfig, NodeError};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

struct Peer { node: Node, _ev: UnboundedReceiver<Event> }

/// Each person has their own drive (`MemStore`); anyone with a link can read (`MemCloud` as reader).
fn start(net: &Arc<MemNet>, cloud: &Arc<MemCloud>, dir: &Path, name: &str, onion: &str) -> Peer {
    let (tr, rx) = net.host(onion);
    let cfg = NodeConfig { backup_reader: Some(cloud.clone()), tick: Some(Duration::from_millis(100)), backup_grace_secs: Some(0), ..Default::default() };
    let (node, ev) = Node::open(dir, "pw", name, tr, rx, cfg).unwrap();
    node.set_backup_store(Some(cloud.store(name)));
    let mut s = node.settings();
    s.mailbox_poll_secs = 1;
    node.set_settings(s);
    Peer { node, _ev: ev }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..300 {
        if f() { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn friends(a: &Node, b: &Node) {
    let inv = a.create_invite(None, 300).unwrap();
    b.add_friend(&inv, None).await.unwrap();
    wait_until("both see each other", || a.contacts().len() == 1 && b.contacts().len() == 1).await;
    a.accept_friend(b.my_id()).unwrap();
    wait_until("accepted", || b.contacts()[0].request == reaper_node::FriendState::Accepted).await;
}

#[tokio::test]
async fn delivers_when_never_online_together_and_dedupes_after() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "a.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "b.onion");
    friends(&a.node, &b.node).await;
    let (aid, bid) = (a.node.my_id(), b.node.my_id());

    // Alice turns it on for Bob. Bob gets the link over E2E while they're both online.
    a.node.set_backup(bid, true).await.unwrap();
    wait_until("Bob knows Alice's share", || b.node.contacts()[0].backup_theirs).await;
    assert!(a.node.contacts()[0].backup_mine && !a.node.contacts()[0].backup_theirs, "asymmetric: only Alice's side is on");

    // Bob goes offline. Alice writes, then she goes offline too.
    b.node.shutdown(); net.take_offline("b.onion");
    wait_until("A sees B gone", || !a.node.contacts()[0].online).await;
    let m1 = a.node.send_text(bid, "left you a note", None).await.unwrap();
    a.node.send_text(bid, "and another", None).await.unwrap();
    wait_until("in Alice's cloud", || a.node.messages(bid).iter().filter(|m| m.backed_up).count() == 2).await;
    a.node.shutdown(); net.take_offline("a.onion");

    // Bob comes back while Alice is gone for good: he reads her backup.
    let b2 = start(&net, &cloud, db.path(), "Bob", "b.onion");
    wait_until("Bob got both from the cloud", || b2.node.messages(aid).len() == 2).await;
    let bodies: Vec<String> = b2.node.messages(aid).into_iter().map(|m| m.body).collect();
    assert_eq!(bodies, vec!["left you a note", "and another"]);

    // Alice comes back; Tor reconnects; her queue resends, Bob dedupes and acks; file is pruned.
    let a2 = start(&net, &cloud, da.path(), "Alice", "a.onion");
    for _ in 0..100 { a2.node.nudge(); if a2.node.contacts()[0].queued == 0 { break; } tokio::time::sleep(Duration::from_millis(100)).await; }
    wait_until("acked over Tor", || a2.node.messages(bid).iter().find(|m| m.id == m1).map_or(false, |m| m.state == MsgState::Delivered)).await;
    assert_eq!(b2.node.messages(aid).len(), 2, "no duplicates after Tor redelivery");
    wait_until("backup flag cleared after prune", || a2.node.messages(bid).iter().all(|m| !m.backed_up)).await;
    a2.node.shutdown(); b2.node.shutdown();
}

#[tokio::test]
async fn friend_with_backup_off_never_uploads() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "a.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "b.onion");
    friends(&a.node, &b.node).await;
    let (aid, bid) = (a.node.my_id(), b.node.my_id());
    a.node.set_backup(bid, true).await.unwrap(); // Alice on, Bob stays off
    wait_until("Bob has Alice's link", || b.node.contacts()[0].backup_theirs).await;
    let files_after_enable = cloud.file_count();

    a.node.shutdown(); net.take_offline("a.onion");
    wait_until("B sees A gone", || !b.node.contacts()[0].online).await;
    let m = b.node.send_text(aid, "only over tor", None).await.unwrap();
    b.node.sync_backups_now().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(cloud.file_count(), files_after_enable, "Bob has backups off for Alice: nothing of his is uploaded");
    assert!(!b.node.messages(aid).iter().find(|x| x.id == m).unwrap().backed_up);
    assert!(!b.node.contacts()[0].backup_mine && b.node.contacts()[0].backup_theirs);
    b.node.shutdown();
}

#[tokio::test]
async fn turning_off_deletes_file_and_revokes() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "a.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "b.onion");
    friends(&a.node, &b.node).await;
    let bid = b.node.my_id();
    a.node.set_backup(bid, true).await.unwrap();
    wait_until("Bob has link", || b.node.contacts()[0].backup_theirs).await;
    assert_eq!(cloud.file_count(), 1);
    a.node.set_backup(bid, false).await.unwrap();
    assert_eq!(cloud.file_count(), 0, "file (and so its link) deleted");
    wait_until("Bob told it's gone", || !b.node.contacts()[0].backup_theirs).await;
    a.node.shutdown(); b.node.shutdown();
}

#[tokio::test]
async fn only_text_goes_to_the_cloud_and_file_is_opaque() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "a.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "b.onion");
    friends(&a.node, &b.node).await;
    let (aid, bid) = (a.node.my_id(), b.node.my_id());
    b.node.send_text(aid, "unread one", None).await.unwrap();
    wait_until("A got it", || a.node.messages(bid).len() == 1).await;
    a.node.set_backup(bid, true).await.unwrap();
    wait_until("Bob has Alice's link", || b.node.contacts()[0].backup_theirs).await;

    b.node.shutdown(); net.take_offline("b.onion");
    wait_until("A sees B gone", || !a.node.contacts()[0].online).await;
    a.node.mark_read(bid).await;                          // a read receipt: must NOT be backed up
    a.node.update_profile("Alice2", "bio").unwrap();     // profile update: must NOT be backed up
    a.node.send_text(bid, "secret words here", None).await.unwrap();
    wait_until("uploaded", || a.node.messages(bid).iter().any(|m| m.backed_up)).await;
    assert!(a.node.contacts()[0].queued >= 3, "receipt + profile + text all queued for Tor");

    let files = cloud.all_bytes();
    assert_eq!(files.len(), 1);
    assert!(!files[0].windows(6).any(|w| w == b"secret"), "plaintext never in the file");
    assert_eq!(files[0].len() % (16 * 1024), 0, "padded to a size bucket");
    assert!(open_container(&[0u8; 32], &files[0]).is_none());
    a.node.shutdown();

    // Bob reads only the text from the file (receipt/profile wait for Tor).
    let b2 = start(&net, &cloud, db.path(), "Bob", "b.onion");
    wait_until("Bob got the text", || b2.node.messages(aid).iter().any(|m| m.body == "secret words here")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b2.node.messages(aid).iter().find(|m| m.body == "unread one").unwrap().state, MsgState::Delivered, "read receipt was not in the cloud");
    b2.node.shutdown();
}

#[tokio::test]
async fn needs_linked_account_and_master_switch() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "a.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "b.onion");
    friends(&a.node, &b.node).await;
    let bid = b.node.my_id();
    a.node.set_backup_store(None);
    assert!(matches!(a.node.set_backup(bid, true).await, Err(NodeError::Backup(_))));
    a.node.set_backup_store(Some(cloud.store("Alice")));
    let mut s = a.node.settings(); s.mailbox_enabled = false; a.node.set_settings(s);
    assert!(matches!(a.node.set_backup(bid, true).await, Err(NodeError::BackupsDisabled)));
    assert_eq!(cloud.file_count(), 0);
    a.node.shutdown(); b.node.shutdown();
}

#[tokio::test]
async fn linking_backs_up_existing_friends_except_opted_out() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "a.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "b.onion");
    let c = start(&net, &cloud, dc.path(), "Carol", "c.onion");
    friends(&a.node, &b.node).await;
    let inv = a.node.create_invite(None, 300).unwrap();
    c.node.add_friend(&inv, None).await.unwrap();
    wait_until("Carol's request", || a.node.contacts().len() == 2).await;
    a.node.accept_friend(c.node.my_id()).unwrap();
    let (bid, cid) = (b.node.my_id(), c.node.my_id());
    // Alice had these friends before linking a cloud account. Carol was switched off by hand.
    a.node.set_backup_choice(cid, false).await.unwrap();
    assert!(a.node.contacts().iter().all(|x| !x.backup_mine));
    a.node.set_cloud_link(Some(reaper_node::backup::CloudLink { provider: "mem".into(), account_label: "Alice".into(), secret: vec![] }));
    a.node.set_backup_store(Some(cloud.store("Alice")));
    wait_until("Bob is added automatically", || a.node.contacts().iter().any(|x| x.id == bid && x.backup_mine)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(a.node.contacts().iter().any(|x| x.id == cid && !x.backup_mine), "a friend switched off by hand stays off");
    // Switching Carol on by hand works and clears the opt-out.
    a.node.set_backup_choice(cid, true).await.unwrap();
    assert!(a.node.contacts().iter().all(|x| x.backup_mine), "both friends share Alice's one outbox file");
    for p in [a, b, c] { p.node.shutdown(); }
}
