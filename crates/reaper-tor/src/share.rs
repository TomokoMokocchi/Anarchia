//! Share a program on this computer over Tor: one onion service per shared port, forwarded to
//! `127.0.0.1:<port>`. Each has an address of its own, so a link never gives away the account's
//! address, and nothing but that one port can be reached through it.
use crate::{wait_for_address, Client, TorError};
use futures::StreamExt;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tor_cell::relaycell::msg::{Connected, End, EndReason};
use tor_hsservice::config::OnionServiceConfigBuilder;
use tor_hsservice::{handle_rend_requests, HsNickname, RunningOnionService};
use tor_proto::stream::IncomingStreamRequest;

/// Connections one shared port takes at the same time.
const MOST: usize = 128;

/// A shared port. Dropping it ends the sharing, open connections included.
pub struct Share {
    pub onion: String,
    pub port: u16,
    open: Arc<AtomicUsize>,
    reachable: Arc<RunningOnionService>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Share {
    fn drop(&mut self) { self.task.abort(); }
}

/// Counts one connection while it lives.
struct Count(Arc<AtomicUsize>);
impl Drop for Count { fn drop(&mut self) { self.0.fetch_sub(1, Relaxed); } }

impl Share {
    /// `name` (letters, digits, "-") decides the address: the same name keeps the same one.
    pub async fn start(client: &Client, name: &str, port: u16) -> Result<Self, TorError> {
        let bad = |e: String| TorError::Service(e);
        let nickname: HsNickname = format!("share-{name}").parse().map_err(|e| bad(format!("{e}")))?;
        let cfg = OnionServiceConfigBuilder::default().nickname(nickname).build().map_err(|e| bad(e.to_string()))?;
        let (service, rend) = client.launch_onion_service(cfg)?.ok_or_else(|| bad("onion service disabled in config".into()))?;
        let onion = wait_for_address(&service).await?;
        let open = Arc::new(AtomicUsize::new(0));
        let n = open.clone();
        let task = tokio::spawn(async move {
            // In this task, so that everything ends with it.
            let mut all = tokio::task::JoinSet::new();
            let reqs = handle_rend_requests(rend);
            futures::pin_mut!(reqs);
            loop {
                let req = tokio::select! { r = reqs.next() => match r { Some(r) => r, None => break }, Some(_) = all.join_next() => continue };
                // 80 as well, so that a web page's link needs no port.
                let ok = matches!(req.request(), IncomingStreamRequest::Begin(b) if b.port() == port || b.port() == 80);
                let n = n.clone();
                let full = n.load(Relaxed) >= MOST;
                if ok && !full { n.fetch_add(1, Relaxed); }
                all.spawn(async move {
                    if !ok || full { let _ = req.reject(End::new_with_reason(EndReason::DONE)).await; return; }
                    let _count = Count(n);
                    let Some(mut local) = local(port).await else { let _ = req.reject(End::new_with_reason(EndReason::CONNECTREFUSED)).await; return };
                    if let Ok(s) = req.accept(Connected::new_empty()).await { let _ = tokio::io::copy_bidirectional(&mut local, &mut s.compat()).await; }
                });
            }
        });
        Ok(Self { onion, port, open, reachable: service, task })
    }
    /// Connections right now.
    pub fn open(&self) -> usize { self.open.load(Relaxed) }
    /// Its address has been announced: the link works for others.
    pub fn reachable(&self) -> bool { self.reachable.status().state().is_fully_reachable() }
}

/// The program on this computer; some listen on IPv6 only.
async fn local(port: u16) -> Option<tokio::net::TcpStream> {
    match tokio::net::TcpStream::connect(("127.0.0.1", port)).await { Ok(s) => Some(s), Err(_) => tokio::net::TcpStream::connect(("::1", port)).await.ok() }
}
/// Is there a program on this port?
pub async fn listening(port: u16) -> bool { local(port).await.is_some() }
