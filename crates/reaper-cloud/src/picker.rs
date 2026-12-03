//! Google's file picker, to give the app (`drive.file`, no Google verification needed) access to
//! ONE file someone else shared: a community's bulletin, so the member can leave a notice on it
//! ("I joined, here's my member file"). A tiny page on 127.0.0.1 shows Google's picker limited to
//! that file; the user clicks it once and Google grants the app access to it.
use crate::{AppKeys, BackupError};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const PICKER_PORT: u16 = 53683;

pub struct PendingPick { pub url: String, listener: TcpListener, page: String, file_ids: Vec<String> }

/// Is the picker configured in this build (API key + project number)?
pub fn available(keys: &AppKeys) -> bool { keys.google_api_key.is_some() && app_id(keys).is_some() }

/// The picker's app id: the Cloud project number of the OAuth client the app signs in with.
/// Google only gives the app access to a picked file when this (and the API key) belong to the
/// SAME project as the sign-in client; otherwise every pick "works" without granting anything and
/// every later call on the file answers 404. The configured number, else the client id's prefix.
pub fn app_id(keys: &AppKeys) -> Option<String> {
    let from_client = keys.google_client_id.as_deref().and_then(|c| c.split('-').next()).filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).map(String::from);
    keys.google_project_number.clone().or(from_client)
}

fn js_str(s: &str) -> String { s.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect() }

/// Get ready: listen on 127.0.0.1 and build the page. Open `url` in the browser, then `finish`.
pub async fn begin_pick(keys: &AppKeys, token: &str, file_id: &str) -> Result<PendingPick, BackupError> { begin_pick_many(keys, token, &[file_id.to_string()]).await }
/// Several files in ONE picker (the user selects them all at once, e.g. every server's host file).
pub async fn begin_pick_many(keys: &AppKeys, token: &str, file_ids: &[String]) -> Result<PendingPick, BackupError> {
    if file_ids.is_empty() { return Err(BackupError::msg("nothing to pick")); }
    let (key, app) = (keys.google_api_key.clone().ok_or(BackupError::NotLinked)?, app_id(keys).ok_or(BackupError::NotLinked)?);
    let bind = std::env::var("ANARCHIA_OAUTH_BIND").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "127.0.0.1".into());
    let listener = TcpListener::bind((bind.as_str(), PICKER_PORT)).await.map_err(|e| BackupError::msg(format!("can't listen on 127.0.0.1:{PICKER_PORT}: {e}")))?;
    let ids: Vec<String> = file_ids.iter().map(|f| js_str(f)).filter(|f| !f.is_empty()).collect();
    let (tok, key, app, id) = (js_str(token), js_str(&key), js_str(&app), ids.join(","));
    let multi = if ids.len() > 1 { ".enableFeature(google.picker.Feature.MULTISELECT_ENABLED)" } else { "" };
    let what = if ids.len() > 1 { "Select all the files shown (Ctrl+A or click each), then Select." } else { "Click the server's file, then Select." };
    let page = format!(r#"<!doctype html><meta charset=utf-8><title>Anarchia</title>
<body style="font-family:sans-serif;background:#1e1f22;color:#ddd;display:grid;place-items:center;height:90vh"><p id=m>Opening Google's file picker… {what}</p>
<script src="https://apis.google.com/js/api.js"></script>
<script>
gapi.load('picker', function () {{
  var view = new google.picker.DocsView(google.picker.ViewId.DOCS).setFileIds('{id}').setMode(google.picker.DocsViewMode.LIST);
  new google.picker.PickerBuilder().addView(view).setOAuthToken('{tok}').setDeveloperKey('{key}').setAppId('{app}'){multi}
    .setCallback(function (d) {{
      if (d.action === google.picker.Action.PICKED) {{ fetch('/picked?id=' + encodeURIComponent(d.docs.map(function (x) {{ return x.id; }}).join(','))).then(function () {{ document.getElementById('m').textContent = 'Done. You can close this tab.'; }}); }}
      else if (d.action === google.picker.Action.CANCEL) {{ fetch('/cancel'); document.getElementById('m').textContent = 'Cancelled. You can close this tab.'; }}
    }}).build().setVisible(true);
}});
</script>"#);
    Ok(PendingPick { url: format!("http://127.0.0.1:{PICKER_PORT}/"), listener, page, file_ids: ids })
}

impl PendingPick {
    /// Serve the page until the user picks the file (Ok), cancels, or `wait` runs out.
    pub async fn finish(self, wait: Duration) -> Result<(), BackupError> {
        let got = self.finish_many(wait).await?;
        if got.is_empty() { return Err(BackupError::msg("a different file was picked")); }
        Ok(())
    }
    /// The files the user picked (of the ones offered).
    pub async fn finish_many(self, wait: Duration) -> Result<Vec<String>, BackupError> {
        tokio::time::timeout(wait, self.serve()).await.map_err(|_| BackupError::msg("the file picker timed out"))?
    }
    async fn serve(&self) -> Result<Vec<String>, BackupError> {
        loop {
            let (mut sock, _) = self.listener.accept().await.map_err(|e| BackupError::msg(e.to_string()))?;
            let mut buf = vec![0u8; 8192];
            let mut n = 0;
            while n < buf.len() {
                let k = sock.read(&mut buf[n..]).await.unwrap_or(0);
                if k == 0 { break; }
                n += k;
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") { break; }
            }
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (route, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
            let q: HashMap<&str, &str> = query.split('&').filter_map(|kv| kv.split_once('=')).collect();
            let reply = |body: &str, ctype: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}", body.len());
            match route {
                "/" => { let _ = sock.write_all(reply(&self.page, "text/html; charset=utf-8").as_bytes()).await; }
                "/picked" => {
                    let _ = sock.write_all(reply("ok", "text/plain").as_bytes()).await;
                    let raw = q.get("id").copied().unwrap_or("").replace("%2C", ",").replace("%2c", ",");
                    let got: Vec<String> = raw.split(',').map(|x| x.to_string()).filter(|x| self.file_ids.contains(x)).collect();
                    return Ok(got);
                }
                "/cancel" => { let _ = sock.write_all(reply("ok", "text/plain").as_bytes()).await; return Err(BackupError::msg("cancelled")); }
                _ => { let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await; }
            }
        }
    }
}
