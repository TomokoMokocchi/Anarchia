//! Everyone keeps all their messages; a newcomer gets the newest 100 and asks for older ones.
use reaper_node::mem::MemNet;
use reaper_node::older::Older;
use reaper_node::{Node, NodeConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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

#[tokio::test(flavor = "multi_thread")]
async fn newcomers_get_100_and_the_rest_on_request() {
    let net = MemNet::new();
    let d: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let a = start(&net, d[0].path(), "Tomoko", "a.onion");
    let b = start(&net, d[1].path(), "Ray", "b.onion");
    let id = a.create_server("club", None, None).unwrap();
    let ch = a.servers()[0].channels[0].0.id;
    let inv = a.export_server_string(id, None, false).unwrap();
    b.import_server_string(&inv, None).unwrap();
    wait_until("Ray joined", || a.servers()[0].members.len() == 2 && b.servers()[0].members.len() == 2).await;
    for n in 0..250 { a.send_server_message(id, ch, &format!("message {n}")).unwrap(); }
    // Someone who was there gets every one, and both keep them all.
    wait_until("Ray has everything", || b.server_messages(id, ch).len() == 250).await;
    assert_eq!(a.server_messages(id, ch).len(), 250);

    let c = start(&net, d[2].path(), "Kim", "c.onion");
    c.import_server_string(&inv, None).unwrap();
    wait_until("Kim's first messages", || c.server_messages(id, ch).len() >= 100).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let got = c.server_messages(id, ch);
    assert_eq!(got.len(), 100, "only the newest 100 without asking");
    for m in &got { assert!(a.server_messages(id, ch).iter().rev().take(100).any(|x| x.id == m.id)); }

    for want in [200, 250] {
        c.ask_older(id, ch);
        wait_until("older ones", || c.server_messages(id, ch).len() == want && c.older_state(id, ch) != Some(Older::Asking)).await;
    }
    c.ask_older(id, ch);
    wait_until("that was the start", || c.older_state(id, ch) == Some(Older::Start)).await;
    assert_eq!(c.server_messages(id, ch).iter().map(|m| m.id).collect::<Vec<_>>(), a.server_messages(id, ch).iter().map(|m| m.id).collect::<Vec<_>>());

    // Everybody gone: says so, and what Kim has stays.
    a.send_server_message(id, ch, "bye").unwrap();
    wait_until("last one", || c.server_messages(id, ch).len() == 251).await;
    a.shutdown(); b.shutdown(); net.take_offline("a.onion"); net.take_offline("b.onion");
    c.ask_older(id, ch);
    wait_until("nobody there", || c.older_state(id, ch) == Some(Older::Nobody)).await;
    c.shutdown();
    let c = start(&net, d[2].path(), "Kim", "c2.onion");
    assert_eq!(c.server_messages(id, ch).len(), 251);
}
