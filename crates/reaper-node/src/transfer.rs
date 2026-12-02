//! Moving the account to a new device (QR code or long string), done so a leaked string isn't enough
//! to steal the account:
//!  1. OLD device: the user re-enters their passphrase, then gets a single-use string/QR that
//!     expires after 5 minutes. It holds the old device's Tor address and a one-time X25519 key.
//!  2. NEW device: uses the string, connects over Tor, both sides derive a key from a fresh X25519
//!     exchange. The NEW device shows a 6-digit code.
//!  3. OLD device: the user must TYPE that code. A wrong code (or anyone else connecting first)
//!     burns the string. Only then is the account sent, encrypted with the derived key.
//!  4. NEW device confirms receipt; the OLD device then wipes its data file (one account = one
//!     device, otherwise the message ratchets would fork). Friends learn the new Tor address
//!     automatically the first time the new device comes online.
//! Cloud sign-ins are never transferred: link the cloud account again on the new device.
use crate::node::{now, Conn, Event, Inner, Node, NodeConfig, NodeError, DIAL_TIMEOUT};
use crate::state::{State, Vault};
use crate::transport::{read_wire, write_wire, BoxIo, Transport};
use reaper_core::protocol::Wire;
use reaper_core::sync::{open_bytes, seal_bytes, SyncKeys, SyncOffer};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

pub const TRANSFER_TTL_SECS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub enum TransferStage {
    /// String/QR is showing; waiting for the new device to connect.
    Waiting,
    /// New device connected: type the code it shows.
    EnterCode,
    Sending,
    /// Sent and confirmed. This device's data has been wiped.
    Done,
    Failed(String),
}

pub(crate) struct Outgoing {
    offer: SyncOffer,
    secret: [u8; 32],
    stage: TransferStage,
    keys: Option<SyncKeys>,
    conn: Option<Arc<Conn>>,
    /// Linking another device (this one keeps running) rather than moving the account: its number.
    link: Option<u32>,
}

/// The account, as received by the new device. Opaque; pass it to `Node::open_from_transfer`.
pub struct TransferBundle(State);
impl TransferBundle {
    pub(crate) fn from_state(st: State) -> Self { TransferBundle(st) }
    pub fn username(&self) -> String { self.0.profile.username.clone() }
    /// This device is being linked to the account (the other device keeps running), not moved.
    pub fn is_linked_device(&self) -> bool { crate::devices::is_linked(&self.0) }
    pub fn friend_count(&self) -> usize { self.0.contacts.len() }
}

impl Node {
    /// Old device: begin moving this account. Requires the passphrase again.
    pub fn start_transfer(&self, passphrase: &str) -> Result<String, NodeError> {
        if !self.check_passphrase(passphrase) { return Err(NodeError::other("wrong passphrase")); }
        let onion = self.onion();
        if onion.is_empty() { return Err(NodeError::NotReady); }
        let (offer, secret) = SyncOffer::create(&onion, now(), TRANSFER_TTL_SECS);
        let s = offer.encode();
        *self.inner.transfer.lock().unwrap() = Some(Outgoing { offer, secret, stage: TransferStage::Waiting, keys: None, conn: None, link: None });
        self.inner.emit(Event::Transfer);
        Ok(s)
    }
    /// Link another device to this account: same string/QR and code as moving it, but this device
    /// keeps working and both stay in step. Requires the passphrase again.
    pub fn start_link(&self, passphrase: &str) -> Result<String, NodeError> {
        if self.inner.my_devices().devs.len() >= crate::devices::MAX_DEVICES { return Err(NodeError::other(format!("an account can have up to {} devices", crate::devices::MAX_DEVICES))); }
        let s = self.start_transfer(passphrase)?;
        let n = crate::devices::new_device_number(&self.inner);
        if let Some(o) = self.inner.transfer.lock().unwrap().as_mut() { o.link = Some(n); }
        Ok(s)
    }
    pub fn transfer_stage(&self) -> Option<TransferStage> {
        let mut g = self.inner.transfer.lock().unwrap();
        if let Some(o) = g.as_mut() {
            if o.stage == TransferStage::Waiting && now() > o.offer.expires_at { o.stage = TransferStage::Failed("expired; start again".into()); }
        }
        g.as_ref().map(|o| o.stage.clone())
    }
    /// The transfer in progress links another device (this one keeps the account).
    pub fn transfer_is_link(&self) -> bool { self.inner.transfer.lock().unwrap().as_ref().map_or(false, |o| o.link.is_some()) }
    pub fn cancel_transfer(&self) { *self.inner.transfer.lock().unwrap() = None; self.inner.emit(Event::Transfer); }

    /// Old device: the user typed the code shown on the new device. Wrong code = string burned.
    pub async fn confirm_transfer(&self, code: &str) -> Result<(), NodeError> {
        let i = &self.inner;
        let (key, conn, ok) = {
            let mut g = i.transfer.lock().unwrap();
            let o = g.as_mut().ok_or(NodeError::other("no transfer in progress"))?;
            if o.stage != TransferStage::EnterCode { return Err(NodeError::other("not waiting for a code")); }
            let (Some(k), Some(c)) = (o.keys.as_ref(), o.conn.clone()) else { return Err(NodeError::other("no device connected")) };
            let typed: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
            // Constant-time compare of the 6 digits.
            let ok = typed.len() == k.confirm_code.len() && typed.bytes().zip(k.confirm_code.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
            let key = k.key;
            if ok { o.stage = TransferStage::Sending; } else {
                o.stage = TransferStage::Failed("the code didn't match. For safety this string can't be used again; start over.".into());
                o.keys = None; o.conn = None;
            }
            (key, c, ok)
        };
        if !ok {
            let _ = i.send_wire(&conn, &Wire::Refused { reason: "wrong code".into() }).await;
            { let mut w = conn.w.lock().await; let _ = tokio::io::AsyncWriteExt::shutdown(&mut *w).await; }
            i.emit(Event::Transfer);
            return Err(NodeError::other("code didn't match"));
        }
        i.emit(Event::Transfer);
        let link = i.transfer.lock().unwrap().as_ref().and_then(|o| o.link);
        // Linking: my own address first (the new device will host the main one too, so my devices
        // must reach each other on their own addresses).
        if link.is_some() { let _ = i.transport.enable_device_onion().await; }
        let raw = {
            let mut st = i.st().clone();
            if let Some(n) = link { crate::devices::prepare_link(i, &mut st, n); }
            st.cloud = None;               // sign-ins never move
            // Moved: old friend strings point at this device's address, which doesn't come along.
            // Linked: the main address is shared, so they keep working on either device.
            if link.is_none() { st.pending_invites.clear(); st.ext.invites.clear(); }
            st.outbox_ep = None;
            for c in st.contacts.values_mut() { c.backup = false; c.my_backup = None; c.backup_digest = None; c.backup_error = None; }
            { let mut b = postcard::to_allocvec(&st).map_err(|e| NodeError::other(e.to_string()))?; b.extend(crate::state::encode_ext(&st).map_err(|e| NodeError::other(e.to_string()))?); b }
        };
        let chunks = seal_bytes(&key, &raw)?;
        let total = chunks.len() as u32;
        for (index, data) in chunks.into_iter().enumerate() {
            if !i.send_wire(&conn, &Wire::SyncData { index: index as u32, total, data }).await {
                i.fail_transfer("the new device disconnected");
                return Err(NodeError::other("the new device disconnected"));
            }
        }
        Ok(())
    }
}

impl Inner {
    fn fail_transfer(&self, why: &str) {
        if let Some(o) = self.transfer.lock().unwrap().as_mut() {
            if !matches!(o.stage, TransferStage::Done | TransferStage::Failed(_)) { o.stage = TransferStage::Failed(why.into()); o.conn = None; o.keys = None; }
        }
        self.emit(Event::Transfer);
    }
    pub(crate) fn on_sync_hello(&self, nonce: [u8; 16], new_pub: [u8; 32], conn: Arc<Conn>) -> bool {
        let mut g = self.transfer.lock().unwrap();
        let Some(o) = g.as_mut() else { return false };
        if o.stage != TransferStage::Waiting || o.offer.nonce != nonce || now() > o.offer.expires_at { return false; }
        o.keys = Some(o.offer.old_device_keys(&o.secret, &new_pub));
        o.conn = Some(conn);
        o.stage = TransferStage::EnterCode; // the string is used up from here on
        drop(g);
        self.emit(Event::Transfer);
        true
    }
    pub(crate) fn on_sync_done(self: &Arc<Self>) {
        {
            let mut g = self.transfer.lock().unwrap();
            let Some(o) = g.as_mut() else { return };
            if o.stage != TransferStage::Sending { return; }
            o.stage = TransferStage::Done;
            if o.link.is_some() {
                // Linked, not moved: this device keeps the account too.
                drop(g);
                self.save();
                self.emit(Event::Transfer);
                return;
            }
        }
        // The account lives on the new device now: wipe it here so the two can't fork.
        if let Err(e) = self.vault.lock().unwrap().destroy() { tracing::error!("wiping old data file failed: {e}"); }
        let _ = self.shutdown.send(true);
        self.emit(Event::Transfer);
    }
    pub(crate) fn transfer_stream_closed(&self) {
        let open = self.transfer.lock().unwrap().as_ref().map_or(false, |o| matches!(o.stage, TransferStage::EnterCode | TransferStage::Sending));
        if open { self.fail_transfer("the new device disconnected"); }
    }
}

/// New device: connect to the old device and receive the account. `code` is filled in with the
/// 6-digit code to show the user (they type it on the old device). Waits up to 10 minutes.
pub async fn receive_transfer(transport: Arc<dyn Transport>, sync_string: &str, code: Arc<Mutex<Option<String>>>) -> Result<TransferBundle, NodeError> {
    let offer = SyncOffer::decode(sync_string, now()).map_err(|e| match e {
        reaper_core::Error::Expired => NodeError::other("that string has expired (they last 5 minutes): start again on your other device"),
        e => NodeError::other(e.to_string().replace("bad friend string: ", "that string isn't right: ").replace("friend string", "string")),
    })?;
    let (my_pub, keys) = offer.new_device_keys();
    let mut io: BoxIo = timeout(DIAL_TIMEOUT, transport.connect(&offer.onion)).await.map_err(|_| NodeError::other("timed out reaching the old device"))??;
    write_wire(&mut io, &Wire::SyncHello { nonce: offer.nonce, new_pub: my_pub }).await?;
    *code.lock().unwrap() = Some(keys.confirm_code.clone());
    let mut chunks: Vec<Vec<u8>> = vec![];
    loop {
        match timeout(Duration::from_secs(600), read_wire(&mut io)).await {
            Ok(Ok(Some(Wire::SyncData { index, total, data }))) => {
                if index as usize != chunks.len() || total == 0 || total > 4096 { return Err(NodeError::other("bad transfer data")); }
                chunks.push(data);
                if chunks.len() == total as usize { break; }
            }
            Ok(Ok(Some(Wire::Refused { reason }))) => return Err(NodeError::Refused(reason)),
            Ok(Ok(None)) | Ok(Ok(Some(_))) | Ok(Err(_)) => return Err(NodeError::other("the old device closed the connection (wrong code or expired string?)")),
            Err(_) => return Err(NodeError::other("timed out waiting for the old device")),
        }
    }
    let raw = open_bytes(&keys.key, &chunks)?;
    let (mut st, rest): (State, &[u8]) = postcard::take_from_bytes(&raw).map_err(|_| NodeError::other("the account data couldn't be read (different app versions?)"))?;
    crate::state::decode_ext(&mut st, rest);
    let _ = write_wire(&mut io, &Wire::SyncDone).await;
    Ok(TransferBundle(st))
}

impl Node {
    /// New device: create the data file from a received account, encrypted with a NEW passphrase.
    pub fn open_from_transfer(dir: &Path, passphrase: &str, bundle: TransferBundle, transport: Arc<dyn Transport>, incoming: mpsc::Receiver<BoxIo>, cfg: NodeConfig)
        -> Result<(Node, mpsc::UnboundedReceiver<Event>), NodeError> {
        if passphrase.chars().count() < 8 { return Err(NodeError::other("use a passphrase of at least 8 characters")); }
        let (vault, existing) = Vault::open(dir, passphrase)?;
        if existing.is_some() || crate::state::vault_exists(dir) { return Err(NodeError::other("there's already a profile on this device")); }
        let mut st = bundle.0;
        st.settings = st.settings.portable(dir.to_path_buf());
        // Moved: `my_onion` still holds the OLD address, so the first start announces the new one.
        // Linked: this is an extra device; it fills in its own address in the device list instead.
        if crate::devices::is_linked(&st) { st.my_onion = String::new(); crate::devices::install_main_key(dir, &mut st); }
        vault.save(&st)?;
        Ok(Node::start(dir, vault, st, transport, incoming, cfg))
    }
}
