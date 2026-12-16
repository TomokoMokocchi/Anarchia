//! The seam between the engine and the network. `reaper-tor` implements this over
//! arti; tests use `mem::MemNet`, an in-process network.
use async_trait::async_trait;
use reaper_core::protocol::{encode_frame, Wire, MAX_FRAME};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type BoxIo = Box<dyn Io>;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("could not reach peer: {0}")]
    Connect(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Proto(#[from] reaper_core::Error),
}

#[async_trait]
pub trait Transport: Send + Sync + 'static {
    /// This node's own address (`xxxx.onion`), embedded in invites. Empty = not ready yet.
    fn onion(&self) -> String;
    /// Open a stream to a friend's address on the Anarchia port.
    async fn connect(&self, onion: &str) -> Result<BoxIo, TransportError>;
    /// The same, but never over a line that's already open to that address (it may be dead without
    /// anyone having noticed).
    async fn connect_fresh(&self, onion: &str) -> Result<BoxIo, TransportError> { self.connect(onion).await }
    /// Multi-device: this device's own address. `onion()` is the account's main address, which
    /// every device of the account hosts (whichever is online answers); this one is only this
    /// device's (my other devices sync with it, calls go to it). None = not started.
    fn device_onion(&self) -> Option<String> { None }
    /// Start this device's own address (the account now has more than one device).
    async fn enable_device_onion(&self) -> Option<String> { None }
}

pub async fn write_wire<W: AsyncWrite + Unpin + ?Sized>(w: &mut W, msg: &Wire) -> Result<(), TransportError> {
    w.write_all(&encode_frame(msg)?).await?;
    w.flush().await?;
    Ok(())
}

/// Read one frame. `Ok(None)` means the peer closed cleanly between frames.
pub async fn read_wire<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> Result<Option<Wire>, TransportError> {
    Ok(read_wire_ex(r).await?.map(|(w, _)| w))
}
/// `read_wire` plus the frame's trailer (see `reaper_core::protocol::decode_frame_ex`).
pub async fn read_wire_ex<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> Result<Option<(Wire, Vec<u8>)>, TransportError> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME { return Err(reaper_core::Error::Serde("frame too large".into()).into()); }
    let mut buf = vec![0u8; 4 + n];
    buf[..4].copy_from_slice(&len);
    r.read_exact(&mut buf[4..]).await?;
    Ok(reaper_core::protocol::decode_frame_ex(&buf)?.map(|(w, t, _)| (w, t)))
}

/// A transport that can be plugged in after the node starts. The app unlocks the encrypted data
/// file immediately (wrong passphrase fails fast, history is readable offline) while Tor
/// bootstraps in the background; until `set` is called `onion()` is empty and `connect` fails.
pub struct LateTransport { inner: RwLock<Option<Arc<dyn Transport>>> }
impl LateTransport {
    pub fn new() -> Arc<Self> { Arc::new(Self { inner: RwLock::new(None) }) }
    pub fn set(&self, t: Arc<dyn Transport>) { *self.inner.write().unwrap() = Some(t); }
    pub fn is_ready(&self) -> bool { self.inner.read().unwrap().is_some() }
}
#[async_trait]
impl Transport for LateTransport {
    fn onion(&self) -> String { self.inner.read().unwrap().as_ref().map(|t| t.onion()).unwrap_or_default() }
    async fn connect(&self, onion: &str) -> Result<BoxIo, TransportError> {
        let t = self.inner.read().unwrap().clone();
        match t { Some(t) => t.connect(onion).await, None => Err(TransportError::Connect("Tor is still starting".into())) }
    }
    async fn connect_fresh(&self, onion: &str) -> Result<BoxIo, TransportError> {
        let t = self.inner.read().unwrap().clone();
        match t { Some(t) => t.connect_fresh(onion).await, None => Err(TransportError::Connect("Tor is still starting".into())) }
    }
    fn device_onion(&self) -> Option<String> { self.inner.read().unwrap().as_ref().and_then(|t| t.device_onion()) }
    async fn enable_device_onion(&self) -> Option<String> {
        let t = self.inner.read().unwrap().clone();
        match t { Some(t) => t.enable_device_onion().await, None => None }
    }
}
