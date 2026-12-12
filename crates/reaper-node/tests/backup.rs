//! Per-friend cloud backup: independent toggles, offline delivery, dedupe, pruning, revoke.
use reaper_node::backup::{mem::MemCloud, open_container};
use reaper_node::mem::MemNet;
use reaper_node::{Event, MsgState, Node, NodeConfig, NodeError};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

struct Peer { node: Node, _ev: UnboundedReceiver<Event> }

/// Files in the cloud apart from friend inboxes (those tests look at outbox files).
/// The backup outbox files in the cloud (they start with the container marker; the cloud also
/// holds other files now: the friend inbox, the public profile files, comment boards...).
fn outbox_files(cloud: &MemCloud) -> Vec<Vec<u8>> {
    // (Same container format, but not an outbox: each person's public profile file.)
    // (Outbox names are 32 hex characters; the fixed-name public profile files are shorter.)
    cloud.all_named().into_iter().filter(|(k, b)| b.starts_with(b"RPRBK1") && k.rsplit('/').next().map_or(false, |n| n.len() == 32)).map(|(_, b)| b).collect()
}
/// The GIF library's files in the cloud: big, and stored as base64 text.
fn gif_files(cloud: &MemCloud) -> Vec<Vec<u8>> { cloud.all_bytes().into_iter().filter(|b| b.len() > 3000 && b.iter().all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(c))).collect() }

/// Each person has their own drive (`MemStore`); anyone with a link can read (`MemCloud` as reader).
fn start(net: &Arc<MemNet>, cloud: &Arc<MemCloud>, dir: &Path, name: &str, onion: &str) -> Peer {
    let (tr, rx) = net.host(onion);
    let cfg = NodeConfig { backup_reader: Some(cloud.clone()), tick: Some(Duration::from_millis(100)), backup_grace_secs: Some(0), ..Default::default() };
    let (node, ev) = Node::open(dir, "pw", name, tr, rx, cfg).unwrap();
    node.set_backup_store(Some(cloud.store(name)));
    // Cloud comments now default OFF (opt-in); these tests exercise the comment path, so turn it on.
    node.set_drive_comments_enabled(true);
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
    assert_eq!(outbox_files(&cloud).len(), 1);
    a.node.set_backup(bid, false).await.unwrap();
    assert_eq!(outbox_files(&cloud).len(), 0, "file (and so its link) deleted");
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

    // Alice's outbox (Bob keeps one of his own too).
    let files: Vec<Vec<u8>> = cloud.files_of("Alice").into_iter().filter(|(n, b)| b.starts_with(b"RPRBK1") && n.len() == 32).map(|(_, b)| b).collect();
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
    assert_eq!(outbox_files(&cloud).len(), 0);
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

/// The phone's background check (no vault): sees that a friend left new messages in their cloud
/// file, once, without being able to read them.
#[tokio::test]
async fn background_check_spots_new_messages() {
    use reaper_node::bgcheck::{bg_check, BgSeen};
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "bga.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "bgb.onion");
    friends(&a.node, &b.node).await;
    let bid = b.node.my_id();
    a.node.set_backup(bid, true).await.unwrap();
    wait_until("Bob knows Alice's share", || b.node.contacts()[0].backup_theirs).await;
    // Bob's app writes its check list, then Bob closes the app.
    let list = b.node.bg_list();
    assert_eq!(list.friends.len(), 1);
    b.node.shutdown(); net.take_offline("bgb.onion");
    let mut seen = BgSeen::default();
    let first = bg_check(&list, &mut seen, cloud.as_ref()).await;
    assert!(first.is_empty(), "nothing new yet: {first:?}");
    wait_until("A sees B gone", || !a.node.contacts()[0].online).await;
    a.node.send_text(bid, "you there?", None).await.unwrap();
    wait_until("in Alice's cloud", || a.node.messages(bid).iter().any(|m| m.backed_up)).await;
    let before = seen.clone();
    let notes = bg_check(&list, &mut seen, cloud.as_ref()).await;
    assert_eq!(notes.len(), 1, "{notes:?} before={before:?} after={seen:?}");
    assert_eq!(notes[0].title, "Alice");
    assert!(!notes[0].body.contains("you there"), "the check can't read the message");
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty(), "only once");
    a.node.shutdown();
}

/// The background check also spots new posts in a server's bulletin, and pings by name.
#[tokio::test]
async fn background_check_spots_server_posts_and_pings() {
    use reaper_node::bgcheck::{bg_check, BgSeen};
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "bsa.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "bsb.onion");
    let sid = a.node.create_community("Club", None).unwrap();
    wait_until("bulletin", || a.node.server_has_bulletin(sid)).await;
    b.node.import_server_string(&a.node.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let list = b.node.bg_list();
    assert_eq!(list.servers.len(), 1);
    b.node.shutdown(); net.take_offline("bsb.onion");
    let mut seen = BgSeen::default();
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty());
    let ann = a.node.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    a.node.send_server_message(sid, ann, "hello @Bob, meeting at 8").unwrap();
    let mut notes = vec![];
    for _ in 0..60 { notes = bg_check(&list, &mut seen, cloud.as_ref()).await; if !notes.is_empty() { break; } tokio::time::sleep(Duration::from_millis(100)).await; }
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].title.starts_with("Club") && notes[0].body.starts_with("mentioned you"), "{notes:?}");
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty(), "only once");
    a.node.shutdown();
}

/// Account export: useless without BOTH the passphrase and the same cloud account; carries the
/// identity and friends (not messages or pictures); the friend keeps talking to the new device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn account_export_needs_cloud_and_passphrase() {
    use reaper_node::account::{export_header, read_account_export};
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, dn) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "ax1.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "bx1.onion");
    friends(&a.node, &b.node).await;
    let (aid, bid) = (a.node.my_id(), b.node.my_id());
    a.node.send_text(bid, "before the move", None).await.unwrap();
    wait_until("Bob got it", || b.node.messages(aid).len() == 1).await;
    a.node.set_picture(false, Some({ let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([7u8; 64]); v })).unwrap();

    let code = a.node.create_invite_full(None, 0, false, true, "permanent").unwrap();
    let old = a.node.export_account("export-pass-1", vec![("tor/key".into(), vec![1, 2, 3])]).await.unwrap();
    assert!(old.len() < 8 * 1024, "the file stays small: {} bytes", old.len());
    let file = a.node.export_account("export-pass-1", vec![("tor/key".into(), vec![1, 2, 3])]).await.unwrap();
    assert_eq!(export_header(&file).unwrap().name, "Alice");
    a.node.shutdown(); net.take_offline("ax1.onion");

    let mine = cloud.store("Alice");
    let other = cloud.store("Eve");
    assert!(read_account_export(&file, "wrong-pass", mine.as_ref()).await.is_err(), "wrong passphrase");
    assert!(read_account_export(&file, "export-pass-1", other.as_ref()).await.is_err(), "someone else's cloud");
    assert!(read_account_export(&old, "export-pass-1", mine.as_ref()).await.is_err(), "an older export stops working");
    let imp = read_account_export(&file, "export-pass-1", mine.as_ref()).await.unwrap();
    assert_eq!(imp.files, vec![("tor/key".to_string(), vec![1, 2, 3])]);
    assert_eq!(imp.bundle.friend_count(), 1);
    let code_still_there = code.clone();

    // The new device.
    let (tr, rx) = net.host("ax2.onion");
    let cfg = NodeConfig { backup_reader: Some(cloud.clone()), tick: Some(Duration::from_millis(100)), backup_grace_secs: Some(0), ..Default::default() };
    let (n2, _ev) = Node::open_from_transfer(dn.path(), "export-pass-1", imp.bundle, tr, rx, cfg).unwrap();
    n2.transport_ready();
    assert_eq!(n2.my_id(), aid, "same identity");
    assert!(n2.messages(bid).is_empty(), "no messages in the export");
    assert!(n2.picture(aid, false).is_some(), "the picture comes back from the cloud (it isn't in the file)");
    // Bob learns the new address and they keep talking.
    wait_until("Bob sees the new address", || b.node.contacts()[0].online).await;
    b.node.send_text(aid, "welcome back", None).await.unwrap();
    wait_until("the new device gets it", || n2.messages(bid).iter().any(|m| m.body == "welcome back")).await;
    assert!(n2.invites().iter().any(|i| i.permanent && i.code == code_still_there), "permanent friend codes survive the move");
    n2.send_text(bid, "hi from the new phone", None).await.unwrap();
    wait_until("Bob gets it", || b.node.messages(aid).iter().any(|m| m.body == "hi from the new phone")).await;
    n2.shutdown(); b.node.shutdown();
}

/// Import restores from the cloud: servers (channels, posts, threads), my picture and banner, and
/// friends' pictures, and never overwrites the live bulletin with the stripped copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn account_import_restores_from_the_cloud() {
    use reaper_core::server::is_thread_channel;
    use reaper_node::account::read_account_export;
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, dn) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "ar1.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "br1.onion");
    friends(&a.node, &b.node).await;
    let (aid, bid) = (a.node.my_id(), b.node.my_id());
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([n; 64]); v };
    a.node.set_picture(false, Some(png(1))).unwrap();
    a.node.set_picture(true, Some(png(2))).unwrap();
    b.node.set_picture(false, Some(png(3))).unwrap();
    wait_until("Alice has Bob's picture", || a.node.contacts()[0].avatar_key.is_some()).await;
    let sid = a.node.create_community("Club", None).unwrap();
    wait_until("bulletin", || a.node.server_has_bulletin(sid)).await;
    let chans = a.node.servers().into_iter().find(|s| s.id == sid).unwrap().channels;
    let ann = chans.iter().find(|c| !is_thread_channel(&c.0.name)).unwrap().0.id;
    let forum = chans.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    a.node.send_server_message(sid, ann, "the rules are posted").unwrap();
    b.node.import_server_string(&a.node.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let t = b.node.start_thread(sid, forum, "Bob's thread", "hello club").unwrap();
    wait_until("Alice has Bob's thread", || a.node.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    tokio::time::sleep(Duration::from_secs(3)).await; // bulletin carries it all

    let file = a.node.export_account("export-pass-1", vec![]).await.unwrap();
    a.node.shutdown(); net.take_offline("ar1.onion");
    let imp = read_account_export(&file, "export-pass-1", cloud.store("Alice").as_ref()).await.unwrap();
    let (tr, rx) = net.host("ar2.onion");
    let cfg = NodeConfig { backup_reader: Some(cloud.clone()), tick: Some(Duration::from_millis(100)), backup_grace_secs: Some(0), ..Default::default() };
    let (n2, _ev) = Node::open_from_transfer(dn.path(), "export-pass-1", imp.bundle, tr, rx, cfg).unwrap();
    n2.set_backup_store(Some(cloud.store("Alice")));
    assert_eq!(n2.picture(aid, false), Some(png(1)), "my picture came back from the cloud");
    assert_eq!(n2.picture(aid, true), Some(png(2)), "my banner came back from the cloud");
    n2.transport_ready();
    wait_until("the announcement is back", || n2.server_messages(sid, ann).iter().any(|m| m.body == "the rules are posted")).await;
    wait_until("Bob's thread is back", || n2.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    wait_until("Bob's picture comes again", || n2.contacts().iter().any(|c| c.id == bid && c.avatar_key.is_some())).await;
    // The live bulletin was never replaced by the stripped copy: someone joining now still sees the post.
    let dl = tempfile::tempdir().unwrap();
    let late = start(&net, &cloud, dl.path(), "Late", "lr1.onion");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(late.node.import_server_qr(&n2.export_server_qr(sid).unwrap()).await.unwrap(), sid);
    wait_until("the bulletin still has the post", || late.node.server_messages(sid, ann).iter().any(|m| m.body == "the rules are posted")).await;
    n2.shutdown(); b.node.shutdown(); late.node.shutdown();
}

/// A friend request while the code's owner is offline: left as a comment on their cloud inbox,
/// picked up when they're back, accepted over Tor as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn friend_request_left_in_the_cloud() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Ann", "fa1.onion");
    let b = start(&net, &cloud, db.path(), "Ben", "fb1.onion");
    wait_until("Ann's inbox exists", || a.node.friend_inbox().is_some()).await;
    wait_until("comments on Ann's files work", || a.node.comment_check() == Some(String::new())).await;
    let code = a.node.create_invite_full(None, 0, false, true, "").unwrap();
    assert!(b.node.friend_inbox_of(&code, None).is_some(), "the code carries the inbox");
    // Ann is offline: Tor can't reach her.
    net.take_offline("fa1.onion");
    // The request is kept (resent over Tor until she's back) and also left in her cloud.
    let kept = b.node.add_friend(&code, None).await.unwrap();
    assert!(b.node.request_waiting(kept));
    let aid = b.node.request_via_cloud(&code, None).await.unwrap();
    assert_eq!(aid, kept, "the same request goes in her cloud");
    assert!(b.node.picked(&b.node.friend_inbox_of(&code, None).unwrap().locator), "the picked file is remembered");
    assert!(b.node.contacts().iter().any(|c| c.id == aid && c.request == reaper_node::FriendState::Outgoing));
    // Ann comes back: the request is waiting.
    net.bring_back("fa1.onion");
    wait_until("Ann sees Ben's request", || a.node.contacts().iter().any(|c| c.id == b.node.my_id() && c.request == reaper_node::FriendState::Incoming)).await;
    a.node.accept_friend(b.node.my_id()).unwrap();
    wait_until("they're friends", || b.node.contacts().iter().any(|c| c.id == aid && c.request == reaper_node::FriendState::Accepted)).await;
    a.node.shutdown(); b.node.shutdown();
}

/// A request that can't get through is kept: retried over Tor, and left in their cloud once I
/// link Google Drive (and picked their file), until we're friends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_friend_requests_get_through() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Ann", "qa1.onion");
    let c = start(&net, &cloud, dc.path(), "Cat", "qc1.onion");
    let b = start(&net, &cloud, db.path(), "Ben", "qb1.onion");
    b.node.set_backup_store(None); // Ben has no cloud yet
    wait_until("inboxes exist", || a.node.friend_inbox().is_some() && c.node.friend_inbox().is_some()).await;
    let (code_a, code_c) = (a.node.create_invite_full(None, 0, false, true, "").unwrap(), c.node.create_invite_full(None, 0, false, true, "").unwrap());
    net.take_offline("qa1.onion"); net.take_offline("qc1.onion");
    // They're offline: the requests are kept (and resent until they get through).
    let aid = b.node.add_friend(&code_a, None).await.unwrap();
    let cid = b.node.add_friend(&code_c, None).await.unwrap();
    assert!(b.node.request_waiting(aid) && b.node.request_waiting(cid));
    b.node.queue_friend_request(&code_a, None).unwrap();
    b.node.queue_friend_request(&code_c, None).unwrap();
    assert_eq!(b.node.queued_requests().len(), 2);
    // Ann comes back: the waiting request goes through over Tor by itself.
    net.bring_back("qa1.onion");
    wait_until("Ann gets Ben's request", || a.node.contacts().iter().any(|x| x.id == b.node.my_id())).await;
    // Ben links Google Drive and picked Cat's inbox once: it's left in Cat's cloud while she's away.
    b.node.set_backup_store(Some(cloud.store("Ben")));
    b.node.remember_pick(&b.node.friend_inbox_of(&code_c, None).unwrap().locator);
    wait_until("left in Cat's cloud", || b.node.queued_requests().iter().any(|r| r.id == cid && r.left_in_cloud) || b.node.queued_requests().iter().all(|r| r.id != cid)).await;
    net.bring_back("qc1.onion");
    wait_until("Cat gets it when she's back", || c.node.contacts().iter().any(|x| x.id == b.node.my_id())).await;
    wait_until("nothing waiting any more", || b.node.queued_requests().is_empty()).await;
    a.node.shutdown(); b.node.shutdown(); c.node.shutdown();
}

/// Export options: DMs and friends' pictures only when ticked; my own profile always.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_options_choose_what_goes_in_the_file() {
    use reaper_node::account::{read_account_export, ExportOptions};
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Ann", "eo1.onion");
    let b = start(&net, &cloud, db.path(), "Ben", "eo2.onion");
    friends(&a.node, &b.node).await;
    let (aid, bid) = (a.node.my_id(), b.node.my_id());
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([n; 64]); v };
    a.node.set_picture(false, Some(png(1))).unwrap();
    b.node.set_picture(false, Some(png(2))).unwrap();
    wait_until("Ann has Ben's picture", || a.node.picture(bid, false).is_some()).await;
    a.node.send_text(bid, "keep this chat", None).await.unwrap();
    let open = |dir: &std::path::Path, file: Vec<u8>, onion: &str| {
        let imp = futures_lite_block(read_account_export(&file, "export-pass-1", cloud.store("Ann").as_ref()));
        let (tr, rx) = net.host(onion);
        let cfg = NodeConfig { backup_reader: Some(cloud.clone()), tick: Some(Duration::from_secs(3600)), ..Default::default() };
        Node::open_from_transfer(dir, "export-pass-1", imp.unwrap().bundle, tr, rx, cfg).unwrap().0
    };
    let plain = a.node.export_account_with("export-pass-1", vec![], ExportOptions::default()).await.unwrap();
    let n1 = open(d1.path(), plain, "eo3.onion");
    assert!(n1.messages(bid).is_empty() && n1.picture(bid, false).is_none(), "nothing extra by default");
    assert_eq!(n1.picture(aid, false), Some(png(1)), "my own picture always");
    let full = a.node.export_account_with("export-pass-1", vec![], ExportOptions { dms: true, friend_pics: true, ..Default::default() }).await.unwrap();
    let n2 = open(d2.path(), full, "eo4.onion");
    assert!(n2.messages(bid).iter().any(|m| m.body == "keep this chat"), "DMs when ticked");
    assert_eq!(n2.picture(bid, false), Some(png(2)), "friends' pictures when ticked");
    n1.shutdown(); n2.shutdown(); a.node.shutdown(); b.node.shutdown();
}

fn futures_lite_block<F: std::future::Future>(f: F) -> F::Output { tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f)) }

/// My GIF library: kept in my cloud as base64 text (encrypted), and back on a new device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gif_library_lives_in_the_cloud() {
    use reaper_node::account::read_account_export;
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, dn) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Gia", "gi1.onion");
    let gif = |n: u8| { let mut v = b"GIF89a".to_vec(); v.extend([n; 3000]); v };
    assert!(a.node.import_gif("not a gif", b"\x89PNG....").is_err(), "only GIFs");
    let id1 = a.node.import_gif("party parrot", &gif(1)).unwrap();
    let id2 = a.node.import_gif("cat", &gif(2)).unwrap();
    assert_eq!(a.node.import_gif("cat again", &gif(2)).unwrap(), id2, "the same GIF twice is one entry");
    assert_eq!(a.node.gifs().len(), 2);
    wait_until("both GIFs are in the cloud", || a.node.gifs().iter().all(|g| g.in_cloud)).await;
    tokio::time::sleep(Duration::from_millis(500)).await; // and the index
    // In the cloud: base64 text, and nothing readable (no GIF in the clear).
    let files: Vec<Vec<u8>> = gif_files(&cloud);
    assert!(files.len() >= 2, "both GIFs uploaded");
    for f in cloud.all_bytes() {
        assert!(!f.windows(6).any(|w| w == b"GIF89a"), "GIFs are never in the cloud in the clear");
    }
    for f in &files { assert!(f.iter().all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(c)), "stored as base64 text"); }

    // The account moves to a new device: the GIFs come back from the cloud.
    let file = a.node.export_account("export-pass-1", vec![]).await.unwrap();
    a.node.shutdown(); net.take_offline("gi1.onion");
    let imp = read_account_export(&file, "export-pass-1", cloud.store("Gia").as_ref()).await.unwrap();
    let (tr, rx) = net.host("gi2.onion");
    let cfg = NodeConfig { backup_reader: Some(cloud.clone()), tick: Some(Duration::from_millis(100)), backup_grace_secs: Some(0), ..Default::default() };
    let (n2, _ev) = Node::open_from_transfer(dn.path(), "export-pass-1", imp.bundle, tr, rx, cfg).unwrap();
    n2.set_backup_store(Some(cloud.store("Gia")));
    n2.transport_ready();
    wait_until("the GIFs are back on the new device", || { let g = n2.gifs(); g.len() == 2 && g.iter().all(|x| x.path.is_some()) }).await;
    let back = n2.gifs().into_iter().find(|g| g.id == id1).unwrap();
    assert_eq!(std::fs::read(back.path.unwrap()).unwrap(), gif(1), "byte for byte");
    assert_eq!(back.name, "party parrot");
    // Removing one takes it out of the cloud too.
    let before = gif_files(&cloud).len();
    n2.remove_gif(&id1);
    assert_eq!(n2.gifs().len(), 1);
    wait_until("gone from the cloud", || gif_files(&cloud).len() == before - 1).await;
    n2.shutdown();
}

/// "Keep N GIFs in the cloud": the newest N stay up, older ones come out (but stay on the device);
/// 0 = none in the cloud.
#[tokio::test]
async fn gif_cloud_limit() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let da = tempfile::tempdir().unwrap();
    let a = start(&net, &cloud, da.path(), "Gil", "gl1.onion");
    let gif = |n: u8| { let mut v = b"GIF89a".to_vec(); v.extend([n; 3000]); v };
    for n in 1..=3 { a.node.import_gif(&format!("g{n}"), &gif(n)).unwrap(); }
    let big = || gif_files(&cloud).len();
    wait_until("all three up", || big() >= 3).await;
    let mut s = a.node.cloud_sync();
    s.gifs_max = 1;
    a.node.set_cloud_sync(s);
    wait_until("only the newest is left", || big() == 1).await;
    assert_eq!(a.node.gifs().len(), 3, "still on this device");
    s.gifs_max = 0;
    a.node.set_cloud_sync(s);
    wait_until("none in the cloud", || big() == 0).await;
    a.node.shutdown();
}

/// The background check tells a DM that mentions me apart from other messages (still without
/// reading it), once.
#[tokio::test]
async fn background_check_spots_dm_mentions() {
    use reaper_node::bgcheck::{bg_check, BgSeen};
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "bma.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "bmb.onion");
    friends(&a.node, &b.node).await;
    let bid = b.node.my_id();
    a.node.set_backup(bid, true).await.unwrap();
    wait_until("Bob knows Alice's share", || b.node.contacts()[0].backup_theirs).await;
    let list = b.node.bg_list();
    b.node.shutdown(); net.take_offline("bmb.onion");
    let mut seen = BgSeen::default();
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty());
    wait_until("A sees B gone", || !a.node.contacts()[0].online).await;
    a.node.send_text(bid, "plain one", None).await.unwrap();
    wait_until("in Alice's cloud", || a.node.messages(bid).iter().all(|m| m.backed_up)).await;
    let n = bg_check(&list, &mut seen, cloud.as_ref()).await;
    assert_eq!(n.len(), 1); assert_eq!(n[0].body, "sent you new messages");
    a.node.send_text(bid, "hey @Bob look", None).await.unwrap();
    wait_until("in Alice's cloud", || a.node.messages(bid).len() == 2 && a.node.messages(bid).iter().all(|m| m.backed_up)).await;
    let n = bg_check(&list, &mut seen, cloud.as_ref()).await;
    assert_eq!(n.len(), 1); assert_eq!(n[0].body, "mentioned you", "{n:?}");
    assert!(!n[0].body.contains("look"), "the check can't read the message");
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty(), "only once");
    a.node.send_text(bid, "and another", None).await.unwrap();
    wait_until("in Alice's cloud", || a.node.messages(bid).len() == 3 && a.node.messages(bid).iter().all(|m| m.backed_up)).await;
    let n = bg_check(&list, &mut seen, cloud.as_ref()).await;
    assert_eq!(n.len(), 1); assert_eq!(n[0].body, "sent you new messages", "an old mention isn't repeated");
    a.node.shutdown();
}

/// Comments left on my friend inbox while the app is closed (a friend request or a ping) are
/// noticed by the background check, once each.
#[tokio::test]
async fn background_check_spots_inbox_comments() {
    use reaper_node::bgcheck::{bg_check, BgSeen};
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = start(&net, &cloud, da.path(), "Alice", "bia.onion");
    let b = start(&net, &cloud, db.path(), "Bob", "bib.onion");
    wait_until("Bob's inbox", || b.node.friend_inbox().is_some()).await;
    let inv = b.node.create_invite(None, 3600).unwrap();
    let list = b.node.bg_list();
    assert!(list.inbox.is_some());
    b.node.shutdown(); net.take_offline("bib.onion");
    let mut seen = BgSeen::default();
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty());
    a.node.request_via_cloud(&inv, None).await.unwrap();
    let n = bg_check(&list, &mut seen, cloud.as_ref()).await;
    assert_eq!(n.len(), 1, "{n:?}"); assert!(n[0].body.contains("friend request"));
    assert!(bg_check(&list, &mut seen, cloud.as_ref()).await.is_empty(), "only once");
    a.node.shutdown();
}
