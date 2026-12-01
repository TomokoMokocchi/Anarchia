//! In-process network for tests and demos: same `Transport` trait as Tor, no sockets.
use crate::transport::{BoxIo, Transport, TransportError};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Default)]
pub struct MemNet { hosts: Mutex<HashMap<String, mpsc::Sender<BoxIo>>>, away: Mutex<HashMap<String, mpsc::Sender<BoxIo>>> }

pub struct MemTransport { net: Arc<MemNet>, onion: String }

impl MemNet {
    pub fn new() -> Arc<MemNet> { Arc::new(MemNet::default()) }
    /// Bring a host online. Returns its transport and its inbound stream channel.
    pub fn host(self: &Arc<Self>, onion: &str) -> (Arc<MemTransport>, mpsc::Receiver<BoxIo>) {
        let (tx, rx) = mpsc::channel(16);
        self.hosts.lock().unwrap().insert(onion.to_string(), tx);
        (Arc::new(MemTransport { net: self.clone(), onion: onion.into() }), rx)
    }
    /// Simulate a host going offline: connects to it now fail.
    pub fn take_offline(&self, onion: &str) { if let Some(tx) = self.hosts.lock().unwrap().remove(onion) { self.away.lock().unwrap().insert(onion.into(), tx); } }
    /// Bring a host that went offline back (same node).
    pub fn bring_back(&self, onion: &str) { if let Some(tx) = self.away.lock().unwrap().remove(onion) { self.hosts.lock().unwrap().insert(onion.into(), tx); } }
}

#[async_trait]
impl Transport for MemTransport {
    fn onion(&self) -> String { self.onion.clone() }
    async fn connect(&self, onion: &str) -> Result<BoxIo, TransportError> {
        let tx = self.net.hosts.lock().unwrap().get(onion).cloned().ok_or_else(|| TransportError::Connect("host offline".into()))?;
        let (a, b) = tokio::io::duplex(1 << 20);
        tx.send(Box::new(b)).await.map_err(|_| TransportError::Connect("host gone".into()))?;
        Ok(Box::new(a))
    }
}
