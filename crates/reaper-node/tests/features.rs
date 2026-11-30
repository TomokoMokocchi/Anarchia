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
    Node::open(dir, "passphrase1", name, tr, incoming, cfg).unwrap()
}
fn start_cloud(net: &Arc<MemNet>, cloud: &Arc<MemCloud>, dir: &Path, name: &str, onion: &str) -> (Node, Events) {
    let (tr, incoming) = net.host(onion);
    let cfg = NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), ..Default::default() };
    Node::open(dir, "passphrase1", name, tr, incoming, cfg).unwrap()
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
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

    // A 700 KB document: over Bob's auto-download limit for "other" (0) -> manual.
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
    assert!(n(0).create_server("Club", None).is_err(), "hosting needs a cloud account");
    n(0).set_backup_store(Some(cloud.store("Own")));
    let sid = n(0).create_server("Club", Some(vec![1, 2, 3])).unwrap();
    let invite = n(0).export_server_string(sid, Some("srvpass"), true).unwrap();
    assert!(n(1).import_server_string(&invite, Some("bad")).is_err());
    n(1).import_server_string(&invite, Some("srvpass")).unwrap();
    wait_until("owner sees B join", || n(0).servers()[0].members.len() == 2).await;
    let file = n(0).export_server_file(sid, None).unwrap();
    for i in 2..5 { n(i).import_server_file(&file, None).unwrap(); tokio::time::sleep(Duration::from_millis(300)).await; }
    wait_until("5 members everywhere", || (0..5).all(|i| n(i).servers().first().map_or(false, |s| s.members.len() == 5))).await;
    assert_eq!(n(3).servers()[0].icon, Some(vec![1, 2, 3]), "icon travels in the file");
    let late = n(0).export_server_file(sid, None).unwrap();
    assert!(n(5).import_server_file(&late, None).is_err(), "6th member refused");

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
    wait_until("old device wiped", || a.transfer_stage() == Some(TransferStage::Done) && !da.path().join("reaper.vault").exists()).await;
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
    let sid = n(0).create_server("Club", None).unwrap();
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
