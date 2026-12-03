//! Minimal HTTP/1.1 GET over Tor for link previews. Everything (DNS included)
//! happens at the exit relay; the receiver of a message never fetches anything.
use crate::Client;
use async_trait::async_trait;
use reaper_core::linkpreview::{check_public_url, resolve, HttpFetcher};
use reaper_core::{Error, Result};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_REDIRECTS: usize = 4;
const MAX_HEADERS: usize = 32 * 1024;
const TIMEOUT: Duration = Duration::from_secs(45);

pub struct TorHttpFetcher { client: Arc<Client> }

impl TorHttpFetcher {
    pub fn new(client: Arc<Client>) -> Self { Self { client } }

    async fn once(&self, u: &Url, max_bytes: usize) -> Result<Resp> {
        let tor = self.client.connect((u.host.as_str(), u.port)).await.map_err(|_| Error::Image("could not connect over tor"))?;
        if u.https {
            let tls = tls_connect(&u.host, tor).await.map_err(|_| Error::Image("tls handshake failed"))?;
            exchange(tls, u, max_bytes).await
        } else {
            exchange(tor, u, max_bytes).await
        }
    }
}

#[async_trait]
impl HttpFetcher for TorHttpFetcher {
    async fn get(&self, url: &str, max_bytes: usize) -> Result<(String, Vec<u8>)> {
        let mut cur = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            check_public_url(&cur)?; // re-check on EVERY hop, redirects included
            let u = Url::parse(&cur)?;
            let resp = tokio::time::timeout(TIMEOUT, self.once(&u, max_bytes)).await.map_err(|_| Error::Image("request timed out"))??;
            if (300..400).contains(&resp.status) {
                let loc = resp.location.ok_or(Error::Image("redirect without location"))?;
                cur = resolve(&cur, &loc);
                continue;
            }
            if !(200..300).contains(&resp.status) { return Err(Error::Image("http error status")); }
            return Ok((resp.content_type, resp.body));
        }
        Err(Error::Image("too many redirects"))
    }
}

/// Link-preview fetcher that can be plugged in after Tor finishes bootstrapping.
/// Until then it fails, so previews are skipped rather than ever fetched directly.
#[derive(Default)]
pub struct LateFetcher { inner: RwLock<Option<Arc<dyn HttpFetcher>>> }
impl LateFetcher {
    pub fn new() -> Arc<Self> { Arc::new(Self::default()) }
    pub fn set(&self, f: Arc<dyn HttpFetcher>) { *self.inner.write().unwrap() = Some(f); }
}
#[async_trait]
impl HttpFetcher for LateFetcher {
    async fn get(&self, url: &str, max_bytes: usize) -> Result<(String, Vec<u8>)> {
        let f = self.inner.read().unwrap().clone();
        match f { Some(f) => f.get(url, max_bytes).await, None => Err(Error::Image("tor not ready")) }
    }
}

/// General HTTPS client over Tor for the cloud backup providers (`reaper_node::backup::Http`).
/// HTTPS only, no redirects followed (callers decide), every request on a fresh Tor stream.
pub struct TorHttp { client: Arc<Client> }
impl TorHttp { pub fn new(client: Arc<Client>) -> Self { Self { client } } }

#[async_trait]
impl reaper_node::backup::Http for TorHttp {
    async fn send(&self, req: reaper_node::backup::HttpRequest, max_body: usize) -> std::result::Result<reaper_node::backup::HttpResponse, reaper_node::backup::BackupError> {
        use reaper_node::backup::{BackupError, HttpResponse};
        let u = Url::parse(&req.url).map_err(|e| BackupError::msg(e.to_string()))?;
        if !u.https { return Err(BackupError::msg("cloud requests must use https")); }
        let raw = build_request(&req.method, &u, &req.headers, &req.body).map_err(|e| BackupError::msg(e.to_string()))?;
        // Opening the stream (Tor circuit + TLS) is retried on a fresh, isolated circuit: a slow or
        // broken exit relay is the usual cause of "operation timed out". The request itself is only
        // written once a stream is up, so nothing is ever sent twice.
        let mut last = String::new();
        let mut tls = None;
        for attempt in 0..4u32 {
            let client = if attempt == 0 { None } else { Some(self.client.isolated_client()) };
            let client: &crate::Client = client.as_ref().unwrap_or(&self.client);
            let open = async {
                let tor = client.connect((u.host.as_str(), u.port)).await.map_err(|e| format!("tor connect: {e}"))?;
                tls_connect(&u.host, tor).await
            };
            match tokio::time::timeout(Duration::from_secs(40), open).await {
                Ok(Ok(t)) => { tls = Some(t); break; }
                Ok(Err(e)) => last = e,
                Err(_) => last = "tor connect: timed out".into(),
            }
            tokio::time::sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
        }
        let tls = tls.ok_or_else(|| BackupError::msg(format!("{last} (tried 4 Tor circuits)")))?;
        let r = tokio::time::timeout(Duration::from_secs(120), send_raw(tls, raw, max_body)).await
            .map_err(|_| BackupError::msg("request timed out"))?.map_err(|e| BackupError::msg(e.to_string()))?;
        Ok(HttpResponse { status: r.status, headers: r.headers, body: r.body })
    }
}

/// TLS over a Tor stream: the system's TLS on desktop, rustls (Mozilla's root list) on phones
/// (Android and iOS — neither links a system OpenSSL, and iOS shares Android's rustls stack).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn tls_connect<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(host: &str, s: S) -> std::result::Result<impl AsyncRead + AsyncWrite + Unpin + Send, String> {
    let cx = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    tokio_native_tls::TlsConnector::from(cx).connect(host, s).await.map_err(|e| format!("tls: {e}"))
}
#[cfg(any(target_os = "android", target_os = "ios"))]
async fn tls_connect<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(host: &str, s: S) -> std::result::Result<impl AsyncRead + AsyncWrite + Unpin + Send, String> {
    use std::sync::{Arc, OnceLock};
    static CFG: OnceLock<Arc<tokio_rustls::rustls::ClientConfig>> = OnceLock::new();
    let cfg = CFG.get_or_init(|| {
        let roots = tokio_rustls::rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        Arc::new(tokio_rustls::rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth())
    }).clone();
    let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| format!("tls: {e}"))?;
    tokio_rustls::TlsConnector::from(cfg).connect(name, s).await.map_err(|e| format!("tls: {e}"))
}

fn build_request(method: &str, u: &Url, headers: &[(String, String)], body: &[u8]) -> Result<Vec<u8>> {
    let ok = |s: &str| !s.bytes().any(|b| b == b'\r' || b == b'\n');
    if !method.bytes().all(|b| b.is_ascii_uppercase()) || headers.iter().any(|(k, v)| !ok(k) || !ok(v)) || !ok(&u.path) {
        return Err(Error::Image("invalid request")); // no header injection
    }
    let mut h = format!("{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Anarchia/0.1\r\nAccept-Encoding: identity\r\nConnection: close\r\n", u.path, u.host_header());
    for (k, v) in headers { h.push_str(&format!("{k}: {v}\r\n")); }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") { h.push_str(&format!("Content-Length: {}\r\n", body.len())); }
    h.push_str("\r\n");
    let mut out = h.into_bytes();
    out.extend_from_slice(body);
    Ok(out)
}

struct Resp { status: u16, content_type: String, location: Option<String>, headers: Vec<(String, String)>, body: Vec<u8> }

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: S, u: &Url, max_bytes: usize) -> Result<Resp> {
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: Mozilla/5.0 (compatible; AnarchiaPreview/1.0)\r\nAccept: text/html,*/*;q=0.5\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
        u.path, u.host_header()
    );
    send_raw(s, req.into_bytes(), max_bytes).await
}

/// Write a full request, read the whole response (Connection: close).
async fn send_raw<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, req: Vec<u8>, max_bytes: usize) -> Result<Resp> {
    s.write_all(&req).await.map_err(|_| Error::Image("write failed"))?;
    s.flush().await.ok();

    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") { break i; }
        if buf.len() > MAX_HEADERS { return Err(Error::Image("headers too large")); }
        fill(&mut s, &mut buf).await?;
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or(Error::Image("bad status line"))?;
    let (mut ctype, mut location, mut chunked, mut headers) = (String::new(), None, false, vec![]);
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        headers.push((k.clone(), v.to_string()));
        match k.as_str() {
            "content-type" => ctype = v.to_string(),
            "location" => location = Some(v.to_string()),
            "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
            _ => {}
        }
    }
    let mut rest = buf.split_off(head_end + 4);
    let body = if chunked {
        read_chunked(&mut s, &mut rest, max_bytes).await?
    } else {
        while rest.len() < max_bytes {
            let mut tmp = [0u8; 8192];
            let n = s.read(&mut tmp).await.unwrap_or(0);
            if n == 0 { break; }
            rest.extend_from_slice(&tmp[..n]);
        }
        rest.truncate(max_bytes);
        rest
    };
    Ok(Resp { status, content_type: ctype, location, headers, body })
}

async fn read_chunked<S: AsyncRead + Unpin>(s: &mut S, pending: &mut Vec<u8>, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = take_line(s, pending).await?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| Error::Image("bad chunk size"))?;
        if size == 0 { break; }
        while pending.len() < size + 2 { fill(s, pending).await?; }
        let room = max.saturating_sub(out.len());
        out.extend_from_slice(&pending[..size.min(room)]);
        pending.drain(..size + 2);
        if out.len() >= max { break; } // truncated at the cap; fine for previews
    }
    Ok(out)
}
async fn fill<S: AsyncRead + Unpin>(s: &mut S, pending: &mut Vec<u8>) -> Result<()> {
    let mut tmp = [0u8; 8192];
    let n = s.read(&mut tmp).await.map_err(|_| Error::Image("read failed"))?;
    if n == 0 { return Err(Error::Image("connection closed early")); }
    pending.extend_from_slice(&tmp[..n]);
    Ok(())
}
async fn take_line<S: AsyncRead + Unpin>(s: &mut S, pending: &mut Vec<u8>) -> Result<String> {
    loop {
        if let Some(i) = find(pending, b"\r\n") {
            let l = String::from_utf8_lossy(&pending[..i]).into_owned();
            pending.drain(..i + 2);
            return Ok(l);
        }
        if pending.len() > 1024 { return Err(Error::Image("bad chunk header")); }
        fill(s, pending).await?;
    }
}
fn find(h: &[u8], n: &[u8]) -> Option<usize> { h.windows(n.len()).position(|w| w == n) }

/// Hostnames only (check_public_url already refuses IP literals and credentials).
struct Url { https: bool, host: String, port: u16, path: String }
impl Url {
    fn parse(s: &str) -> Result<Url> {
        let (https, rest) = if let Some(r) = s.strip_prefix("https://") { (true, r) }
            else if let Some(r) = s.strip_prefix("http://") { (false, r) }
            else { return Err(Error::Image("unsupported scheme")); };
        let end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
        let (auth, tail) = rest.split_at(end);
        if auth.is_empty() || auth.contains('@') || auth.contains('[') { return Err(Error::Image("bad authority")); }
        let (host, port) = match auth.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| Error::Image("bad port"))?),
            None => (auth, if https { 443 } else { 80 }),
        };
        let tail = tail.split('#').next().unwrap_or("");
        let path = if tail.is_empty() { "/".to_string() } else if tail.starts_with('/') { tail.to_string() } else { format!("/{tail}") };
        Ok(Url { https, host: host.to_ascii_lowercase(), port, path })
    }
    fn host_header(&self) -> String {
        if self.port == if self.https { 443 } else { 80 } { self.host.clone() } else { format!("{}:{}", self.host, self.port) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing() {
        let u = Url::parse("https://Example.com/a/b?x=1#frag").unwrap();
        assert!(u.https && u.host == "example.com" && u.port == 443 && u.path == "/a/b?x=1");
        let u = Url::parse("http://example.com:8080").unwrap();
        assert!(!u.https && u.port == 8080 && u.path == "/" && u.host_header() == "example.com:8080");
        assert!(Url::parse("https://user:pw@example.com/").is_err());
        assert!(Url::parse("ftp://example.com/").is_err());
    }

    #[tokio::test]
    async fn parses_chunked_response() {
        let (mut server, client) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut req = [0u8; 512];
            let _ = server.read(&mut req).await;
            server.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").await.unwrap();
        });
        let r = exchange(client, &Url::parse("http://x.test/").unwrap(), 1000).await.unwrap();
        assert_eq!((r.status, r.content_type.as_str(), r.body.as_slice()), (200, "text/html", &b"hello world"[..]));
    }

    #[tokio::test]
    async fn generic_request_has_body_and_headers() {
        let u = Url::parse("https://api.example.com/up?x=1").unwrap();
        let raw = build_request("PUT", &u, &[("Authorization".into(), "Bearer t".into())], b"abc").unwrap();
        let t = String::from_utf8(raw).unwrap();
        assert!(t.starts_with("PUT /up?x=1 HTTP/1.1\r\nHost: api.example.com\r\n"));
        assert!(t.contains("Authorization: Bearer t\r\n") && t.contains("Content-Length: 3\r\n") && t.ends_with("\r\n\r\nabc"));
        assert!(build_request("GET", &u, &[("X".into(), "a\r\nEvil: 1".into())], b"").is_err(), "header injection refused");
        let (mut server, client) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut b = [0u8; 512]; let _ = server.read(&mut b).await;
            server.write_all(b"HTTP/1.1 302 Found\r\nLocation: https://cdn.example.com/f\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        });
        let r = send_raw(client, b"GET / HTTP/1.1\r\n\r\n".to_vec(), 100).await.unwrap();
        assert_eq!(r.status, 302);
        assert!(r.headers.iter().any(|(k, v)| k == "location" && v == "https://cdn.example.com/f"));
    }

    #[tokio::test]
    async fn redirect_and_size_cap() {
        let (mut server, client) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut req = [0u8; 512];
            let _ = server.read(&mut req).await;
            server.write_all(b"HTTP/1.1 301 Moved\r\nLocation: /next\r\nContent-Length: 20\r\n\r\n01234567890123456789").await.unwrap();
        });
        let r = exchange(client, &Url::parse("http://x.test/").unwrap(), 8).await.unwrap();
        assert_eq!((r.status, r.location.as_deref(), r.body.len()), (301, Some("/next"), 8));
    }
}
