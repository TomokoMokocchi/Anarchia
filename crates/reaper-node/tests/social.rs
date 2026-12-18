//! Media posts reach people who don't know each other, and nothing more than they should.
use reaper_node::mem::MemNet;
use reaper_node::social::{Fetch, MediaInfo, MediaKind, SocialCfg};
use reaper_node::{FriendState, Node, NodeConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn start(net: &Arc<MemNet>, dir: &Path, name: &str, onion: &str) -> Node {
    let (tr, incoming) = net.host(onion);
    let (node, mut ev) = Node::open(dir, "passphrase1", name, tr, incoming, NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() }).unwrap();
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    node
}
fn on(n: &Node) { n.set_social_cfg(SocialCfg { on: true, share: true, hide_tab: false, daily_mb: 500, disk_mb: 100 }); }
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t = std::time::Instant::now();
    for _ in 0..1200 { if f() { eprintln!("  {:>5.1} s  {what}", t.elapsed().as_secs_f32()); return; } tokio::time::sleep(Duration::from_millis(50)).await; }
    panic!("timed out waiting for: {what}");
}
async fn friends(a: &Node, b: &Node) {
    let inv = a.create_invite(None, 300).unwrap();
    b.add_friend(&inv, None).await.unwrap();
    wait_until("request", || a.contacts().iter().any(|c| c.id == b.my_id())).await;
    a.accept_friend(b.my_id()).unwrap();
    wait_until("accepted", || b.contacts().iter().any(|c| c.id == a.my_id() && c.request == FriendState::Accepted)).await;
}
fn info(kind: MediaKind) -> MediaInfo { MediaInfo { hash: [0; 32], size: 0, kind, w: 640, h: 480, secs: if kind.is_video() { 30 } else { 0 }, thumb: vec![] } }
fn picture(n: u8) -> Vec<u8> { let mut v = vec![0xff, 0xd8, n]; v.resize(300_000, n); v }
fn video() -> Vec<u8> { let mut v = b"\0\0\0\x18ftypmp42".to_vec(); v.extend((0..5_000_000u32).map(|i| (i % 253) as u8)); v }

#[tokio::test(flavor = "multi_thread")]
async fn posts_travel_through_friends_of_friends() {
    let net = MemNet::new();
    let d: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    // a - b - c - d: a and d have never heard of each other.
    let n: Vec<Node> = ["Tomoko", "Ray", "Kim", "Lee"].iter().enumerate().map(|(i, name)| start(&net, d[i].path(), name, &format!("{i}.onion"))).collect();
    for i in 0..3 { friends(&n[i], &n[i + 1]).await; }
    let (a, b, last) = (&n[0], &n[1], &n[3]);
    assert!(a.social_post("off", info(MediaKind::Picture), &picture(1), false).is_err(), "Media is off until switched on");
    for x in &n { on(x); }

    // By name: a picture, and the file comes along. Then a video of 5 MB.
    let p = a.social_post("hello everyone", info(MediaKind::Picture), &picture(1), false).unwrap();
    wait_until("post at the far end", || last.social_posts().len() == 1).await;
    let got = last.social_posts().remove(0);
    assert!(got.id == p && got.text == "hello everyone" && got.author == Some((a.my_id(), "Tomoko".into())) && !got.mine);
    wait_until("its picture", || last.social_path(&got.media).is_some()).await;
    assert_eq!(std::fs::read(last.social_path(&got.media).unwrap()).unwrap(), picture(1));
    a.social_post("a film", info(MediaKind::Mp4), &video(), false).unwrap();
    wait_until("video post", || last.social_posts().len() == 2).await;
    let film = last.social_posts().into_iter().find(|p| p.media.kind == MediaKind::Mp4).unwrap();
    last.social_get(&film.media);
    wait_until("the video", || last.social_path(&film.media).is_some()).await;
    assert_eq!(std::fs::read(last.social_path(&film.media).unwrap()).unwrap(), video());

    // Comments go all the way back, with a name and without.
    last.social_comment(p, "nice one", false).unwrap();
    n[2].social_comment(p, "who is this", true).unwrap();
    wait_until("comments", || a.social_comments(p).len() == 2).await;
    let c = a.social_comments(p);
    assert!(c.iter().any(|c| c.author == Some((last.my_id(), "Lee".into())) && c.text == "nice one"));
    assert!(c.iter().any(|c| c.author.is_none() && c.text == "who is this" && !c.mine && !c.by_poster));

    // Hearts: one per person, nobody knows whose, and they can be taken back.
    for x in [last, &n[2], a] { x.social_heart(p, true).unwrap(); x.social_heart(p, true).unwrap(); }
    let hearts = |x: &Node| x.social_posts().into_iter().find(|x| x.id == p).map(|x| (x.hearts, x.hearted)).unwrap();
    wait_until("hearts everywhere", || n.iter().all(|x| hearts(x).0 == 3)).await;
    assert!(hearts(last).1 && hearts(a).1 && !hearts(b).1);
    last.social_heart(p, false).unwrap();
    wait_until("one taken back", || n.iter().all(|x| hearts(x).0 == 2)).await;
    assert!(!hearts(last).1);
    last.social_heart(p, true).unwrap();
    wait_until("and given again", || n.iter().all(|x| hearts(x).0 == 3)).await;

    // Without a name: waits first, then nothing in it says whose it is. Only its author can delete it.
    let q = a.social_post("secret", info(MediaKind::Picture), &picture(7), true).unwrap();
    let mine = a.social_posts().into_iter().find(|x| x.id == q).unwrap();
    assert!(mine.mine && mine.author.is_none() && mine.waits.is_some());
    assert_eq!(mine.at % 600, 0);
    wait_until("nameless post", || last.social_posts().iter().any(|x| x.id == q)).await;
    for x in [b, last] { let v = x.social_posts().into_iter().find(|x| x.id == q).unwrap(); assert!(v.author.is_none() && !v.mine); }
    assert!(b.social_delete(q).is_err());
    a.social_delete(q).unwrap();
    wait_until("deleted everywhere", || n.iter().all(|x| x.social_posts().len() == 2)).await;

    // Hidden: gone here, still there for others, and it doesn't come back.
    b.social_hide(p);
    b.social_look();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(b.social_posts().iter().all(|x| x.id != p) && last.social_posts().iter().any(|x| x.id == p));
    last.social_hide_author(a.my_id(), "Tomoko", true);
    assert!(last.social_posts().is_empty());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(last.social_posts().is_empty());
    last.social_hide_author(a.my_id(), "Tomoko", false);
    wait_until("allowed again", || last.social_posts().len() == 2).await;

    // Saved, and readable only with the identity.
    a.shutdown();
    let raw = std::fs::read(d[0].path().join("media.dat")).unwrap();
    assert!(!raw.windows(14).any(|w| w == b"hello everyone"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let a = start(&net, d[0].path(), "Tomoko", "0b.onion");
    assert!(a.social_on() && a.social_posts().len() == 2 && a.social_posts().iter().all(|p| p.mine));
}

#[tokio::test(flavor = "multi_thread")]
async fn server_members_pass_posts_on_and_the_allowance_holds() {
    let net = MemNet::new();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let n: Vec<Node> = ["Tomoko", "Ray", "Kim"].iter().enumerate().map(|(i, name)| start(&net, d[i].path(), name, &format!("s{i}.onion"))).collect();
    // Only in a server together; nobody is anybody's friend.
    let id = n[0].create_server("club", None, None).unwrap();
    let inv = n[0].export_server_string(id, None, false).unwrap();
    for x in &n[1..] { x.import_server_string(&inv, None).unwrap(); }
    wait_until("members", || n[0].servers().iter().any(|s| s.members.len() == 3)).await;
    for x in &n { on(x); }
    n[1].social_post("from Ray", info(MediaKind::Picture), &picture(3), false).unwrap();
    wait_until("at both others", || [&n[0], &n[2]].iter().all(|x| x.social_posts().len() == 1)).await;
    assert!(n.iter().all(|x| x.contacts().is_empty()));

    // A day's allowance of 1 MB: the post arrives, the 5 MB video doesn't.
    wait_until("picture", || n[2].social_path(&n[2].social_posts()[0].media).is_some()).await;
    n[2].set_social_cfg(SocialCfg { on: true, share: true, hide_tab: false, daily_mb: 1, disk_mb: 100 });
    n[1].social_post("a film", info(MediaKind::Webm), &[&[0x1a, 0x45, 0xdf, 0xa3][..], &video()].concat(), false).unwrap();
    wait_until("video post", || n[2].social_posts().len() == 2).await;
    let film = n[2].social_posts().into_iter().find(|p| p.media.kind == MediaKind::Webm).unwrap();
    n[2].social_get(&film.media);
    wait_until("stopped", || matches!(n[2].social_fetching(&film.media), Some(Fetch::Failed(e)) if e.contains("allowance"))).await;
    let used = n[2].social_info().used_today;
    assert!(n[2].social_path(&film.media).is_none() && used < 2 * 1024 * 1024, "{used}");
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_has_to_pass_anything_on() {
    let net = MemNet::new();
    let d: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    // Ray has three friends who don't know each other. Lee never switches Media on.
    let n: Vec<Node> = ["Tomoko", "Ray", "Kim", "Lee"].iter().enumerate().map(|(i, name)| start(&net, d[i].path(), name, &format!("q{i}.onion"))).collect();
    for i in [0, 2, 3] { friends(&n[i], &n[1]).await; }
    for i in [0, 2] { on(&n[i]); }
    let watch = SocialCfg { share: false, ..SocialCfg { on: true, share: true, hide_tab: false, daily_mb: 500, disk_mb: 100 } };
    n[1].set_social_cfg(watch.clone());
    n[0].social_post("from Tomoko", info(MediaKind::Picture), &picture(1), false).unwrap();
    n[1].social_post("from Ray", info(MediaKind::Picture), &picture(2), false).unwrap();
    wait_until("Ray sees both", || n[1].social_posts().len() == 2).await;
    wait_until("Kim gets Ray's own", || n[2].social_posts().len() == 1).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    // Tomoko's went no further. Its picture comes to Ray's device anyway, with the feed closed, for Ray
    // alone: it isn't handed on.
    assert!(n[2].social_posts().len() == 1 && n[2].social_posts()[0].text == "from Ray");
    let other = n[1].social_posts().into_iter().find(|p| p.text == "from Tomoko").unwrap();
    wait_until("fetched before Ray looks", || n[1].social_path(&other.media).is_some()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(n[2].social_posts().len() == 1);
    // A heart still counts.
    n[1].social_heart(other.id, true).unwrap();
    wait_until("Ray's heart", || n[0].social_posts().iter().any(|p| p.id == other.id && p.hearts == 1)).await;
    // Without passing on, "no name" would be a lie.
    assert!(n[1].social_post("psst", info(MediaKind::Picture), &picture(3), true).is_err());
    // Off: nothing arrived, nothing on disk.
    assert!(n[3].social_posts().is_empty() && !d[3].path().join("media").exists());
    // Changing one's mind: it travels on.
    n[1].set_social_cfg(SocialCfg { share: true, ..watch });
    wait_until("now passed on", || n[2].social_posts().len() == 2).await;
    assert!(n[3].social_posts().is_empty());
    // Off again: what others posted is gone from the device, Ray's own stays.
    n[1].set_social_cfg(SocialCfg { on: false, ..n[1].social_info().cfg });
    assert!(n[1].social_posts().len() == 1 && n[1].social_posts()[0].mine && n[1].social_path(&other.media).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn who_comes_online_later_catches_up() {
    let net = MemNet::new();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let names = ["Tomoko", "Ray", "Kim"];
    let up = |i: usize| start(&net, d[i].path(), names[i], &format!("c{i}.onion"));
    let (a, b, c) = (up(0), up(1), up(2));
    friends(&a, &b).await;
    friends(&b, &c).await;
    for x in [&a, &b, &c] { on(x); }
    let has = |n: &Node, id| n.social_posts().into_iter().find(|p| p.id == id);
    let full = |n: &Node, id| has(n, id).map_or(false, |p| n.social_path(&p.media).is_some());

    // Posted while Ray is away. Ray comes online afterwards and gets it, file and comment included.
    b.shutdown(); drop(b);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let p = a.social_post("while you were away", info(MediaKind::Picture), &picture(1), false).unwrap();
    let film = a.social_post("a film too", info(MediaKind::Mp4), &video(), false).unwrap();
    a.social_comment(p, "first", false).unwrap();
    let many: Vec<_> = (0..5).map(|n| a.social_post(&format!("post {n}"), info(MediaKind::Picture), &picture(10 + n), false).unwrap()).collect();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let b = up(1);
    wait_until("everything Ray missed", || full(&b, p) && full(&b, film) && many.iter().all(|m| full(&b, *m)) && b.social_comments(p).len() == 1).await;

    // Now Tomoko is gone, and Kim, who has never met Tomoko, comes online: it comes from Ray.
    c.shutdown(); drop(c);
    let late = a.social_post("one more before I go", info(MediaKind::Picture), &picture(99), false).unwrap();
    wait_until("the last one at Ray's", || full(&b, late)).await;
    a.shutdown(); drop(a);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let c = up(2);
    wait_until("Kim has it all", || full(&c, p) && full(&c, film) && full(&c, late) && c.social_comments(p).len() == 1).await;

    // And the other way round: who stayed online gets what the one coming back posts.
    b.shutdown(); drop(b);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let b = up(1);
    let back = b.social_post("I'm back", info(MediaKind::Picture), &picture(50), false).unwrap();
    wait_until("Kim gets Ray's new one", || full(&c, back)).await;
}

/// An account on two devices shares one address, and whichever was started last answers there. The
/// post is on the PC; the phone, with Media off, is the one that answers.
#[tokio::test(flavor = "multi_thread")]
async fn catches_up_with_the_device_that_has_it() {
    let net = MemNet::new();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let cfg = || NodeConfig { tick: Some(Duration::from_millis(200)), ..Default::default() };
    let (pc, b) = (start(&net, d[0].path(), "Ann", "ann.onion"), start(&net, d[1].path(), "Bob", "bob.onion"));
    pc.transport_ready();
    friends(&pc, &b).await;
    // The phone is linked.
    let s = pc.start_link("passphrase1").unwrap();
    let (tmp, _rx) = net.host("tmp.onion");
    let code = Arc::new(std::sync::Mutex::new(None));
    let h = { let (s, c, t) = (s.clone(), code.clone(), tmp.clone()); tokio::spawn(async move { reaper_node::receive_transfer(t, &s, c).await }) };
    wait_until("code", || code.lock().unwrap().is_some()).await;
    wait_until("asked for", || pc.transfer_stage() == Some(reaper_node::TransferStage::EnterCode)).await;
    let typed = code.lock().unwrap().clone().unwrap();
    pc.confirm_transfer(&typed).await.unwrap();
    let bundle = h.await.unwrap().unwrap();
    wait_until("linked", || pc.transfer_stage() == Some(reaper_node::TransferStage::Done)).await;
    let (t, rx) = net.host("ann.onion");
    let (phone, mut ev) = Node::open_from_transfer(d[2].path(), "second device pass", bundle, t, rx, cfg()).unwrap();
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    phone.transport_ready();
    wait_until("Bob knows both devices", || b.friend_devices(pc.my_id()).len() == 2).await;
    on(&pc); on(&b);

    b.shutdown(); drop(b);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let p = pc.social_post("from my PC", info(MediaKind::Picture), &picture(1), false).unwrap();
    let b = start(&net, d[1].path(), "Bob", "bob.onion");
    b.transport_ready();
    wait_until("Bob has the post and its picture", || b.social_posts().iter().any(|x| x.id == p && b.social_path(&x.media).is_some())).await;
    assert!(!phone.social_on());
}

/// Media's settings from before they were kept in the account get there by themselves.
#[tokio::test(flavor = "multi_thread")]
async fn older_settings_join_the_account() {
    let net = MemNet::new();
    let d = tempfile::tempdir().unwrap();
    let a = start(&net, d.path(), "Tomoko", "s1.onion");
    on(&a);
    let cfg = a.social_cfg();
    a.forget_account_media_settings();
    assert!(!a.account_has_media_settings());
    a.shutdown();
    drop(a);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let a = start(&net, d.path(), "Tomoko", "s2.onion");
    assert!(a.account_has_media_settings());
    assert_eq!(a.social_cfg(), cfg);
}
