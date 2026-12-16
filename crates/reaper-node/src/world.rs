//! Friends playing in my always-on Minecraft (Eaglercraft) world.
//!
//! The app runs the world server on 127.0.0.1 and tells the engine its port (`Node::set_world`).
//! A friend's app opens a stream here with `Wire::WorldHi`; the bytes of their game travel sealed with
//! keys from our session, and come out at that local port. The server runs in offline mode (it
//! believes any name), so THIS side decides who the player is: the name in the game's login packet is
//! replaced by the one that belongs to that friend, whatever their game says.
use crate::node::{Conn, Event, Inner, Kind, Node, NodeError, DIAL_TIMEOUT};
use crate::transport::read_wire;
use reaper_core::call::{open_media, seal_media, Track};
use reaper_core::identity::PublicId;
use reaper_core::protocol::{Payload, Wire};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Game bytes per frame.
const CHUNK: usize = 32 * 1024;
/// Streams one friend can have open (a reconnect overlaps the old one for a moment).
const MAX_PER_FRIEND: usize = 3;
const MAX_STREAMS: usize = 32;
const NAMES: &str = "world_names";
const DENIED: &str = "world_denied";

#[derive(Default)]
pub(crate) struct World {
    /// My world server's local port while it's up, and its Minecraft version.
    port: Mutex<Option<u16>>,
    version: Mutex<String>,
    /// Friends whose world is open, as they told me: their device's address, the Minecraft version.
    open: Mutex<HashMap<PublicId, (String, String)>>,
    /// Players connected to my world, by stream.
    players: Mutex<HashMap<u64, PublicId>>,
}

/// Minecraft names: letters, digits and _ only, 3-16 long.
pub fn minecraft_name(name: &str) -> String {
    let mut n: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(16).collect();
    while n.len() < 3 { n.push('_'); }
    n
}

/// A Minecraft version's name ("26.2"). Friends send theirs, and it ends up in a file name.
pub fn good_version(v: &str) -> bool { (1..=24).contains(&v.len()) && !v.starts_with('.') && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') }

/// `want`, or with a number if somebody else already has it (case doesn't count).
fn free_name(want: &str, taken: &HashMap<PublicId, String>) -> String {
    let used = |n: &str| taken.values().any(|t| t.eq_ignore_ascii_case(n));
    if !used(want) { return want.into(); }
    (2u32..).map(|i| { let s = i.to_string(); format!("{}{s}", &want[..want.len().min(16 - s.len())]) }).find(|n| !used(n)).unwrap()
}

impl Node {
    /// My world server is up on this local port, with this Minecraft version (None = it stopped).
    /// Friends are told.
    pub fn set_world(&self, world: Option<(u16, &str)>) {
        let i = &self.inner;
        if let Some((_, v)) = world { *i.world.version.lock().unwrap() = v.into(); }
        let port = world.map(|w| w.0);
        { let mut p = i.world.port.lock().unwrap(); if *p == port { return; } *p = port; }
        if port.is_some() { i.world_name(i.identity.public()); } // my own name is mine before anyone joins
        let i = i.clone();
        self.inner.rt.spawn(async move {
            for id in i.connected_friends() { i.tell_world(id).await; }
        });
    }
    /// Did this friend say their world is open?
    pub fn friend_world_open(&self, id: PublicId) -> bool { self.inner.world.open.lock().unwrap().contains_key(&id) }
    /// The Minecraft version of a friend's open world.
    pub fn friend_world_version(&self, id: PublicId) -> Option<String> { self.inner.world.open.lock().unwrap().get(&id).map(|w| w.1.clone()) }
    /// My name in my own world (it stays mine: friends with the same name get a number).
    pub fn my_world_name(&self) -> String { self.inner.world_name(self.inner.identity.public()) }
    /// Friends playing in my world right now.
    pub fn world_players(&self) -> Vec<PublicId> {
        let s: HashSet<PublicId> = self.inner.world.players.lock().unwrap().values().copied().collect();
        s.into_iter().collect()
    }
    pub fn world_allowed(&self, id: PublicId) -> bool { self.inner.world_ok_for(id) }
    /// Keep a friend out of my world (or let them in again). Takes effect at once.
    pub fn set_world_allowed(&self, id: PublicId, ok: bool) {
        {
            let mut st = self.inner.st();
            let mut d: HashSet<PublicId> = st.ext7.get(DENIED).unwrap_or_default();
            if ok { d.remove(&id); } else { d.insert(id); }
            st.ext7.set(DENIED, &d);
        }
        self.inner.save();
        let i = self.inner.clone();
        self.inner.rt.spawn(async move { i.tell_world(id).await });
    }

    /// A connection into my own world, for my own game.
    pub async fn open_my_world(&self) -> Result<DuplexStream, NodeError> {
        let port = self.inner.world.port.lock().unwrap().ok_or_else(|| NodeError::other("your world isn't running"))?;
        let (mine, theirs) = tokio::io::duplex(256 * 1024);
        let name = self.my_world_name();
        self.inner.rt.spawn(async move {
            let (r, mut w) = tokio::io::split(theirs);
            serve_player(port, &name, r, &mut w).await;
        });
        Ok(mine)
    }

    /// Open a stream into a friend's world. Returns the stream, my name there and the world's version.
    pub async fn join_world(&self, id: PublicId) -> Result<(DuplexStream, String, String), NodeError> {
        let i = &self.inner;
        let (_, tag) = i.dial_info(id).ok_or(NodeError::NoSuchContact)?;
        let mut targets = i.dial_targets(id);
        // The device that hosts first (only ever one of their known addresses).
        if let Some((o, _)) = i.world.open.lock().unwrap().get(&id) { if let Some(p) = targets.iter().position(|t| t == o) { targets.swap(0, p); } }
        let mut why = None;
        for onion in targets {
            let Ok(Ok(io)) = timeout(DIAL_TIMEOUT, i.transport.connect(&onion)).await else { continue };
            let (conn, mut rd) = i.new_conn(io);
            let nonce = crate::node::rand_id();
            if !i.send_wire(&conn, &Wire::WorldHi { tag, nonce }).await { continue; }
            match timeout(Duration::from_secs(30), read_wire(&mut rd)).await {
                Ok(Ok(Some(Wire::WorldOk { nonce: theirs, name, version }))) if good_version(&version) => {
                    let Some((tx_key, rx_key)) = i.world_keys(id, &nonce, &theirs) else { continue };
                    let (mine, far) = tokio::io::duplex(256 * 1024);
                    let (from_game, mut to_game) = tokio::io::split(far);
                    let me = i.clone();
                    i.rt.spawn(async move {
                        let mut sd = me.shutdown.subscribe();
                        let up = me.seal_out(&conn, &tx_key, from_game);
                        let down = async {
                            let mut seq = 0u64;
                            while let Ok(Some(Wire::WorldData { data })) = read_wire(&mut rd).await {
                                let Ok(plain) = open_media(&rx_key, Track::Audio, seq, &data) else { break };
                                seq += 1;
                                if to_game.write_all(&plain).await.is_err() || to_game.flush().await.is_err() { break; }
                            }
                        };
                        tokio::select! { _ = up => {}, _ = down => {}, _ = sd.wait_for(|v| *v) => {} }
                        let _ = to_game.shutdown().await;
                        let _ = conn.w.lock().await.shutdown().await;
                    });
                    return Ok((mine, minecraft_name(&name), version));
                }
                Ok(Ok(Some(Wire::Refused { .. }))) => why = Some("their world isn't open to you right now"),
                _ => {}
            }
        }
        Err(NodeError::other(why.unwrap_or("couldn't reach their world: they have to be online with the world switched on, in this version of Anarchia or newer")))
    }
}

impl Inner {
    fn connected_friends(&self) -> Vec<PublicId> {
        let ids: Vec<PublicId> = self.st().contacts.values().filter(|c| c.accepted() && !c.blocked).map(|c| c.id).collect();
        ids.into_iter().filter(|id| self.conn_for(*id).is_some()).collect()
    }
    fn world_ok_for(&self, id: PublicId) -> bool {
        let st = self.st();
        st.contacts.get(&id).map_or(false, |c| c.accepted() && !c.blocked) && !st.ext7.get::<HashSet<PublicId>>(DENIED).map_or(false, |d| d.contains(&id))
    }
    /// The Minecraft name that belongs to `id` in my world. Fixed the first time they play: offline
    /// servers keep inventories by name, so nobody can take another player's by renaming themselves.
    fn world_name(&self, id: PublicId) -> String {
        let name = {
            let mut st = self.st();
            let mut names: HashMap<PublicId, String> = st.ext7.get(NAMES).unwrap_or_default();
            if let Some(n) = names.get(&id) { return n.clone(); }
            // Their own name, not the nickname I gave them (that one is private).
            let own = if id == self.identity.public() { st.profile.username.clone() } else { st.contacts.get(&id).map(|c| c.profile.username.clone()).unwrap_or_default() };
            let n = free_name(&minecraft_name(&own), &names);
            names.insert(id, n.clone());
            st.ext7.set(NAMES, &names);
            n
        };
        self.save();
        name
    }
    /// (my sending key, my receiving key) for one world stream: from the session, and both sides' nonces.
    fn world_keys(&self, id: PublicId, joiner: &[u8; 16], host: &[u8; 16]) -> Option<([u8; 32], [u8; 32])> {
        let h = blake3::hash(&[&b"anarchia-world"[..], joiner, host].concat());
        let cid: [u8; 16] = h.as_bytes()[..16].try_into().unwrap();
        let st = self.st();
        let s = &st.contacts.get(&id)?.session;
        Some((s.call_key(&cid, s.is_initiator()), s.call_key(&cid, !s.is_initiator())))
    }
    /// Tell a connected friend whether my world is open to them.
    pub(crate) async fn tell_world(self: &Arc<Self>, id: PublicId) {
        let on = self.world.port.lock().unwrap().is_some() && self.world_ok_for(id);
        self.send_ephemeral(id, Payload::World(on.then(|| (self.own_onion(), self.world.version.lock().unwrap().clone())))).await;
    }
    /// A new stream: only worth a word if there's a world.
    pub(crate) async fn greet_world(self: &Arc<Self>, id: PublicId) {
        if self.world.port.lock().unwrap().is_some() { self.tell_world(id).await; }
    }
    pub(crate) fn on_friend_world(&self, id: PublicId, at: Option<(String, String)>) {
        let mut m = self.world.open.lock().unwrap();
        match at { Some((o, v)) if o.len() <= 80 && good_version(&v) => { m.insert(id, (o, v)); } _ => { m.remove(&id); } }
        drop(m);
        self.emit(Event::Activity(id));
    }

    /// A friend wants into my world: check them, answer, and hand their bytes to a player task.
    pub(crate) async fn on_world_hi(self: &Arc<Self>, tag: [u8; 16], theirs: [u8; 16], conn: &Arc<Conn>, kind: &mut Kind) -> bool {
        let Some(id) = self.friend_by_tag(&tag) else { return false };
        let port = *self.world.port.lock().unwrap();
        let room = { let p = self.world.players.lock().unwrap(); p.len() < MAX_STREAMS && p.values().filter(|x| **x == id).count() < MAX_PER_FRIEND };
        let (Some(port), true, true) = (port, self.world_ok_for(id), room) else {
            let _ = self.send_wire(conn, &Wire::Refused { reason: "no world".into() }).await;
            return false;
        };
        let name = self.world_name(id);
        let version = self.world.version.lock().unwrap().clone();
        let nonce = crate::node::rand_id();
        let Some((tx_key, rx_key)) = self.world_keys(id, &theirs, &nonce) else { return false };
        if !self.send_wire(conn, &Wire::WorldOk { nonce, name: name.clone(), version }).await { return false; }
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
        *kind = Kind::World { key: rx_key, seq: 0, tx };
        self.world.players.lock().unwrap().insert(conn.id, id);
        let (me, conn) = (self.clone(), conn.clone());
        tokio::spawn(async move {
            let (far, near) = tokio::io::duplex(256 * 1024);
            let (near_r, mut near_w) = tokio::io::split(near);
            let (far_r, mut far_w) = tokio::io::split(far);
            let feed = async { while let Some(d) = rx.recv().await { if near_w.write_all(&d).await.is_err() { break; } } let _ = near_w.shutdown().await; };
            // Blocked, unfriended, kept out, or the world closed: they're out within seconds.
            let guard = async { loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if *me.world.port.lock().unwrap() != Some(port) || !me.world_ok_for(id) || me.stopping() { break; }
            } };
            tokio::select! {
                // Ends through `seal_out`, so the server's last words (a kick message) still arrive.
                _ = async {
                    tokio::join!(feed, async { serve_player(port, &name, far_r, &mut far_w).await; let _ = far_w.shutdown().await; });
                    std::future::pending::<()>().await
                } => {}
                _ = me.seal_out(&conn, &tx_key, near_r) => {}
                _ = guard => {}
            }
            me.world.players.lock().unwrap().remove(&conn.id);
            let _ = conn.w.lock().await.shutdown().await;
        });
        true
    }

    /// Everything read from `r`, sealed, onto the stream (until either ends).
    async fn seal_out<R: AsyncRead + Unpin>(&self, conn: &Conn, key: &[u8; 32], mut r: R) {
        let (mut seq, mut buf) = (0u64, vec![0u8; CHUNK]);
        loop {
            let n = match r.read(&mut buf).await { Ok(0) | Err(_) => break, Ok(n) => n };
            let Ok(data) = seal_media(key, Track::Audio, seq, &buf[..n]) else { break };
            seq += 1;
            if !self.send_wire(conn, &Wire::WorldData { data }).await { break; }
        }
    }
}

/// One player's connection to the local server, with their login name set to `name`.
async fn serve_player<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(port: u16, name: &str, mut r: R, w: &mut W) {
    let Ok(Ok(Some(hello))) = timeout(Duration::from_secs(60), login_as(&mut r, name)).await else { return };
    let Ok(sock) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
    let _ = sock.set_nodelay(true);
    let (mut sr, mut sw) = sock.into_split();
    if sw.write_all(&hello).await.is_err() { return; }
    tokio::select! {
        _ = async { let _ = tokio::io::copy(&mut r, &mut sw).await; let _ = sw.shutdown().await; } => {}
        _ = tokio::io::copy(&mut sr, w) => {}
    }
    let _ = w.shutdown().await;
}

/// The start of a Minecraft connection: a handshake, then (for a login) the login packet with the
/// player's name. Returns the bytes to send the server, with the name replaced. None = not allowed.
async fn login_as<R: AsyncRead + Unpin>(r: &mut R, name: &str) -> std::io::Result<Option<Vec<u8>>> {
    let Some(hs) = packet(r).await? else { return Ok(None) };
    let next = (|| {
        let mut p = &hs[..];
        if varint(&mut p)? != 0 { return None; } // packet id
        varint(&mut p)?; // protocol version
        let n = varint(&mut p)? as usize; // address they typed
        p = p.get(n..)?.get(2..)?; // and the port
        let next = varint(&mut p)?;
        p.is_empty().then_some(next)
    })();
    let mut out = framed(&hs);
    match next {
        Some(1) => Ok(Some(out)), // server list ping
        Some(2) => {
            let Some(login) = packet(r).await? else { return Ok(None) };
            let rest = (|| { let mut p = &login[..]; if varint(&mut p)? != 0 { return None; } let n = varint(&mut p)? as usize; p.get(n..) })();
            let Some(rest) = rest else { return Ok(None) };
            let mut l = vec![0u8];
            put_varint(&mut l, name.len() as u32);
            l.extend_from_slice(name.as_bytes());
            l.extend_from_slice(rest);
            out.extend(framed(&l));
            Ok(Some(out))
        }
        _ => Ok(None), // transfers and anything else
    }
}
/// One length-prefixed packet (the two we look at are small).
async fn packet<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let (mut n, mut shift) = (0usize, 0);
    loop {
        let b = r.read_u8().await?;
        n |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 { break; }
        shift += 7;
        if shift > 14 { return Ok(None); }
    }
    if n == 0 || n > 2048 { return Ok(None); }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).await?;
    Ok(Some(b))
}
fn varint(p: &mut &[u8]) -> Option<u32> {
    let mut v = 0u32;
    for i in 0..5 {
        let (b, rest) = p.split_first()?;
        *p = rest;
        v |= ((b & 0x7f) as u32) << (7 * i);
        if b & 0x80 == 0 { return Some(v); }
    }
    None
}
fn put_varint(o: &mut Vec<u8>, mut v: u32) { while v >= 0x80 { o.push(v as u8 | 0x80); v >>= 7; } o.push(v as u8); }
fn framed(b: &[u8]) -> Vec<u8> { let mut o = vec![]; put_varint(&mut o, b.len() as u32); o.extend_from_slice(b); o }

#[cfg(test)]
mod tests {
    use super::*;
    fn hello(next: u32, name: &str) -> Vec<u8> {
        let mut h = vec![0u8];
        put_varint(&mut h, 776); put_varint(&mut h, 9); h.extend(b"localhost"); h.extend([0x63, 0xdd]); put_varint(&mut h, next);
        let mut l = vec![0u8];
        put_varint(&mut l, name.len() as u32); l.extend(name.as_bytes()); l.extend([7u8; 16]);
        [framed(&h), framed(&l)].concat()
    }
    #[tokio::test]
    async fn the_login_name_is_replaced_whatever_the_game_says() {
        let game = hello(2, "Notch");
        assert_eq!(login_as(&mut &game[..], "Friendo").await.unwrap().unwrap(), hello(2, "Friendo"));
        assert!(login_as(&mut &hello(3, "Notch")[..], "Friendo").await.unwrap().is_none()); // transfer
        assert!(login_as(&mut &b"\xfe\x01\xfa"[..], "Friendo").await.map_or(true, |o| o.is_none()));
        assert!(login_as(&mut &[5u8, 0, 0xff, 0xff, 0xff, 0xff][..], "Friendo").await.unwrap().is_none());
    }
    #[test]
    fn names_fit_minecraft_and_stay_unique() {
        assert_eq!(minecraft_name("Tomoko ✨ Moko!!"), "TomokoMoko");
        assert_eq!(minecraft_name("✨"), "___");
        let mut t = HashMap::new();
        for (i, want) in ["Ray", "Ray2", "ray3"].iter().enumerate() { t.insert(PublicId([i as u8; 32]), want.to_string()); }
        assert_eq!(free_name("ray", &t), "ray4");
        t.insert(PublicId([9; 32]), "ABCDEFGHIJKLMNOP".into());
        assert_eq!(free_name("ABCDEFGHIJKLMNOP", &t), "ABCDEFGHIJKLMNO2");
    }
}
