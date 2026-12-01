//! Linking a cloud account: OAuth 2.0 authorization code + PKCE with a loopback redirect.
//! The sign-in page opens in the user's normal browser (the only step not over Tor); the code
//! exchange and everything after goes through the injected `Http` (Tor).
use crate::{form, json_of, now, AppKeys, Provider, Secret};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine};
use rand::RngCore;
use reaper_node::backup::{BackupError, CloudLink, Http, HttpRequest};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Register this redirect URI with each provider (see README).
pub const REDIRECT_PORT: u16 = 53682;

pub struct PendingLink {
    pub provider: Provider,
    /// Open this in the browser.
    pub url: String,
    /// A short address that sends the browser on to `url` (useful when the browser runs on another
    /// machine, e.g. the computer hosting a VM, with this port forwarded).
    pub start_url: String,
    /// The user pastes the address their browser ended on here (when the redirect can't reach us).
    pub paste: tokio::sync::mpsc::UnboundedSender<String>,
    pasted: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>,
    listener: TcpListener,
    verifier: String,
    state: String,
    redirect: String,
    keys: AppKeys,
    /// iCloud: wait for `ckWebAuthToken` instead of an OAuth code.
    icloud: bool,
}

/// Where to listen for the sign-in redirect: 127.0.0.1, or `ANARCHIA_OAUTH_BIND` (the VM image
/// sets 0.0.0.0 so the host's forwarded port reaches it).
fn bind_addr() -> String { std::env::var("ANARCHIA_OAUTH_BIND").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "127.0.0.1".into()) }
fn paste_pair() -> (tokio::sync::mpsc::UnboundedSender<String>, tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>) { let (t, r) = tokio::sync::mpsc::unbounded_channel(); (t, tokio::sync::Mutex::new(r)) }

fn enc(s: &str) -> String { String::from_utf8(form(&[("", s)])[1..].to_vec()).unwrap() }
fn rand_b64(n: usize) -> String { let mut b = vec![0u8; n]; rand::rngs::OsRng.fill_bytes(&mut b); B64URL.encode(b) }

/// Start linking: listen on the loopback port and build the sign-in URL.
pub async fn begin_link(p: Provider, keys: &AppKeys) -> Result<PendingLink, BackupError> { begin_link_on(p, keys, REDIRECT_PORT).await }

pub async fn begin_link_on(p: Provider, keys: &AppKeys, port: u16) -> Result<PendingLink, BackupError> {
    if p == Provider::ICloud { return Err(BackupError::msg("use begin_link_icloud")); }
    let (cid, _) = keys.client(p).ok_or_else(|| BackupError::msg(format!("{} isn't configured in this build (no client id)", p.label())))?;
    let listener = TcpListener::bind((bind_addr().as_str(), port)).await.map_err(|e| BackupError::msg(format!("can't listen on port {port} for the sign-in redirect: {e}")))?;
    let port = listener.local_addr().map_err(|e| BackupError::msg(e.to_string()))?.port();
    let host = if p == Provider::OneDrive { "localhost" } else { "127.0.0.1" };
    let redirect = format!("http://{host}:{port}/");
    let verifier = rand_b64(48);
    let challenge = B64URL.encode(Sha256::digest(verifier.as_bytes()));
    let state = rand_b64(24);
    let common = format!("client_id={}&response_type=code&redirect_uri={}&code_challenge={challenge}&code_challenge_method=S256&state={state}", enc(&cid), enc(&redirect));
    let url = match p {
        Provider::GoogleDrive => format!("https://accounts.google.com/o/oauth2/v2/auth?{common}&scope={}&access_type=offline&prompt=consent", enc("https://www.googleapis.com/auth/drive.file")),
        Provider::OneDrive => format!("https://login.microsoftonline.com/common/oauth2/v2.0/authorize?{common}&response_mode=query&scope={}", enc("Files.ReadWrite.AppFolder offline_access")),
        Provider::Dropbox => format!("https://www.dropbox.com/oauth2/authorize?{common}&token_access_type=offline&scope={}", enc("files.content.write files.content.read sharing.write sharing.read")),
        Provider::ICloud => unreachable!(),
    };
    let (paste, pasted) = paste_pair();
    Ok(PendingLink { provider: p, url, start_url: format!("http://127.0.0.1:{port}/start"), paste, pasted, listener, verifier, state, redirect, keys: keys.clone(), icloud: false })
}

/// iCloud: ask CloudKit (over `http`) for its Apple ID sign-in page. The API token's sign-in
/// callback must be `http://127.0.0.1:<port>/`; CloudKit appends `ckWebAuthToken` to it.
pub async fn begin_link_icloud(keys: &AppKeys, http: Arc<dyn Http>) -> Result<PendingLink, BackupError> { begin_link_icloud_on(keys, http, REDIRECT_PORT).await }
pub async fn begin_link_icloud_on(keys: &AppKeys, http: Arc<dyn Http>, port: u16) -> Result<PendingLink, BackupError> {
    let ck = keys.icloud().ok_or_else(|| BackupError::msg("iCloud isn't configured in this build (no CloudKit container/API token)"))?;
    let listener = TcpListener::bind((bind_addr().as_str(), port)).await.map_err(|e| BackupError::msg(format!("can't listen on port {port} for the sign-in redirect: {e}")))?;
    let port = listener.local_addr().map_err(|e| BackupError::msg(e.to_string()))?.port();
    let r = http.send(HttpRequest::new("GET", ck.users_current(None)), 64 * 1024).await?;
    let j = json_of(&r);
    let url = j["redirectURL"].as_str().filter(|u| u.starts_with("https://")).ok_or_else(|| BackupError::msg(format!("iCloud sign-in isn't available (HTTP {})", r.status)))?.to_string();
    let (paste, pasted) = paste_pair();
    Ok(PendingLink { provider: Provider::ICloud, url, start_url: format!("http://127.0.0.1:{port}/start"), paste, pasted, listener, verifier: String::new(), state: String::new(), redirect: String::new(), keys: keys.clone(), icloud: true })
}

impl PendingLink {
    /// Wait for the browser to come back with a code, then exchange it (over `http`).
    pub async fn finish(self, http: Arc<dyn Http>, wait: Duration) -> Result<CloudLink, BackupError> {
        let code = tokio::time::timeout(wait, self.accept_code()).await.map_err(|_| BackupError::msg("sign-in timed out"))??;
        if self.icloud {
            // Check the token works (and that it's for a signed-in user) before keeping it.
            let ck = self.keys.icloud().ok_or(BackupError::NotLinked)?;
            let r = http.send(HttpRequest::new("GET", ck.users_current(Some(&code))), 64 * 1024).await?;
            let j = json_of(&r);
            if !r.ok() || j["userRecordName"].as_str().is_none() { return Err(BackupError::msg(format!("iCloud sign-in failed (HTTP {})", r.status))); }
            let access = j["ckWebAuthToken"].as_str().map(String::from).unwrap_or(code);
            let secret = Secret { access, refresh: String::new(), expires_at: u64::MAX, files: HashMap::new() };
            return Ok(CloudLink { provider: Provider::ICloud.id().into(), account_label: "iCloud".into(), secret: serde_json::to_vec(&secret).unwrap() });
        }
        let (cid, csec) = self.keys.client(self.provider).ok_or(BackupError::NotLinked)?;
        let mut f = vec![("grant_type", "authorization_code"), ("code", code.as_str()), ("redirect_uri", self.redirect.as_str()), ("client_id", cid.as_str()), ("code_verifier", self.verifier.as_str())];
        if let Some(s) = csec.as_deref() { f.push(("client_secret", s)); }
        let r = http.send(HttpRequest::new("POST", self.provider.token_url()).header("Content-Type", "application/x-www-form-urlencoded").body(form(&f)), 256 * 1024).await?;
        if !r.ok() { return Err(BackupError::msg(format!("sign-in failed (HTTP {}): {}", r.status, String::from_utf8_lossy(&r.body).chars().take(200).collect::<String>()))); }
        let j = json_of(&r);
        let secret = Secret {
            access: j["access_token"].as_str().ok_or_else(|| BackupError::msg("sign-in: no access token"))?.into(),
            refresh: j["refresh_token"].as_str().ok_or_else(|| BackupError::msg("sign-in: no refresh token (offline access was not granted)"))?.into(),
            expires_at: now() + j["expires_in"].as_u64().unwrap_or(3600),
            files: HashMap::new(),
        };
        Ok(CloudLink { provider: self.provider.id().into(), account_label: self.provider.label().into(), secret: serde_json::to_vec(&secret).unwrap() })
    }

    /// The code from an address the user pasted (the one their browser ended on).
    fn code_from(&self, pasted: &str) -> Option<Result<String, BackupError>> {
        let q: HashMap<String, String> = pasted.trim().split_once('?').map(|(_, q)| q).unwrap_or("").split(['&', '#']).filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), decode(v))).collect();
        if self.icloud { return q.get("ckWebAuthToken").filter(|t| !t.is_empty()).cloned().map(Ok); }
        match (q.get("state"), q.get("code"), q.get("error")) {
            (Some(s), Some(c), _) if *s == self.state => Some(Ok(c.clone())),
            (Some(s), _, Some(_)) if *s == self.state => Some(Err(BackupError::msg("sign-in was cancelled"))),
            _ => None,
        }
    }

    async fn accept_code(&self) -> Result<String, BackupError> {
        let mut pasted = self.pasted.lock().await;
        loop {
            let accepted = tokio::select! {
                a = self.listener.accept() => a,
                p = pasted.recv() => {
                    match p.and_then(|p| self.code_from(&p)) { Some(r) => return r, None => continue }
                }
            };
            let (mut sock, _) = accepted.map_err(|e| BackupError::msg(e.to_string()))?;
            let mut buf = vec![0u8; 8192];
            let mut n = 0;
            while n < buf.len() {
                let k = sock.read(&mut buf[n..]).await.unwrap_or(0);
                if k == 0 { break; }
                n += k;
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") { break; }
            }
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = req.split_whitespace().nth(1).unwrap_or("");
            // The short address: send the browser on to the sign-in page.
            if path == "/start" || path == "/start/" {
                let _ = sock.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", self.url).as_bytes()).await;
                continue;
            }
            let q: HashMap<String, String> = path.split_once('?').map(|(_, q)| q).unwrap_or("").split('&')
                .filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), decode(v))).collect();
            if self.icloud {
                let Some(tok) = q.get("ckWebAuthToken").filter(|t| !t.is_empty()).cloned() else {
                    let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await; continue;
                };
                let body = "<!doctype html><meta charset=utf-8><title>Anarchia</title><body style=\"font-family:sans-serif;background:#1e1f22;color:#ddd;display:grid;place-items:center;height:90vh\"><p>Anarchia is linked to iCloud. You can close this tab.</p>";
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                return Ok(tok);
            }
            let (ok, msg) = match (q.get("state"), q.get("code"), q.get("error")) {
                (Some(s), Some(c), _) if *s == self.state => (Some(c.clone()), "Anarchia is linked. You can close this tab."),
                (Some(s), _, Some(_)) if *s == self.state => (None, "Sign-in was cancelled. You can close this tab."),
                _ => { let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await; continue; } // favicon etc.
            };
            let body = format!("<!doctype html><meta charset=utf-8><title>Anarchia</title><body style=\"font-family:sans-serif;background:#1e1f22;color:#ddd;display:grid;place-items:center;height:90vh\"><p>{msg}</p>");
            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            return ok.ok_or_else(|| BackupError::msg("sign-in was cancelled"));
        }
    }
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => { out.push(b' '); i += 1; }
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) { Ok(v) => { out.push(v); i += 3; } Err(_) => { out.push(b'%'); i += 1; } }
            }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{keys, MockHttp};

    /// The browser runs elsewhere (a VM's host): /start forwards to the sign-in page, and the
    /// address the browser ended on can be pasted back instead of reaching us.
    #[tokio::test]
    async fn start_redirect_and_paste_back() {
        let pending = begin_link_on(Provider::Dropbox, &keys(), 0).await.unwrap();
        let port: u16 = pending.redirect.rsplit(':').next().unwrap().trim_end_matches('/').parse().unwrap();
        assert_eq!(pending.start_url, format!("http://127.0.0.1:{port}/start"));
        let state = pending.url.split("state=").nth(1).unwrap().split('&').next().unwrap().to_string();
        let http = MockHttp::new();
        http.on("POST", "https://api.dropboxapi.com/oauth2/token", 200, r#"{"access_token":"A","refresh_token":"R","expires_in":14400}"#);
        let paste = pending.paste.clone();
        let url = pending.url.clone();
        let h2 = http.clone();
        let task = tokio::spawn(async move { pending.finish(h2, Duration::from_secs(5)).await });
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /start HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 302") && resp.contains(&url));
        paste.send("http://127.0.0.1:53682/?code=bad&state=wrong".into()).unwrap();
        paste.send(format!("http://127.0.0.1:53682/?code=the%2Bcode&state={state}")).unwrap();
        let link = task.await.unwrap().unwrap();
        assert_eq!(link.provider, "dropbox");
        assert!(String::from_utf8_lossy(&http.requests()[0].body).contains("code=the%2Bcode"));
    }

    #[tokio::test]
    async fn pkce_loopback_flow() {
        let pending = begin_link_on(Provider::Dropbox, &keys(), 0).await.unwrap();
        let url = pending.url.clone();
        assert!(url.starts_with("https://www.dropbox.com/oauth2/authorize?client_id=dkey&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A"));
        assert!(url.contains("code_challenge_method=S256") && url.contains("token_access_type=offline"));
        let state = url.split("state=").nth(1).unwrap().split('&').next().unwrap().to_string();
        let port: u16 = pending.redirect.rsplit(':').next().unwrap().trim_end_matches('/').parse().unwrap();

        let http = MockHttp::new();
        http.on("POST", "https://api.dropboxapi.com/oauth2/token", 200, r#"{"access_token":"A","refresh_token":"R","expires_in":14400}"#);
        let h2 = http.clone();
        let task = tokio::spawn(async move { pending.finish(h2, Duration::from_secs(5)).await });

        // Wrong state is ignored (another tab / attacker), then the real redirect arrives.
        for (st, expect_ok) in [("nope", false), (state.as_str(), true)] {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(format!("GET /?code=the%2Bcode&state={st} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).await.unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).await.unwrap();
            assert_eq!(resp.contains("Anarchia is linked"), expect_ok);
        }
        let link = task.await.unwrap().unwrap();
        assert_eq!(link.provider, "dropbox");
        let body = String::from_utf8(http.requests()[0].body.clone()).unwrap();
        assert!(body.contains("grant_type=authorization_code&code=the%2Bcode") && body.contains("code_verifier="), "{body}");
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(decode("a%2Fb+c"), "a/b c");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%zz"), "%zz");
    }

    #[tokio::test]
    async fn unconfigured_provider_says_so() {
        assert!(begin_link_on(Provider::GoogleDrive, &AppKeys::default(), 0).await.is_err());
    }
}

#[cfg(test)]
mod icloud_tests {
    use super::*;
    use crate::testutil::{keys, MockHttp};

    #[tokio::test]
    async fn icloud_sign_in_via_loopback() {
        let http = MockHttp::new();
        http.on("GET", "https://api.apple-cloudkit.com/database/1/iCloud.com.example.reaper/production/public/users/current?ckAPIToken=apitok", 421,
            r#"{"serverErrorCode":"AUTHENTICATION_REQUIRED","redirectURL":"https://idmsa.apple.com/IDMSWebAuth/auth?x=1"}"#);
        let p = begin_link_icloud_on(&keys(), http.clone(), 0).await.unwrap();
        assert!(p.url.starts_with("https://idmsa.apple.com/"));
        let port = p.listener.local_addr().unwrap().port();
        http.on("GET", "https://api.apple-cloudkit.com/database/1/iCloud.com.example.reaper/production/public/users/current?ckAPIToken=apitok&ckWebAuthToken=", 200, r#"{"userRecordName":"_abc"}"#);
        let h = tokio::spawn(async move { p.finish(http, Duration::from_secs(5)).await });
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /?ckWebAuthToken=AB%2BCD%3D HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let link = h.await.unwrap().unwrap();
        assert_eq!(link.provider, "icloud");
        assert!(String::from_utf8_lossy(&link.secret).contains("AB+CD="));
    }
}
