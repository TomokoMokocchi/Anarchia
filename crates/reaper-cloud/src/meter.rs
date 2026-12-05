//! Every request this app makes to a cloud provider, for the Cloud screen: what it was, when, how
//! long it took and whether it worked. Also the optional limits (requests per minute) the user can
//! set there; a request over the limit waits for a free slot instead of failing.
//!
//! Two kinds: my own account (uploads, comments, token refreshes: what Google counts against my
//! account's quota) and public reads (downloading friends' and hosts' shared files by link, which
//! needs no account at all).
use async_trait::async_trait;
use reaper_node::backup::{BackupError, Http, HttpRequest, HttpResponse};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Account, Public }

#[derive(Clone, Debug)]
pub struct Entry {
    /// Unix time in milliseconds.
    pub at_ms: u64,
    pub kind: Kind,
    /// "upload", "download", "comment", ... (see `describe`).
    pub what: &'static str,
    pub host: String,
    /// The path without its query (file ids shortened).
    pub path: String,
    /// HTTP status (0 = it never got an answer).
    pub status: u16,
    pub ok: bool,
    pub ms: u32,
    pub bytes: u64,
    pub error: Option<String>,
    /// How long it waited for the limit before going out.
    pub waited_ms: u32,
}

const KEEP: usize = 1000;
static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
/// Requests per minute (0 = no limit), per kind.
static LIMIT_ACCOUNT: AtomicU32 = AtomicU32::new(0);
static LIMIT_PUBLIC: AtomicU32 = AtomicU32::new(0);
/// Nothing goes out (the Cloud screen's pause switch).
static PAUSED: AtomicBool = AtomicBool::new(false);
static SENT_ACCOUNT: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());
static SENT_PUBLIC: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());

pub fn entries() -> Vec<Entry> { LOG.lock().unwrap().iter().cloned().collect() }
pub fn clear() { LOG.lock().unwrap().clear(); }
pub fn set_limits(account_per_min: u32, public_per_min: u32) { LIMIT_ACCOUNT.store(account_per_min, Ordering::Relaxed); LIMIT_PUBLIC.store(public_per_min, Ordering::Relaxed); }
pub fn limits() -> (u32, u32) { (LIMIT_ACCOUNT.load(Ordering::Relaxed), LIMIT_PUBLIC.load(Ordering::Relaxed)) }
pub fn set_paused(p: bool) { PAUSED.store(p, Ordering::Relaxed); }
pub fn paused() -> bool { PAUSED.load(Ordering::Relaxed) }

/// Counts over the last `secs` seconds: (requests, failed, rate-limited by the provider).
pub fn counts(kind: Option<Kind>, secs: u64) -> (usize, usize, usize) {
    let cut = now_ms().saturating_sub(secs * 1000);
    let l = LOG.lock().unwrap();
    let it = l.iter().filter(|e| e.at_ms >= cut && kind.map_or(true, |k| e.kind == k));
    let (mut n, mut bad, mut limited) = (0, 0, 0);
    for e in it { n += 1; if !e.ok { bad += 1; } if is_rate_limited(e) { limited += 1; } }
    (n, bad, limited)
}
/// The provider said "slow down" (429, or Google's 403 rateLimitExceeded / userRateLimitExceeded).
pub fn is_rate_limited(e: &Entry) -> bool { e.status == 429 || (e.status == 403 && e.error.as_deref().map_or(false, |m| m.contains("ateLimit"))) }

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

/// What a request is, from its method and URL (never its contents).
fn describe(method: &str, url: &str) -> (&'static str, String, String) {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let (host, path) = rest.split_once('/').map(|(h, p)| (h.to_string(), format!("/{p}"))).unwrap_or((rest.to_string(), "/".into()));
    let query = path.split_once('?').map(|x| x.1.to_string()).unwrap_or_default();
    let path = path.split('?').next().unwrap_or("").to_string();
    // Long ids (file ids, record names) shortened.
    let short: String = path.split('/').map(|seg| if seg.len() > 20 { format!("{}…", &seg[..8]) } else { seg.to_string() }).collect::<Vec<_>>().join("/");
    let m = method.to_ascii_uppercase();
    let what = if host.contains("oauth2") || path.contains("/token") { "token refresh" }
        else if path.ends_with("/comments") && m == "POST" { "comment" }
        else if path.contains("/comments/") && m == "DELETE" { "delete comment" }
        else if path.contains("/comments") { "read comments" }
        else if path.contains("/permissions") || path.contains("createLink") || path.contains("create_shared_link") { "share" }
        else if host.contains("usercontent") || host.contains("dropboxusercontent") || path.contains("/content") || query.contains("alt=media") || path.contains("download") { "download" }
        else if path.contains("/upload/") || m == "PUT" || (m == "PATCH" && query.contains("uploadType")) || path.contains("assets/upload") { "upload" }
        else if m == "PATCH" { "move / rename" }
        else if m == "DELETE" { "delete" }
        else if m == "GET" && (query.contains("q=") || path.ends_with("/files")) { "find file" }
        else if m == "POST" && path.ends_with("/files") { "create" }
        else if path.contains("records/") { "record" }
        else { "other" };
    (what, host, short)
}

async fn wait_for_slot(kind: Kind) -> u32 {
    let start = Instant::now();
    loop {
        while paused() { tokio::time::sleep(Duration::from_millis(500)).await; }
        let limit = match kind { Kind::Account => LIMIT_ACCOUNT.load(Ordering::Relaxed), Kind::Public => LIMIT_PUBLIC.load(Ordering::Relaxed) };
        let q = match kind { Kind::Account => &SENT_ACCOUNT, Kind::Public => &SENT_PUBLIC };
        let wait = {
            let mut q = q.lock().unwrap();
            while q.front().map_or(false, |t| t.elapsed() >= Duration::from_secs(60)) { q.pop_front(); }
            if limit == 0 || (q.len() as u32) < limit { q.push_back(Instant::now()); None }
            else { q.front().map(|t| Duration::from_secs(60).saturating_sub(t.elapsed()) + Duration::from_millis(20)) }
        };
        match wait { None => return start.elapsed().as_millis().min(u32::MAX as u128) as u32, Some(d) => tokio::time::sleep(d.min(Duration::from_secs(5))).await }
    }
}

/// At most this many requests in flight at once, per kind, whatever the per-minute limit says
/// ("no limit" included). Without it a burst (a post with images, a republish, comment reads) fired
/// every request at the same moment, which exhausted Tor circuits and memory and hung the app.
const IN_FLIGHT_ACCOUNT: usize = 4;
const IN_FLIGHT_PUBLIC: usize = 6;
static SLOTS_ACCOUNT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(IN_FLIGHT_ACCOUNT);
static SLOTS_PUBLIC: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(IN_FLIGHT_PUBLIC);

/// `Http` that logs (and limits) every request through it.
pub struct Metered { inner: Arc<dyn Http>, kind: Kind }
impl Metered { pub fn wrap(inner: Arc<dyn Http>, kind: Kind) -> Arc<dyn Http> { Arc::new(Metered { inner, kind }) } }

#[async_trait]
impl Http for Metered {
    async fn send(&self, req: HttpRequest, max_body: usize) -> Result<HttpResponse, BackupError> {
        let (what, host, path) = describe(&req.method, &req.url);
        let w = Instant::now();
        let _slot = match self.kind { Kind::Account => SLOTS_ACCOUNT.acquire().await, Kind::Public => SLOTS_PUBLIC.acquire().await };
        let _ = wait_for_slot(self.kind).await;
        let waited_ms = w.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let at_ms = now_ms();
        let t = Instant::now();
        let sent = req.body.len() as u64;
        let r = self.inner.send(req, max_body).await;
        let ms = t.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let (status, ok, bytes, error) = match &r {
            Ok(x) => {
                let err = (!(200..400).contains(&x.status)).then(|| {
                    // Google's reason ("rateLimitExceeded", ...) if it gave one.
                    let body = String::from_utf8_lossy(&x.body[..x.body.len().min(2000)]).to_string();
                    serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|j| j["error"]["errors"][0]["reason"].as_str().map(String::from).or_else(|| j["error"]["message"].as_str().map(String::from)))
                        .unwrap_or_else(|| format!("HTTP {}", x.status))
                });
                (x.status, (200..400).contains(&x.status) || (x.status == 404 && what == "download"), sent + x.body.len() as u64, err)
            }
            Err(e) => (0, false, sent, Some(e.to_string())),
        };
        let mut l = LOG.lock().unwrap();
        l.push_back(Entry { at_ms, kind: self.kind, what, host, path, status, ok, ms, bytes, error, waited_ms });
        while l.len() > KEEP { l.pop_front(); }
        drop(l);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn describes_requests() {
        assert_eq!(describe("POST", "https://www.googleapis.com/drive/v3/files/1AbCdEfGhIjKlMnOpQrStUvWxYz/comments?fields=id").0, "comment");
        assert_eq!(describe("GET", "https://drive.usercontent.google.com/download?id=abc&export=download").0, "download");
        assert_eq!(describe("POST", "https://oauth2.googleapis.com/token").0, "token refresh");
        assert_eq!(describe("PATCH", "https://www.googleapis.com/upload/drive/v3/files/x?uploadType=media").0, "upload");
        assert!(describe("GET", "https://www.googleapis.com/drive/v3/files/1AbCdEfGhIjKlMnOpQrStUvWxYz").2.contains('…'));
    }
}
