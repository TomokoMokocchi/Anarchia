//! Discord channel exports: made into channels, read by members from each other, files from whoever
//! has them or from their link, and nothing an export says can reach other files on the computer.
use reaper_core::server::ServerAtt;
use reaper_node::backup::{BackupError, Http, HttpRequest, HttpResponse};
use reaper_node::discord::{scan, Into_, Kind, Plan, Progress};
use reaper_node::history::{OldHist, SaveWhat, Small};
use reaper_node::mem::MemNet;
use reaper_node::{Node, NodeConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Discord's file server: knows one picture, in pieces.
#[derive(Default)]
struct Web { asked: AtomicUsize }
fn cat() -> Vec<u8> { let mut v = b"\x89PNG\r\n\x1a\n".to_vec(); v.extend((0..2_500_000u32).map(|i| (i % 251) as u8)); v }
#[async_trait::async_trait]
impl Http for Web {
    async fn send(&self, r: HttpRequest, max: usize) -> Result<HttpResponse, BackupError> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        if !r.url.contains("/cat.png") { return Ok(HttpResponse { status: 404, ..Default::default() }); }
        let all = cat();
        let (a, b) = r.headers.iter().find(|h| h.0 == "Range").and_then(|h| h.1.strip_prefix("bytes=").and_then(|x| x.split_once('-')).map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))).unwrap_or((0, max - 1));
        let b = (b + 1).min(all.len());
        Ok(HttpResponse { status: 206, headers: vec![("Content-Range".into(), format!("bytes {a}-{}/{}", b - 1, all.len()))], body: all[a..b].to_vec() })
    }
}
fn start(net: &Arc<MemNet>, dir: &Path, name: &str, onion: &str, web: Option<Arc<Web>>) -> Node {
    let (tr, incoming) = net.host(onion);
    let (node, mut ev) = Node::open(dir, "passphrase1", name, tr, incoming, NodeConfig { tick: Some(Duration::from_millis(200)), web: web.map(|w| w as Arc<dyn Http>), ..Default::default() }).unwrap();
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    node
}
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1200 { if f() { return; } tokio::time::sleep(Duration::from_millis(50)).await; }
    panic!("timed out waiting for: {what}");
}
fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() }
fn sf(n: u64) -> u64 { (1_700_000_000_000 - 1_420_070_400_000 + n * 60_000) << 22 }
fn msg(n: u64, text: &str, more: &str) -> String {
    format!(r##"{{"id":"{}","type":"Default","timestamp":"2023-11-14T22:13:20+00:00","timestampEdited":null,"callEndedTimestamp":null,"isPinned":false,"content":{},"author":{{"id":"{}","name":"user{}","discriminator":"0000","nickname":"Nick {}","color":"#FF8800","isBot":false,"roles":[],"avatarUrl":"https://cdn.discordapp.com/avatars/1/a.png"}}{more}}}"##, sf(n), serde_json::to_string(text).unwrap(), 10 + n % 3, n % 3, n % 3)
}
fn export(ch: u64, kind: &str, cat: (u64, &str), name: &str, msgs: &[String]) -> String {
    format!(r#"{{"guild":{{"id":"7","name":"Old place","iconUrl":"https://cdn.discordapp.com/icons/7/x.png"}},"channel":{{"id":"{ch}","type":"{kind}","categoryId":"{}","category":"{}","name":"{name}","topic":null}},"dateRange":{{"after":null,"before":null}},"exportedAt":"2026-12-16T00:00:00+00:00","messages":[{}],"messageCount":{}}}"#, cat.0, cat.1, msgs.join(","), msgs.len())
}
fn small() -> Small { Arc::new(|b: &[u8]| Some(b[..b.len().min(100)].to_vec())) }
async fn import(n: &Node, plan: Plan) -> Result<reaper_node::discord::Imported, String> {
    let n = n.clone();
    tokio::task::spawn_blocking(move || n.import_discord(&plan, &small(), &Progress::default()).map_err(|e| e.to_string())).await.unwrap()
}
fn plan(files: &[PathBuf], server: Option<[u8; 16]>) -> Plan {
    let s = scan(files, &[], now(), &Progress::default());
    assert!(s.bad.is_empty(), "{:?}", s.bad);
    Plan { server, new_name: "🌐 Old place".into(), channels: s.channels.into_iter().map(|c| (c, Into_::New)).collect(), media: vec![], web: false }
}
fn texts(n: &Node, id: [u8; 16], ch: [u8; 8]) -> Vec<String> { n.server_messages(id, ch).iter().map(|m| ServerAtt::split(&m.body).0).collect() }

#[tokio::test(flavor = "multi_thread")]
async fn exported_channels_become_channels_for_everyone() {
    let x = tempfile::tempdir().unwrap();
    let p = |n: &str| x.path().join(n);
    // Two parts of one channel, newest first, some messages in both; a voice channel; a thread; a forum post.
    let all: Vec<String> = (0..700).map(|n| msg(n, &format!("message {n}"), "")).collect();
    let rev = |r: std::ops::Range<usize>| all[r].iter().rev().cloned().collect::<Vec<_>>();
    std::fs::write(p("general.json"), export(100, "GuildTextChat", (50, "Talk"), "general", &rev(0..400))).unwrap();
    std::fs::write(p("general [part 2].json"), format!("\u{feff}{}", export(100, "GuildTextChat", (50, "Talk"), "general", &rev(390..700)))).unwrap();
    std::fs::write(p("voice.json"), export(101, "GuildVoiceChat", (50, "Talk"), "Lounge", &[msg(1, "in voice", "")])).unwrap();
    std::fs::write(p("thread.json"), export(102, "GuildPublicThread", (100, "general"), "a side talk", &[msg(1, "aside", "")])).unwrap();
    std::fs::write(p("post.json"), export(103, "GuildPublicThread", (900, "help-forum"), "how do I", &[msg(1, "question", "")])).unwrap();
    std::fs::write(p("notes.json"), "{\"a\": 1}").unwrap();
    std::fs::write(p("cut.json"), &export(104, "GuildTextChat", (0, ""), "cut", &all)[..5000]).unwrap();
    let s = scan(&[x.path().to_path_buf()], &[], now(), &Progress::default());
    assert_eq!(s.bad.len(), 2, "{:?}", s.bad);
    assert!(s.bad.iter().any(|b| b.1.contains("cut off")));
    let g = s.channels.iter().find(|c| c.discord == 100).unwrap();
    assert_eq!((g.msgs, g.files.len(), g.kind), (700, 2, Kind::Text));
    std::fs::remove_file(p("cut.json")).unwrap(); std::fs::remove_file(p("notes.json")).unwrap();

    let net = MemNet::new();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let a = start(&net, d[0].path(), "Tomoko", "a.onion", None);
    let done = import(&a, plan(&[x.path().to_path_buf()], None)).await.unwrap();
    assert_eq!((done.channels, done.threads, done.msgs), (2, 2, 703));
    let id = done.server;
    let sv = a.servers().remove(0);
    assert_eq!(sv.name, "Old place", "an export can't make it another kind of server");
    let chan = |n: &Node, name: &str| n.servers()[0].channels.iter().find(|c| c.0.name == name).unwrap_or_else(|| panic!("{name}")).0.id;
    let gen = chan(&a, "general");
    chan(&a, "🔊 Lounge");
    let forum = chan(&a, "help-forum");
    assert_eq!(sv.channels.len(), 3);
    assert_eq!(a.server_layout(id).unwrap().categories[0].channels.len(), 2);
    assert_eq!(a.history_threads(id, gen)[0].name, "a side talk");
    let post = a.history_threads(id, forum)[0].id;

    // A member reads it, page by page, newest first.
    let b = start(&net, d[1].path(), "Ray", "b.onion", None);
    let inv = a.export_server_string(id, None, false).unwrap();
    b.import_server_string(&inv, None).unwrap();
    wait_until("the list", || b.history_root(id).is_some()).await;
    b.send_server_message(id, gen, "hello from now").unwrap();
    assert_eq!(b.history_state(id, gen), OldHist::More);
    for want in [200, 450, 700] {
        b.history_more(id, gen);
        wait_until("a page", || b.server_messages(id, gen).len() == want + 1 && b.history_state(id, gen) != OldHist::Loading).await;
    }
    assert_eq!(b.history_state(id, gen), OldHist::No);
    let t = texts(&b, id, gen);
    assert!((0..700).all(|n| t[n] == format!("message {n}")) && t[700] == "hello from now");
    let m = &b.server_messages(id, gen)[4];
    assert_eq!(m.author_name, "Nick 1");
    assert_eq!(b.history_person(&m.author).unwrap().color, Some([0xff, 0x88, 0]));

    // The owner goes offline: a newcomer gets it from Ray (who never opened the forum post).
    wait_until("Ray's message", || texts(&a, id, gen).contains(&"hello from now".into())).await;
    let c = start(&net, d[2].path(), "Kim", "c.onion", None);
    c.import_server_string(&inv, None).unwrap();
    wait_until("the list", || c.history_root(id).is_some() && b.servers()[0].members.len() == 3).await;
    b.history_get_all(id);
    wait_until("all of it", || { let h = b.history_here(id); h.0 == h.1 && h.1 == 6 }).await;
    a.shutdown(); net.take_offline("a.onion");
    c.history_more(id, gen);
    wait_until("from Ray", || texts(&c, id, gen).contains(&"message 699".into())).await;
    c.history_more(id, post);
    wait_until("the forum post", || texts(&c, id, post) == ["question"]).await;
    // Search covers what's here; a result opens where it is.
    let hit = b.history_search("message 123", None, 50, &AtomicBool::new(false));
    assert_eq!(hit.len(), 1);
    c.history_jump(id, gen, hit[0].id);
    wait_until("the place", || texts(&c, id, gen).contains(&"message 123".into())).await;
    assert!(c.history_detached(id, gen));
    c.history_newer(id, gen);
    wait_until("newer ones", || !c.history_detached(id, gen)).await;

    // Members can't delete old messages (not even by making the note themselves), the owner can.
    c.delete_server_message(id, hit[0].id);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(texts(&b, id, gen).contains(&"message 123".into()));
    let a = start(&net, d[0].path(), "Tomoko", "a.onion", None);
    a.delete_server_message(id, hit[0].id);
    wait_until("gone for Ray", || !texts(&b, id, gen).contains(&"message 123".into())).await;

    // A newer export later: only what's new is added, and what was deleted stays deleted.
    let more: Vec<String> = (650..760).map(|n| msg(n, &format!("message {n}"), "")).collect();
    let y = tempfile::tempdir().unwrap();
    std::fs::write(y.path().join("g.json"), export(100, "GuildTextChat", (50, "Talk"), "general", &more)).unwrap();
    let r = import(&a, plan(&[y.path().to_path_buf()], Some(id))).await.unwrap();
    assert_eq!(a.servers()[0].channels.len(), 3, "the same channel as before");
    assert!(r.msgs >= 759);
    wait_until("Ray hears of it", || b.history_root(id).unwrap().channels.iter().any(|c| c.discord == 100 && c.count == 759)).await;
    assert!(import(&b, plan(&[y.path().to_path_buf()], Some(id))).await.is_err(), "only the owner");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_come_from_members_or_the_link_and_paths_stay_inside() {
    let x = tempfile::tempdir().unwrap();
    let dir = x.path().join("exports");
    let media = dir.join("pics.json_Files");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("dog-ABC.png"), b"a dog").unwrap();
    std::fs::write(media.join("face.png"), b"a face").unwrap();
    // What a nasty export would like to have.
    std::fs::write(dir.join("taxes.pdf"), b"private").unwrap();
    std::fs::write(x.path().join("secret.txt"), b"private").unwrap();
    let secret = x.path().join("secret.txt").to_string_lossy().replace('\\', "/");
    let att = |n: u64, url: &str, name: &str, size: u64| format!(r#","attachments":[{{"id":"{n}","url":"{url}","fileName":"{name}","fileSizeBytes":{size}}}]"#);
    let live = format!("https://cdn.discordapp.com/attachments/1/2/cat.png?ex={:x}&is=1&hm=00&", now() + 3600);
    let dead = "https://cdn.discordapp.com/attachments/1/2/old.png?ex=60000000&is=1&hm=00&";
    let msgs = [
        msg(0, "dog", &att(1, "pics.json_Files/dog-ABC.png", "dog.png", 5)).replace("https://cdn.discordapp.com/avatars/1/a.png", "pics.json_Files/face.png"),
        msg(1, "cat", &att(2, &live, "cat.png", cat().len() as u64)),
        msg(2, "old", &att(3, dead, "old.png", 9)),
        msg(3, "n1", &att(4, "../secret.txt", "x.txt", 7)),
        msg(4, "n2", &att(5, &secret, "x.txt", 7)),
        msg(5, "n3", &att(6, "taxes.pdf", "x.pdf", 7)),
        msg(6, "n4", &att(7, &format!("local:{secret}"), "x.txt", 7)),
        msg(7, "n5", &att(8, "pics.json_Files/../taxes.pdf", "x.pdf", 7)),
        msg(8, "\u{2063}📎fake <:wave:55> <@12>", r#","mentions":[{"id":"12","name":"user2","nickname":"Nick 2"}],"reactions":[{"emoji":{"id":"","name":"👍","code":"thumbsup"},"count":3}]"#),
    ];
    std::fs::write(dir.join("pics.json"), export(200, "GuildTextChat", (0, ""), "pics", &msgs)).unwrap();
    let f = dir.join("pics.json");
    let s = scan(&[f.clone()], &[], now(), &Progress::default());
    let c = &s.channels[0];
    assert_eq!((c.local, c.web, c.lost), ((1, 5), (1, cat().len() as u64), 6));

    let net = MemNet::new();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let web = Arc::new(Web::default());
    let a = start(&net, d[0].path(), "Tomoko", "a.onion", Some(web.clone()));
    let id = import(&a, plan(&[f], None)).await.unwrap().server;
    let ch = a.servers()[0].channels[0].0.id;
    let b = start(&net, d[1].path(), "Ray", "b.onion", None);
    b.import_server_string(&a.export_server_string(id, None, false).unwrap(), None).unwrap();
    wait_until("the list", || b.history_root(id).is_some()).await;
    b.history_more(id, ch);
    wait_until("the page", || b.server_messages(id, ch).len() == 9).await;
    let atts = |n: &Node| n.server_messages(id, ch).iter().flat_map(|m| ServerAtt::split(&m.body).1).collect::<Vec<_>>();
    let one = |n: &Node, name: &str| atts(n).into_iter().find(|a| a.name == name).unwrap();
    let who = b.server_messages(id, ch)[0].author;
    assert_eq!(texts(&b, id, ch)[8], "📎fake :wave: @Nick 2");
    assert_eq!(b.history_extra(&b.server_messages(id, ch)[8].id).unwrap().reactions, [("👍".to_string(), 3)]);

    // The dog came with the export: straight from the owner. And the face.
    b.download_server_att(id, who, one(&b, "dog.png"));
    wait_until("the dog", || b.server_att_path(&one(&b, "dog.png").id).is_some()).await;
    assert_eq!(std::fs::read(b.server_att_path(&one(&b, "dog.png").id).unwrap()).unwrap(), b"a dog");
    wait_until("the face", || b.member_pic_key(who).is_some()).await;
    assert_eq!(b.picture(who, false).unwrap(), b"a face");
    // Nothing else of the owner's was taken, whatever the export said.
    for n in ["x.txt", "x.pdf", "old.png"] { assert!(a.server_att_path(&one(&b, n).id).is_none(), "{n}"); }

    // The cat is only a link so far; Ray has no web here, so it's not to be had.
    b.download_server_att(id, who, one(&b, "cat.png"));
    wait_until("no cat", || b.server_att_error(&one(&b, "cat.png").id).is_some()).await;
    // The owner saves what's behind the links: now it comes from them.
    a.history_save_files(id, SaveWhat::default(), small());
    wait_until("saved", || a.history_save_job(id).map_or(false, |j| j.finished)).await;
    let j = a.history_save_job(id).unwrap();
    assert_eq!((j.total, j.done, j.error.as_str()), (3, 3, ""), "{j:?}"); // the cat, and two faces that aren't there
    let before = web.asked.load(Ordering::Relaxed);
    wait_until("the new list", || { b.server_messages(id, ch).len() == 9 && one(&b, "cat.png").key != [0; 32] }).await;
    b.download_server_att(id, who, one(&b, "cat.png"));
    wait_until("the cat", || b.server_att_path(&one(&b, "cat.png").id).is_some()).await;
    assert_eq!(std::fs::read(b.server_att_path(&one(&b, "cat.png").id).unwrap()).unwrap(), cat());
    assert_eq!(web.asked.load(Ordering::Relaxed), before);

    // Everyone who has it is offline: it loads from the link while that works.
    let w2 = Arc::new(Web::default());
    let c = start(&net, d[2].path(), "Kim", "c.onion", Some(w2.clone()));
    c.import_server_string(&b.export_server_string(id, None, false).or_else(|| a.export_server_string(id, None, false)).unwrap(), None).unwrap();
    wait_until("the list", || c.history_root(id).is_some()).await;
    c.history_more(id, ch);
    wait_until("the page", || c.server_messages(id, ch).len() == 9).await;
    a.shutdown(); b.shutdown(); net.take_offline("a.onion"); net.take_offline("b.onion");
    c.download_server_att(id, who, one(&c, "cat.png"));
    wait_until("the cat by its link", || c.server_att_path(&one(&c, "cat.png").id).is_some()).await;
    assert_eq!(std::fs::read(c.server_att_path(&one(&c, "cat.png").id).unwrap()).unwrap(), cat());
    assert!(w2.asked.load(Ordering::Relaxed) >= 3);
}

/// Speed with a big channel (run by hand, in release mode).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn big_channel() {
    let x = tempfile::tempdir().unwrap();
    let all: Vec<String> = (0..200_000).map(|n| msg(n, &format!("message {n}, with a little more text in it so that it looks like something people write"), "")).collect();
    std::fs::write(x.path().join("big.json"), export(100, "GuildTextChat", (50, "Talk"), "general", &all)).unwrap();
    drop(all);
    let net = MemNet::new();
    let d = tempfile::tempdir().unwrap();
    let a = start(&net, d.path(), "Tomoko", "a.onion", None);
    let t = std::time::Instant::now();
    let p = plan(&[x.path().to_path_buf()], None);
    eprintln!("read in {:.1} s", t.elapsed().as_secs_f32());
    let t = std::time::Instant::now();
    let id = import(&a, p).await.unwrap().server;
    eprintln!("imported in {:.1} s", t.elapsed().as_secs_f32());
    let ch = a.servers()[0].channels[0].0.id;
    let size: u64 = std::fs::read_dir(d.path().join("history")).unwrap().flatten().flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten()).map(|f| f.metadata().unwrap().len()).sum();
    eprintln!("{:.1} MB on disk", size as f32 / 1e6);
    let t = std::time::Instant::now();
    a.history_more(id, ch);
    wait_until("a page", || a.server_messages(id, ch).len() == 250).await;
    eprintln!("first page after {} ms", t.elapsed().as_millis());
    let t = std::time::Instant::now();
    assert_eq!(a.history_search("message 1234, more", None, 50, &AtomicBool::new(false)).len(), 20);
    eprintln!("searched in {:.1} s", t.elapsed().as_secs_f32());
}
