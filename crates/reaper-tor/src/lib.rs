//! Tor transport for Anarchia, built on arti (pure-Rust Tor).
//!
//!  * [`TorTransport::start`] bootstraps a `TorClient` (state/cache under the data
//!    dir) and launches ONE onion service. Its keys live in arti's keystore, so the
//!    `.onion` address is stable across restarts; friend strings carry it.
//!  * Inbound streams to [`REAPER_PORT`] are handed to the engine on a channel.
//!  * `connect()` opens a stream to a friend's onion address.
//!  * [`TorHttpFetcher`] does HTTP(S) GETs *through Tor* for link previews.
mod http;
pub use http::{LateFetcher, TorHttp, TorHttpFetcher};

use arti_client::config::{BoolOrAuto, TorClientConfigBuilder};
use arti_client::{StreamPrefs, TorClient};
use async_trait::async_trait;
use futures::StreamExt;
use reaper_node::transport::{BoxIo, Transport, TransportError};
use safelog::DisplayRedacted;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;
use tor_cell::relaycell::msg::{Connected, End, EndReason};
use tor_hsservice::config::OnionServiceConfigBuilder;
use tor_hsservice::{handle_rend_requests, HsNickname, RunningOnionService, StreamRequest};
use tor_proto::stream::IncomingStreamRequest;

pub type Client = TorClient<tor_rtcompat::PreferredRuntime>;

/// Virtual port the onion service listens on.
pub const REAPER_PORT: u16 = 4242;
const NICKNAME: &str = "reaper";

#[derive(Debug, thiserror::Error)]
pub enum TorError {
    #[error("tor: {0}")]
    Arti(#[from] arti_client::Error),
    #[error("onion service: {0}")]
    Service(String),
}

pub struct TorTransport {
    client: Arc<Client>,
    // Dropping the RunningOnionService shuts the service down, so keep it alive.
    _service: Arc<RunningOnionService>,
    onion: String,
}

impl TorTransport {
    /// Bootstrap Tor and bring the onion service up. First run downloads the
    /// directory (tens of seconds); later runs reuse the cache in `data_dir/tor`.
    /// Returns the transport plus the stream of inbound connections.
    pub async fn start(data_dir: &Path) -> Result<(Arc<Self>, mpsc::Receiver<BoxIo>), TorError> {
        let state = data_dir.join("tor").join("state");
        let cache = data_dir.join("tor").join("cache");
        for d in [data_dir.join("tor"), state.clone(), cache.clone()] { private_dir(&d)?; }
        let cfg = TorClientConfigBuilder::from_directories(state, cache).build().map_err(|e| TorError::Service(e.to_string()))?;
        let client = TorClient::create_bootstrapped(cfg).await?; // already an Arc

        let nickname: HsNickname = NICKNAME.parse().map_err(|e| TorError::Service(format!("{e}")))?;
        let svc_cfg = OnionServiceConfigBuilder::default().nickname(nickname).build().map_err(|e| TorError::Service(e.to_string()))?;
        let (service, rend) = client
            .launch_onion_service(svc_cfg)?
            .ok_or_else(|| TorError::Service("onion service disabled in config".into()))?;

        let onion = wait_for_address(&service).await?;
        let (tx, rx) = mpsc::channel::<BoxIo>(64);
        tokio::spawn(accept_loop(rend, tx));
        Ok((Arc::new(Self { client, _service: service, onion }), rx))
    }

    /// The bootstrapped client, for sharing with [`TorHttpFetcher`].
    pub fn client(&self) -> Arc<Client> { self.client.clone() }
}

#[async_trait]
impl Transport for TorTransport {
    fn onion(&self) -> String { self.onion.clone() }

    async fn connect(&self, onion: &str) -> Result<BoxIo, TransportError> {
        let host = onion.trim().trim_end_matches('.').to_ascii_lowercase();
        if !host.ends_with(".onion") { return Err(TransportError::Connect("not an onion address".into())); }
        let mut prefs = StreamPrefs::new();
        prefs.connect_to_onion_services(BoolOrAuto::Explicit(true));
        let stream = self.client.connect_with_prefs((host.as_str(), REAPER_PORT), &prefs).await
            .map_err(|e| TransportError::Connect(e.to_string()))?;
        Ok(Box::new(stream))
    }
}

/// arti refuses to use key/state folders that other users can read (fs-mistrust), so make them 0700.
fn private_dir(d: &Path) -> Result<(), TorError> {
    std::fs::create_dir_all(d).map_err(|e| TorError::Service(format!("{}: {e}", d.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).map_err(|e| TorError::Service(format!("{}: {e}", d.display())))?;
    }
    Ok(())
}

/// The address comes from the keystore entry created at launch; it can take a moment on a first run.
async fn wait_for_address(svc: &Arc<RunningOnionService>) -> Result<String, TorError> {
    for _ in 0..100 {
        // arti redacts addresses in Display by default; we need the real one for friend strings.
        if let Some(id) = svc.onion_address() { return Ok(id.display_unredacted().to_string()); }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(TorError::Service("onion address never became available".into()))
}

async fn accept_loop(rend: impl futures::Stream<Item = tor_hsservice::RendRequest> + Send + 'static, tx: mpsc::Sender<BoxIo>) {
    let streams = handle_rend_requests(rend);
    futures::pin_mut!(streams);
    while let Some(req) = streams.next().await {
        let tx = tx.clone();
        tokio::spawn(async move { handle_stream_request(req, tx).await });
    }
    tracing::warn!("onion service stream ended");
}

async fn handle_stream_request(req: StreamRequest, tx: mpsc::Sender<BoxIo>) {
    // Only accept BEGIN to our port; reject everything else with DONE, which is
    // what other onion service implementations do (stays indistinguishable).
    let ok = matches!(req.request(), IncomingStreamRequest::Begin(b) if b.port() == REAPER_PORT);
    if !ok {
        let _ = req.reject(End::new_with_reason(EndReason::DONE)).await;
        return;
    }
    match req.accept(Connected::new_empty()).await {
        Ok(stream) => { let _ = tx.send(Box::new(stream)).await; }
        Err(e) => tracing::debug!("accept failed: {e}"),
    }
}
