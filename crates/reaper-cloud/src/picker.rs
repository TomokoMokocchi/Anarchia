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

pub struct PendingPick { pub url: String, listener: TcpListener, page: String, file_id: String }

/// Is the picker configured in this build (API key + project number)?
pub fn available(keys: &AppKeys) -> bool { keys.google_api_key.is_some() && keys.google_project_number.is_some() }

fn js_str(s: &str) -> String { s.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect() }

/// Get ready: listen on 127.0.0.1 and build the page. Open `url` in the browser, then `finish`.
pub async fn begin_pick(keys: &AppKeys, token: &str, file_id: &str) -> Result<PendingPick, BackupError> {
    let (key, app) = (keys.google_api_key.clone().ok_or(BackupError::NotLinked)?, keys.google_project_number.clone().ok_or(BackupError::NotLinked)?);
    let bind = std::env::var("ANARCHIA_OAUTH_BIND").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "127.0.0.1".into());
    let listener = TcpListener::bind((bind.as_str(), PICKER_PORT)).await.map_err(|e| BackupError::msg(format!("can't listen on 127.0.0.1:{PICKER_PORT}: {e}")))?;
    let (tok, key, app, id) = (js_str(token), js_str(&key), js_str(&app), js_str(file_id));
    let page = format!(r#"<!doctype html><meta charset=utf-8><title>Anarchia</title>
<body style="font-family:sans-serif;background:#1e1f22;color:#ddd;display:grid;place-items:center;height:90vh"><p id=m>Opening Google's file picker… Click the server's file, then Select.</p>
<script src="https://apis.google.com/js/api.js"></script>
<script>
gapi.load('picker', function () {{
  var view = new google.picker.DocsView(google.picker.ViewId.DOCS).setFileIds('{id}').setMode(google.picker.DocsViewMode.LIST);
  new google.picker.PickerBuilder().addView(view).setOAuthToken('{tok}').setDeveloperKey('{key}').setAppId('{app}')
    .setCallback(function (d) {{
      if (d.action === google.picker.Action.PICKED) {{ fetch('/picked?id=' + encodeURIComponent(d.docs[0].id)).then(function () {{ document.getElementById('m').textContent = 'Done. You can close this tab.'; }}); }}
      else if (d.action === google.picker.Action.CANCEL) {{ fetch('/cancel'); document.getElementById('m').textContent = 'Cancelled. You can close this tab.'; }}
    }}).build().setVisible(true);
}});
</script>"#);
    Ok(PendingPick { url: format!("http://127.0.0.1:{PICKER_PORT}/"), listener, page, file_id: file_id.to_string() })
}

impl PendingPick {
    /// Serve the page until the user picks the file (Ok), cancels, or `wait` runs out.
    pub async fn finish(self, wait: Duration) -> Result<(), BackupError> {
        tokio::time::timeout(wait, self.serve()).await.map_err(|_| BackupError::msg("the file picker timed out"))?
    }
    async fn serve(&self) -> Result<(), BackupError> {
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
                    if q.get("id").map_or(false, |v| *v == self.file_id) { return Ok(()); }
                    return Err(BackupError::msg("a different file was picked"));
                }
                "/cancel" => { let _ = sock.write_all(reply("ok", "text/plain").as_bytes()).await; return Err(BackupError::msg("cancelled")); }
                _ => { let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await; }
            }
        }
    }
}
