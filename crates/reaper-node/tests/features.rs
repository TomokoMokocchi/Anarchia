//! Friend requests, mutes/pings, passphrase change, attachments, activity, calls, servers, device transfer.
use reaper_core::call::Track;
use reaper_node::backup::mem::MemCloud;
use reaper_node::mem::MemNet;
use reaper_node::{CallStage, Event, FileState, FriendState, Node, NodeConfig, NodeError, TransferStage};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

type Events = UnboundedReceiver<Event>;

fn start(net: &Arc<MemNet>, dir: &Path, name: &str, onion: &str) -> (Node, Events) {
    let (tr, incoming) = net.host(onion);
    let cfg = NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() };
    let (node, ev) = Node::open(dir, "passphrase1", name, tr, incoming, cfg).unwrap();
    node.set_drive_comments_enabled(true); // comments now default OFF; these tests exercise them
    (node, ev)
}
fn start_cloud(net: &Arc<MemNet>, cloud: &Arc<MemCloud>, dir: &Path, name: &str, onion: &str) -> (Node, Events) {
    let (tr, incoming) = net.host(onion);
    let cfg = NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), ..Default::default() };
    let (node, ev) = Node::open(dir, "passphrase1", name, tr, incoming, cfg).unwrap();
    node.set_drive_comments_enabled(true); // comments now default OFF; these tests exercise them
    (node, ev)
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1200 { // up to 60 s: tests share the CPU when they run together
        if f() { return; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn friends(a: &Node, b: &Node) {
    let inv = a.create_invite(None, 300).unwrap();
    b.add_friend(&inv, None).await.unwrap();
    wait_until("request arrives", || a.contacts().iter().any(|c| c.id == b.my_id())).await;
    a.accept_friend(b.my_id()).unwrap();
    wait_until("accepted", || b.contacts().iter().any(|c| c.id == a.my_id() && c.request == FriendState::Accepted)).await;
}

fn drain(e: &mut Events) -> Vec<Event> { let mut v = vec![]; while let Ok(x) = e.try_recv() { v.push(x); } v }

#[tokio::test]
async fn requests_gate_everything_until_accepted() {
    let net = MemNet::new();
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, mut ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    let (c, _ec) = start(&net, dc.path(), "Carol", "c.onion");

    let inv = a.create_invite_ext(None, 300, true).unwrap(); // reusable
    b.add_friend(&inv, None).await.unwrap();
    wait_until("Alice sees Bob's request with his name", || a.contacts().iter().any(|x| x.id == b.my_id() && x.request == FriendState::Incoming && x.name == "Bob")).await;
    assert!(drain(&mut ea).iter().any(|e| matches!(e, Event::FriendRequest(id) if *id == b.my_id())));
    assert_eq!(b.contacts()[0].request, FriendState::Outgoing);
    assert!(matches!(b.send_text(a.my_id(), "hi?", None).await, Err(NodeError::NotAccepted)));
    assert!(matches!(a.send_text(b.my_id(), "hi?", None).await, Err(NodeError::NotAccepted)));
    assert!(!a.contacts()[0].online, "pending requests don't show as online friends");

    // Reusable string: Carol can use it too; Alice declines her.
    c.add_friend(&inv, None).await.unwrap();
    wait_until("Carol's request", || a.contacts().iter().any(|x| x.id == c.my_id())).await;
    a.remove_contact(c.my_id()).await;
    wait_until("Carol learns she was declined", || c.contacts().iter().any(|x| x.request == FriendState::Removed)).await;
    assert!(matches!(c.send_text(a.my_id(), "pls", None).await, Err(NodeError::NotAccepted)));

    a.accept_friend(b.my_id()).unwrap();
    wait_until("Bob accepted", || b.contacts()[0].request == FriendState::Accepted).await;
    let m = b.send_text(a.my_id(), "now it works", None).await.unwrap();
    wait_until("delivered", || a.messages(b.my_id()).iter().any(|x| x.id == m)).await;

    // Unfriend: Bob keeps history but can't send.
    a.remove_contact(b.my_id()).await;
    wait_until("Bob sees removal", || b.contacts()[0].request == FriendState::Removed).await;
    assert_eq!(b.messages(a.my_id()).len(), 1);
    assert!(b.send_text(a.my_id(), "?", None).await.is_err());
    a.shutdown(); b.shutdown(); c.shutdown();
}

#[tokio::test]
async fn mute_unread_and_pings() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, mut ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    friends(&a, &b).await;
    let bid = b.my_id();
    a.set_muted(bid, true);
    drain(&mut ea);
    b.send_text(a.my_id(), "boring", None).await.unwrap();
    wait_until("1 unread", || a.contacts()[0].unread == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!drain(&mut ea).iter().any(|e| matches!(e, Event::Notify { .. })), "muted: no notification");
    b.send_text(a.my_id(), "hey @alice look", None).await.unwrap();
    wait_until("ping counted", || a.contacts()[0].mentions == 1 && a.contacts()[0].unread == 2).await;
    assert!(drain(&mut ea).iter().any(|e| matches!(e, Event::Notify { ping: true, .. })), "pings break through mute");
    assert!(a.contacts()[0].muted);
    a.mark_read(bid).await;
    assert_eq!((a.contacts()[0].unread, a.contacts()[0].mentions), (0, 0));
    a.shutdown(); b.shutdown();
}

#[tokio::test]
async fn change_passphrase_only_with_the_current_one() {
    let net = MemNet::new();
    let d = tempfile::tempdir().unwrap();
    let (a, _e) = start(&net, d.path(), "Alice", "a.onion");
    let id = a.my_id();
    assert!(a.change_passphrase("wrong one", "newpassphrase").is_err());
    assert!(a.change_passphrase("passphrase1", "short").is_err());
    a.change_passphrase("passphrase1", "newpassphrase").unwrap();
    a.shutdown();
    let (tr, rx) = net.host("a2.onion");
    assert!(Node::open(d.path(), "passphrase1", "x", tr, rx, NodeConfig::default()).is_err());
    let (tr, rx) = net.host("a3.onion");
    let (a2, _e) = Node::open(d.path(), "newpassphrase", "x", tr, rx, NodeConfig::default()).unwrap();
    assert_eq!(a2.my_id(), id);
    a2.shutdown();
}

#[tokio::test]
async fn attachments_p2p_from_original_path() {
    let net = MemNet::new();
    let (da, db, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    friends(&a, &b).await;
    let (aid, bid) = (a.my_id(), b.my_id());

    // A 700 KB document with Bob's auto-download for "other" files off -> a manual download.
    // (The default auto-downloads up to 20 MB of anything since the storage-aware defaults.)
    let mut s = b.settings(); s.auto_download.other = 0; b.set_settings(s);
    let doc = files.path().join("report.bin");
    let bytes: Vec<u8> = (0..700_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&doc, &bytes).unwrap();
    let m = a.send_file(bid, &doc).await.unwrap();
    wait_until("offer arrives", || b.messages(aid).iter().any(|x| x.id == m)).await;
    let att = b.messages(aid)[0].attachments[0].clone();
    assert_eq!(att.state, FileState::Remote);
    let mine = &a.messages(bid)[0].attachments[0];
    assert_eq!(mine.path.as_deref().map(std::fs::canonicalize).unwrap().unwrap(), std::fs::canonicalize(&doc).unwrap(), "sender keeps the original path, no copy");
    b.download(aid, m, att.offer.id);
    wait_until("downloaded", || b.messages(aid)[0].attachments[0].state == FileState::Done).await;
    let got = b.messages(aid)[0].attachments[0].path.clone().unwrap();
    assert_eq!(std::fs::read(&got).unwrap(), bytes);

    // Pasted image: copied into the cache, auto-downloaded on the other side (under the image limit).
    let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    let m2 = a.send_pasted_image(bid, &png).await.unwrap();
    wait_until("image auto-downloaded", || b.messages(aid).iter().any(|x| x.id == m2 && x.attachments[0].state == FileState::Done)).await;
    assert!(a.messages(bid).iter().find(|x| x.id == m2).unwrap().attachments[0].cached);

    // Deleted original: the download reports it gone.
    let gone = files.path().join("gone.bin");
    std::fs::write(&gone, vec![1u8; 10]).unwrap();
    let m3 = a.send_file(bid, &gone).await.unwrap();
    wait_until("offer 3", || b.messages(aid).iter().any(|x| x.id == m3)).await;
    std::fs::remove_file(&gone).unwrap();
    let id3 = b.messages(aid).iter().find(|x| x.id == m3).unwrap().attachments[0].offer.id;
    b.download(aid, m3, id3);
    wait_until("missing on both sides", || {
        b.messages(aid).iter().find(|x| x.id == m3).unwrap().attachments[0].state == FileState::Gone
            && a.messages(bid).iter().find(|x| x.id == m3).unwrap().attachments[0].state == FileState::Missing
    }).await;
    a.shutdown(); b.shutdown();
}

#[tokio::test]
async fn activity_is_opt_in() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    friends(&a, &b).await;
    assert!(!a.settings().activity_sharing, "off by default");
    a.set_activity(Some("Minecraft".into()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(b.contacts()[0].activity.is_none(), "nothing shared while it's off");
    let mut s = a.settings(); s.activity_sharing = true; a.set_settings(s);
    a.set_activity(Some("Minecraft".into()));
    wait_until("Bob sees the game", || b.contacts()[0].activity.as_ref().map(|x| x.name.as_str()) == Some("Minecraft")).await;
    let mut s = a.settings(); s.activity_sharing = false; a.set_settings(s);
    wait_until("cleared when turned off", || b.contacts()[0].activity.is_none()).await;
    a.shutdown(); b.shutdown();
}

#[tokio::test]
async fn call_signalling_and_media() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    friends(&a, &b).await;
    let mut brx = b.take_media_rx().unwrap();
    let mut arx = a.take_media_rx().unwrap();
    a.start_call(b.my_id()).await.unwrap();
    wait_until("ringing", || b.call_info().map(|c| c.stage) == Some(CallStage::Ringing { incoming: true })).await;
    assert!(!a.send_media(Track::Audio, vec![1]), "no media before answer");
    b.accept_call().await.unwrap();
    wait_until("active", || a.call_info().map(|c| c.stage) == Some(CallStage::Active)).await;
    for i in 0..5u8 { a.send_media(Track::Audio, vec![i; 60]); tokio::time::sleep(Duration::from_millis(20)).await; }
    let p = tokio::time::timeout(Duration::from_secs(5), brx.recv()).await.unwrap().unwrap();
    assert_eq!((p.peer, p.track, p.data.len()), (a.my_id(), Track::Audio, 60));
    b.set_sharing(Track::Screen, true).await;
    wait_until("A sees screen track", || a.call_info().unwrap().remote_tracks.contains(&Track::Screen)).await;
    b.send_media(Track::Screen, vec![9; 5000]);
    let p = tokio::time::timeout(Duration::from_secs(5), arx.recv()).await.unwrap().unwrap();
    assert_eq!((p.track, p.data.len()), (Track::Screen, 5000));
    a.end_call().await;
    wait_until("ended on both", || a.call_info().is_none() && b.call_info().is_none()).await;
    a.shutdown(); b.shutdown();
}

#[tokio::test]
async fn servers_join_sync_cap_and_ban() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..6).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Own", "B", "C", "D", "E", "F"];
    let cloud = MemCloud::new();
    let nodes: Vec<(Node, Events)> = (0..6).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("n{i}.onion"))).collect();
    let n = |i: usize| &nodes[i].0;
    for (x, _) in &nodes { x.transport_ready(); }
    n(0).set_backup_store(Some(cloud.store("Own")));
    let sid = n(0).create_server("Club", Some(vec![1, 2, 3]), None).unwrap();
    let invite = n(0).export_server_string(sid, Some("srvpass"), true).unwrap();
    assert!(n(1).import_server_string(&invite, Some("bad")).is_err());
    n(1).import_server_string(&invite, Some("srvpass")).unwrap();
    wait_until("owner sees B join", || n(0).servers()[0].members.len() == 2).await;
    let file = n(0).export_server_file(sid, None).unwrap();
    for i in 2..5 { n(i).import_server_file(&file, None).unwrap(); tokio::time::sleep(Duration::from_millis(300)).await; }
    wait_until("5 members everywhere", || (0..5).all(|i| n(i).servers().first().map_or(false, |s| s.members.len() == 5))).await;
    assert_eq!(n(3).servers()[0].icon, Some(vec![1, 2, 3]), "icon travels in the file");
    let late = n(0).export_server_file(sid, None).unwrap();

    let ch = n(0).servers()[0].channels[0].0.id;
    n(2).send_server_message(sid, ch, "hello @own").unwrap();
    wait_until("everyone got it", || (0..5).all(|i| n(i).server_messages(sid, ch).iter().any(|m| m.body == "hello @own"))).await;
    assert_eq!(n(0).servers()[0].mentions, 1);
    assert_eq!(n(4).servers()[0].unread, 1);

    wait_until("members learn where the bulletin is", || (1..5).all(|i| n(i).server_has_bulletin(sid))).await;
    // D is offline when E gets kicked: it can't be told directly, so it must pick the new key up from the bulletin.
    net.take_offline("n3.onion");
    n(0).kick_member(sid, n(4).my_id()).unwrap();
    wait_until("E removed", || n(4).servers().is_empty()).await;
    assert_eq!(n(0).server_key_epoch(sid), 1, "key rotated on kick");
    wait_until("online members switched", || n(1).server_key_epoch(sid) == 1 && n(2).server_key_epoch(sid) == 1).await;
    wait_until("offline member got the new key from the bulletin", || n(3).server_key_epoch(sid) == 1).await;
    assert_eq!(n(4).server_key_epoch(sid), 0, "the kicked member never gets it");
    n(1).send_server_message(sid, ch, "after the kick").unwrap();
    wait_until("messages still flow on the new key", || n(0).server_messages(sid, ch).iter().any(|m| m.body == "after the kick") && n(2).server_messages(sid, ch).iter().any(|m| m.body == "after the kick")).await;
    // An old copy of the file doesn't know about the ban yet; the first member it reaches says so.
    let _ = n(4).import_server_file(&late, None);
    wait_until("banned can't rejoin", || n(4).servers().is_empty() && n(0).servers()[0].members.len() == 4).await;
    for (x, _) in &nodes { x.shutdown(); }
}

#[tokio::test]
async fn move_account_to_new_device() {
    let net = MemNet::new();
    let (da, db, dn) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    friends(&a, &b).await;
    b.send_text(a.my_id(), "before the move", None).await.unwrap();
    wait_until("A has history", || a.messages(b.my_id()).len() == 1).await;
    let aid = a.my_id();

    assert!(a.start_transfer("not my passphrase").is_err(), "passphrase required");
    // Wrong code burns the string.
    let s = a.start_transfer("passphrase1").unwrap();
    let (tn, rn) = net.host("new.onion");
    let code = Arc::new(Mutex::new(None));
    let (s2, c2, t2) = (s.clone(), code.clone(), tn.clone());
    let h = tokio::spawn(async move { reaper_node::receive_transfer(t2, &s2, c2).await });
    wait_until("code shown on new device", || code.lock().unwrap().is_some()).await;
    wait_until("old device asks for code", || a.transfer_stage() == Some(TransferStage::EnterCode)).await;
    assert!(a.confirm_transfer("000000x").await.is_err());
    assert!(matches!(a.transfer_stage(), Some(TransferStage::Failed(_))));
    assert!(h.await.unwrap().is_err());
    let code2 = Arc::new(Mutex::new(None));
    assert!(reaper_node::receive_transfer(tn.clone(), &s, code2).await.is_err(), "burned string can't be reused");

    // Right code.
    let s = a.start_transfer("passphrase1").unwrap();
    let code = Arc::new(Mutex::new(None));
    let (s2, c2, t2) = (s.clone(), code.clone(), tn.clone());
    let h = tokio::spawn(async move { reaper_node::receive_transfer(t2, &s2, c2).await });
    wait_until("code", || code.lock().unwrap().is_some()).await;
    wait_until("enter code", || a.transfer_stage() == Some(TransferStage::EnterCode)).await;
    let typed = code.lock().unwrap().clone().unwrap();
    a.confirm_transfer(&typed).await.unwrap();
    let bundle = h.await.unwrap().unwrap();
    assert_eq!((bundle.username(), bundle.friend_count()), ("Alice".to_string(), 1));
    wait_until("old device wiped", || a.transfer_stage() == Some(TransferStage::Done) && !da.path().join("anarchia.vault").exists()).await;
    net.take_offline("a.onion");

    let cfg = NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() };
    let (n2, _en) = Node::open_from_transfer(dn.path(), "brand new pass", bundle, tn, rn, cfg).unwrap();
    assert_eq!(n2.my_id(), aid);
    assert_eq!(n2.messages(b.my_id()).len(), 1, "history came along");
    n2.transport_ready(); // announces the new address
    let m = n2.send_text(b.my_id(), "hi from my new pc", None).await.unwrap();
    wait_until("Bob got it", || b.messages(aid).iter().any(|x| x.id == m)).await;
    let r = b.send_text(aid, "and back", None).await.unwrap();
    wait_until("Bob can reach the new address", || n2.messages(b.my_id()).iter().any(|x| x.id == r)).await;
    n2.shutdown(); b.shutdown();
}

#[tokio::test]
async fn remove_keeps_chat_and_friends_can_come_back() {
    let net = MemNet::new();
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    let (c, _ec) = start(&net, dc.path(), "Carol", "c.onion");
    for x in [&a, &b, &c] { x.transport_ready(); }
    friends(&a, &b).await;
    b.send_text(a.my_id(), "keep me", None).await.unwrap();
    wait_until("A has it", || a.messages(b.my_id()).len() == 1).await;

    // Unfriend: both sides end up "not friends", the history stays.
    a.remove_friend(b.my_id()).await;
    wait_until("B sees removal", || b.contacts().iter().any(|x| x.id == a.my_id() && x.request == FriendState::Removed)).await;
    assert_eq!(a.messages(b.my_id()).len(), 1, "removing a friend keeps the conversation");
    assert!(b.contacts()[0].removed_at.is_some(), "B can see when it happened");

    // Add again over the old conversation, no friend string.
    a.add_friend_again(b.my_id()).unwrap();
    wait_until("B gets a request", || b.contacts().iter().any(|x| x.id == a.my_id() && x.request == FriendState::Incoming)).await;
    b.accept_friend(a.my_id()).unwrap();
    wait_until("friends again", || a.contacts().iter().any(|x| x.id == b.my_id() && x.request == FriendState::Accepted)).await;

    // Delete conversation: messages go, the friend stays.
    a.delete_conversation(b.my_id()).await;
    assert!(a.messages(b.my_id()).is_empty());
    assert!(a.contacts().iter().any(|x| x.id == b.my_id() && x.request == FriendState::Accepted));

    // Permanent code: used by two people, still listed afterwards, then revoked.
    let code = a.create_invite_full(None, 0, false, true, "site").unwrap();
    c.add_friend(&code, None).await.unwrap();
    wait_until("C's request", || a.contacts().iter().any(|x| x.id == c.my_id())).await;
    let inv = a.invites().into_iter().find(|i| i.permanent).unwrap();
    assert_eq!((inv.uses, inv.label.as_str(), inv.code == code), (1, "site", true));
    a.revoke_invite(inv.key);
    assert!(a.invites().iter().all(|i| !i.permanent));
    for x in [&a, &b, &c] { x.shutdown(); }
}

#[tokio::test]
async fn one_sided_removal_repairs_itself() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    for x in [&a, &b] { x.transport_ready(); }
    friends(&a, &b).await;
    // Bob goes offline; Alice's side ends up thinking they aren't friends (the reported bug).
    net.take_offline("b.onion");
    a.remove_friend(b.my_id()).await; // can't reach Bob: only Alice's side changes
    assert!(b.contacts().iter().any(|x| x.request == FriendState::Accepted), "Bob never heard");
    let (tr, rx) = net.host("b.onion");
    drop((tr, rx));
    let (b2, _eb2) = { b.shutdown(); start(&net, db.path(), "Bob", "b.onion") };
    b2.transport_ready();
    // "Add friend again": Bob still has Alice as a friend, so it's fixed without asking him.
    a.add_friend_again(b2.my_id()).unwrap();
    wait_until("repaired", || a.contacts().iter().any(|x| x.id == b2.my_id() && x.request == FriendState::Accepted)).await;
    let m = a.send_text(b2.my_id(), "back", None).await.unwrap();
    wait_until("delivered", || b2.messages(a.my_id()).iter().any(|x| x.id == m)).await;
    a.shutdown(); b2.shutdown();
}

#[tokio::test]
async fn voice_channels_mesh() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Own", "B", "C"][i], &format!("v{i}.onion"))).collect();
    let n = |i: usize| &nodes[i].0;
    for (x, _) in &nodes { x.transport_ready(); }
    n(0).set_backup_store(Some(cloud.store("Own")));
    let sid = n(0).create_server("Club", None, None).unwrap();
    n(0).add_channel(sid, &format!("{}General", reaper_core::server::VOICE_PREFIX)).unwrap();
    let s = n(0).export_server_string(sid, None, false).unwrap();
    for i in 1..3 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("3 members with the voice channel", || (0..3).all(|i| n(i).servers().first().map_or(false, |s| s.members.len() == 3 && s.channels.len() == 2))).await;
    let vc = n(0).servers()[0].channels.iter().find(|c| reaper_core::server::is_voice_channel(&c.0.name)).unwrap().0.id;
    let text = n(0).servers()[0].channels.iter().find(|c| !reaper_core::server::is_voice_channel(&c.0.name)).unwrap().0.id;
    assert!(n(0).join_voice(sid, text).is_err(), "text channels aren't voice channels");
    let mut rx_b = n(1).take_voice_rx().unwrap();
    let mut rx_c = n(2).take_voice_rx().unwrap();
    n(0).join_voice(sid, vc).unwrap();
    n(1).join_voice(sid, vc).unwrap();
    wait_until("both see each other in the channel", || n(0).voice_participants(sid, vc).len() == 2 && n(1).voice_participants(sid, vc).len() == 2 && n(2).voice_participants(sid, vc).len() == 2).await;
    for _ in 0..50 { n(0).send_voice(vec![7; 160]); tokio::time::sleep(Duration::from_millis(20)).await; }
    let p = tokio::time::timeout(Duration::from_secs(5), rx_b.recv()).await.unwrap().unwrap();
    assert_eq!((p.from, p.data.len()), (n(0).my_id(), 160));
    assert!(rx_c.try_recv().is_err(), "not in the channel, so no audio");
    n(1).leave_voice();
    wait_until("B left", || n(0).voice_participants(sid, vc).len() == 1).await;
    for (x, _) in &nodes { x.shutdown(); }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn message_burst_never_stalls_the_ui() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Alice", "a.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "b.onion");
    for x in [&a, &b] { x.transport_ready(); }
    friends(&a, &b).await;
    // Give Alice a big history so every save is a real amount of work.
    for i in 0..300 { b.send_text(a.my_id(), &format!("history {i} {}", "x".repeat(400)), None).await.unwrap(); }
    wait_until("history arrived", || a.messages(b.my_id()).len() == 300).await;
    // Now a burst, while the "UI thread" keeps reading like egui does every frame.
    let (a2, bid) = (a.clone(), b.my_id());
    let reader = std::thread::spawn(move || {
        let mut worst = Duration::ZERO;
        let end = std::time::Instant::now() + Duration::from_secs(6);
        while std::time::Instant::now() < end {
            let t = std::time::Instant::now();
            let _ = a2.contacts();
            let _ = a2.messages(bid);
            worst = worst.max(t.elapsed());
            std::thread::sleep(Duration::from_millis(16));
        }
        worst
    });
    for i in 0..300 { b.send_text(a.my_id(), &format!("burst {i}"), None).await.unwrap(); }
    wait_until("burst arrived", || a.messages(b.my_id()).len() == 600).await;
    let worst = tokio::task::spawn_blocking(move || reader.join().unwrap()).await.unwrap();
    assert!(worst < Duration::from_millis(250), "UI read blocked for {worst:?}");
    a.shutdown(); b.shutdown();
    // Everything is on disk after shutdown.
    let (a3, _e) = start(&net, da.path(), "Alice", "a2.onion");
    assert_eq!(a3.messages(b.my_id()).len(), 600);
    a3.shutdown();
}

#[tokio::test]
async fn group_dms() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..4).map(|i| start(&net, dirs[i].path(), ["Ann", "Bo", "Cy", "Dee"][i], &format!("g{i}.onion"))).collect();
    let n = |i: usize| &nodes[i].0;
    for (x, _) in &nodes { x.transport_ready(); }
    friends(n(0), n(1)).await;
    friends(n(0), n(2)).await;
    friends(n(2), n(3)).await;
    // No cloud account needed for a group.
    let gid = n(0).create_group("", &[n(1).my_id(), n(2).my_id()]).unwrap();
    wait_until("both friends are in the group", || (1..3).all(|i| n(i).servers().iter().any(|s| s.id == gid && s.is_group && s.members.len() == 3))).await;
    let g = n(1).servers().into_iter().find(|s| s.id == gid).unwrap();
    assert!(g.name.contains("Ann") && g.name.contains("Bo") && g.name.contains("Cy"), "named after the people: {}", g.name);
    assert!(g.channels.iter().any(|c| reaper_core::server::is_voice_channel(&c.0.name)), "has a call channel");
    let chat = g.channels.iter().find(|c| !reaper_core::server::is_voice_channel(&c.0.name)).unwrap().0.id;
    n(1).send_server_message(gid, chat, "hi group").unwrap();
    wait_until("everyone has it", || [0, 2].iter().all(|&i| n(i).server_messages(gid, chat).iter().any(|m| m.body == "hi group"))).await;
    // Cy (a member) adds their friend Dee.
    n(2).add_to_group(gid, &[n(3).my_id()]).unwrap();
    wait_until("Dee joined", || n(0).servers().iter().any(|s| s.id == gid && s.members.len() == 4)).await;
    // Leaving sticks: another invite doesn't pull Bo back in.
    n(1).leave_server(gid).await;
    n(0).add_to_group(gid, &[n(1).my_id()]).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(n(1).servers().iter().all(|s| s.id != gid), "left on purpose stays left");
    for (x, _) in &nodes { x.shutdown(); }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn communities_threads_and_mailbox_pings() {
    use reaper_core::server::{is_thread_channel, thread_channel};
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Bo", "Cy", "Dee"];
    let mut nodes: Vec<(Node, Events)> = (0..4).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("c{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    // Everyone has a cloud account (Host for the bulletin, Cy for a ping mailbox).
    for (i, (x, _)) in nodes.iter().enumerate() {
        x.set_backup_store(Some(cloud.store(names[i])));
    }
    let sid = nodes[0].0.create_community("Among Us Mods", None).unwrap();
    let s = nodes[0].0.export_server_string(sid, None, true).unwrap();
    for i in 1..4 { nodes[i].0.import_server_string(&s, None).unwrap(); }
    let n = |nodes: &Vec<(Node, Events)>, i: usize| nodes[i].0.clone();
    wait_until("members know where the bulletin is", || (1..4).all(|i| n(&nodes, i).server_has_bulletin(sid))).await;
    let sv = n(&nodes, 0).servers().into_iter().find(|x| x.id == sid).unwrap();
    let ann = sv.channels.iter().find(|c| !is_thread_channel(&c.0.name)).unwrap().0.id;
    let forum = sv.channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;

    // Only the host posts in normal channels.
    assert!(n(&nodes, 1).send_server_message(sid, ann, "me too").is_err(), "members can't post in announcements");
    n(&nodes, 0).send_server_message(sid, ann, "Welcome!").unwrap();
    wait_until("members get the host's post from the bulletin", || (1..4).all(|i| n(&nodes, i).server_messages(sid, ann).iter().any(|m| m.body == "Welcome!"))).await;

    // Bo starts a thread; everyone sees it in the thread list (via the host's bulletin).
    let th = n(&nodes, 1).start_thread(sid, forum, "Project Lotus", "a mod for the visuals").unwrap();
    wait_until("thread listed everywhere", || (0..4).all(|i| n(&nodes, i).threads(sid, forum).iter().any(|t| t.0.id == th))).await;

    // Cy opens it and is connected live; a reply reaches Bo (who has it open) directly.
    n(&nodes, 2).open_thread(sid, th);
    wait_until("Cy is live in the thread", || matches!(n(&nodes, 2).thread_live(sid, th), reaper_node::ThreadLive::Live(_))).await;
    let tc = thread_channel(&th);
    n(&nodes, 2).send_server_message(sid, tc, "looks great").unwrap();
    wait_until("Bo got the reply live", || n(&nodes, 1).server_messages(sid, tc).iter().any(|m| m.body == "looks great")).await;
    // Bo started the thread: the reply is in his inbox.
    wait_until("reply in my thread goes to my inbox", || n(&nodes, 1).inbox().iter().any(|x| x.snippet == "looks great" && !x.ping && !x.read)).await;

    // Profile pictures reach members who aren't friends: the host's through the bulletin, Bo's
    // only P2P (Cy is connected to him in the thread).
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend(vec![n; 300]); v };
    n(&nodes, 0).set_picture(false, Some(png(1))).unwrap();
    n(&nodes, 1).set_picture(false, Some(png(2))).unwrap();
    let (host, bo) = (n(&nodes, 0).my_id(), n(&nodes, 1).my_id());
    wait_until("Cy sees the host's picture", || n(&nodes, 2).picture(host, false) == Some(png(1))).await;
    wait_until("Cy sees Bo's picture", || n(&nodes, 2).picture(bo, false) == Some(png(2))).await;
    assert!(n(&nodes, 2).member_pic_key(host).is_some());
    // Name colour / font travel too (Cy isn't Bo's friend).
    n(&nodes, 1).set_card(reaper_core::protocol::CardInfo { color: Some([255, 0, 0]), font: 2, ..Default::default() });
    wait_until("Cy sees Bo's name colour", || n(&nodes, 2).member_card(bo).map_or(false, |c| c.color == Some([255, 0, 0]) && c.font == 2)).await;
    n(&nodes, 1).set_pronouns("he/him");
    n(&nodes, 1).update_profile("Bo", "I make mods").unwrap();
    wait_until("Cy sees Bo's pronouns and About Me", || n(&nodes, 2).pronouns(bo) == "he/him" && n(&nodes, 2).member_bio(bo).as_deref() == Some("I make mods")).await;

    // A key-locked thread: everyone sees the title, only people with the key read it.
    let lt = n(&nodes, 1).start_thread_locked(sid, forum, "Secret", "the plan", Some(reaper_node::ThreadLockChoice::Key("hunter2".into()))).unwrap();
    wait_until("Cy lists the locked thread", || n(&nodes, 2).threads(sid, forum).iter().any(|t| t.0.id == lt)).await;
    let shown = n(&nodes, 2).threads(sid, forum).into_iter().find(|t| t.0.id == lt).unwrap().0.body;
    assert!(shown.starts_with("Secret") && !shown.contains("the plan"));
    assert!(!n(&nodes, 2).unlock_thread(sid, lt, "nope"));
    assert!(n(&nodes, 2).unlock_thread(sid, lt, "hunter2"));
    assert!(n(&nodes, 2).thread_starter(sid, thread_channel(&lt)).unwrap().body.contains("the plan"));

    // A friends-only thread: Cy and the host aren't Bo's friends, so they never see it.
    let ft = n(&nodes, 1).start_thread_locked(sid, forum, "Just us", "hi friends", Some(reaper_node::ThreadLockChoice::Friends)).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(n(&nodes, 1).threads(sid, forum).iter().any(|t| t.0.id == ft), "Bo sees his own");
    assert!(!n(&nodes, 2).threads(sid, forum).iter().any(|t| t.0.id == ft) && !n(&nodes, 0).threads(sid, forum).iter().any(|t| t.0.id == ft), "nobody else does");

    // A call in a thread: Bo and Cy (both in it) can talk.
    n(&nodes, 1).join_voice(sid, tc).unwrap();
    n(&nodes, 2).join_voice(sid, tc).unwrap();
    wait_until("both in the thread call", || n(&nodes, 2).voice_participants(sid, tc).len() == 2).await;
    wait_until("Bo sees Cy in the call too", || n(&nodes, 1).voice_participants(sid, tc).len() == 2).await;
    // Camera frames go to the others in the call.
    let mut got = false;
    for _ in 0..100 {
        n(&nodes, 1).send_group_media(1, vec![0xFF, 0xD8, 1, 2, 3]);
        if n(&nodes, 2).group_frames(sid, tc).iter().any(|f| f.0 == n(&nodes, 1).my_id() && f.1 == 1) { got = true; break; }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(got, "Cy got Bo's camera frame");
    n(&nodes, 1).leave_voice(); n(&nodes, 2).leave_voice();

    // Dee is offline; Cy pings her: it goes into Cy's mailbox, and Dee reads it when she's back.
    nodes[3].0.shutdown(); net.take_offline("c3.onion");
    n(&nodes, 2).send_server_message(sid, tc, "@Dee you should see this").unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (dee, _e) = start_cloud(&net, &cloud, dirs[3].path(), "Dee", "c3b.onion");
    dee.transport_ready();
    dee.set_backup_store(Some(cloud.store("Dee")));
    wait_until("Dee got the ping from Cy's mailbox", || dee.server_messages(sid, tc).iter().any(|m| m.body.contains("@Dee"))).await;
    nodes.push((dee, _e));

    // Roles: the host makes a "Mod" role that may post in announcement channels and gives it to Cy.
    use reaper_core::server::{perm, Role};
    let cy = n(&nodes, 2).my_id();
    n(&nodes, 0).edit_layout(sid, |l| { l.roles.push(Role { id: [1; 8], name: "Mod".into(), color: [200, 80, 80], perms: perm::POST | perm::BAN }); l.assigned.push((cy, vec![[1; 8]])); }).unwrap();
    wait_until("Cy has the role", || n(&nodes, 2).my_perms(sid) & perm::POST != 0).await;
    assert!(n(&nodes, 2).edit_layout(sid, |l| l.roles[0].perms = perm::ALL).is_err(), "can't change her own (top) role");
    n(&nodes, 2).send_server_message(sid, ann, "mod announcement").unwrap();
    wait_until("the host got the mod's post", || n(&nodes, 0).server_messages(sid, ann).iter().any(|m| m.body == "mod announcement")).await;
    // A category, made on demand.
    n(&nodes, 0).edit_layout(sid, |l| l.categories.push(reaper_core::server::Category { id: [9; 8], name: "Main channels".into(), channels: vec![ann] })).unwrap();
    wait_until("Cy sees the category", || n(&nodes, 2).server_layout(sid).map_or(false, |l| l.categories.iter().any(|c| c.name == "Main channels"))).await;

    // Banning Bo: no key rotation (no per-member keys), the ban list in the bulletin is enough.
    // Bo's app sees it and drops the server; nobody connects to Bo any more.
    n(&nodes, 0).kick_member(sid, n(&nodes, 1).my_id()).unwrap();
    assert_eq!(n(&nodes, 0).server_key_epoch(sid), 0, "communities don't rotate");
    wait_until("Bo is out", || n(&nodes, 1).servers().iter().all(|s| s.id != sid)).await;
    wait_until("Cy knows Bo is banned", || n(&nodes, 2).banned_members(sid).contains(&n(&nodes, 1).my_id())).await;
    n(&nodes, 0).send_server_message(sid, ann, "after the kick").unwrap();
    wait_until("Cy reads on the new key", || n(&nodes, 2).server_messages(sid, ann).iter().any(|m| m.body == "after the kick")).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// The host's announcements go through the cloud bulletin; only when the cloud can't take them do
/// they go to members directly (paced, a few connections at a time).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn announcements_fall_back_to_paced_p2p_when_the_cloud_is_down() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let k = 6;
    let dirs: Vec<_> = (0..k).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..k).map(|i| start_cloud(&net, &cloud, dirs[i].path(), &format!("U{i}"), &format!("f{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("U0")));
    let sid = nodes[0].0.create_community("Big", None).unwrap();
    wait_until("bulletin published", || nodes[0].0.server_has_bulletin(sid)).await;
    let s = nodes[0].0.export_server_string(sid, None, false).unwrap();
    for i in 1..k { nodes[i].0.import_server_string(&s, None).unwrap(); }
    let ann = nodes[0].0.servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| !is_thread_channel(&c.0.name)).unwrap().0.id;

    // Normal case: through the bulletin.
    nodes[0].0.send_server_message(sid, ann, "via cloud").unwrap();
    wait_until("everyone read it from the bulletin", || (1..k).all(|i| nodes[i].0.server_messages(sid, ann).iter().any(|m| m.body == "via cloud"))).await;

    // The host's image in a normal channel rides in the bulletin: members get it with the host offline.
    let img_dir = tempfile::tempdir().unwrap();
    let mut paths = vec![];
    for n in 0..6u8 { let p = img_dir.path().join(format!("pic{n}.png")); std::fs::write(&p, vec![n; 1000 + n as usize]).unwrap(); paths.push(p); }
    // (A second apart: messages are timestamped to the second.)
    for p in &paths { nodes[0].0.post_server_file(sid, ann, p, "", false).await.unwrap(); tokio::time::sleep(Duration::from_millis(1100)).await; }
    let att_of = |i: usize, name: &str| nodes[i].0.server_messages(sid, ann).iter().flat_map(|m| reaper_core::server::ServerAtt::split(&m.body).1).find(|a| a.name == name);
    wait_until("members got the newest image from the cloud", || (1..k).all(|i| att_of(i, "pic5.png").map_or(false, |a| nodes[i].0.server_att_path(&a.id).is_some()))).await;
    // Someone joining now only finds the 5 newest in the bulletin (older ones come from the host's device).
    let late_dir = tempfile::tempdir().unwrap();
    let (late, _le) = start_cloud(&net, &cloud, late_dir.path(), "Late", "late.onion");
    late.transport_ready();
    late.import_server_string(&nodes[0].0.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let late_att = |name: &str| late.server_messages(sid, ann).iter().flat_map(|m| reaper_core::server::ServerAtt::split(&m.body).1).find(|a| a.name == name);
    wait_until("late joiner got pic1..5", || (1..6).all(|n| late_att(&format!("pic{n}.png")).map_or(false, |a| late.server_att_path(&a.id).is_some()))).await;
    assert!(late_att("pic0.png").map_or(false, |a| late.server_att_path(&a.id).is_none()), "only the 5 newest go in the bulletin");
    late.shutdown();

    // The host needs members' addresses for the fallback: here they come from a thread they all opened.
    let forum = nodes[0].0.servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let th = nodes[0].0.start_thread(sid, forum, "hi", "say hi").unwrap();
    wait_until("thread everywhere", || (1..k).all(|i| nodes[i].0.threads(sid, forum).iter().any(|t| t.0.id == th))).await;
    for i in 1..k { nodes[i].0.open_thread(sid, th); }
    wait_until("host knows everyone", || nodes[0].0.servers().iter().find(|x| x.id == sid).map_or(false, |x| x.members.len() >= k)).await;

    // Cloud down: the host pushes it to each member itself, a few at a time.
    *cloud.broken.lock().unwrap() = true;
    nodes[0].0.send_server_message(sid, ann, "cloud is down").unwrap();
    wait_until("everyone got it over P2P", || (1..k).all(|i| nodes[i].0.server_messages(sid, ann).iter().any(|m| m.body == "cloud is down"))).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// A community host's image stored in the server cloud (the 5-slot choice) must be downloadable by
/// members even while the host is OFFLINE. Regression: the cloud upload used a non-hex file name
/// ("att-<id>"), which the cloud rejects (hex-only), so the upload silently fell back to P2P and
/// `a.cloud` was never set - members could only get it while the host was online.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_cloud_image_downloads_while_host_offline() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let hdir = tempfile::tempdir().unwrap();
    let mdir = tempfile::tempdir().unwrap();
    let (host, _he) = start_cloud(&net, &cloud, hdir.path(), "Host", "host.onion");
    let (mem, _me) = start_cloud(&net, &cloud, mdir.path(), "Mem", "mem.onion");
    host.transport_ready(); mem.transport_ready();
    host.set_backup_store(Some(cloud.store("Host")));
    let host_id = host.my_id();
    let sid = host.create_community("Pics", None).unwrap();
    wait_until("bulletin published", || host.server_has_bulletin(sid)).await;
    mem.import_server_string(&host.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let ann = host.servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| !is_thread_channel(&c.0.name)).unwrap().0.id;

    // A >2 MB image: too big for the bulletin (BULLETIN_IMAGE_MAX), so the ONLY way a member can get
    // it is the host's cloud. Posted with cloud = true (the host's "store in my cloud" choice).
    let img_dir = tempfile::tempdir().unwrap();
    let p = img_dir.path().join("big.png");
    std::fs::write(&p, vec![7u8; 3 * 1024 * 1024]).unwrap();
    host.post_server_file(sid, ann, &p, "", true).await.unwrap();

    // The member learns about it (the message body rides the bulletin) and sees it IS cloud-backed.
    let att_of = || mem.server_messages(sid, ann).iter().flat_map(|m| reaper_core::server::ServerAtt::split(&m.body).1).find(|a| a.name == "big.png");
    wait_until("member sees the cloud attachment", || att_of().map_or(false, |a| a.cloud_ready().is_some())).await;

    // Host offline: the file can only come from the host's cloud now.
    host.shutdown();
    let a = att_of().unwrap();
    mem.download_server_att(sid, host_id, a.clone());
    wait_until("member downloaded the host's image from the cloud with the host offline", || mem.server_att_path(&a.id).is_some()).await;
    mem.shutdown();
}

/// Server attachments are content-addressed: the SAME file posted twice gets the SAME id, so a member
/// that already has it doesn't download it again (and the cloud copy is deduplicated to one file).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_server_files_are_reused_not_redownloaded() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let hdir = tempfile::tempdir().unwrap();
    let mdir = tempfile::tempdir().unwrap();
    let (host, _he) = start_cloud(&net, &cloud, hdir.path(), "Host", "host2.onion");
    let (mem, _me) = start_cloud(&net, &cloud, mdir.path(), "Mem", "mem2.onion");
    host.transport_ready(); mem.transport_ready();
    host.set_backup_store(Some(cloud.store("Host")));
    let sid = host.create_community("Pics2", None).unwrap();
    wait_until("bulletin", || host.server_has_bulletin(sid)).await;
    mem.import_server_string(&host.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let ann = host.servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| !is_thread_channel(&c.0.name)).unwrap().0.id;

    let img_dir = tempfile::tempdir().unwrap();
    let p = img_dir.path().join("same.png");
    std::fs::write(&p, vec![9u8; 1500]).unwrap();
    // Post the identical file twice (two separate messages).
    host.post_server_file(sid, ann, &p, "first", true).await.unwrap();
    host.post_server_file(sid, ann, &p, "second", true).await.unwrap();

    let atts = || -> Vec<reaper_core::server::ServerAtt> { mem.server_messages(sid, ann).iter().flat_map(|m| reaper_core::server::ServerAtt::split(&m.body).1).collect() };
    wait_until("member sees both messages' attachment", || atts().len() >= 2).await;
    let a = atts();
    // Content-addressed: identical bytes => identical id (so both messages point at the one file).
    assert!(a.iter().all(|x| x.id == a[0].id), "the same file must get the same content-addressed id");
    mem.shutdown(); host.shutdown();
}

/// Per-server name and picture, message edits and replies in a small server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_profiles_edits_and_replies() {
    use reaper_core::server::split_reply;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Bo"][i], &format!("p{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, b) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = h.create_server("Small", None, None).unwrap();
    b.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let ch = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    wait_until("both members", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.len() == 2)).await;

    // Bo uses another name and picture in this server only.
    let mut png = vec![0x89, b'P', b'N', b'G']; png.extend(vec![7u8; 200]);
    b.set_server_profile(sid, Some("Bobby".into()), Some(png.clone())).unwrap();
    wait_until("host sees Bo's server name", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.name == "Bobby"))).await;
    wait_until("host sees Bo's server picture", || h.server_pic(sid, b.my_id()) == Some(png.clone())).await;
    assert_eq!(h.picture(b.my_id(), false), None, "his usual picture isn't replaced elsewhere");

    // Edits: only the author's count.
    b.send_server_message(sid, ch, "helo").unwrap();
    wait_until("host got it", || h.server_messages(sid, ch).iter().any(|m| m.body == "helo")).await;
    let mid = h.server_messages(sid, ch).iter().find(|m| m.body == "helo").unwrap().id;
    assert!(h.edit_server_message(sid, mid, "nope").is_err(), "can't edit someone else's");
    b.edit_server_message(sid, mid, "hello").unwrap();
    wait_until("host sees the edit", || h.server_messages(sid, ch).iter().any(|m| m.id == mid && m.body == "hello")).await;
    assert!(h.edited_server_messages(sid, ch).contains(&mid));

    // Replies point at the message.
    h.reply_server_message(sid, ch, mid, "hi Bobby").unwrap();
    wait_until("Bo sees the reply", || b.server_messages(sid, ch).iter().any(|m| split_reply(&m.body) == (Some(mid), "hi Bobby".to_string()))).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// Editing a DM changes the friend's copy too; replies keep what they reply to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dm_edits_and_replies() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "e1.onion");
    let (b, _eb) = start(&net, db.path(), "Ben", "e2.onion");
    a.transport_ready(); b.transport_ready();
    friends(&a, &b).await;
    let mid = a.send_text(b.my_id(), "teh plan", None).await.unwrap();
    wait_until("Ben got it", || b.messages(a.my_id()).iter().any(|m| m.id == mid)).await;
    assert!(b.edit_message(a.my_id(), mid, "nope").is_err(), "only your own");
    a.edit_message(b.my_id(), mid, "the plan").unwrap();
    wait_until("Ben sees the edit", || b.messages(a.my_id()).iter().any(|m| m.id == mid && m.body == "the plan")).await;
    assert!(b.is_edited(&mid));
    a.set_pronouns("she/her");
    wait_until("Ben sees Ann's pronouns", || b.pronouns(a.my_id()) == "she/her").await;
    let r = b.send_text(a.my_id(), "sounds good", Some(mid)).await.unwrap();
    wait_until("Ann gets the reply", || a.messages(b.my_id()).iter().any(|m| m.id == r && m.reply_to == Some(mid))).await;
    a.shutdown(); b.shutdown();
}

/// A member with no cloud account starts a thread: it goes out P2P (paced) and reaches the cloud
/// through people who have one, so everyone sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn threads_from_members_without_cloud_still_spread() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy", "Nocloud"][i], &format!("q{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    nodes[1].0.set_backup_store(Some(cloud.store("Amy")));
    let (h, a, n) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let inv = h.export_server_string(sid, None, false).unwrap();
    a.import_server_string(&inv, None).unwrap();
    n.import_server_string(&inv, None).unwrap();
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let t = n.start_thread(sid, forum, "No cloud here", "can you see this?").unwrap();
    wait_until("the host got it directly", || h.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    wait_until("Amy got it (through the cloud)", || a.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// After the one-click grant (Google's picker), a member's "I'm here" goes as a comment on the
/// host's bulletin, and the host's app picks it up and deletes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn granted_members_leave_a_notice_on_the_bulletin() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy"][i], &format!("g{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    nodes[1].0.set_backup_store(Some(cloud.store("Amy")));
    let (h, a) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    net.take_offline("g0.onion"); // the host can't be reached: only the cloud is left
    a.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    a.notice_granted(sid);
    wait_until("Amy left a notice", || *cloud.comment_count.lock().unwrap() > 0).await;
    wait_until("the host found Amy through it", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == a.my_id()))).await;
    // A new thread goes to the host as a comment too (the host is still unreachable over P2P).
    use reaper_core::server::is_thread_channel;
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let before = *cloud.comment_count.lock().unwrap();
    let t = a.start_thread(sid, forum, "Via a comment", "hi").unwrap();
    wait_until("a thread notice was left", || *cloud.comment_count.lock().unwrap() > before).await;
    wait_until("the host has the thread", || h.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// A file posted in a server (kept on the poster's device) downloads over P2P.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_files_download_from_the_poster() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Bo"][i], &format!("d{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, b) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = h.create_server("Files", None, None).unwrap();
    b.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    wait_until("both in", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.len() == 2)).await;
    let ch = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    let src = dirs[0].path().join("cat.gif");
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();
    h.post_server_file(sid, ch, &src, "look", false).await.unwrap();
    let att = || b.server_messages(sid, ch).iter().flat_map(|m| reaper_core::server::ServerAtt::split(&m.body).1).next();
    wait_until("Bo has the message", || att().is_some()).await;
    let a = att().unwrap();
    b.download_server_att(sid, h.my_id(), a.clone());
    wait_until("downloaded", || b.server_att_path(&a.id).is_some()).await;
    assert_eq!(std::fs::read(b.server_att_path(&a.id).unwrap()).unwrap(), data);
    for (x, _) in &nodes { x.shutdown(); }
}

/// A message the host deletes disappears for members who got it from the cloud bulletin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletions_reach_cloud_synced_members() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Tess"][i], &format!("x{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, t) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    t.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let ann = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| !is_thread_channel(&c.0.name)).unwrap().0.id;
    h.send_server_message(sid, ann, "keep me").unwrap();
    h.send_server_message(sid, ann, "delete me").unwrap();
    wait_until("Tess has both", || t.server_messages(sid, ann).len() == 2).await;
    let gone = h.server_messages(sid, ann).into_iter().find(|m| m.body == "delete me").unwrap().id;
    h.delete_server_message(sid, gone);
    wait_until("Tess lost it", || !t.server_messages(sid, ann).iter().any(|m| m.id == gone)).await;
    assert!(t.server_messages(sid, ann).iter().any(|m| m.body == "keep me"));
    for (x, _) in &nodes { x.shutdown(); }
}

/// Joining from the small QR invite: the rest comes from the host's bulletin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn join_from_a_qr_invite() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Qin"][i], &format!("r{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, q) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = h.create_community("QR Land", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let ann = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    h.send_server_message(sid, ann, "welcome").unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let code = h.export_server_qr(sid).unwrap();
    assert!(code.len() < 1200, "fits in a QR code ({} chars)", code.len());
    assert_eq!(q.import_server_qr(&code).await.unwrap(), sid);
    let sv = q.servers().into_iter().find(|s| s.id == sid).unwrap();
    assert!(sv.name.contains("QR Land") && sv.channels.len() >= 2);
    wait_until("Qin has the host's post", || q.server_messages(sid, ann).iter().any(|m| m.body == "welcome")).await;
    assert!(q.import_server_qr(&code.replace("anarchia-srvqr1:", "anarchia-srvqr1:AAAA")).await.is_err(), "a damaged code is refused");
    for (x, _) in &nodes { x.shutdown(); }
}

/// Pictures, banner and pronouns set BEFORE becoming friends reach both sides once the request is
/// accepted (the requester's copy sent with the request was dropped until then); a later change
/// reaches the friend too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn profile_set_before_befriending_reaches_both() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "pf1.onion");
    let (b, _eb) = start(&net, db.path(), "Ben", "pf2.onion");
    a.transport_ready(); b.transport_ready();
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([n; 40]); v };
    a.set_picture(false, Some(png(1))).unwrap(); a.set_picture(true, Some(png(2))).unwrap(); a.set_pronouns("she/her");
    b.set_picture(false, Some(png(3))).unwrap(); b.set_picture(true, Some(png(4))).unwrap(); b.set_pronouns("he/him");
    friends(&a, &b).await; // Ben sends the request, Ann accepts
    let has = |n: &Node, who| n.contacts().iter().any(|c| c.id == who && c.avatar_key.is_some() && c.banner_key.is_some());
    wait_until("Ann has Ben's picture, banner and pronouns", || has(&a, b.my_id()) && a.pronouns(b.my_id()) == "he/him").await;
    wait_until("Ben has Ann's picture, banner and pronouns", || has(&b, a.my_id()) && b.pronouns(a.my_id()) == "she/her").await;
    let before = a.contacts().iter().find(|c| c.id == b.my_id()).unwrap().avatar_key;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    b.set_picture(false, Some(png(9))).unwrap();
    wait_until("Ann gets Ben's new picture", || a.contacts().iter().any(|c| c.id == b.my_id() && c.avatar_key.is_some() && c.avatar_key != before)).await;
    a.shutdown(); b.shutdown();
}

/// Sending a request shows the other person's full profile (picture, banner, pronouns) at once,
/// before they accept, also when they have a cloud linked. The other way round stays gated: the
/// one who got the request sees only the requester's name until accepting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requester_sees_full_profile_before_accept() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start_cloud(&net, &cloud, da.path(), "Ann", "rq1.onion");
    let (b, _eb) = start(&net, db.path(), "Ben", "rq2.onion");
    a.transport_ready(); b.transport_ready();
    a.set_backup_store(Some(cloud.store("ann")));
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([n; 40]); v };
    a.set_picture(false, Some(png(1))).unwrap(); a.set_picture(true, Some(png(2))).unwrap(); a.set_pronouns("she/her");
    b.set_picture(false, Some(png(3))).unwrap(); b.set_pronouns("he/him");
    let inv = a.create_invite(None, 300).unwrap();
    b.add_friend(&inv, None).await.unwrap(); // Ben asks Ann (who has a cloud)
    wait_until("Ben sees Ann's name, picture, banner and pronouns while waiting", || {
        b.contacts().iter().any(|c| c.id == a.my_id() && c.request == FriendState::Outgoing && c.name == "Ann" && c.avatar_key.is_some() && c.banner_key.is_some())
            && b.pronouns(a.my_id()) == "she/her"
    }).await;
    wait_until("Ann sees Ben's request", || a.contacts().iter().any(|c| c.id == b.my_id() && c.name == "Ben")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(a.contacts().iter().any(|c| c.id == b.my_id() && c.avatar_key.is_none()), "no pictures from a stranger before accepting");
    a.accept_friend(b.my_id()).unwrap();
    wait_until("Ann gets Ben's picture after accepting", || a.contacts().iter().any(|c| c.id == b.my_id() && c.avatar_key.is_some())).await;
    a.shutdown(); b.shutdown();
}

/// A requester WITH a cloud: the one they asked sees their picture, banner and pronouns before
/// accepting (the requester's cloud link vouches for them).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requester_with_cloud_shows_profile_before_accept() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "rc1.onion");
    let (b, _eb) = start_cloud(&net, &cloud, db.path(), "Ben", "rc2.onion");
    a.transport_ready(); b.transport_ready();
    b.set_backup_store(Some(cloud.store("ben")));
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([n; 40]); v };
    b.set_picture(false, Some(png(3))).unwrap(); b.set_picture(true, Some(png(4))).unwrap(); b.set_pronouns("he/him");
    let inv = a.create_invite(None, 300).unwrap();
    b.add_friend(&inv, None).await.unwrap(); // Ben (with a cloud) asks Ann
    wait_until("Ann sees Ben's name, picture, banner and pronouns before accepting", || {
        a.contacts().iter().any(|c| c.id == b.my_id() && c.request == FriendState::Incoming && c.name == "Ben" && c.avatar_key.is_some() && c.banner_key.is_some())
            && a.pronouns(b.my_id()) == "he/him"
    }).await;
    a.shutdown(); b.shutdown();
}

/// The real case: a friend joins from an invite card (QR code inside), has no cloud account, and
/// another member is offline. The host must list them, they must get every thread, and a thread
/// they start must reach the host AND the host's bulletin (so cloud readers get it too).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invited_member_without_cloud_joins_fully() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..4).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy", "Off", "Vee"][i], &format!("iv{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    nodes[1].0.set_backup_store(Some(cloud.store("Amy")));
    let (h, a, off, v) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone(), nodes[3].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let inv = h.export_server_string(sid, None, false).unwrap();
    a.import_server_string(&inv, None).unwrap();
    off.import_server_string(&inv, None).unwrap();
    wait_until("host lists Amy and Off", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.len() == 3)).await;
    net.take_offline("iv2.onion");
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let t_host = h.start_thread(sid, forum, "Host thread", "hi").unwrap();
    let t_amy = a.start_thread(sid, forum, "Amy thread", "yo").unwrap();
    wait_until("host has Amy's thread", || h.threads(sid, forum).iter().any(|x| x.0.id == t_amy)).await;
    tokio::time::sleep(Duration::from_secs(3)).await; // bulletin refresh
    // Vee joins from the QR code inside the invite card.
    let code = h.export_server_qr(sid).unwrap();
    assert_eq!(v.import_server_qr(&code).await.unwrap(), sid);
    wait_until("Vee has both threads", || { let t = v.threads(sid, forum); t.iter().any(|x| x.0.id == t_host) && t.iter().any(|x| x.0.id == t_amy) }).await;
    wait_until("host lists Vee", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == v.my_id()))).await;
    let t_vee = v.start_thread(sid, forum, "Vee thread", "made with no cloud").unwrap();
    wait_until("host got Vee's thread", || h.threads(sid, forum).iter().any(|x| x.0.id == t_vee)).await;
    // ...and it's in the host's bulletin: someone joining fresh from the cloud sees it.
    let d5 = tempfile::tempdir().unwrap();
    let (late, _el) = start_cloud(&net, &cloud, d5.path(), "Late", "iv5.onion");
    late.transport_ready();
    net.take_offline("iv1.onion"); net.take_offline("iv3.onion");
    tokio::time::sleep(Duration::from_secs(3)).await;
    net.take_offline("iv0.onion"); // only the cloud is left
    assert_eq!(late.import_server_qr(&code).await.unwrap(), sid);
    wait_until("the bulletin carries Vee's thread", || late.threads(sid, forum).iter().any(|x| x.0.id == t_vee)).await;
    late.shutdown();
    for (x, _) in &nodes { x.shutdown(); }
}

/// The host can't be reached when someone joins (no cloud on their side): once the host is back,
/// the newcomer's app keeps trying, the host lists them and their thread arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn join_reaches_the_host_after_a_failed_first_try() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Vee"][i], &format!("jf{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, v) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let code = h.export_server_qr(sid).unwrap();
    net.take_offline("jf0.onion");
    assert_eq!(v.import_server_qr(&code).await.unwrap(), sid);
    tokio::time::sleep(Duration::from_secs(2)).await; // its first try fails
    net.bring_back("jf0.onion");
    wait_until("host lists Vee", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == v.my_id()))).await;
    let t = v.start_thread(sid, forum, "Hello", "made after the host came back").unwrap();
    wait_until("host got Vee's thread", || h.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// A newcomer announces themselves to the members listed in the host's bulletin (not just the
/// host): with the host offline, a listed member still learns about them and sends what's new.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn newcomer_announces_to_listed_members() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy", "Vee"][i], &format!("na{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, a, v) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    a.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    wait_until("host lists Amy", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == a.my_id()))).await;
    tokio::time::sleep(Duration::from_secs(3)).await; // Amy is in the bulletin's member list
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let code = h.export_server_qr(sid).unwrap();
    net.take_offline("na0.onion"); // host unreachable from here on
    let t = a.start_thread(sid, forum, "Fresh", "posted while the host is away").unwrap();
    assert_eq!(v.import_server_qr(&code).await.unwrap(), sid);
    wait_until("Amy knows Vee joined", || a.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == v.my_id()))).await;
    wait_until("Vee got Amy's new thread from Amy", || v.threads(sid, forum).iter().any(|x| x.0.id == t)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// The real test setup: the newcomer has a cloud account but uploading to it fails (Tor exits
/// timing out), they never did the picker grant, and they're friends with the host. The host
/// still lists them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn friend_with_failing_cloud_still_joins() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let bad = MemCloud::new();
    *bad.broken.lock().unwrap() = true;
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Off", "Vee"][i], &format!("fw{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, off, v) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    v.set_backup_store(Some(bad.store("Vee")));
    friends(&h, &v).await;
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    off.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    wait_until("host lists Off", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == off.my_id()))).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    net.take_offline("fw1.onion"); // a listed member who's offline
    let code = h.export_server_qr(sid).unwrap();
    assert_eq!(v.import_server_qr(&code).await.unwrap(), sid);
    wait_until("host lists Vee", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == v.my_id()))).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// Invited by a friend who isn't the host: the newcomer and that friend sync with each other
/// directly (the host offline the whole time).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn friends_in_a_community_sync_directly() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy", "Vee"][i], &format!("fs{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, a, v) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    a.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let code = a.export_server_qr(sid).unwrap(); // Amy's invite
    net.take_offline("fs0.onion");
    friends(&a, &v).await;
    assert_eq!(v.import_server_qr_from(&code, Some(a.my_id())).await.unwrap(), sid);
    wait_until("Amy knows Vee", || a.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == v.my_id()))).await;
    let t1 = a.start_thread(sid, forum, "From Amy", "hi Vee").unwrap();
    wait_until("Vee has Amy's thread", || v.threads(sid, forum).iter().any(|x| x.0.id == t1)).await;
    let t2 = v.start_thread(sid, forum, "From Vee", "hi Amy").unwrap();
    wait_until("Amy has Vee's thread", || a.threads(sid, forum).iter().any(|x| x.0.id == t2)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// A no-cloud member starts a thread, then gets banned: the thread stays (like Discord) and
/// reaches everyone through the host: members already in, and people joining later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn banned_members_old_threads_still_reach_everyone() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..4).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Tess", "Vee", "Late"][i], &format!("bt{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Host")));
    let (h, t, v, late) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone(), nodes[3].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let code = h.export_server_qr(sid).unwrap();
    assert_eq!(t.import_server_qr(&code).await.unwrap(), sid);
    let forum = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let th = t.start_thread(sid, forum, "User-made thread", "Testing a thread created by a user!").unwrap();
    wait_until("host has Tess's thread", || h.threads(sid, forum).iter().any(|x| x.0.id == th)).await;
    net.take_offline("bt1.onion"); // Tess goes away for good
    h.kick_member(sid, t.my_id()).unwrap();
    assert_eq!(v.import_server_qr(&code).await.unwrap(), sid);
    wait_until("Vee sees the banned member's old thread", || v.threads(sid, forum).iter().any(|x| x.0.id == th)).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    net.take_offline("bt0.onion"); net.take_offline("bt2.onion"); // only the host's cloud file left
    assert_eq!(late.import_server_qr(&code).await.unwrap(), sid);
    wait_until("a later joiner sees it from the bulletin", || late.threads(sid, forum).iter().any(|x| x.0.id == th)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// Friends see my servers only when I turn it on, can join only when I allow it, and a server I
/// hide disappears from their list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn friends_discover_and_join_servers() {
    use reaper_node::Share;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Ann", "Ben"][i], &format!("ds{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    nodes[0].0.set_backup_store(Some(cloud.store("Ann")));
    let (a, b) = (nodes[0].0.clone(), nodes[1].0.clone());
    friends(&a, &b).await;
    let big = a.create_community("Big", None).unwrap();
    let small = a.create_server("Small", None, None).unwrap();
    wait_until("bulletin", || a.server_has_bulletin(big)).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(b.discover_servers().is_empty(), "off by default");
    a.set_servers_visible(true);
    wait_until("Ben sees both servers", || b.discover_servers().len() == 2).await;
    assert!(b.discover_servers().iter().all(|d| d.joinable_via.is_none()), "visible, but no joining yet");
    assert!(b.join_friend_server(a.my_id(), big).await.is_err());
    a.set_servers_joinable(true);
    wait_until("joinable now", || b.discover_servers().iter().all(|d| d.joinable_via == Some(a.my_id()))).await;
    a.set_server_share(small, Share::Off, Share::Default);
    wait_until("Small is hidden", || b.discover_servers().len() == 1).await;
    assert_eq!(b.join_friend_server(a.my_id(), big).await.unwrap(), big);
    wait_until("Ann lists Ben", || a.servers().iter().find(|s| s.id == big).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == b.my_id()))).await;
    assert!(b.discover_servers().is_empty(), "servers I'm in aren't suggested");
    a.set_servers_visible(false);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!b.servers().is_empty());
    for (x, _) in &nodes { x.shutdown(); }
}

/// A permanent friend code works for several people, and still after the app restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permanent_friend_codes_work() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, _ea) = start(&net, dirs[0].path(), "Ann", "pc0.onion");
    let (b, _eb) = start(&net, dirs[1].path(), "Ben", "pc1.onion");
    let (c, _ec) = start(&net, dirs[2].path(), "Cat", "pc2.onion");
    for x in [&a, &b, &c] { x.transport_ready(); }
    let code = a.create_invite_full(None, 0, false, true, "my link").unwrap();
    b.add_friend(&code, None).await.unwrap();
    wait_until("Ben's request arrives", || a.contacts().iter().any(|x| x.id == b.my_id())).await;
    // Ann restarts.
    a.shutdown(); drop(_ea);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (a, _ea) = start(&net, dirs[0].path(), "Ann", "pc0.onion");
    a.transport_ready();
    assert!(a.invites().iter().any(|i| i.permanent), "the permanent code is still listed");
    c.add_friend(&code, None).await.unwrap();
    wait_until("Cat's request arrives", || a.contacts().iter().any(|x| x.id == c.my_id())).await;
    for x in [&a, &b, &c] { x.shutdown(); }
}

/// "I joined" comments carry how to reach the newcomer over Tor; other members read them straight
/// from the host's file (host away), and the host keeps one per member.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn newcomers_found_through_the_hosts_comments() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy", "Neo"][i], &format!("jc{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, n) in ["Host", "Amy", "Neo"].iter().enumerate() { nodes[i].0.set_backup_store(Some(cloud.store(n))); }
    let (h, a, n) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    let sid = h.create_community("Big", None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let inv = h.export_server_string(sid, None, false).unwrap();
    a.import_server_string(&inv, None).unwrap();
    a.notice_granted(sid); // Amy picked the host's file once
    wait_until("host lists Amy", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == a.my_id()))).await;
    // The host goes away; Neo joins and leaves his "I joined" comment.
    net.take_offline("jc0.onion");
    net.take_offline("jc1.onion"); // nobody can reach Amy over P2P either: only the cloud is left
    n.import_server_string(&inv, None).unwrap();
    n.notice_granted(sid);
    wait_until("Amy found Neo through the host's file", || a.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == n.my_id()))).await;
    // The host comes back: it keeps one comment per member (Neo's, Amy's), not more.
    net.bring_back("jc0.onion"); net.bring_back("jc1.onion");
    wait_until("host lists Neo", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == n.my_id()))).await;
    n.notice_granted(sid); // posted again (e.g. a new address)
    tokio::time::sleep(Duration::from_secs(3)).await;
    let left = cloud.comments_on_file(&h.server_bulletin_locator(sid).unwrap());
    assert!(left <= 2, "one comment per member: {left}");
    for (x, _) in &nodes { x.shutdown(); }
}

/// Deleting a conversation removes my copy and takes it out of the DM list; it stays out (even when
/// I friend someone else) until there's a new message with that person.
#[tokio::test]
async fn deleted_conversation_stays_hidden_until_a_new_message() {
    let net = MemNet::new();
    let (da, db, dc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "dha.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "dhb.onion");
    let (c, _ec) = start(&net, dc.path(), "Cat", "dhc.onion");
    friends(&a, &b).await;
    let bid = b.my_id();
    b.send_text(a.my_id(), "hello", None).await.unwrap();
    wait_until("message", || a.messages(bid).len() == 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    a.delete_conversation(bid).await;
    let hidden = |n: &Node| n.contacts().iter().find(|x| x.id == bid).map(|x| x.hidden);
    assert_eq!(a.messages(bid).len(), 0, "messages deleted");
    assert_eq!(hidden(&a), Some(true), "out of the DM list, still a friend");
    // Friending someone else doesn't bring it back.
    friends(&a, &c).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(hidden(&a), Some(true), "still hidden after another friendship");
    // A new message does.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    b.send_text(a.my_id(), "you there?", None).await.unwrap();
    wait_until("back in the list", || hidden(&a) == Some(false)).await;
    a.shutdown(); b.shutdown(); c.shutdown();
}

/// A small server with no cloud anywhere: fully peer to peer. Changes reach a member who was offline
/// through any other member, and members keep talking with the host gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_server_without_any_cloud() {
    let net = MemNet::new();
    let (d0, d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (own, _e0) = start(&net, d0.path(), "Own", "p2pown.onion");
    let (b, _e1) = start(&net, d1.path(), "Ben", "p2pben.onion");
    let (c, _e2) = start(&net, d2.path(), "Cid", "p2pcid.onion");
    for n in [&own, &b, &c] { n.transport_ready(); }
    assert!(!own.can_host_servers(), "no cloud linked");
    let sid = own.create_server("Garage", None, None).expect("a small server needs no cloud");
    let code = own.export_server_string(sid, None, false).unwrap();
    b.import_server_string(&code, None).unwrap();
    c.import_server_string(&code, None).unwrap();
    wait_until("three members everywhere", || [&own, &b, &c].iter().all(|n| n.servers().iter().any(|s| s.id == sid && s.members.len() == 3))).await;
    let ch = own.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    let has = |n: &Node, t: &str| n.server_messages(sid, ch).iter().any(|m| m.body == t);
    own.send_server_message(sid, ch, "welcome").unwrap();
    wait_until("everyone has it", || has(&b, "welcome") && has(&c, "welcome")).await;
    // Cid is away while the host renames the server, then the host goes away too.
    net.take_offline("p2pcid.onion");
    own.edit_server(sid, |m| m.name = "Garage Band".into()).unwrap();
    wait_until("Ben has the new name", || b.servers().iter().any(|s| s.id == sid && s.name == "Garage Band")).await;
    own.shutdown(); net.take_offline("p2pown.onion");
    net.bring_back("p2pcid.onion");
    wait_until("Cid gets the new name from Ben", || c.servers().iter().any(|s| s.id == sid && s.name == "Garage Band")).await;
    b.send_server_message(sid, ch, "host is out, still here").unwrap();
    wait_until("Cid gets Ben's post", || has(&c, "host is out, still here")).await;
    c.send_server_message(sid, ch, "same").unwrap();
    wait_until("Ben gets Cid's", || has(&b, "same")).await;
    b.shutdown(); c.shutdown();
}

/// Someone who joins (or comes online) after a call started still sees who's in it.
#[tokio::test]
async fn late_viewers_see_the_call() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start(&net, dirs[i].path(), ["Own", "B", "C"][i], &format!("lv{i}.onion"))).collect();
    let n = |i: usize| &nodes[i].0;
    for (x, _) in &nodes { x.transport_ready(); }
    let sid = n(0).create_server("Club", None, None).unwrap();
    n(0).add_channel(sid, &format!("{}General", reaper_core::server::VOICE_PREFIX)).unwrap();
    let s = n(0).export_server_string(sid, None, false).unwrap();
    n(1).import_server_string(&s, None).unwrap();
    wait_until("B is in", || n(0).servers().first().map_or(false, |s| s.members.len() == 2) && n(1).servers().first().map_or(false, |s| s.channels.len() == 2)).await;
    let vc = n(0).servers()[0].channels.iter().find(|c| reaper_core::server::is_voice_channel(&c.0.name)).unwrap().0.id;
    n(0).join_voice(sid, vc).unwrap();
    n(1).join_voice(sid, vc).unwrap();
    wait_until("both in", || n(0).voice_participants(sid, vc).len() == 2).await;
    // C joins the server only now.
    n(2).import_server_string(&s, None).unwrap();
    wait_until("C has the server", || n(2).servers().first().map_or(false, |s| s.channels.len() == 2)).await;
    let t0 = std::time::Instant::now();
    n(2).set_viewing(Some((sid, vc)));
    wait_until("C sees both in the call", || n(2).voice_participants(sid, vc).len() == 2).await;
    assert!(t0.elapsed() < Duration::from_secs(30), "asking is quick (not the once-a-minute announcement)");
    for (x, _) in &nodes { x.shutdown(); }
}

/// Normal servers too: a member who allowed comments on the host's file says "I joined" there,
/// and the others find them through it while nobody is reachable over P2P.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn normal_servers_announce_joins_on_the_hosts_file() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy", "Neo"][i], &format!("nj{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, n) in ["Host", "Amy", "Neo"].iter().enumerate() { nodes[i].0.set_backup_store(Some(cloud.store(n))); }
    let (h, a, n) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    let sid = h.create_server("Club", None, None).unwrap();
    wait_until("bulletin", || h.server_has_bulletin(sid)).await;
    let inv = h.export_server_string(sid, None, false).unwrap();
    a.import_server_string(&inv, None).unwrap();
    a.notice_granted(sid);
    wait_until("host lists Amy", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == a.my_id()))).await;
    net.take_offline("nj0.onion");
    net.take_offline("nj1.onion");
    n.import_server_string(&inv, None).unwrap();
    n.notice_granted(sid);
    wait_until("Amy found Neo through the host's file", || a.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == n.my_id()))).await;
    // Once each (again once when their member file's link exists), never on every tick.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = cloud.comments_on_file(&h.server_bulletin_locator(sid).unwrap());
    assert!(before <= 4, "at most two per member: {before}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(cloud.comments_on_file(&h.server_bulletin_locator(sid).unwrap()), before);
    for (x, _) in &nodes { x.shutdown(); }
}

/// Two people who never wrote in a thread open it: they still find each other, through someone who
/// heard from both (here the thread's starter, who doesn't have it open).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_who_never_posted_find_each_other_in_a_thread() {
    use reaper_core::server::is_thread_channel;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Bo", "Cy", "Dee"];
    let nodes: Vec<(Node, Events)> = (0..4).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("rt{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, (x, _)) in nodes.iter().enumerate() { x.set_backup_store(Some(cloud.store(names[i]))); }
    let n = |i: usize| nodes[i].0.clone();
    let sid = n(0).create_community("Readers", None).unwrap();
    let s = n(0).export_server_string(sid, None, true).unwrap();
    for i in 1..4 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("members know the bulletin", || (1..4).all(|i| n(i).server_has_bulletin(sid))).await;
    let forum = n(0).servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let th = n(1).start_thread(sid, forum, "Quiet thread", "hello").unwrap();
    n(1).close_thread(sid, th); // Bo doesn't have it open any more
    wait_until("thread listed", || (2..4).all(|i| n(i).threads(sid, forum).iter().any(|t| t.0.id == th))).await;
    n(2).open_thread(sid, th);
    tokio::time::sleep(Duration::from_millis(500)).await;
    n(3).open_thread(sid, th);
    wait_until("Cy and Dee see each other in the thread", || n(2).thread_live(sid, th) == reaper_node::ThreadLive::Live(2) && n(3).thread_live(sid, th) == reaper_node::ThreadLive::Live(2)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// A ping in a thread that can't reach someone (offline): with the setting on, the app offers to
/// leave it as a comment on their member file, and they get it from there when they're back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_pings_can_go_to_their_cloud_as_a_comment() {
    use reaper_core::server::{is_thread_channel, thread_channel};
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Cy", "Dee"];
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("pc{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, (x, _)) in nodes.iter().enumerate() { x.set_backup_store(Some(cloud.store(names[i]))); }
    let n = |i: usize| nodes[i].0.clone();
    let sid = n(0).create_community("Pings", None).unwrap();
    let s = n(0).export_server_string(sid, None, true).unwrap();
    for i in 1..3 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("members know the bulletin", || (1..3).all(|i| n(i).server_has_bulletin(sid))).await;
    let forum = n(0).servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    // Dee's member file exists and Cy knows where it is.
    let th = n(2).start_thread(sid, forum, "Dee's thread", "hi").unwrap();
    let dee = n(2).my_id();
    wait_until("Cy knows Dee's member file", || n(1).server_member_files(sid).contains(&dee)).await;
    // Cy keeps no mailbox of her own (so the comment is the only way), and allows ping comments.
    n(1).set_member_cloud(true, false);
    n(1).set_ping_comments(true);
    nodes[2].0.shutdown(); net.take_offline("pc2.onion");
    n(1).send_server_message(sid, thread_channel(&th), "@Dee look at this").unwrap();
    wait_until("Cy is offered to leave it on Dee's cloud", || n(1).undelivered_pings().iter().any(|p| p.to == dee)).await;
    let p = n(1).undelivered_pings().into_iter().find(|p| p.to == dee).unwrap();
    n(1).send_ping_comment(p.server, p.to, p.msg).await.unwrap();
    assert!(n(1).undelivered_pings().is_empty());
    let (d2, _e) = start_cloud(&net, &cloud, dirs[2].path(), "Dee", "pc2b.onion");
    d2.transport_ready();
    d2.set_backup_store(Some(cloud.store("Dee")));
    wait_until("Dee got the ping from the comment", || d2.inbox().iter().any(|x| x.ping && x.snippet.contains("look at this"))).await;
    d2.shutdown();
    for (x, _) in &nodes { x.shutdown(); }
}

/// In a call in a thread: looking elsewhere keeps me in the thread (its people stay connected);
/// hanging up closes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thread_call_keeps_the_thread_open() {
    use reaper_core::server::{is_thread_channel, thread_channel};
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Bo", "Cy"];
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("tc{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, (x, _)) in nodes.iter().enumerate() { x.set_backup_store(Some(cloud.store(names[i]))); }
    let n = |i: usize| nodes[i].0.clone();
    let sid = n(0).create_community("Calls", None).unwrap();
    let s = n(0).export_server_string(sid, None, true).unwrap();
    for i in 1..3 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("bulletin", || (1..3).all(|i| n(i).server_has_bulletin(sid))).await;
    let forum = n(0).servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let th = n(1).start_thread(sid, forum, "Talk", "hi").unwrap();
    wait_until("listed", || n(2).threads(sid, forum).iter().any(|t| t.0.id == th)).await;
    n(2).open_thread(sid, th);
    wait_until("Cy live", || n(2).thread_live(sid, th) == reaper_node::ThreadLive::Live(2)).await;
    let tc = thread_channel(&th);
    n(2).join_voice(sid, tc).unwrap();
    n(2).close_thread(sid, th); // looks at something else
    assert!(matches!(n(2).thread_live(sid, th), reaper_node::ThreadLive::Live(_)), "still in the thread during the call");
    n(2).leave_voice();
    assert_eq!(n(2).thread_live(sid, th), reaper_node::ThreadLive::Closed, "closed once the call ended");
    for (x, _) in &nodes { x.shutdown(); }
}

/// A repository channel: following it makes a bare git repository on this device (what the user's
/// own git clones from and pushes to); unfollowing removes it.
#[tokio::test]
async fn following_a_repository_channel() {
    let net = MemNet::new();
    let d = tempfile::tempdir().unwrap();
    let (a, _e) = start(&net, d.path(), "Rae", "repo1.onion");
    a.transport_ready();
    let sid = a.create_server("Code", None, None).unwrap();
    a.add_channel(sid, &format!("{}engine", reaper_core::server::REPO_PREFIX)).unwrap();
    let ch = a.servers()[0].channels.iter().find(|c| reaper_core::server::is_repo_channel(&c.0.name)).unwrap().0.id;
    let text = a.servers()[0].channels.iter().find(|c| !reaper_core::server::is_repo_channel(&c.0.name)).unwrap().0.id;
    assert!(a.repo_follow(sid, text, true).is_err(), "only repository channels");
    assert!(!a.repo_following(sid, ch));
    a.repo_follow(sid, ch, true).unwrap();
    assert!(a.repo_following(sid, ch));
    assert!(a.repo_path(sid, ch).join("HEAD").is_file(), "a bare repository");
    assert!(a.repo_branches(sid, ch).is_empty(), "empty until the first push");
    a.repo_follow(sid, ch, false).unwrap();
    assert!(!a.repo_path(sid, ch).exists());
    a.shutdown();
}

/// A ping in a normal server, to someone who can't be reached and shares their identity inbox for
/// pings: left there as a comment (sealed to them), and they get it from there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pings_wait_on_the_identity_inbox() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Amy", "Bo"];
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("pi{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, (x, _)) in nodes.iter().enumerate() { x.set_backup_store(Some(cloud.store(names[i]))); }
    let n = |i: usize| nodes[i].0.clone();
    wait_until("Bo has an identity inbox", || n(2).friend_inbox().is_some()).await;
    n(2).set_ping_inbox_shared(true);
    let sid = n(0).create_server("Club", None, None).unwrap();
    let s = n(0).export_server_string(sid, None, false).unwrap();
    n(1).import_server_string(&s, None).unwrap();
    n(2).import_server_string(&s, None).unwrap();
    wait_until("everyone in", || (0..3).all(|i| n(i).servers().first().map_or(false, |s| s.members.len() == 3))).await;
    let ch = n(1).servers()[0].channels[0].0.id;
    // Amy learns where Bo's pings can wait (it comes with his hellos).
    n(1).send_server_message(sid, ch, "hello all").unwrap();
    n(2).send_server_message(sid, ch, "hi").unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    n(1).set_ping_comments(true);
    let bo = n(2).my_id();
    nodes[2].0.shutdown(); net.take_offline("pi2.onion");
    n(1).send_server_message(sid, ch, "@Bo where are you").unwrap();
    wait_until("Amy is offered to leave it in Bo's cloud", || n(1).undelivered_pings().iter().any(|p| p.to == bo)).await;
    let p = n(1).undelivered_pings().into_iter().find(|p| p.to == bo).unwrap();
    assert_eq!(Some(p.file.clone()), cloud_inbox_locator(&n, 2), "his identity inbox, not a member file");
    n(1).send_ping_comment(p.server, p.to, p.msg).await.unwrap();
    // Bo comes back (nobody else online to hand it over P2P): the ping comes from his inbox.
    nodes[0].0.shutdown(); net.take_offline("pi0.onion");
    nodes[1].0.shutdown(); net.take_offline("pi1.onion");
    let (b2, _e) = start_cloud(&net, &cloud, dirs[2].path(), "Bo", "pi2b.onion");
    b2.transport_ready();
    b2.set_backup_store(Some(cloud.store("Bo")));
    wait_until("Bo got the ping from his inbox", || b2.inbox().iter().any(|x| x.ping && x.snippet.contains("where are you"))).await;
    b2.shutdown();
}
fn cloud_inbox_locator(n: &impl Fn(usize) -> Node, i: usize) -> Option<String> { n(i).friend_inbox().map(|e| e.locator) }

/// Repository channel, phase 2: a commit pushed into one follower's copy reaches the other
/// follower's copy member to member, and back the other way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repository_copies_stay_in_step() {
    use reaper_node::git_local;
    let net = MemNet::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start(&net, dirs[i].path(), ["Amy", "Bo"][i], &format!("rs{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    let (a, b) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = a.create_server("Code", None, None).unwrap();
    a.add_channel(sid, &format!("{}engine", reaper_core::server::REPO_PREFIX)).unwrap();
    let s = a.export_server_string(sid, None, false).unwrap();
    b.import_server_string(&s, None).unwrap();
    wait_until("Bo has the repo channel", || b.servers().first().map_or(false, |s| s.members.len() == 2 && s.channels.iter().any(|c| reaper_core::server::is_repo_channel(&c.0.name)))).await;
    let ch = a.servers()[0].channels.iter().find(|c| reaper_core::server::is_repo_channel(&c.0.name)).unwrap().0.id;
    a.repo_follow(sid, ch, true).unwrap();
    b.repo_follow(sid, ch, true).unwrap();
    // Amy pushes into her copy (here: a commit made straight in it, like `git push` would).
    let ra = git_local::open_or_init(&a.repo_path(sid, ch)).unwrap();
    let c1 = git_local::commit_file(&ra, "main", "README.md", b"# Engine\n", "first", "Amy").unwrap();
    wait_until("Bo's copy has Amy's commit", || b.repo_branches(sid, ch).iter().any(|(n, id)| n == "main" && *id == c1)).await;
    assert_eq!(b.repo_file(sid, ch, &c1, "README.md").as_deref(), Some(&b"# Engine\n"[..]));
    // And back: Bo commits on top; Amy's copy follows (a fast-forward).
    let rb = git_local::open_or_init(&b.repo_path(sid, ch)).unwrap();
    let c2 = git_local::commit_file(&rb, "main", "notes.md", b"notes\n", "second", "Bo").unwrap();
    wait_until("Amy's copy has Bo's commit", || a.repo_branches(sid, ch).iter().any(|(n, id)| n == "main" && *id == c2)).await;
    assert_eq!(a.repo_log(sid, ch, &c2, 10).len(), 2);
    // Pushes show in the channel.
    wait_until("Bo's push is posted in the channel", || a.server_messages(sid, ch).iter().any(|m| m.body.contains("pushed to main: second"))).await;
    // Editing in the app (phones): a file in a folder, committed and sent like any push.
    let c3 = b.repo_commit(sid, ch, "main", "docs/guide/start.md", b"start here
", "add a guide").unwrap();
    wait_until("Amy's copy has the edit", || a.repo_branches(sid, ch).iter().any(|(n, id)| n == "main" && *id == c3)).await;
    assert_eq!(a.repo_file(sid, ch, &c3, "docs/guide/start.md").as_deref(), Some(&b"start here
"[..]));
    assert_eq!(a.repo_file(sid, ch, &c3, "README.md").as_deref(), Some(&b"# Engine
"[..]), "other files kept");
    // A branch the owner (Amy) deletes in her copy goes away in Bo's too.
    let _ = b.repo_commit(sid, ch, "old", "x.txt", b"x", "temp").unwrap();
    wait_until("Amy has the old branch", || a.repo_branches(sid, ch).iter().any(|(n, _)| n == "old")).await;
    git_local::delete_branch(&ra, "heads/old").unwrap();
    wait_until("Bo's old branch is gone", || !b.repo_branches(sid, ch).iter().any(|(n, _)| n == "old")).await;
    // Bo (not the owner) deleting a branch only in his copy: it comes back.
    git_local::delete_branch(&rb, "heads/main").unwrap();
    wait_until("main is back in Bo's copy", || b.repo_branches(sid, ch).iter().any(|(n, _)| n == "main")).await;
    a.shutdown(); b.shutdown();
}

/// Repository channel, phase 3: the host's server file carries the branches, so a member who was
/// away learns what's new while the host is offline, and gets it from another follower.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repository_branches_in_the_hosts_file() {
    use reaper_node::git_local;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Amy", "Bo"];
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("rb{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    let n = |i: usize| nodes[i].0.clone();
    n(0).set_backup_store(Some(cloud.store("Host")));
    let sid = n(0).create_server("Code", None, None).unwrap();
    n(0).add_channel(sid, &format!("{}engine", reaper_core::server::REPO_PREFIX)).unwrap();
    wait_until("bulletin", || n(0).server_has_bulletin(sid)).await;
    let s = n(0).export_server_string(sid, None, false).unwrap();
    for i in 1..3 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("everyone in", || (0..3).all(|i| n(i).servers().first().map_or(false, |s| s.members.len() == 3 && s.channels.len() == 2))).await;
    let ch = n(0).servers()[0].channels.iter().find(|c| reaper_core::server::is_repo_channel(&c.0.name)).unwrap().0.id;
    n(0).repo_follow(sid, ch, true).unwrap();
    n(1).repo_follow(sid, ch, true).unwrap();
    let c1 = n(0).repo_commit(sid, ch, "main", "README.md", b"# Engine\n", "first").unwrap();
    wait_until("Amy has it", || n(1).repo_branches(sid, ch).iter().any(|(_, id)| *id == c1)).await;
    wait_until("the host's file lists the branch", || n(0).server_has_bulletin(sid)).await;
    tokio::time::sleep(Duration::from_secs(3)).await; // (the bulletin is republished with the branch)
    // The host goes away. Bo follows now: he finds out through the host's file and gets it from Amy.
    nodes[0].0.shutdown(); net.take_offline("rb0.onion");
    n(2).repo_follow(sid, ch, true).unwrap();
    wait_until("Bo has it", || n(2).repo_branches(sid, ch).iter().any(|(_, id)| *id == c1)).await;
    for i in 1..3 { n(i).shutdown(); }
}

/// In a community, members may push to repository channels (like threads; the owner can limit a
/// channel to some roles), while normal channels stay owner-only.
#[tokio::test]
async fn community_members_may_push_to_repositories() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Host", "Amy"][i], &format!("cr{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    let (h, a) = (nodes[0].0.clone(), nodes[1].0.clone());
    h.set_backup_store(Some(cloud.store("Host")));
    let sid = h.create_community("Big", None).unwrap();
    h.add_channel(sid, &format!("{}code", reaper_core::server::REPO_PREFIX)).unwrap();
    let s = h.export_server_string(sid, None, true).unwrap();
    a.import_server_string(&s, None).unwrap();
    wait_until("Amy has the repo channel", || a.servers().iter().any(|s| s.channels.iter().any(|c| reaper_core::server::is_repo_channel(&c.0.name)))).await;
    let sv = a.servers().into_iter().find(|s| s.id == sid).unwrap();
    let repo = sv.channels.iter().find(|c| reaper_core::server::is_repo_channel(&c.0.name)).unwrap().0.id;
    let ann = sv.channels.iter().find(|c| !reaper_core::server::is_repo_channel(&c.0.name) && !reaper_core::server::is_thread_channel(&c.0.name)).unwrap().0.id;
    assert!(a.may_post(sid, repo), "members push to repositories");
    assert!(!a.may_post(sid, ann), "announcements stay owner-only");
    h.shutdown(); a.shutdown();
}

/// No cloud: a request to someone who's offline is kept and retried over P2P, also after the
/// sender restarts, until it gets through. Then accepting works as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_request_retried_p2p_across_restarts() {
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "or1.onion");
    let (b, _eb) = start(&net, db.path(), "Ben", "or2.onion");
    a.transport_ready(); b.transport_ready();
    let (aid, bid) = (a.my_id(), b.my_id());
    let inv = a.create_invite(None, 3600).unwrap();
    a.shutdown(); net.take_offline("or1.onion");
    let kept = b.add_friend(&inv, None).await.unwrap();
    assert!(b.request_waiting(kept), "Ann is offline: the request waits");
    b.queue_friend_request(&inv, None).unwrap();
    // Ben goes away and comes back: the request is still waiting.
    b.shutdown(); net.take_offline("or2.onion");
    let (b, _eb) = start(&net, db.path(), "Ben", "or2.onion");
    b.transport_ready();
    assert_eq!(b.queued_requests().len(), 1);
    let (a, _ea) = start(&net, da.path(), "Ann", "or1.onion");
    a.transport_ready();
    wait_until("Ann gets Ben's request", || a.contacts().iter().any(|c| c.id == bid && c.request == FriendState::Incoming)).await;
    a.accept_friend(bid).unwrap();
    wait_until("Ben sees it accepted", || b.contacts().iter().any(|c| c.id == aid && c.request == FriendState::Accepted)).await;
    wait_until("nothing waiting any more", || b.queued_requests().is_empty()).await;
    a.shutdown(); b.shutdown();
}

/// A request left in a cloud the recipient can't read (no comment access, or they unlinked it) is
/// also sent over P2P, again and again, until it gets through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cloud_request_also_goes_p2p() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start_cloud(&net, &cloud, da.path(), "Ann", "cp1.onion");
    let (b, _eb) = start_cloud(&net, &cloud, db.path(), "Ben", "cp2.onion");
    a.transport_ready(); b.transport_ready();
    a.set_backup_store(Some(cloud.store("ann"))); b.set_backup_store(Some(cloud.store("ben")));
    wait_until("Ann's inbox", || a.friend_inbox().is_some()).await;
    let (aid, bid) = (a.my_id(), b.my_id());
    let inv = a.create_invite(None, 3600).unwrap();
    a.shutdown(); net.take_offline("cp1.onion");
    b.request_via_cloud(&inv, None).await.unwrap();
    // Ann comes back without her cloud: the comment is never read.
    let (a, _ea) = start(&net, da.path(), "Ann", "cp1.onion");
    a.transport_ready();
    wait_until("Ann gets Ben's request over P2P", || a.contacts().iter().any(|c| c.id == bid && c.request == FriendState::Incoming)).await;
    a.accept_friend(bid).unwrap();
    wait_until("Ben sees it accepted", || b.contacts().iter().any(|c| c.id == aid && c.request == FriendState::Accepted)).await;
    a.shutdown(); b.shutdown();
}

/// No cloud anywhere: a friend added to a group while offline gets in once they and the one who
/// added them are both online again, and everyone sees them as a member.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_add_while_offline_lands_later() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, _e0) = start(&net, dirs[0].path(), "Ann", "go0.onion");
    let (b, _e1) = start(&net, dirs[1].path(), "Bo", "go1.onion");
    let (c, _e2) = start(&net, dirs[2].path(), "Cy", "go2.onion");
    for x in [&a, &b, &c] { x.transport_ready(); }
    friends(&a, &b).await;
    friends(&a, &c).await;
    let cid = c.my_id();
    c.shutdown(); net.take_offline("go2.onion");
    let gid = a.create_group("", &[b.my_id(), cid]).unwrap();
    wait_until("Bo is in", || b.servers().iter().any(|s| s.id == gid)).await;
    // Ann goes offline too before Cy is back; then both return.
    a.shutdown(); net.take_offline("go0.onion");
    let (c, _e2) = start(&net, dirs[2].path(), "Cy", "go2.onion");
    c.transport_ready();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (a, _e0) = start(&net, dirs[0].path(), "Ann", "go0.onion");
    a.transport_ready();
    wait_until("Cy got the group", || c.servers().iter().any(|s| s.id == gid && s.is_group)).await;
    wait_until("everyone lists Cy", || [&a, &b, &c].iter().all(|n| n.servers().iter().any(|s| s.id == gid && s.members.len() == 3))).await;
    let chat = c.servers().into_iter().find(|s| s.id == gid).unwrap().channels.iter().find(|ch| !reaper_core::server::is_voice_channel(&ch.0.name)).unwrap().0.id;
    c.send_server_message(gid, chat, "made it").unwrap();
    wait_until("they get Cy's message", || [&a, &b].iter().all(|n| n.server_messages(gid, chat).iter().any(|m| m.body == "made it"))).await;
    a.shutdown(); b.shutdown(); c.shutdown();
}

/// A ping to someone offline when the cloud way isn't there (no member file of mine, no comments,
/// e.g. Dropbox): it's kept and sent again over P2P, and they get it once they're back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_pings_retry_p2p_without_comments() {
    use reaper_core::server::{is_thread_channel, thread_channel};
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Host", "Cy", "Dee"];
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("pr{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, (x, _)) in nodes.iter().enumerate() { x.set_backup_store(Some(cloud.store(names[i]))); }
    let n = |i: usize| nodes[i].0.clone();
    let sid = n(0).create_community("Pings", None).unwrap();
    let s = n(0).export_server_string(sid, None, true).unwrap();
    for i in 1..3 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("members know the bulletin", || (1..3).all(|i| n(i).server_has_bulletin(sid))).await;
    let forum = n(0).servers().into_iter().find(|x| x.id == sid).unwrap().channels.iter().find(|c| is_thread_channel(&c.0.name)).unwrap().0.id;
    let th = n(2).start_thread(sid, forum, "Dee's thread", "hi").unwrap();
    let dee = n(2).my_id();
    wait_until("Cy has Dee's thread", || n(1).server_messages(sid, forum).iter().any(|m| m.id == th)).await;
    // Cy keeps no member file and doesn't leave comments: only P2P is left.
    n(1).set_member_cloud(true, false);
    nodes[2].0.shutdown(); net.take_offline("pr2.onion");
    n(1).send_server_message(sid, thread_channel(&th), "@Dee over p2p later").unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(n(1).undelivered_pings().iter().all(|p| p.to != dee), "no comment offer");
    // Dee is back (no cloud): the ping arrives over P2P.
    let (d2, _e) = start(&net, dirs[2].path(), "Dee", "pr2.onion");
    d2.transport_ready();
    wait_until("Dee got the ping over P2P", || d2.inbox().iter().any(|x| x.ping && x.snippet.contains("over p2p later"))).await;
    d2.shutdown();
    for (x, _) in &nodes { x.shutdown(); }
}

/// Google Drive: a community host keeps 10 comment boards (each linking to the next) and lists
/// them in its bulletin; members leave notices on the emptiest board they can use, and a crowded
/// board makes the host add more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notices_spread_over_comment_boards() {
    use reaper_node::backup::BackupReader;
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let names = ["Host", "Amy", "Neo", "Ola"];
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..4).map(|i| start_cloud(&net, &cloud, dirs[i].path(), names[i], &format!("cb{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, n) in names.iter().enumerate() { nodes[i].0.set_backup_store(Some(cloud.store(n))); }
    let (h, a, n, o) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone(), nodes[3].0.clone());
    let sid = h.create_community("Boards", None).unwrap();
    wait_until("10 boards", || h.server_has_bulletin(sid) && h.comment_boards(sid) == 10).await;
    let inv = h.export_server_string(sid, None, false).unwrap();
    for m in [&a, &n, &o] { m.import_server_string(&inv, None).unwrap(); }
    wait_until("members know the boards", || [&a, &n, &o].iter().all(|m| m.known_comment_boards(sid).len() == 10)).await;
    let boards = a.known_comment_boards(sid);
    // Each board links to the next.
    for (i, b) in boards.iter().enumerate() {
        let text = String::from_utf8(cloud.fetch(b, 4096).await.unwrap().unwrap()).unwrap();
        let next = boards.get(i + 1).map_or(String::new(), |x| format!("{}:{}", x.provider, x.locator));
        assert!(text.contains(&format!("next: {next}\n")), "board {i}: {text}");
    }
    let bulletin = h.server_bulletin_locator(sid).unwrap();
    // Amy can use the first board only: her notice goes there, not on the bulletin.
    a.remember_pick(&boards[0].locator);
    a.notice_granted(sid);
    wait_until("host lists Amy", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == a.my_id()))).await;
    wait_until("Amy's notice is on the first board", || cloud.comments_on_file(&boards[0].locator) == 1).await;
    assert_eq!(cloud.comments_on_file(&bulletin), 0, "nothing on the bulletin");
    // Neo too: that board is now crowded (in tests: 2 kept notices), so the host adds boards.
    n.remember_pick(&boards[0].locator);
    n.notice_granted(sid);
    wait_until("host lists Neo", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == n.my_id()))).await;
    wait_until("twice as many boards", || h.comment_boards(sid) == 20).await;
    wait_until("members see them", || a.known_comment_boards(sid).len() == 20).await;
    // Ola can use two boards: she picks the emptier one.
    o.remember_pick(&boards[0].locator);
    o.remember_pick(&boards[1].locator);
    o.notice_granted(sid);
    wait_until("host lists Ola", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.iter().any(|(m, _)| m.id == o.my_id()))).await;
    wait_until("Ola's notice is on the emptier board", || cloud.comments_on_file(&boards[1].locator) == 1).await;
    assert_eq!(cloud.comments_on_file(&boards[0].locator), 2);
    // The crowded board stays crowded: that alone doesn't make more and more boards.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(h.comment_boards(sid), 20);
    for (x, _) in &nodes { x.shutdown(); }
}

/// Anarchy servers: anyone makes channels and posts, nobody (not the creator either) can change
/// or moderate anything, and the member limit chosen at the start holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anarchy_servers_have_no_rulers() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..4).map(|i| start(&net, dirs[i].path(), ["Ann", "Bo", "Cy", "Dee"][i], &format!("an{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    let n = |i: usize| nodes[i].0.clone();
    let sid = n(0).create_anarchy("Wild", None, 0).unwrap();
    assert_eq!(n(0).anarchy_limit(sid), Some(0));
    let s = n(0).export_server_string(sid, None, false).unwrap();
    for i in 1..3 { n(i).import_server_string(&s, None).unwrap(); }
    wait_until("all three in", || (0..3).all(|i| n(i).servers().iter().any(|x| x.id == sid && x.members.len() == 3))).await;
    // Bo (not the creator) makes a channel; everyone gets it and can post in it.
    let ch = n(1).create_channel(sid, "memes", None).unwrap();
    wait_until("everyone has Bo's channel", || (0..3).all(|i| n(i).servers().iter().find(|x| x.id == sid).map_or(false, |x| x.channels.iter().any(|c| c.0.id == ch && c.0.name == "memes")))).await;
    n(2).send_server_message(sid, ch, "first!").unwrap();
    wait_until("everyone has Cy's post", || (0..3).all(|i| n(i).server_messages(sid, ch).iter().any(|m| m.body == "first!"))).await;
    // Categories: anyone makes them; channels go in them; only the maker renames; never deleted.
    let cat = n(2).create_category(sid, "Cy's corner").unwrap();
    let inside = n(1).create_channel(sid, "bo-in-cy", Some(cat)).unwrap();
    let cat_has = |i: usize, name: &str| n(i).servers().iter().find(|x| x.id == sid).map_or(false, |x| x.layout.categories.iter().any(|c| c.id == cat && c.name == name && c.channels.contains(&inside)));
    wait_until("everyone has Cy's category with Bo's channel in it", || (0..3).all(|i| cat_has(i, "Cy's corner"))).await;
    assert!(n(1).rename_category(sid, cat, "Bo's now").is_err(), "not Bo's category");
    n(2).rename_category(sid, cat, "Cy's place").unwrap();
    wait_until("renamed everywhere", || (0..3).all(|i| cat_has(i, "Cy's place"))).await;
    // Only a channel's maker deletes it: not the server's creator, not someone else.
    assert!(n(0).delete_channel(sid, inside).is_err());
    assert!(n(2).delete_channel(sid, inside).is_err());
    n(1).delete_channel(sid, inside).unwrap();
    let has_ch = |i: usize| n(i).servers().iter().find(|x| x.id == sid).map_or(false, |x| x.channels.iter().any(|c| c.0.id == inside));
    wait_until("Bo's channel is gone everywhere", || (0..3).all(|i| !has_ch(i))).await;
    // Categories stay (even their maker can't delete the post that made it).
    let sys = reaper_core::server::anarchy_channels_channel(&sid);
    let cat_post = n(2).server_messages(sid, sys).into_iter().find(|m| reaper_core::server::anarchy_category_name(&m.body).is_some()).expect("Cy's category post").id;
    n(2).delete_server_message(sid, cat_post);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!((0..3).all(|i| n(i).servers().iter().find(|x| x.id == sid).map_or(false, |x| x.layout.categories.iter().any(|c| c.id == cat))), "the category stays");
    // The creator can't rename it or ban anyone.
    assert!(n(0).edit_server(sid, |m| m.name = "Mine now".into()).is_err());
    assert!(n(0).edit_layout(sid, |l| l.banned.push(n(1).my_id())).is_err());
    // A limit of 2: the third person can't get in.
    let small = n(0).create_anarchy("Pair", None, 2).unwrap();
    let s2 = n(0).export_server_string(small, None, false).unwrap();
    n(1).import_server_string(&s2, None).unwrap();
    wait_until("Ann sees Bo", || n(0).servers().iter().find(|x| x.id == small).map_or(false, |x| x.members.len() == 2)).await;
    // Dee had an invite from before Bo joined, so her copy thought there was room. Once the copies
    // meet, the first two by join time keep the seats: Dee isn't a member, for anyone.
    tokio::time::sleep(Duration::from_millis(1100)).await; // (join times are in seconds: Dee is clearly later)
    let _ = n(3).import_server_string(&s2, None);
    let dee = n(3).my_id();
    let in_small = |i: usize| n(i).servers().iter().find(|x| x.id == small).map_or(false, |x| x.members.iter().any(|m| m.0.id == dee));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!in_small(0) && !in_small(1), "full at 2: Ann and Bo don't count Dee");
    wait_until("Dee's copy agrees", || !in_small(3)).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// Anarchy servers on Google Drive: a newcomer's "I joined" and a new channel also reach the
/// creator through comments on the creator's files (here: while they can't reach each other).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anarchy_joins_and_channels_reach_the_creator_by_comments() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..2).map(|i| start_cloud(&net, &cloud, dirs[i].path(), ["Ann", "Bo"][i], &format!("ad{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    for (i, nm) in ["Ann", "Bo"].iter().enumerate() { nodes[i].0.set_backup_store(Some(cloud.store(nm))); }
    let (a, b) = (nodes[0].0.clone(), nodes[1].0.clone());
    let sid = a.create_anarchy("Drive", None, 0).unwrap();
    wait_until("Ann's file", || a.server_has_bulletin(sid)).await;
    let s = a.export_server_string(sid, None, false).unwrap();
    // Ann is unreachable over P2P: only her Drive is left.
    net.take_offline("ad0.onion");
    b.import_server_string(&s, None).unwrap();
    b.notice_granted(sid); // Bo picked Ann's file once
    let ch = b.create_channel(sid, "from-bo", None).unwrap();
    net.bring_back("ad0.onion");
    net.take_offline("ad1.onion"); // and now Bo is away: Ann reads her comments
    wait_until("Ann lists Bo", || a.servers().iter().find(|x| x.id == sid).map_or(false, |x| x.members.iter().any(|m| m.0.id == b.my_id()))).await;
    wait_until("Ann has Bo's channel", || a.servers().iter().find(|x| x.id == sid).map_or(false, |x| x.channels.iter().any(|c| c.0.id == ch))).await;
    for (x, _) in &nodes { x.shutdown(); }
}

/// Deleting an identity everywhere (it has cloud storage): its cloud is wiped except a "Deleted user"
/// profile, and a friend - reading that profile while the deleted identity is long gone - shows
/// "Deleted user" and wipes its messages once the chosen period is over (here: at once).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_identity_is_wiped_from_friends() {
    let net = MemNet::new();
    let cloud = MemCloud::new();
    let (adir, bdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ae) = start_cloud(&net, &cloud, adir.path(), "Ann", "ann-del.onion");
    let (b, _be) = start_cloud(&net, &cloud, bdir.path(), "Bob", "bob-del.onion");
    a.transport_ready(); b.transport_ready();
    a.set_backup_store(Some(cloud.store("Ann")));
    friends(&a, &b).await;
    let aid = a.my_id();
    a.send_text(b.my_id(), "remember me", None).await.unwrap();
    wait_until("message arrives", || b.messages(aid).iter().any(|m| m.body == "remember me")).await;
    wait_until("Bob knows where Ann's profile is", || b.knows_friend_profile_cloud(aid)).await;
    // Something else of Ann's in her cloud (a backup, a server file...).
    use reaper_node::backup::BackupStore;
    cloud.store("Ann").put("abcdef01", b"other stuff").await.unwrap();
    assert!(cloud.files_of("Ann").len() > 1);

    a.delete_identity_everywhere(0).await.unwrap();
    a.shutdown();
    let left = cloud.files_of("Ann");
    assert_eq!(left.len(), 1, "only the deleted profile is left: {left:?}");

    wait_until("Bob shows Ann as a deleted user", || b.contacts().iter().any(|c| c.id == aid && c.name == reaper_node::deletion::DELETED_NAME)).await;
    wait_until("Bob wiped Ann's messages", || b.messages(aid).is_empty()).await;
    b.shutdown();
}

/// No cloud anywhere. Bo sends Ann a request while Ann is offline: it's kept and gets through when
/// she's back, even though her 2-second friend string expired meanwhile (it was used in time).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_to_someone_offline_arrives_when_they_are_back() {
    let net = MemNet::new();
    let (adir, bdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ae) = start(&net, adir.path(), "Ann", "off-a.onion");
    let (b, _be) = start(&net, bdir.path(), "Bo", "off-b.onion");
    a.transport_ready(); b.transport_ready();
    let inv = a.create_invite(None, 2).unwrap();
    let aid = a.my_id();
    a.shutdown(); drop(a); net.take_offline("off-a.onion");

    let id = b.add_friend(&inv, None).await.expect("kept, not refused");
    assert_eq!(id, aid);
    assert!(b.request_waiting(aid), "waiting to get through");
    tokio::time::sleep(Duration::from_secs(3)).await; // her string has expired by now

    let (a, _ae) = start(&net, adir.path(), "Ann", "off-a.onion");
    a.transport_ready();
    wait_until("Ann gets the request", || a.contacts().iter().any(|c| c.id == b.my_id() && c.request == FriendState::Incoming)).await;
    wait_until("Bo knows it arrived", || !b.request_waiting(aid)).await;
    a.accept_friend(b.my_id()).unwrap();
    wait_until("Bo sees they're friends", || b.contacts().iter().any(|c| c.id == aid && c.request == FriendState::Accepted)).await;
    a.shutdown(); b.shutdown();
}

/// No cloud anywhere, and they're never online at the same time for a while: the request waits
/// through both going offline; the acceptance waits through the requester being offline; both
/// see they're friends and can talk once they're on together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_and_accept_survive_both_being_offline() {
    let net = MemNet::new();
    let (adir, bdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ae) = start(&net, adir.path(), "Ann", "both-a.onion");
    let (b, _be) = start(&net, bdir.path(), "Bo", "both-b.onion");
    a.transport_ready(); b.transport_ready();
    let (aid, bid) = (a.my_id(), b.my_id());
    let inv = a.create_invite(None, 2).unwrap();
    a.shutdown(); drop(a); net.take_offline("both-a.onion");
    b.add_friend(&inv, None).await.unwrap();
    // Bo goes offline too; Ann comes on alone for a bit (nothing to get), then goes again.
    b.shutdown(); drop(b); net.take_offline("both-b.onion");
    let (a, _ae) = start(&net, adir.path(), "Ann", "both-a.onion"); a.transport_ready();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!a.contacts().iter().any(|c| c.id == bid), "nothing could arrive yet");
    a.shutdown(); drop(a); net.take_offline("both-a.onion");
    // Later both are on: the request gets through.
    let (b, _be) = start(&net, bdir.path(), "Bo", "both-b.onion"); b.transport_ready();
    let (a, _ae) = start(&net, adir.path(), "Ann", "both-a.onion"); a.transport_ready();
    wait_until("Ann gets the request", || a.contacts().iter().any(|c| c.id == bid && c.request == FriendState::Incoming)).await;
    wait_until("Bo knows it arrived", || !b.request_waiting(aid)).await;
    // Bo goes offline; Ann accepts while he's away, then goes offline herself.
    b.shutdown(); drop(b); net.take_offline("both-b.onion");
    a.accept_friend(bid).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    a.shutdown(); drop(a); net.take_offline("both-a.onion");
    // Both back: Bo learns they're friends, and messages go both ways.
    let (b, _be) = start(&net, bdir.path(), "Bo", "both-b.onion"); b.transport_ready();
    let (a, _ae) = start(&net, adir.path(), "Ann", "both-a.onion"); a.transport_ready();
    wait_until("Bo sees they're friends", || b.contacts().iter().any(|c| c.id == aid && c.request == FriendState::Accepted)).await;
    b.send_text(aid, "hi Ann", None).await.unwrap();
    wait_until("Ann gets it", || a.messages(bid).iter().any(|m| m.body == "hi Ann")).await;
    a.send_text(bid, "hi Bo", None).await.unwrap();
    wait_until("Bo gets it", || b.messages(aid).iter().any(|m| m.body == "hi Bo")).await;
    a.shutdown(); b.shutdown();
}

/// Chess in a DM: the game's steps travel as messages; both sides replay the same board, moves
/// aren't counted as unread, and a spectator-free DM still needs the other person to click Play.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chess_in_a_dm_both_see_the_same_board() {
    use reaper_core::games::{collect, Game, GameKind, GameMsg, Op};
    let net = MemNet::new();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "gm1.onion");
    let (b, _eb) = start(&net, db.path(), "Bo", "gm2.onion");
    friends(&a, &b).await;
    let (aid, bid) = (a.my_id(), b.my_id());
    let step = |op| GameMsg { game: "c0ffee01".into(), op }.encode();
    let board = |n: &Node, other: reaper_core::identity::PublicId| {
        let me = n.my_id();
        let msgs = n.messages(other);
        let g = collect(msgs.iter().map(|m| (if m.outgoing { me } else { other }, m.sent_at, m.id, m.body.as_str())));
        g.get("c0ffee01").and_then(|s| Game::fold(s))
    };
    a.send_text(bid, &step(Op::New(GameKind::Chess)), None).await.unwrap();
    wait_until("Bo sees the game", || board(&b, aid).is_some()).await;
    b.send_text(aid, &step(Op::Join), None).await.unwrap();
    let moves = ["e2e4", "e7e5", "g1f3", "b8c6"];
    for (i, m) in moves.iter().enumerate() {
        let (who, other) = if i % 2 == 0 { (&a, bid) } else { (&b, aid) };
        // Wait until the mover sees the board up to here (the other side's move arrived).
        wait_until("the previous move arrives", || board(who, other).map_or(false, |g| g.moves.len() == i && g.players[1].is_some())).await;
        let snap = board(who, other).unwrap().snap_after(m);
        who.send_text(other, &step(Op::Move { ply: i as u32, mv: m.to_string(), snap }), None).await.unwrap();
    }
    wait_until("Ann's board has all four moves", || board(&a, bid).map_or(false, |g| g.moves.len() == 4)).await;
    wait_until("Bo's board has all four moves", || board(&b, aid).map_or(false, |g| g.moves.len() == 4)).await;
    let (ga, gb) = (board(&a, bid).unwrap(), board(&b, aid).unwrap());
    assert_eq!(ga.moves, gb.moves);
    assert_eq!(ga.players, [Some(aid), Some(bid)]);
    assert!(ga.my_turn(&aid) && !gb.my_turn(&bid));
    // Only the game's start counts as an unread message for Bo (not Ann's moves).
    let unread = b.contacts().iter().find(|c| c.id == aid).unwrap().unread;
    assert_eq!(unread, 1);
    a.shutdown(); b.shutdown();
}

/// A P2P server: every member's device keeps the whole history (not just the newest 100 per
/// channel), including someone who joins later; only cloud copies are cut to 100.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_history_is_kept_on_devices() {
    let net = MemNet::new();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let nodes: Vec<(Node, Events)> = (0..3).map(|i| start(&net, dirs[i].path(), ["Host", "Bo", "Cy"][i], &format!("hist{i}.onion"))).collect();
    for (x, _) in &nodes { x.transport_ready(); }
    let (h, b, c) = (nodes[0].0.clone(), nodes[1].0.clone(), nodes[2].0.clone());
    let sid = h.create_server("Long", None, None).unwrap();
    b.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let ch = h.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    wait_until("both members", || h.servers().iter().find(|s| s.id == sid).map_or(false, |s| s.members.len() == 2)).await;
    for i in 0..150 { h.send_server_message(sid, ch, &format!("msg {i}")).unwrap(); }
    wait_until("Bo has all 150", || b.server_messages(sid, ch).len() >= 150).await;
    assert_eq!(h.server_messages(sid, ch).len(), 150, "the host keeps them all too");
    // Cy joins later: the newest 100 at once, the rest when asked for.
    c.import_server_string(&h.export_server_string(sid, None, false).unwrap(), None).unwrap();
    wait_until("Cy has the newest", || c.server_messages(sid, ch).len() >= 100).await;
    c.ask_older(sid, ch);
    wait_until("Cy has all 150", || c.server_messages(sid, ch).len() >= 150).await;
    assert!(c.server_messages(sid, ch).iter().any(|m| m.body == "msg 0"));
    for (x, _) in &nodes { x.shutdown(); }
}
