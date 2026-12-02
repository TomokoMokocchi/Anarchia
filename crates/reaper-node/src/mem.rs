//! In-process network for tests and demos: same `Transport` trait as Tor, no sockets.
use crate::transport::{BoxIo, Transport, TransportError};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

type Reg = (u64, mpsc::Sender<BoxIo>);

/// Like Tor: several hosts may publish the same address (an account's main address on each of its
/// devices); the newest one that's still running answers.
#[derive(Default)]
pub struct MemNet { hosts: Mutex<HashMap<String, Vec<Reg>>>, away: Mutex<HashMap<String, Vec<Reg>>>, next: std::sync::atomic::AtomicU64 }

pub struct MemTransport { net: Arc<MemNet>, onion: String, id: u64, tx: mpsc::Sender<BoxIo>, dev: Mutex<Option<String>> }

impl MemNet {
    pub fn new() -> Arc<MemNet> { Arc::new(MemNet::default()) }
    /// Bring a host online. Returns its transport and its inbound stream channel.
    pub fn host(self: &Arc<Self>, onion: &str) -> (Arc<MemTransport>, mpsc::Receiver<BoxIo>) {
        let (tx, rx) = mpsc::channel(16);
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.hosts.lock().unwrap().entry(onion.to_string()).or_default().push((id, tx.clone()));
        (Arc::new(MemTransport { net: self.clone(), onion: onion.into(), id, tx, dev: Mutex::new(None) }), rx)
    }
    /// Simulate a host going offline: connects to it now fail.
    pub fn take_offline(&self, onion: &str) { if let Some(v) = self.hosts.lock().unwrap().remove(onion) { self.away.lock().unwrap().insert(onion.into(), v); } }
    /// Bring a host that went offline back (same node).
    pub fn bring_back(&self, onion: &str) { if let Some(v) = self.away.lock().unwrap().remove(onion) { self.hosts.lock().unwrap().entry(onion.into()).or_default().extend(v); } }
    /// Take one particular host's registrations away (that device switched off), keeping others' of the same address.
    pub fn take_host_offline(&self, t: &MemTransport) {
        let mut h = self.hosts.lock().unwrap();
        for v in h.values_mut() { v.retain(|(id, _)| *id != t.id); }
    }
}

#[async_trait]
impl Transport for MemTransport {
    fn onion(&self) -> String { self.onion.clone() }
    async fn connect(&self, onion: &str) -> Result<BoxIo, TransportError> {
        let tx = self.net.hosts.lock().unwrap().get(onion).and_then(|v| v.iter().rev().find(|(_, t)| !t.is_closed()).map(|(_, t)| t.clone()))
            .ok_or_else(|| TransportError::Connect("host offline".into()))?;
        let (a, b) = tokio::io::duplex(1 << 20);
        tx.send(Box::new(b)).await.map_err(|_| TransportError::Connect("host gone".into()))?;
        Ok(Box::new(a))
    }
    fn device_onion(&self) -> Option<String> { self.dev.lock().unwrap().clone() }
    async fn enable_device_onion(&self) -> Option<String> {
        if let Some(d) = self.device_onion() { return Some(d); }
        let name = format!("dev{}-{}", self.id, self.onion);
        self.net.hosts.lock().unwrap().entry(name.clone()).or_default().push((self.id, self.tx.clone()));
        *self.dev.lock().unwrap() = Some(name.clone());
        Some(name)
    }
}
