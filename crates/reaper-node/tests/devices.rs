//! Multi-device: one account on two devices at once.
use reaper_node::backup::mem::MemCloud;
use reaper_node::mem::MemNet;
use reaper_node::{Event, FriendState, Node, NodeConfig, TransferStage};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

type Events = UnboundedReceiver<Event>;

fn cfg() -> NodeConfig { NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() } }
fn start(net: &Arc<MemNet>, dir: &Path, name: &str, onion: &str) -> (Node, Events) {
    let (tr, incoming) = net.host(onion);
    let (n, e) = Node::open(dir, "passphrase1", name, tr, incoming, cfg()).unwrap();
    n.transport_ready();
    (n, e)
}
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1200 {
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
fn has_text(n: &Node, with: reaper_core::identity::PublicId, body: &str) -> bool { n.messages(with).iter().any(|m| m.body == body) }

/// Link a second device to `a` (it keeps running). Returns the new device's node.
async fn link(net: &Arc<MemNet>, a: &Node, dir: &Path, onion: &str) -> (Node, Events) { link_with(net, a, dir, onion, cfg()).await }
async fn link_with(net: &Arc<MemNet>, a: &Node, dir: &Path, onion: &str, config: NodeConfig) -> (Node, Events) {
    let s = a.start_link("passphrase1").unwrap();
    // Like the app: a temporary Tor client fetches the account; the device's addresses come after.
    let (tmp, _tmp_rx) = net.host(&format!("tmp-{onion}"));
    let code = Arc::new(Mutex::new(None));
    let (s2, c2, t2) = (s.clone(), code.clone(), tmp.clone());
    let h = tokio::spawn(async move { reaper_node::receive_transfer(t2, &s2, c2).await });
    wait_until("code shown on the new device", || code.lock().unwrap().is_some()).await;
    wait_until("old device asks for the code", || a.transfer_stage() == Some(TransferStage::EnterCode)).await;
    let typed = code.lock().unwrap().clone().unwrap();
    a.confirm_transfer(&typed).await.unwrap();
    let bundle = h.await.unwrap().unwrap();
    assert!(bundle.is_linked_device());
    wait_until("linked", || a.transfer_stage() == Some(TransferStage::Done)).await;
    let (tn, rn) = net.host(onion);
    let (n, e) = Node::open_from_transfer(dir, "second device pass", bundle, tn, rn, config).unwrap();
    n.transport_ready();
    (n, e)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_account_on_two_devices() {
    let net = MemNet::new();
    let (da, db, dc, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "ann1.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bob.onion");
    friends(&a, &b).await;
    b.send_text(a.my_id(), "before linking", None).await.unwrap();
    wait_until("history", || has_text(&a, b.my_id(), "before linking")).await;
    let (aid, bid) = (a.my_id(), b.my_id());

    // Link a second device: the first keeps working.
    let (a2, _e2) = link(&net, &a, d2.path(), "ann2.onion").await;
    assert_eq!(a2.my_id(), aid, "same account");
    assert_ne!(a2.device_number(), a.device_number());
    assert!(da.path().join("anarchia.vault").exists(), "the first device keeps its data");
    assert!(has_text(&a2, bid, "before linking"), "history came along");
    wait_until("both devices know both addresses", || {
        let (l1, l2) = (a.my_devices(), a2.my_devices());
        l1.devs.len() == 2 && l1.devs.iter().all(|d| !d.onion.is_empty()) && l1 == l2
    }).await;
    wait_until("Bob knows both of Ann's devices", || b.friend_devices(aid).len() == 2).await;

    // Both of Ann's devices talk to Bob, and each sees the whole conversation.
    a2.send_text(bid, "hi from my second device", None).await.unwrap();
    wait_until("Bob gets it", || has_text(&b, aid, "hi from my second device")).await;
    wait_until("the first device shows it too", || has_text(&a, bid, "hi from my second device")).await;
    a.send_text(bid, "and from the first", None).await.unwrap();
    wait_until("Bob gets that too", || has_text(&b, aid, "and from the first")).await;
    b.send_text(aid, "hello both", None).await.unwrap();
    wait_until("both of Ann's devices have Bob's reply", || has_text(&a, bid, "hello both") && has_text(&a2, bid, "hello both")).await;

    // The first device is off: Bob still reaches Ann on the second, and the first catches up later.
    a.shutdown(); net.take_offline("ann1.onion");
    tokio::time::sleep(Duration::from_millis(500)).await;
    b.send_text(aid, "while your first device is off", None).await.unwrap();
    wait_until("the second device gets it", || has_text(&a2, bid, "while your first device is off")).await;
    a2.send_text(bid, "replying from device two", None).await.unwrap();
    wait_until("Bob gets the reply", || has_text(&b, aid, "replying from device two")).await;
    let (tr, incoming) = net.host("ann1.onion"); // back on, same address
    let (a, _ea) = Node::open(da.path(), "passphrase1", "Ann", tr, incoming, cfg()).unwrap();
    a.transport_ready();
    wait_until("the first device catches up", || has_text(&a, bid, "while your first device is off") && has_text(&a, bid, "replying from device two")).await;

    // A friend made on one device is on the other, and the other can talk to them.
    let (c, _ec) = start(&net, dc.path(), "Cat", "cat.onion");
    friends(&a2, &c).await;
    let cid = c.my_id();
    wait_until("the first device has Cat", || a.contacts().iter().any(|x| x.id == cid && x.request == FriendState::Accepted)).await;
    a.send_text(cid, "hi Cat, from my other device", None).await.unwrap();
    wait_until("Cat gets it", || has_text(&c, aid, "hi Cat, from my other device")).await;
    c.send_text(aid, "hi Ann", None).await.unwrap();
    wait_until("both devices get Cat's answer", || has_text(&a, cid, "hi Ann") && has_text(&a2, cid, "hi Ann")).await;

    // My profile follows me.
    a.update_profile("Annie", "two devices now").unwrap();
    wait_until("the second device has the new name", || a2.my_profile().username == "Annie").await;

    a.shutdown(); a2.shutdown(); b.shutdown(); c.shutdown();
}

// A device that's been offline catches its profile up from the cloud, with no other device online to
// sync with over Tor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn profile_catches_up_from_the_cloud() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ccfg = || NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), backup_grace_secs: Some(0), ..Default::default() };
    let (tr, incoming) = net.host("pc1.onion");
    let (a, _ea) = Node::open(d1.path(), "passphrase1", "Ann", tr, incoming, ccfg()).unwrap();
    a.set_backup_store(Some(cloud.store("Ann")));
    a.transport_ready();
    // Link a second device (so both share the sibling key), then take it offline.
    let (a2, _e2) = link_with(&net, &a, d2.path(), "pc2.onion", ccfg()).await;
    a2.set_backup_store(Some(cloud.store("Ann")));
    wait_until("device 2 has the account", || a2.my_profile().username == a.my_profile().username).await;
    a2.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Device 1 changes the profile (publishing it to the cloud), then goes offline too.
    a.update_profile("CloudCaught", "only reachable via the cloud").unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await; // let the cloud publish land
    a.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Device 2 comes back alone: it can't reach device 1 over Tor, so it must pull from the cloud.
    let (tr2, inc2) = net.host("pc2b.onion");
    let (a2b, _e2b) = Node::open(d2.path(), "second device pass", "Ann", tr2, inc2, ccfg()).unwrap();
    a2b.set_backup_store(Some(cloud.store("Ann")));
    a2b.transport_ready();
    wait_until("device 2 caught up from the cloud", || a2b.my_profile().username == "CloudCaught").await;
    a2b.shutdown();
}

fn fake_png() -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    v.extend(std::iter::repeat(0x7u8).take(96));
    v
}

// A friend's avatar, set while my phone is already linked and both my devices are online, must reach
// my phone too (not only the device that received it over Tor).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_friends_avatar_reaches_my_other_device() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, dpc, dph) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ccfg = || NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), backup_grace_secs: Some(0), ..Default::default() };
    let open = |dir: &Path, name: &str, onion: &str| {
        let (tr, incoming) = net.host(onion);
        let (n, e) = Node::open(dir, "passphrase1", name, tr, incoming, ccfg()).unwrap();
        n.set_backup_store(Some(cloud.store(name)));
        n.transport_ready();
        (n, e)
    };
    let (a, _ea) = open(da.path(), "Ann", "ann.onion");
    let (b, _eb) = open(dpc.path(), "Bob", "bpc.onion");
    friends(&a, &b).await;
    let aid = a.my_id();
    // Link Bob's phone (a sibling); keep it running. Both of Bob's devices are now online.
    let (b2, _e2) = link_with(&net, &b, dph.path(), "bphone.onion", ccfg()).await;
    b2.set_backup_store(Some(cloud.store("Bob")));
    wait_until("phone has the account", || b2.contacts().iter().any(|c| c.id == aid)).await;
    // Ann sets an avatar AFTER Bob's phone was linked.
    let png = fake_png();
    a.set_picture(false, Some(png.clone())).unwrap();
    wait_until("PC got Ann's avatar", || b.picture(aid, false).as_deref() == Some(png.as_slice())).await;
    wait_until("phone got Ann's avatar", || b2.picture(aid, false).as_deref() == Some(png.as_slice())).await;
}

fn srv_has(n: &Node, sid: reaper_core::server::ServerId, body: &str) -> bool {
    n.servers().into_iter().find(|s| s.id == sid).map_or(false, |s| s.channels.iter().any(|(c, _)| n.server_messages(sid, c.id).iter().any(|m| m.body == body)))
}
fn first_channel(n: &Node, sid: reaper_core::server::ServerId) -> reaper_core::server::ChannelId { n.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_on_two_devices() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ccfg = || NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), backup_grace_secs: Some(0), ..Default::default() };
    let open = |dir: &Path, name: &str, onion: &str| {
        let (tr, incoming) = net.host(onion);
        let (n, e) = Node::open(dir, "passphrase1", name, tr, incoming, ccfg()).unwrap();
        n.set_backup_store(Some(cloud.store(name)));
        n.transport_ready();
        (n, e)
    };
    let (a, _ea) = open(da.path(), "Ann", "sa1.onion");
    let (b, _eb) = open(db.path(), "Bob", "sb.onion");
    friends(&a, &b).await;
    let aid = a.my_id();
    // A server Ann made before linking, which Bob joined.
    let club = a.create_server("Club", None, None).unwrap();
    b.import_server_string(&a.export_server_string(club, None, false).unwrap(), None).unwrap();
    wait_until("Bob is in", || a.servers().iter().any(|s| s.id == club && s.members.len() == 2)).await;
    let ch = first_channel(&a, club);

    let (a2, _e2) = link(&net, &a, d2.path(), "sa1.onion").await; // the main address comes along
    a2.set_backup_store(Some(cloud.store("Ann"))); // same cloud account (read-only from here for now)
    assert!(a2.servers().iter().any(|s| s.id == club), "the server came with the account");
    // My member entry lists both devices (and both devices agree, so they don't keep rewriting it).
    let entry = |n: &Node| n.servers().into_iter().find(|s| s.id == club).and_then(|s| s.members.into_iter().find(|m| m.0.id == aid)).map(|m| m.0.onion).unwrap_or_default();
    // Her entry: the main address, then each device's own.
    wait_until("Bob sees Ann's main address and both devices'", || { let e = entry(&b); e.starts_with("sa1.onion") && e.matches("dev").count() == 2 }).await;
    wait_until("both devices agree on the entry", || entry(&a) == entry(&a2) && entry(&a) == entry(&b)).await;

    // Posts reach both devices, whichever one Bob's app talks to.
    b.send_server_message(club, ch, "hello club").unwrap();
    wait_until("both of Ann's devices have Bob's post", || srv_has(&a, club, "hello club") && srv_has(&a2, club, "hello club")).await;
    a2.send_server_message(club, ch, "from Ann's second device").unwrap();
    wait_until("Bob and Ann's first device have it", || srv_has(&b, club, "from Ann's second device") && srv_has(&a, club, "from Ann's second device")).await;

    // A server made on one device shows up on the other, and works from there.
    let den = a.create_server("Den", None, None).unwrap();
    wait_until("the second device has the new server", || a2.servers().iter().any(|s| s.id == den)).await;
    b.import_server_string(&a2.export_server_string(den, None, false).unwrap(), None).unwrap();
    wait_until("Bob is in Den", || a.servers().iter().any(|s| s.id == den && s.members.len() == 2) || a2.servers().iter().any(|s| s.id == den && s.members.len() == 2)).await;
    let ch2 = first_channel(&a, den);
    b.send_server_message(den, ch2, "in the den").unwrap();
    wait_until("both devices get it", || srv_has(&a, den, "in the den") && srv_has(&a2, den, "in the den")).await;

    // The first device is off: Bob's posts still reach Ann on the second one.
    a.shutdown(); // (the phone still answers the main address)
    tokio::time::sleep(Duration::from_millis(500)).await;
    b.send_server_message(club, ch, "anyone home?").unwrap();
    wait_until("the second device gets it", || srv_has(&a2, club, "anyone home?")).await;

    // Leaving on one device leaves on the other too.
    let (a, _ea) = open(da.path(), "Ann", "sa1.onion");
    wait_until("the first device catches up", || srv_has(&a, club, "anyone home?")).await;
    a2.leave_server(den).await;
    wait_until("left on both", || !a.servers().iter().any(|s| s.id == den)).await;

    a.shutdown(); a2.shutdown(); b.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unlinking_a_device() {
    let net = MemNet::new();
    let (da, db, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "ua1.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "ub.onion");
    friends(&a, &b).await;
    let (aid, bid) = (a.my_id(), b.my_id());
    let (a2, _e2) = link(&net, &a, d2.path(), "ua2.onion").await;
    wait_until("Bob knows both devices", || b.friend_devices(aid).len() == 2).await;
    a2.send_text(bid, "still linked", None).await.unwrap();
    wait_until("works while linked", || has_text(&b, aid, "still linked") && has_text(&a, bid, "still linked")).await;

    // The second device is lost: unlink it from the first.
    assert!(a.unlink_device(a.device_number()).is_err(), "not this device");
    a.unlink_device(a2.device_number()).unwrap();
    assert_eq!(a.my_devices().devs.len(), 1);
    wait_until("Bob gets the new list", || b.friend_devices(aid).len() == 1).await;
    // Whatever it still sends is refused, by friends and by my own devices.
    a2.send_text(bid, "from the lost device", None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!has_text(&b, aid, "from the lost device"), "friends refuse an unlinked device");
    assert!(!has_text(&a, bid, "from the lost device"), "my devices don't take its updates");
    // The account keeps working from the first device.
    a.send_text(bid, "all good here", None).await.unwrap();
    wait_until("Bob still hears from Ann", || has_text(&b, aid, "all good here")).await;
    a.shutdown(); a2.shutdown(); b.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn texts_from_a_linked_device_go_to_the_cloud() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ccfg = || NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), backup_grace_secs: Some(0), ..Default::default() };
    let open = |dir: &Path, name: &str, onion: &str| {
        let (tr, incoming) = net.host(onion);
        let (n, e) = Node::open(dir, "passphrase1", name, tr, incoming, ccfg()).unwrap();
        n.set_backup_store(Some(cloud.store(name)));
        let mut s = n.settings(); s.mailbox_poll_secs = 1; n.set_settings(s);
        n.transport_ready();
        (n, e)
    };
    let (a, _ea) = open(da.path(), "Ann", "ca1.onion");
    let (b, _eb) = open(db.path(), "Bob", "cb.onion");
    friends(&a, &b).await;
    let (aid, bid) = (a.my_id(), b.my_id());
    a.set_backup(bid, true).await.unwrap();
    wait_until("Bob knows Ann's share", || b.contacts()[0].backup_theirs).await;
    let (a2, _e2) = link_with(&net, &a, d2.path(), "ca2.onion", ccfg()).await;
    a2.set_backup_store(Some(cloud.store("Ann")));
    wait_until("Bob knows both devices", || b.friend_devices(aid).len() == 2).await;

    // Bob is away. Ann writes from her second device (which only reads the cloud): her first device
    // puts it in the cloud outbox for her.
    b.shutdown(); net.take_offline("cb.onion");
    a2.send_text(bid, "written on my phone", None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    // Both of Ann's devices go offline; Bob comes back and finds it in her cloud.
    a.shutdown(); a2.shutdown(); net.take_offline("ca1.onion"); net.take_offline("ca2.onion");
    let (b2, _eb2) = open(db.path(), "Bob", "cb.onion");
    wait_until("Bob reads it from Ann's cloud", || has_text(&b2, aid, "written on my phone")).await;
    b2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_ring_every_device() {
    use reaper_core::call::Track;
    use reaper_node::CallStage;
    let net = MemNet::new();
    let (da, db, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "ka1.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "kb.onion");
    friends(&a, &b).await;
    let aid = a.my_id();
    let (a2, _e2) = link(&net, &a, d2.path(), "ka2.onion").await;
    wait_until("Bob knows both devices", || b.friend_devices(aid).len() == 2).await;
    let (mut brx, mut a0rx, mut a2rx) = (b.take_media_rx().unwrap(), a.take_media_rx().unwrap(), a2.take_media_rx().unwrap());
    let ringing = |n: &Node| n.call_info().map(|c| c.stage) == Some(CallStage::Ringing { incoming: true });

    // Twice: answered on one device, then on the other.
    for answer_on_second in [true, false] {
        b.start_call(aid).await.unwrap();
        wait_until("both of Ann's devices ring", || ringing(&a) && ringing(&a2)).await;
        let (ans, other, rx) = if answer_on_second { (&a2, &a, &mut a2rx) } else { (&a, &a2, &mut a0rx) };
        ans.accept_call().await.unwrap();
        wait_until("Bob is in the call", || b.call_info().map(|c| c.stage) == Some(CallStage::Active)).await;
        wait_until("the other device stops ringing", || other.call_info().is_none()).await;
        // Voice both ways, with the device that answered.
        for i in 0..5u8 { b.send_media(Track::Audio, vec![i; 60]); tokio::time::sleep(Duration::from_millis(20)).await; }
        let p = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("Ann's device hears Bob").unwrap();
        assert_eq!((p.peer, p.track), (b.my_id(), Track::Audio));
        for i in 0..5u8 { ans.send_media(Track::Audio, vec![i; 40]); tokio::time::sleep(Duration::from_millis(20)).await; }
        let p = tokio::time::timeout(Duration::from_secs(10), brx.recv()).await.expect("Bob hears Ann").unwrap();
        assert_eq!((p.peer, p.data.len()), (aid, 40));
        ans.end_call().await;
        wait_until("ended", || b.call_info().is_none() && a.call_info().is_none() && a2.call_info().is_none()).await;
        while brx.try_recv().is_ok() {}
    }
    a.shutdown(); a2.shutdown(); b.shutdown();
}

/// Sign in with the cloud on a new device: it joins the account as a new device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_in_with_the_cloud() {
    use reaper_node::cloud_account::read_cloud_account;
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, dn) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ccfg = || NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), backup_grace_secs: Some(0), ..Default::default() };
    let open = |dir: &Path, name: &str, onion: &str| {
        let (tr, incoming) = net.host(onion);
        let (n, e) = Node::open(dir, "passphrase1", name, tr, incoming, ccfg()).unwrap();
        n.set_backup_store(Some(cloud.store(name)));
        n.transport_ready();
        (n, e)
    };
    assert!(read_cloud_account(cloud.store("Nobody").as_ref(), "x").await.unwrap().is_none(), "no account in an empty cloud");
    let (a, _ea) = open(da.path(), "Ann", "wa1.onion");
    let (b, _eb) = open(db.path(), "Bob", "wb.onion");
    friends(&a, &b).await;
    let (aid, bid) = (a.my_id(), b.my_id());
    b.send_text(aid, "before signing in elsewhere", None).await.unwrap();
    wait_until("history", || has_text(&a, bid, "before signing in elsewhere")).await;
    // Things that should come back on a device that signs in with the cloud.
    let png = |n: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.extend([n; 64]); v };
    a.set_picture(false, Some(png(1))).unwrap();
    a.set_picture(true, Some(png(2))).unwrap();
    a.update_profile("Ann", "about me text").unwrap();
    b.set_picture(false, Some(png(3))).unwrap();
    wait_until("Ann has Bob's picture", || a.contacts().iter().any(|c| c.id == bid && c.avatar_key.is_some())).await;
    let mut gif = b"GIF89a".to_vec(); gif.extend([7u8; 4000]);
    let gid = a.import_gif("dance", &gif).unwrap();
    wait_until("the GIF is in the cloud", || a.gifs().iter().all(|g| g.in_cloud)).await;
    let club = a.create_server("Club", None, None).unwrap();
    let media = reaper_node::social::SocialCfg { on: true, share: true, hide_tab: true, daily_mb: 321, disk_mb: 654 };
    a.set_social_cfg(media.clone());
    a.social_hide_author(bid, "Bob", true);
    a.set_app_prefs("{\"translate\":false}");
    assert!(a.set_cloud_signin(true, Some("wrong one")).is_err(), "needs the account passphrase");
    a.set_cloud_signin(true, Some("passphrase1")).unwrap();
    wait_until("the account is in Ann's cloud", || a.cloud_signin_updated() > 0).await;

    // A new device: only the cloud sign-in (and a new local passphrase).
    assert!(read_cloud_account(cloud.store("Ann").as_ref(), "not my passphrase").await.is_err(), "the cloud alone isn't enough");
    let bundle = read_cloud_account(cloud.store("Ann").as_ref(), "passphrase1").await.unwrap().expect("found the account");
    assert!(bundle.is_linked_device(), "joins as a new device");
    let (tn, rn) = net.host("wa2.onion");
    let (n2, _en) = Node::open_from_transfer(dn.path(), "my phone pass", bundle, tn, rn, ccfg()).unwrap();
    n2.set_backup_store(Some(cloud.store("Ann")));
    n2.transport_ready();
    assert_eq!(n2.my_id(), aid);
    assert!(has_text(&n2, bid, "before signing in elsewhere"), "history came from the cloud");
    assert_eq!(n2.picture(aid, false), Some(png(1)), "my picture");
    assert_eq!(n2.picture(aid, true), Some(png(2)), "my banner");
    assert_eq!(n2.my_profile().bio, "about me text", "About Me");
    assert!(n2.servers().iter().any(|s| s.id == club), "my servers");
    assert!(n2.contacts().iter().any(|c| c.id == bid && c.avatar_key.is_some()), "friends' pictures");
    assert_eq!(n2.social_cfg(), media, "Media as I had it");
    assert_eq!(n2.social_info().hidden_authors, vec![(bid, "Bob".to_string())]);
    assert_eq!(n2.app_prefs().map(|p| p.1).as_deref(), Some("{\"translate\":false}"), "the app's own settings");
    wait_until("my saved GIFs, files and all", || n2.gifs().iter().any(|g| g.id == gid && g.path.is_some())).await;
    let g = n2.gifs().into_iter().find(|g| g.id == gid).unwrap();
    assert_eq!(std::fs::read(g.path.unwrap()).unwrap(), gif);
    wait_until("Ann's first device welcomes the new one", || { let l = a.my_devices(); l.devs.len() == 2 && l.devs.iter().all(|d| !d.onion.is_empty()) }).await;
    n2.send_text(bid, "hi from the cloud sign-in", None).await.unwrap();
    wait_until("Bob gets it, Ann's first device too", || has_text(&b, aid, "hi from the cloud sign-in") && has_text(&a, bid, "hi from the cloud sign-in")).await;
    b.send_text(aid, "welcome", None).await.unwrap();
    wait_until("both of Ann's devices", || has_text(&a, bid, "welcome") && has_text(&n2, bid, "welcome")).await;

    // Off: the copy leaves the cloud.
    a.set_cloud_signin(false, None).unwrap();
    wait_until("gone from the cloud", || futures_lite_block(read_cloud_account_none(&cloud))).await;
    a.shutdown(); b.shutdown(); n2.shutdown();
}
fn read_cloud_account_none(cloud: &Arc<MemCloud>) -> bool {
    let s = cloud.store("Ann");
    let h = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| h.block_on(async { reaper_node::cloud_account::read_cloud_account(s.as_ref(), "passphrase1").await.map_or(false, |x| x.is_none()) }))
}
fn futures_lite_block(b: bool) -> bool { b }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gifs_on_every_device() {
    let net = MemNet::new();
    let (da, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "ga1.onion");
    let (a2, _e2) = link(&net, &a, d2.path(), "ga2.onion").await;
    wait_until("linked", || a.my_devices().devs.iter().filter(|d| !d.onion.is_empty()).count() == 2).await;
    // Bigger than one frame between devices: goes in parts.
    let mut big = b"GIF89a".to_vec();
    big.extend((0..1_300_000u32).map(|i| (i % 251) as u8));
    let id = a2.import_gif("dancing", &big).unwrap();
    wait_until("the first device has it", || a.gifs().iter().any(|g| g.id == id && g.path.is_some())).await;
    let g = a.gifs().into_iter().find(|g| g.id == id).unwrap();
    assert_eq!(std::fs::read(g.path.unwrap()).unwrap(), big, "byte for byte");
    assert_eq!(g.name, "dancing");
    a.remove_gif(&id);
    wait_until("removed on both", || a2.gifs().is_empty()).await;
    a.shutdown(); a2.shutdown();
}

/// The account's main address is hosted by every device: whichever is online answers it. Friend
/// codes (which carry the main address) work on any device; device-to-device sync uses each
/// device's own address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn main_address_follows_the_online_device() {
    let net = MemNet::new();
    let (da, db, dc, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "annmain.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bobm.onion");
    friends(&a, &b).await;
    let aid = a.my_id();
    // The phone hosts the same main address (its key came with the link).
    let (a2, _e2) = link(&net, &a, d2.path(), "annmain.onion").await;
    wait_until("both devices have their own addresses", || {
        let l = a.my_devices();
        l.devs.len() == 2 && l.devs.iter().all(|d| d.onion.starts_with("dev")) && l == a2.my_devices()
    }).await;
    // A friend code made on the PC after linking...
    let code = a.create_invite(None, 600).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await; // reaches the phone
    // ...still works when the PC is off: the phone answers the main address and accepts.
    a.shutdown();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (c, _ec) = start(&net, dc.path(), "Cat", "catm.onion");
    c.add_friend(&code, None).await.unwrap();
    let cid = c.my_id();
    wait_until("the phone gets Cat's request", || a2.contacts().iter().any(|x| x.id == cid)).await;
    a2.accept_friend(cid).unwrap();
    wait_until("Cat and Ann are friends", || c.contacts().iter().any(|x| x.id == aid && x.request == FriendState::Accepted)).await;
    b.send_text(aid, "pc is off", None).await.unwrap();
    wait_until("the phone gets Bob's message", || has_text(&a2, b.my_id(), "pc is off")).await;
    // The PC comes back (publishing the main address again) and catches up with its own address.
    let (tr, incoming) = net.host("annmain.onion");
    let (a, _ea) = Node::open(da.path(), "passphrase1", "Ann", tr, incoming, cfg()).unwrap();
    a.transport_ready();
    wait_until("the PC has Cat too", || a.contacts().iter().any(|x| x.id == cid && x.request == FriendState::Accepted)).await;
    wait_until("and Bob's message", || has_text(&a, b.my_id(), "pc is off")).await;
    a.shutdown(); a2.shutdown(); b.shutdown(); c.shutdown();
}

/// The first device is off (or lost): the second one takes over writing the cloud by itself, so a
/// text to a friend who's away still reaches them through the cloud.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_device_writes_the_cloud_when_the_first_is_gone() {
    let (net, cloud) = (MemNet::new(), MemCloud::new());
    let (da, db, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ccfg = || NodeConfig { tick: Some(Duration::from_millis(200)), backup_reader: Some(cloud.clone()), backup_grace_secs: Some(0), ..Default::default() };
    let open = |dir: &Path, name: &str, onion: &str| {
        let (tr, incoming) = net.host(onion);
        let (n, e) = Node::open(dir, "passphrase1", name, tr, incoming, ccfg()).unwrap();
        n.set_backup_store(Some(cloud.store(name)));
        let mut s = n.settings(); s.mailbox_poll_secs = 1; n.set_settings(s);
        n.transport_ready();
        (n, e)
    };
    let (a, _ea) = open(da.path(), "Ann", "wa1.onion");
    let (b, _eb) = open(db.path(), "Bob", "wb.onion");
    friends(&a, &b).await;
    let (aid, bid) = (a.my_id(), b.my_id());
    a.set_backup(bid, true).await.unwrap();
    wait_until("Bob knows Ann's share", || b.contacts()[0].backup_theirs).await;
    let (a2, _e2) = link_with(&net, &a, d2.path(), "wa2.onion", ccfg()).await;
    a2.set_backup_store(Some(cloud.store("Ann")));
    wait_until("Bob knows both devices", || b.friend_devices(aid).len() == 2).await;
    // Ann's first device is gone for good. Bob is away too.
    a.shutdown(); net.take_offline("wa1.onion");
    b.shutdown(); net.take_offline("wb.onion");
    tokio::time::sleep(Duration::from_secs(6)).await; // (the first device stops counting as alive)
    a2.send_text(bid, "only my phone is left", None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    a2.shutdown(); net.take_offline("wa2.onion");
    let (b2, _eb2) = open(db.path(), "Bob", "wb.onion");
    wait_until("Bob reads it from Ann's cloud", || has_text(&b2, aid, "only my phone is left")).await;
    b2.shutdown();
}

/// Settings follow me between my devices (the newest change wins); what's about one device
/// (folders, audio devices, online status) stays on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_between_devices() {
    let net = MemNet::new();
    let (da, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "sa1.onion");
    let (a2, _e2) = link(&net, &a, d2.path(), "sa2.onion").await;
    let mut s2 = a2.settings(); s2.voice.input_device = Some("Phone mic".into()); a2.set_settings(s2);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut s = a.settings();
    s.language = "de".into();
    s.appearance.compact = true;
    s.voice.input_device = Some("Desk mic".into());
    a.set_settings(s);
    wait_until("the phone has the new settings", || { let x = a2.settings(); x.language == "de" && x.appearance.compact }).await;
    assert_eq!(a2.settings().voice.input_device.as_deref(), Some("Phone mic"), "audio devices stay per device");
    // And back the other way.
    let mut s = a2.settings(); s.appearance.compact = false; a2.set_settings(s);
    wait_until("the PC has the phone's change", || !a.settings().appearance.compact).await;
    assert_eq!(a.settings().language, "de");
    a.shutdown(); a2.shutdown();
}

/// Pins are mine only: they follow me to my other devices (both ways, the newest change wins) and
/// nobody else ever gets them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pins_follow_me_to_my_devices_only() {
    let net = MemNet::new();
    let (da, d2, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "pin1.onion");
    a.transport_ready();
    let (b, _eb) = start(&net, db.path(), "Bo", "pinb.onion");
    b.transport_ready();
    let sid = a.create_server("Mine", None, None).unwrap();
    let ch = a.servers().into_iter().find(|s| s.id == sid).unwrap().channels[0].0.id;
    b.import_server_string(&a.export_server_string(sid, None, false).unwrap(), None).unwrap();
    let (a2, _e2) = link(&net, &a, d2.path(), "pin2.onion").await;
    a.pin(sid, ch, None, "general");
    wait_until("my other device has the pin", || a2.is_pinned(sid, ch)).await;
    // Unpinned on the other device: gone here too.
    a2.unpin(sid, ch);
    wait_until("unpinned on both", || !a.is_pinned(sid, ch)).await;
    a2.pin(sid, ch, None, "general");
    wait_until("pinned again from the other device", || a.is_pinned(sid, ch)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(b.pins().is_empty(), "another member never gets my pins");
    a.shutdown(); a2.shutdown(); b.shutdown();
}

// A profile with a big picture AND a big banner is more than one frame holds. It used to fail every
// time, and everything queued for the other device after it never arrived either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_big_profile_reaches_the_other_device_and_doesnt_block_the_rest() {
    let net = MemNet::new();
    let (da, db, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "ann1.onion");
    let (b, _eb) = start(&net, db.path(), "Bob", "bob.onion");
    friends(&a, &b).await;
    let (a2, _e2) = link(&net, &a, d2.path(), "ann2.onion").await;
    wait_until("both devices know both addresses", || a.my_devices().devs.iter().filter(|d| !d.onion.is_empty()).count() == 2 && a2.my_devices().devs.iter().filter(|d| !d.onion.is_empty()).count() == 2).await;
    let png = |fill: u8| { let mut v = vec![0x89, b'P', b'N', b'G']; v.resize(850 * 1024, fill); v };
    a.set_picture(false, Some(png(1))).unwrap();
    a.set_picture(true, Some(png(2))).unwrap();
    a.update_profile("Annie", "big pictures").unwrap();
    b.send_text(a.my_id(), "after the big profile", None).await.unwrap();
    wait_until("the second device has the big profile", || { let p = a2.my_profile(); p.username == "Annie" && p.avatar.as_ref().map(|x| x.len()) == Some(850 * 1024) && p.banner.as_ref().map(|x| x.len()) == Some(850 * 1024) }).await;
    wait_until("and the message after it", || has_text(&a2, b.my_id(), "after the big profile")).await;
    a.shutdown(); a2.shutdown(); b.shutdown();
}

/// What I imported from Discord on the computer is on my phone too: the messages, and the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn imported_history_is_on_my_other_device() {
    let net = MemNet::new();
    let (da, d2, x) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, _ea) = start(&net, da.path(), "Ann", "ann1.onion");
    let (a2, _e2) = link(&net, &a, d2.path(), "ann2.onion").await;
    let media = x.path().join("g.json_Files");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("dog.png"), b"a dog").unwrap();
    std::fs::write(x.path().join("g.json"), r#"{"guild":{"id":"7","name":"Old"},"channel":{"id":"5","type":"GuildTextChat","name":"general"},"messages":[{"id":"1174000000000000000","type":"Default","content":"hi","author":{"id":"9","name":"Bo"},"attachments":[{"id":"4","url":"g.json_Files/dog.png","fileName":"dog.png","fileSizeBytes":5}]}]}"#).unwrap();
    let n = a.clone();
    let path = x.path().join("g.json");
    let id = tokio::task::spawn_blocking(move || {
        use reaper_node::discord::*;
        let pr = Progress::default();
        let s = scan(&[path], &[], 0, &pr);
        let small: reaper_node::history::Small = Arc::new(|b: &[u8]| Some(b.to_vec()));
        n.import_discord(&Plan { server: None, new_name: "Old".into(), channels: s.channels.into_iter().map(|c| (c, Into_::New)).collect(), media: vec![], web: false }, &small, &pr).unwrap().server
    }).await.unwrap();
    wait_until("the phone knows", || a2.history_root(id).is_some()).await;
    let ch = first_channel(&a2, id);
    a2.history_more(id, ch);
    wait_until("the message", || a2.server_messages(id, ch).len() == 1).await;
    let m = a2.server_messages(id, ch).remove(0);
    let att = reaper_core::server::ServerAtt::split(&m.body).1.remove(0);
    a2.download_server_att(id, m.author, att.clone());
    wait_until("the file", || a2.server_att_path(&att.id).is_some()).await;
    assert_eq!(std::fs::read(a2.server_att_path(&att.id).unwrap()).unwrap(), b"a dog");
}
