//! Cloud backup providers: the user's OWN Google Drive, OneDrive, Dropbox or iCloud.
//!
//! Write side ([`CloudStore`], implements `BackupStore`): one shared outbox file, overwritten in
//! place so its share link never changes, shared as "anyone with the link can VIEW". The link (and
//! the key for its outer layer) is only sent to friends you turned backups on for, inside E2E chat.
//! Each friend can only open their own entry inside it.
//!
//! iCloud has no OAuth for iCloud Drive outside Apple's own apps, so it uses CloudKit Web Services
//! instead: the file is an asset on a record in the app's CloudKit container (public database),
//! written by the signed-in Apple ID and readable by friends who know the random record name. Least-privilege scopes: the app can only
//! see files it created itself (Drive `drive.file`, OneDrive/Dropbox app folder).
//!
//! Read side ([`CloudReader`], implements `BackupReader`): downloads a friend's shared file with no
//! account at all. Only well-known provider hosts are accepted as a starting point, every redirect
//! must stay on https and on a public host.
//!
//! All traffic (uploads, downloads, token refresh) goes through the injected `Http`, which is Tor in
//! the app. Only the one-time sign-in page is opened in the normal browser.
pub mod icloud;
pub mod meter;
pub mod oauth;
pub mod picker;

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine};
use reaper_core::mailbox::Endpoint;
use reaper_node::backup::{BackupError, BackupReader, BackupStore, CloudLink, Http, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const MAX_JSON: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Hash)]
pub enum Provider { GoogleDrive, OneDrive, Dropbox, ICloud }

impl Provider {
    pub const ALL: [Provider; 4] = [Provider::GoogleDrive, Provider::OneDrive, Provider::Dropbox, Provider::ICloud];
    pub fn id(self) -> &'static str { match self { Provider::GoogleDrive => "gdrive", Provider::OneDrive => "onedrive", Provider::Dropbox => "dropbox", Provider::ICloud => "icloud" } }
    pub fn from_id(s: &str) -> Option<Provider> { Provider::ALL.into_iter().find(|p| p.id() == s) }
    pub fn label(self) -> &'static str { match self { Provider::GoogleDrive => "Google Drive", Provider::OneDrive => "OneDrive", Provider::Dropbox => "Dropbox", Provider::ICloud => "iCloud" } }
    fn token_url(self) -> &'static str {
        match self {
            Provider::GoogleDrive => "https://oauth2.googleapis.com/token",
            Provider::OneDrive => "https://login.microsoftonline.com/common/oauth2/v2.0/token",
            Provider::Dropbox => "https://api.dropboxapi.com/oauth2/token",
            Provider::ICloud => "",
        }
    }
}

/// OAuth client registrations. Each provider requires the app's publisher to register an app
/// (see README). Read from environment variables at runtime, or baked in at build time.
#[derive(Clone, Debug, Default)]
pub struct AppKeys {
    pub google_client_id: Option<String>,
    /// Google "desktop app" clients have a secret that isn't actually secret; PKCE protects the flow.
    pub google_client_secret: Option<String>,
    pub microsoft_client_id: Option<String>,
    pub dropbox_app_key: Option<String>,
    /// CloudKit container id (`iCloud.com.example.reaper`) and its web-services API token.
    pub icloud_container: Option<String>,
    pub icloud_api_token: Option<String>,
    /// `production` (default) or `development`.
    pub icloud_environment: Option<String>,
    /// Google Picker (one click to give the app access to a server's file): a browser API key
    /// and the Cloud project number. Optional.
    pub google_api_key: Option<String>,
    pub google_project_number: Option<String>,
}

impl AppKeys {
    /// Keys from a `cloud-keys.json` file (`{"google_client_id": "...", ...}`, any subset), with
    /// environment variables / build-time values filling the gaps.
    pub fn from_file_or_env(path: &std::path::Path) -> AppKeys {
        let mut k = AppKeys::from_env();
        if let Ok(b) = std::fs::read(path) {
            if let Ok(j) = serde_json::from_slice::<serde_json::Value>(&b) { k.merge_json(&j); }
        }
        k
    }

    /// Same as `from_file_or_env` but from a JSON string already in memory (the built-in
    /// `cloud-keys.json`). No temp file, so it can't fail on a read-only or odd filesystem — which
    /// is exactly the live-USB case where the keys must still produce the Google/Dropbox buttons.
    pub fn from_str_or_env(json: &str) -> AppKeys {
        let mut k = AppKeys::from_env();
        if let Ok(j) = serde_json::from_str::<serde_json::Value>(json) { k.merge_json(&j); }
        k
    }

    /// Overlay any present (non-empty, non-placeholder) fields from a parsed cloud-keys JSON.
    fn merge_json(&mut self, j: &serde_json::Value) {
        let s = |name: &str| j.get(name).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty() && !v.starts_with("PASTE")).map(String::from);
        if let Some(v) = s("google_client_id") { self.google_client_id = Some(v); }
        if let Some(v) = s("google_client_secret") { self.google_client_secret = Some(v); }
        if let Some(v) = s("microsoft_client_id") { self.microsoft_client_id = Some(v); }
        if let Some(v) = s("dropbox_app_key") { self.dropbox_app_key = Some(v); }
        if let Some(v) = s("icloud_container") { self.icloud_container = Some(v); }
        if let Some(v) = s("icloud_api_token") { self.icloud_api_token = Some(v); }
        if let Some(v) = s("icloud_environment") { self.icloud_environment = Some(v); }
        if let Some(v) = s("google_api_key") { self.google_api_key = Some(v); }
        if let Some(v) = s("google_project_number") { self.google_project_number = Some(v); }
    }

    pub fn from_env() -> AppKeys {
        // `ANARCHIA_*` (older builds used `REAPER_*`, still read).
        let get = |k: &str, built: Option<&'static str>| std::env::var(format!("ANARCHIA_{k}")).or_else(|_| std::env::var(format!("REAPER_{k}"))).ok().filter(|v| !v.trim().is_empty()).or(built.map(String::from)).filter(|v| !v.is_empty());
        AppKeys {
            google_client_id: get("GOOGLE_CLIENT_ID", option_env!("ANARCHIA_GOOGLE_CLIENT_ID").or(option_env!("REAPER_GOOGLE_CLIENT_ID"))),
            google_client_secret: get("GOOGLE_CLIENT_SECRET", option_env!("ANARCHIA_GOOGLE_CLIENT_SECRET").or(option_env!("REAPER_GOOGLE_CLIENT_SECRET"))),
            microsoft_client_id: get("MICROSOFT_CLIENT_ID", option_env!("ANARCHIA_MICROSOFT_CLIENT_ID").or(option_env!("REAPER_MICROSOFT_CLIENT_ID"))),
            dropbox_app_key: get("DROPBOX_APP_KEY", option_env!("ANARCHIA_DROPBOX_APP_KEY").or(option_env!("REAPER_DROPBOX_APP_KEY"))),
            icloud_container: get("ICLOUD_CONTAINER", option_env!("ANARCHIA_ICLOUD_CONTAINER").or(option_env!("REAPER_ICLOUD_CONTAINER"))),
            icloud_api_token: get("ICLOUD_API_TOKEN", option_env!("ANARCHIA_ICLOUD_API_TOKEN").or(option_env!("REAPER_ICLOUD_API_TOKEN"))),
            icloud_environment: get("ICLOUD_ENV", option_env!("ANARCHIA_ICLOUD_ENV").or(option_env!("REAPER_ICLOUD_ENV"))),
            google_api_key: get("GOOGLE_API_KEY", option_env!("ANARCHIA_GOOGLE_API_KEY")),
            google_project_number: get("GOOGLE_PROJECT_NUMBER", option_env!("ANARCHIA_GOOGLE_PROJECT_NUMBER")),
        }
    }
    /// (client_id, client_secret)
    pub fn client(&self, p: Provider) -> Option<(String, Option<String>)> {
        match p {
            Provider::GoogleDrive => self.google_client_id.clone().map(|id| (id, self.google_client_secret.clone())),
            Provider::OneDrive => self.microsoft_client_id.clone().map(|id| (id, None)),
            Provider::Dropbox => self.dropbox_app_key.clone().map(|id| (id, None)),
            Provider::ICloud => self.icloud().map(|c| (c.container, Some(c.token))),
        }
    }
    pub fn icloud(&self) -> Option<icloud::Ck> {
        Some(icloud::Ck { container: self.icloud_container.clone()?, token: self.icloud_api_token.clone()?, env: self.icloud_environment.clone().unwrap_or_else(|| "production".into()) })
    }
    pub fn available(&self) -> Vec<Provider> { Provider::ALL.into_iter().filter(|p| self.client(*p).is_some()).collect() }
}

/// What lives (encrypted, in the vault) inside `CloudLink::secret`.
#[derive(Clone, Serialize, Deserialize, Default, Debug)]
pub(crate) struct Secret {
    pub access: String,
    pub refresh: String,
    pub expires_at: u64,
    /// Google Drive addresses files by id: backup name -> file id.
    #[serde(default)]
    pub files: HashMap<String, String>,
}

fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

pub(crate) fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let enc = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&").into_bytes()
}
pub(crate) fn json_of(r: &HttpResponse) -> Value { serde_json::from_slice(&r.body).unwrap_or(Value::Null) }
fn fail(what: &str, r: &HttpResponse) -> BackupError {
    let detail = String::from_utf8_lossy(&r.body).chars().take(200).collect::<String>();
    if r.status == 401 { BackupError::Auth } else { BackupError::msg(format!("{what} failed (HTTP {}): {detail}", r.status)) }
}

pub type OnUpdate = Arc<dyn Fn(CloudLink) + Send + Sync>;

/// My storage at one provider.
pub struct CloudStore {
    p: Provider,
    keys: AppKeys,
    http: Arc<dyn Http>,
    label: String,
    secret: Mutex<Secret>,
    on_update: OnUpdate,
    /// Google Drive: files already moved into the Anarchia folder this run.
    tidied: std::sync::atomic::AtomicBool,
    /// Google Drive: one upload at a time per file name, so two tasks writing a NEW file at once
    /// don't both find nothing and both create it (duplicates, then lookups pick either).
    names: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl CloudStore {
    /// Rebuild from what the vault stored. `on_update` is called with new tokens/ids to persist.
    pub fn from_link(link: &CloudLink, keys: AppKeys, http: Arc<dyn Http>, on_update: OnUpdate) -> Option<Arc<CloudStore>> {
        let p = Provider::from_id(&link.provider)?;
        let secret: Secret = serde_json::from_slice(&link.secret).ok()?;
        let http = meter::Metered::wrap(http, meter::Kind::Account);
        Some(Arc::new(CloudStore { p, keys, http, label: link.account_label.clone(), secret: Mutex::new(secret), on_update, tidied: Default::default(), names: Default::default() }))
    }
    pub fn provider_kind(&self) -> Provider { self.p }

    fn persist(&self) {
        let secret = serde_json::to_vec(&*self.secret.lock().unwrap()).unwrap_or_default();
        (self.on_update)(CloudLink { provider: self.p.id().into(), account_label: self.label.clone(), secret });
    }

    async fn refresh(&self) -> Result<(), BackupError> {
        if self.p == Provider::ICloud { return Err(BackupError::Auth); } // web auth tokens can't be refreshed: sign in again
        let (cid, csec) = self.keys.client(self.p).ok_or_else(|| BackupError::msg(format!("{} isn't configured in this build", self.p.label())))?;
        let rt = self.secret.lock().unwrap().refresh.clone();
        if rt.is_empty() { return Err(BackupError::Auth); }
        let mut f = vec![("grant_type", "refresh_token"), ("refresh_token", rt.as_str()), ("client_id", cid.as_str())];
        if let Some(s) = csec.as_deref() { f.push(("client_secret", s)); }
        let r = self.http.send(HttpRequest::new("POST", self.p.token_url()).header("Content-Type", "application/x-www-form-urlencoded").body(form(&f)), MAX_JSON).await?;
        if r.status == 400 || r.status == 401 { return Err(BackupError::Auth); } // refresh token revoked
        if !r.ok() { return Err(fail("token refresh", &r)); }
        let j = json_of(&r);
        let access = j["access_token"].as_str().ok_or_else(|| BackupError::msg("token refresh: no access_token"))?.to_string();
        {
            let mut s = self.secret.lock().unwrap();
            s.access = access;
            s.expires_at = now() + j["expires_in"].as_u64().unwrap_or(3600);
            if let Some(n) = j["refresh_token"].as_str() { s.refresh = n.to_string(); } // Microsoft rotates
        }
        self.persist();
        Ok(())
    }

    /// A current access token (refreshed first if it's about to expire), e.g. for Google's file picker.
    pub async fn fresh_token(&self) -> Result<String, BackupError> {
        let stale = self.secret.lock().unwrap().expires_at <= now() + 120;
        if stale { self.refresh().await?; }
        Ok(self.secret.lock().unwrap().access.clone())
    }
    /// Authenticated request; refreshes the token when it's (nearly) expired or rejected, once.
    async fn call(&self, build: impl Fn() -> HttpRequest + Send + Sync, max: usize) -> Result<HttpResponse, BackupError> {
        if self.secret.lock().unwrap().expires_at <= now() + 60 { self.refresh().await?; }
        for attempt in 0..2 {
            let token = self.secret.lock().unwrap().access.clone();
            let r = self.http.send(build().header("Authorization", format!("Bearer {token}")), max).await?;
            if r.status == 401 && attempt == 0 { self.refresh().await?; continue; }
            return Ok(r);
        }
        unreachable!()
    }

    fn file_id(&self, name: &str) -> Option<String> { self.secret.lock().unwrap().files.get(name).cloned() }
    /// Google Drive: the id of my file `name`, looked up among this app's files if this device
    /// doesn't know it yet (e.g. after importing an account), so the SAME file (and its share link)
    /// keeps being used.
    /// Google Drive: the "Anarchia" folder everything goes in (made once; the app only sees folders it made).
    async fn gdrive_folder(&self) -> Option<String> {
        const KEY: &str = "folder:Anarchia";
        if let Some(id) = self.file_id(KEY) { return Some(id); }
        let q = "name = 'Anarchia' and mimeType = 'application/vnd.google-apps.folder' and trashed = false";
        let enc: String = q.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let url = format!("https://www.googleapis.com/drive/v3/files?q={enc}&fields=files(id)&spaces=drive");
        let r = self.call(|| HttpRequest::new("GET", url.clone()), MAX_JSON).await.ok()?;
        let found = if r.ok() { json_of(&r)["files"].as_array().and_then(|a| a.first()).and_then(|f| f["id"].as_str()).map(String::from) } else { None };
        let id = match found {
            Some(id) => id,
            None => {
                let body = json!({ "name": "Anarchia", "mimeType": "application/vnd.google-apps.folder" }).to_string();
                let r = self.call(|| HttpRequest::new("POST", "https://www.googleapis.com/drive/v3/files?fields=id").header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await.ok()?;
                if !r.ok() { return None; }
                json_of(&r)["id"].as_str()?.to_string()
            }
        };
        self.secret.lock().unwrap().files.insert(KEY.into(), id.clone());
        self.persist();
        Some(id)
    }
    /// Google Drive, once per run: move Anarchia's files that are loose in My Drive into its folder
    /// (links and comments follow the files, so nothing breaks).
    async fn gdrive_tidy(&self) {
        if self.tidied.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
        let Some(folder) = self.gdrive_folder().await else { return };
        let q = "'root' in parents and trashed = false and mimeType != 'application/vnd.google-apps.folder'";
        let enc: String = q.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let url = format!("https://www.googleapis.com/drive/v3/files?q={enc}&fields=files(id,name)&pageSize=1000&spaces=drive");
        let Ok(r) = self.call(|| HttpRequest::new("GET", url.clone()), MAX_JSON).await else { return };
        if !r.ok() { return; }
        let files: Vec<String> = json_of(&r)["files"].as_array().map(|a| a.iter()
            .filter(|f| f["name"].as_str().map_or(false, |n| n.ends_with(".bin")))
            .filter_map(|f| f["id"].as_str().map(String::from)).collect()).unwrap_or_default();
        for id in files {
            let url = format!("https://www.googleapis.com/drive/v3/files/{id}?addParents={folder}&removeParents=root&fields=id");
            let _ = self.call(|| HttpRequest::new("PATCH", url.clone()).header("Content-Type", "application/json").body(b"{}".to_vec()), MAX_JSON).await;
        }
    }
    /// Google Drive: subfolder `name` of the Anarchia folder (e.g. one per server I host).
    async fn gdrive_subfolder(&self, name: &str) -> Option<String> {
        let key = format!("folder:{name}");
        if let Some(id) = self.file_id(&key) { return Some(id); }
        let top = self.gdrive_folder().await?;
        let q = format!("name = '{name}' and mimeType = 'application/vnd.google-apps.folder' and '{top}' in parents and trashed = false");
        let enc: String = q.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let url = format!("https://www.googleapis.com/drive/v3/files?q={enc}&fields=files(id)&spaces=drive");
        let r = self.call(|| HttpRequest::new("GET", url.clone()), MAX_JSON).await.ok()?;
        // The lookup failed (not "nothing found"): don't make another folder; try again next time.
        if !r.ok() { return None; }
        let found = json_of(&r)["files"].as_array().and_then(|a| a.first()).and_then(|f| f["id"].as_str()).map(String::from);
        let id = match found {
            Some(id) => id,
            None => {
                let body = json!({ "name": name, "mimeType": "application/vnd.google-apps.folder", "parents": [top] }).to_string();
                let r = self.call(|| HttpRequest::new("POST", "https://www.googleapis.com/drive/v3/files?fields=id").header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await.ok()?;
                if !r.ok() { return None; }
                json_of(&r)["id"].as_str()?.to_string()
            }
        };
        self.secret.lock().unwrap().files.insert(key, id.clone());
        self.persist();
        Some(id)
    }
    /// Google Drive: move file `id` into `parent` (folder `fname`), once (remembered).
    async fn gdrive_move_once(&self, id: &str, fname: &str, parent: &str) {
        let key = format!("moved:{id}:{fname}");
        if self.file_id(&key).is_some() { return; }
        let Some(top) = self.gdrive_folder().await else { return };
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}?addParents={parent}&removeParents={top}&fields=id");
        if let Ok(r) = self.call(|| HttpRequest::new("PATCH", url.clone()).header("Content-Type", "application/json").body(b"{}".to_vec()), MAX_JSON).await {
            if r.ok() { self.secret.lock().unwrap().files.insert(key, "1".into()); self.persist(); }
        }
    }
    async fn gdrive_id(&self, name: &str) -> Result<Option<String>, BackupError> {
        if let Some(id) = self.file_id(name) { return Ok(Some(id)); }
        let q = format!("name = '{name}.bin' and trashed = false");
        let enc: String = q.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let url = format!("https://www.googleapis.com/drive/v3/files?q={enc}&fields=files(id)&spaces=drive");
        let r = self.call(|| HttpRequest::new("GET", url.clone()), MAX_JSON).await?;
        if !r.ok() { return Err(fail("search", &r)); }
        let Some(id) = json_of(&r)["files"].as_array().and_then(|a| a.first()).and_then(|f| f["id"].as_str()).map(String::from) else { return Ok(None) };
        self.secret.lock().unwrap().files.insert(name.into(), id.clone());
        self.persist();
        Ok(Some(id))
    }
}

impl CloudStore {
    /// Create or overwrite `name` with this file type (Google Drive; the others ignore the type).
    /// An existing Drive file switches to the type too (e.g. a bulletin that was binary becomes
    /// plain text, so it takes comments everywhere).
    async fn put_mime(&self, name: &str, data: &[u8], mime: &str, folder: Option<&str>) -> Result<(), BackupError> {
        let name = checked(name)?;
        match self.p {
            Provider::ICloud => self.ck_put(name, data).await,
            Provider::GoogleDrive => {
                let lock = self.names.lock().unwrap().entry(name.to_string()).or_default().clone();
                let _one = lock.lock().await;
                self.gdrive_tidy().await;
                // A file of its own folder (a server's): that subfolder of "Anarchia".
                let parent = match folder { Some(f) => self.gdrive_subfolder(f).await, None => self.gdrive_folder().await };
                if let Some(id) = self.gdrive_id(name).await? {
                    // Made before it had a folder of its own: moved there once (link and comments stay).
                    if let (Some(f), Some(p)) = (folder, &parent) { self.gdrive_move_once(&id, f, p).await; }
                    let url = format!("https://www.googleapis.com/upload/drive/v3/files/{id}?uploadType=media");
                    let r = self.call(|| HttpRequest::new("PATCH", url.clone()).header("Content-Type", mime).body(data.to_vec()), MAX_JSON).await?;
                    if r.ok() {
                        // The file's type, once (remembered): every bulletin re-upload used to pay
                        // one more Tor round trip for it.
                        let key = format!("mime:{id}:{mime}");
                        if mime != "application/octet-stream" && self.file_id(&key).is_none() {
                            let meta = format!("https://www.googleapis.com/drive/v3/files/{id}?fields=id");
                            let body = json!({ "mimeType": mime }).to_string();
                            if let Ok(m) = self.call(|| HttpRequest::new("PATCH", meta.clone()).header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await {
                                if m.ok() { self.secret.lock().unwrap().files.insert(key, "1".into()); self.persist(); }
                            }
                        }
                        return Ok(());
                    }
                    if r.status != 404 { return Err(fail("upload", &r)); }
                    self.secret.lock().unwrap().files.remove(name); // deleted on the web: recreate
                }
                let boundary = format!("reaper{:016x}", rand::random::<u64>());
                // In the Anarchia folder, or its own subfolder (My Drive's top level if it couldn't be made).
                let meta = match parent {
                    Some(f) => json!({ "name": format!("{name}.bin"), "mimeType": mime, "parents": [f] }),
                    None => json!({ "name": format!("{name}.bin"), "mimeType": mime }),
                }.to_string();
                let mut body = format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
                body.extend_from_slice(data);
                body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
                let r = self.call(|| HttpRequest::new("POST", "https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart&fields=id")
                    .header("Content-Type", format!("multipart/related; boundary={boundary}")).body(body.clone()), MAX_JSON).await?;
                if !r.ok() { return Err(fail("upload", &r)); }
                let id = json_of(&r)["id"].as_str().ok_or_else(|| BackupError::msg("upload: no file id"))?.to_string();
                self.secret.lock().unwrap().files.insert(name.into(), id);
                self.persist();
                Ok(())
            }
            Provider::OneDrive => {
                let url = format!("https://graph.microsoft.com/v1.0/me/drive/special/approot:/{name}.bin:/content");
                let r = self.call(|| HttpRequest::new("PUT", url.clone()).header("Content-Type", "application/octet-stream").body(data.to_vec()), MAX_JSON).await?;
                if r.ok() { Ok(()) } else { Err(fail("upload", &r)) }
            }
            Provider::Dropbox => {
                let arg = json!({ "path": format!("/{name}.bin"), "mode": "overwrite", "mute": true }).to_string();
                let r = self.call(|| HttpRequest::new("POST", "https://content.dropboxapi.com/2/files/upload")
                    .header("Dropbox-API-Arg", arg.clone()).header("Content-Type", "application/octet-stream").body(data.to_vec()), MAX_JSON).await?;
                if r.ok() { Ok(()) } else { Err(fail("upload", &r)) }
            }
        }
    }
}

fn checked(name: &str) -> Result<&str, BackupError> {
    if !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) { Ok(name) } else { Err(BackupError::msg("bad backup name")) }
}

#[async_trait]
impl BackupStore for CloudStore {
    fn provider(&self) -> String { self.p.id().into() }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), BackupError> { self.put_mime(name, data, "application/octet-stream", None).await }
    async fn put_text(&self, name: &str, data: &[u8]) -> Result<(), BackupError> { self.put_mime(name, data, "text/plain", None).await }
    async fn put_text_in(&self, folder: &str, name: &str, data: &[u8]) -> Result<(), BackupError> { self.put_mime(name, data, "text/plain", Some(checked(folder)?)).await }

    async fn share_commentable(&self, name: &str) -> Result<Endpoint, BackupError> {
        if self.p != Provider::GoogleDrive { return self.share(name).await; }
        let name = checked(name)?;
        // (A new device finds the file by name: the same file, the same link.)
        let id = self.gdrive_id(name).await?.ok_or_else(|| BackupError::msg("file not uploaded yet"))?;
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}/permissions?fields=id");
        // "Anyone with the link can comment" (also upgrades a file shared read-only before).
        let body = json!({ "role": "commenter", "type": "anyone", "allowFileDiscovery": false }).to_string();
        let r = self.call(|| HttpRequest::new("POST", url.clone()).header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
        if !r.ok() { return Err(fail("share", &r)); }
        Ok(Endpoint { provider: self.p.id().into(), locator: id })
    }
    async fn comments(&self, name: &str) -> Result<Vec<(String, String)>, BackupError> {
        if self.p != Provider::GoogleDrive { return Ok(vec![]); }
        let Some(id) = self.file_id(checked(name)?) else { return Ok(vec![]) };
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}/comments?fields=comments(id,content)&pageSize=100");
        let r = self.call(|| HttpRequest::new("GET", url.clone()), 4 * MAX_JSON).await?;
        if !r.ok() { return Err(fail("read comments", &r)); }
        Ok(json_of(&r)["comments"].as_array().map(|a| a.iter().filter_map(|c| Some((c["id"].as_str()?.to_string(), c["content"].as_str()?.to_string()))).collect()).unwrap_or_default())
    }
    async fn delete_comment(&self, name: &str, cid: &str) -> Result<(), BackupError> {
        if self.p != Provider::GoogleDrive { return Ok(()); }
        let Some(id) = self.file_id(checked(name)?) else { return Ok(()) };
        if !cid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return Ok(()); }
        let url = format!("https://www.googleapis.com/drive/v3/files/{id}/comments/{cid}");
        let r = self.call(|| HttpRequest::new("DELETE", url.clone()), MAX_JSON).await?;
        if r.ok() || r.status == 404 { Ok(()) } else { Err(fail("delete comment", &r)) }
    }
    async fn comments_on(&self, ep: &Endpoint, since: Option<&str>) -> Result<Vec<(String, String, String)>, BackupError> {
        if self.p != Provider::GoogleDrive || ep.provider != Provider::GoogleDrive.id() { return Ok(vec![]); }
        if !ep.locator.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return Err(BackupError::msg("bad link")); }
        let enc = |s: &str| -> String { s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect() };
        let mut out = vec![];
        let mut page: Option<String> = None;
        // Only what changed since the last read: cheap even with thousands of comments.
        for _ in 0..100 {
            let mut url = format!("https://www.googleapis.com/drive/v3/files/{}/comments?fields=comments(id,content,modifiedTime,deleted),nextPageToken&pageSize=100", ep.locator);
            if let Some(s) = since { url.push_str(&format!("&startModifiedTime={}", enc(s))); }
            if let Some(p) = &page { url.push_str(&format!("&pageToken={}", enc(p))); }
            let r = self.call(|| HttpRequest::new("GET", url.clone()), 4 * MAX_JSON).await?;
            if !r.ok() { return Err(fail("read comments", &r)); }
            let j = json_of(&r);
            for c in j["comments"].as_array().cloned().unwrap_or_default() {
                if c["deleted"].as_bool() == Some(true) { continue; }
                if let (Some(id), Some(t), Some(m)) = (c["id"].as_str(), c["content"].as_str(), c["modifiedTime"].as_str()) { out.push((id.to_string(), t.to_string(), m.to_string())); }
            }
            page = j["nextPageToken"].as_str().map(String::from);
            if page.is_none() { break; }
        }
        out.sort_by(|a, b| a.2.cmp(&b.2));
        Ok(out)
    }

    async fn comment_on(&self, ep: &Endpoint, text: &str) -> Result<(), BackupError> {
        if self.p != Provider::GoogleDrive || ep.provider != Provider::GoogleDrive.id() { return Err(BackupError::msg("comments need Google Drive on both sides")); }
        if !ep.locator.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return Err(BackupError::msg("bad link")); }
        let url = format!("https://www.googleapis.com/drive/v3/files/{}/comments?fields=id", ep.locator);
        let body = json!({ "content": text }).to_string();
        let r = self.call(|| HttpRequest::new("POST", url.clone()).header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
        if r.ok() { Ok(()) } else { Err(fail("comment (re-link Google Drive to allow it)", &r)) }
    }

    async fn share(&self, name: &str) -> Result<Endpoint, BackupError> {
        let name = checked(name)?;
        let locator = match self.p {
            // Public-database records are readable with the app's API token by anyone who knows the name.
            Provider::ICloud => { let ck = self.ck()?; icloud::locator(&ck, name) }
            Provider::GoogleDrive => {
                let id = self.file_id(name).ok_or_else(|| BackupError::msg("file not uploaded yet"))?;
                let url = format!("https://www.googleapis.com/drive/v3/files/{id}/permissions?fields=id");
                let body = json!({ "role": "reader", "type": "anyone", "allowFileDiscovery": false }).to_string();
                let r = self.call(|| HttpRequest::new("POST", url.clone()).header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
                if !r.ok() { return Err(fail("share", &r)); }
                id
            }
            Provider::OneDrive => {
                let url = format!("https://graph.microsoft.com/v1.0/me/drive/special/approot:/{name}.bin:/createLink");
                let body = json!({ "type": "view", "scope": "anonymous" }).to_string();
                let r = self.call(|| HttpRequest::new("POST", url.clone()).header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
                if !r.ok() { return Err(fail("share (your account may not allow anonymous view links)", &r)); }
                json_of(&r)["link"]["webUrl"].as_str().ok_or_else(|| BackupError::msg("share: no link"))?.to_string()
            }
            Provider::Dropbox => {
                let path = format!("/{name}.bin");
                let body = json!({ "path": path, "settings": { "requested_visibility": "public", "audience": "public", "access": "viewer" } }).to_string();
                let r = self.call(|| HttpRequest::new("POST", "https://api.dropboxapi.com/2/sharing/create_shared_link_with_settings").header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
                let j = json_of(&r);
                if r.ok() { j["url"].as_str().map(String::from) }
                else if r.status == 409 { j["error"]["shared_link_already_exists"]["metadata"]["url"].as_str().map(String::from) }
                else { return Err(fail("share", &r)); }
                .ok_or_else(|| BackupError::msg("share: no link"))?
            }
        };
        Ok(Endpoint { provider: self.p.id().into(), locator })
    }

    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, BackupError> {
        let name = checked(name)?;
        const MAX: usize = 64 * 1024 * 1024;
        let r = match self.p {
            Provider::ICloud => return Err(BackupError::msg("iCloud can't read files back yet")),
            Provider::GoogleDrive => {
                // A new device doesn't know the file id yet: look it up among the files this app made.
                let Some(id) = self.gdrive_id(name).await? else { return Ok(None) };
                let url = format!("https://www.googleapis.com/drive/v3/files/{id}?alt=media");
                self.call(|| HttpRequest::new("GET", url.clone()), MAX).await?
            }
            Provider::OneDrive => {
                let url = format!("https://graph.microsoft.com/v1.0/me/drive/special/approot:/{name}.bin:/content");
                let r = self.call(|| HttpRequest::new("GET", url.clone()), MAX).await?;
                // OneDrive answers with a redirect to a pre-signed download link.
                match (r.status, r.header("location").map(String::from)) {
                    (300..=399, Some(loc)) if loc.starts_with("https://") => self.http.send(HttpRequest::new("GET", loc), MAX).await?,
                    _ => r,
                }
            }
            Provider::Dropbox => {
                let arg = json!({ "path": format!("/{name}.bin") }).to_string();
                let r = self.call(|| HttpRequest::new("POST", "https://content.dropboxapi.com/2/files/download").header("Dropbox-API-Arg", arg.clone()), MAX).await?;
                if r.status == 409 && String::from_utf8_lossy(&r.body).contains("not_found") { return Ok(None); }
                r
            }
        };
        if r.status == 404 { return Ok(None); }
        if r.ok() { Ok(Some(r.body)) } else { Err(fail("download", &r)) }
    }

    async fn wipe_all(&self, keep: &[&str]) -> Result<usize, BackupError> {
        let kept = |n: &str| { let n = n.strip_suffix(".bin").unwrap_or(n); keep.contains(&n) };
        let mut n = 0;
        match self.p {
            Provider::ICloud => {
                for name in self.ck_list().await? { if !kept(&name) { self.ck_remove(&name).await?; n += 1; } }
            }
            Provider::GoogleDrive => {
                // drive.file: the listing holds only files and folders this app made.
                let (mut items, mut page): (Vec<(String, String, bool)>, Option<String>) = (vec![], None);
                for _ in 0..200 {
                    let mut url = "https://www.googleapis.com/drive/v3/files?q=trashed%20%3D%20false&pageSize=1000&fields=nextPageToken,files(id,name,mimeType)".to_string();
                    if let Some(p) = &page { url.push_str(&format!("&pageToken={}", p.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>())); }
                    let r = self.call(|| HttpRequest::new("GET", url.clone()), MAX_JSON * 16).await?;
                    if !r.ok() { return Err(fail("list", &r)); }
                    let j = json_of(&r);
                    for f in j["files"].as_array().into_iter().flatten() {
                        let (Some(id), Some(name)) = (f["id"].as_str(), f["name"].as_str()) else { continue };
                        items.push((id.into(), name.into(), f["mimeType"].as_str() == Some("application/vnd.google-apps.folder")));
                    }
                    page = j["nextPageToken"].as_str().map(String::from);
                    if page.is_none() { break; }
                }
                // Files first, then folders (the top "Anarchia" folder stays: the kept file is in it).
                items.sort_by_key(|(_, _, folder)| *folder);
                for (id, name, folder) in items {
                    if kept(&name) || (folder && name == "Anarchia") { continue; }
                    let url = format!("https://www.googleapis.com/drive/v3/files/{id}");
                    let r = self.call(|| HttpRequest::new("DELETE", url.clone()), MAX_JSON).await?;
                    if !(r.ok() || r.status == 404) { return Err(fail("delete", &r)); }
                    n += 1;
                }
                let mut s = self.secret.lock().unwrap();
                s.files.retain(|k, _| keep.contains(&k.as_str()) || k == "folder:Anarchia");
                drop(s); self.persist();
            }
            Provider::OneDrive => {
                let mut url = Some("https://graph.microsoft.com/v1.0/me/drive/special/approot/children?$select=id,name&$top=999".to_string());
                let mut items: Vec<(String, String)> = vec![];
                while let Some(u) = url.take() {
                    let r = self.call(|| HttpRequest::new("GET", u.clone()), MAX_JSON * 16).await?;
                    if !r.ok() { return Err(fail("list", &r)); }
                    let j = json_of(&r);
                    for f in j["value"].as_array().into_iter().flatten() { if let (Some(id), Some(name)) = (f["id"].as_str(), f["name"].as_str()) { items.push((id.into(), name.into())); } }
                    url = j["@odata.nextLink"].as_str().filter(|l| l.starts_with("https://graph.microsoft.com/")).map(String::from);
                }
                for (id, name) in items {
                    if kept(&name) { continue; }
                    let url = format!("https://graph.microsoft.com/v1.0/me/drive/items/{id}");
                    let r = self.call(|| HttpRequest::new("DELETE", url.clone()), MAX_JSON).await?;
                    if !(r.ok() || r.status == 404) { return Err(fail("delete", &r)); }
                    n += 1;
                }
            }
            Provider::Dropbox => {
                let mut names: Vec<String> = vec![];
                let r = self.call(|| HttpRequest::new("POST", "https://api.dropboxapi.com/2/files/list_folder").header("Content-Type", "application/json").body(json!({ "path": "" }).to_string()), MAX_JSON * 16).await?;
                if !r.ok() { return Err(fail("list", &r)); }
                let mut j = json_of(&r);
                for _ in 0..200 {
                    names.extend(j["entries"].as_array().into_iter().flatten().filter_map(|e| e["path_lower"].as_str().map(String::from)));
                    if j["has_more"].as_bool() != Some(true) { break; }
                    let cursor = j["cursor"].as_str().unwrap_or("").to_string();
                    let r = self.call(|| HttpRequest::new("POST", "https://api.dropboxapi.com/2/files/list_folder/continue").header("Content-Type", "application/json").body(json!({ "cursor": cursor }).to_string()), MAX_JSON * 16).await?;
                    if !r.ok() { return Err(fail("list", &r)); }
                    j = json_of(&r);
                }
                for path in names {
                    if kept(path.trim_start_matches('/')) { continue; }
                    let body = json!({ "path": path }).to_string();
                    let r = self.call(|| HttpRequest::new("POST", "https://api.dropboxapi.com/2/files/delete_v2").header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
                    if !(r.ok() || (r.status == 409 && String::from_utf8_lossy(&r.body).contains("not_found"))) { return Err(fail("delete", &r)); }
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    async fn remove(&self, name: &str) -> Result<(), BackupError> {
        let name = checked(name)?;
        let r = match self.p {
            Provider::ICloud => return self.ck_remove(name).await,
            Provider::GoogleDrive => {
                let Some(id) = self.file_id(name) else { return Ok(()) };
                let url = format!("https://www.googleapis.com/drive/v3/files/{id}");
                let r = self.call(|| HttpRequest::new("DELETE", url.clone()), MAX_JSON).await?;
                if r.ok() || r.status == 404 { self.secret.lock().unwrap().files.remove(name); self.persist(); }
                r
            }
            Provider::OneDrive => {
                let url = format!("https://graph.microsoft.com/v1.0/me/drive/special/approot:/{name}.bin");
                self.call(|| HttpRequest::new("DELETE", url.clone()), MAX_JSON).await?
            }
            Provider::Dropbox => {
                let body = json!({ "path": format!("/{name}.bin") }).to_string();
                let r = self.call(|| HttpRequest::new("POST", "https://api.dropboxapi.com/2/files/delete_v2").header("Content-Type", "application/json").body(body.clone()), MAX_JSON).await?;
                if r.status == 409 && String::from_utf8_lossy(&r.body).contains("not_found") { return Ok(()); }
                r
            }
        };
        if r.ok() || r.status == 404 { Ok(()) } else { Err(fail("delete", &r)) }
    }
}

/// Downloads friends' shared files. Needs no account.
pub struct CloudReader { http: Arc<dyn Http>, google_key: Option<String> }

impl CloudReader {
    pub fn new(http: Arc<dyn Http>) -> Arc<Self> { Arc::new(Self { http: meter::Metered::wrap(http, meter::Kind::Public), google_key: None }) }
    /// Also able to see that a Google Drive file shared with "anyone with the link" has new
    /// comments (the app's API key, no account): the phone's background check uses it.
    pub fn with_google_key(http: Arc<dyn Http>, key: Option<String>) -> Arc<Self> { Arc::new(Self { http: meter::Metered::wrap(http, meter::Kind::Public), google_key: key }) }

    /// Turn a friend-supplied endpoint into a download URL, refusing anything that isn't a
    /// well-formed link at the provider it claims to be.
    pub fn download_url(ep: &Endpoint) -> Result<String, BackupError> {
        let bad = || BackupError::msg("friend sent an invalid backup link");
        let l = ep.locator.trim();
        if l.len() > 512 || l.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) { return Err(bad()); }
        match Provider::from_id(&ep.provider).ok_or_else(bad)? {
            Provider::ICloud => { let (ck, rec) = icloud::parse_locator(l).ok_or_else(bad)?; Ok(ck.url("records/lookup", None) + &format!("#{rec}")) }
            Provider::GoogleDrive => {
                if l.len() < 10 || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') { return Err(bad()); }
                Ok(format!("https://drive.usercontent.google.com/download?id={l}&export=download&confirm=t"))
            }
            Provider::OneDrive => {
                if !(l.starts_with("https://1drv.ms/") || l.starts_with("https://onedrive.live.com/")) { return Err(bad()); }
                Ok(format!("https://api.onedrive.com/v1.0/shares/u!{}/root/content", B64URL.encode(l)))
            }
            Provider::Dropbox => {
                let rest = l.strip_prefix("https://www.dropbox.com/").ok_or_else(bad)?;
                let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
                let mut q: Vec<&str> = query.split('&').filter(|p| !p.is_empty() && !p.starts_with("dl=")).collect();
                q.push("dl=1");
                Ok(format!("https://dl.dropboxusercontent.com/{path}?{}", q.join("&")))
            }
        }
    }
}

#[async_trait]
impl BackupReader for CloudReader {
    async fn fetch(&self, ep: &Endpoint, max_bytes: usize) -> Result<Option<Vec<u8>>, BackupError> {
        if ep.provider == Provider::ICloud.id() { return icloud::fetch(&*self.http, &ep.locator, max_bytes).await; }
        let mut url = Self::download_url(ep)?;
        for _ in 0..6 {
            if !url.starts_with("https://") { return Err(BackupError::msg("backup link redirected off https")); }
            reaper_core::linkpreview::check_public_url(&url).map_err(|_| BackupError::msg("backup link redirected to a private address"))?;
            let r = self.http.send(HttpRequest::new("GET", url.clone()), max_bytes).await?;
            match r.status {
                200..=299 => return Ok(Some(r.body)),
                301 | 302 | 303 | 307 | 308 => {
                    let loc = r.header("location").ok_or_else(|| BackupError::msg("redirect without location"))?;
                    url = reaper_core::linkpreview::resolve(&url, loc);
                }
                404 | 410 => return Ok(None), // removed: friend turned it off, or nothing uploaded yet
                s => return Err(BackupError::msg(format!("download failed (HTTP {s})"))),
            }
        }
        Err(BackupError::msg("too many redirects"))
    }

    /// Fetch one byte range with an HTTP `Range` request, so a big file (a bulletin with embedded
    /// images, or a cloud attachment) is pulled a window at a time and never held whole in memory.
    async fn fetch_range(&self, ep: &Endpoint, start: u64, len: usize) -> Result<Option<Vec<u8>>, BackupError> {
        if ep.provider == Provider::ICloud.id() {
            // CloudKit has no plain Range GET here: fall back to whole-file fetch + slice.
            let end = start.saturating_add(len as u64);
            return Ok(icloud::fetch(&*self.http, &ep.locator, end as usize).await?.map(|d| {
                let s = (start as usize).min(d.len());
                d[s..s.saturating_add(len).min(d.len())].to_vec()
            }));
        }
        let mut url = Self::download_url(ep)?;
        let cap = len + 256; // the range itself, plus a little slack for headers/short reads
        let range = format!("bytes={}-{}", start, start.saturating_add(len as u64).saturating_sub(1));
        for _ in 0..6 {
            if !url.starts_with("https://") { return Err(BackupError::msg("backup link redirected off https")); }
            reaper_core::linkpreview::check_public_url(&url).map_err(|_| BackupError::msg("backup link redirected to a private address"))?;
            let r = self.http.send(HttpRequest::new("GET", url.clone()).header("Range", range.clone()), cap).await?;
            match r.status {
                206 => { let mut b = r.body; b.truncate(len); return Ok(Some(b)); }
                200 => {
                    // The server ignored Range and sent from the start. Only safe when we wanted the
                    // start anyway; otherwise refuse rather than return the wrong bytes.
                    if start == 0 { let mut b = r.body; b.truncate(len); return Ok(Some(b)); }
                    return Err(BackupError::msg("cloud provider doesn't support ranged downloads"));
                }
                301 | 302 | 303 | 307 | 308 => {
                    let loc = r.header("location").ok_or_else(|| BackupError::msg("redirect without location"))?;
                    url = reaper_core::linkpreview::resolve(&url, loc);
                }
                404 | 410 => return Ok(None),
                s => return Err(BackupError::msg(format!("ranged download failed (HTTP {s})"))),
            }
        }
        Err(BackupError::msg("too many redirects"))
    }
    /// Google Drive only, with the app's API key: the newest comment's time. Google may want a
    /// signed-in account for this; then it fails and the check just doesn't see comments.
    async fn newest_comment(&self, ep: &Endpoint) -> Result<Option<String>, BackupError> {
        let Some(key) = self.google_key.as_deref() else { return Ok(None) };
        if ep.provider != Provider::GoogleDrive.id() { return Ok(None); }
        if !ep.locator.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return Err(BackupError::msg("bad link")); }
        if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return Ok(None); }
        let url = format!("https://www.googleapis.com/drive/v3/files/{}/comments?fields=comments(modifiedTime,deleted)&pageSize=100&key={key}", ep.locator);
        let r = self.http.send(HttpRequest::new("GET", url), 4 * MAX_JSON).await?;
        if !r.ok() { return Err(fail("read comments", &r)); }
        Ok(json_of(&r)["comments"].as_array().and_then(|a| a.iter().filter(|c| c["deleted"].as_bool() != Some(true)).filter_map(|c| c["modifiedTime"].as_str().map(String::from)).max()))
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    /// Scripted HTTP: (method, url prefix) -> queue of responses. Records every request.
    #[derive(Default)]
    pub struct MockHttp { pub routes: Mutex<Vec<(String, String, HttpResponse)>>, pub log: Mutex<Vec<HttpRequest>> }
    impl MockHttp {
        pub fn new() -> Arc<Self> { Arc::new(Self::default()) }
        pub fn on(&self, method: &str, prefix: &str, status: u16, body: &str) {
            self.routes.lock().unwrap().push((method.into(), prefix.into(), HttpResponse { status, headers: vec![], body: body.as_bytes().to_vec() }));
        }
        pub fn on_redirect(&self, method: &str, prefix: &str, to: &str) {
            self.routes.lock().unwrap().push((method.into(), prefix.into(), HttpResponse { status: 302, headers: vec![("location".into(), to.into())], body: vec![] }));
        }
        pub fn requests(&self) -> Vec<HttpRequest> { self.log.lock().unwrap().clone() }
    }
    #[async_trait]
    impl Http for MockHttp {
        async fn send(&self, req: HttpRequest, _max: usize) -> Result<HttpResponse, BackupError> {
            self.log.lock().unwrap().push(req.clone());
            let mut routes = self.routes.lock().unwrap();
            let i = routes.iter().position(|(m, p, _)| *m == req.method && req.url.starts_with(p.as_str()))
                .ok_or_else(|| BackupError::msg(format!("no mock for {} {}", req.method, req.url)))?;
            Ok(routes.remove(i).2)
        }
    }
    pub fn link(p: Provider, expires_at: u64) -> CloudLink {
        let s = Secret { access: "AT".into(), refresh: "RT".into(), expires_at, files: HashMap::new() };
        CloudLink { provider: p.id().into(), account_label: "me".into(), secret: serde_json::to_vec(&s).unwrap() }
    }
    pub fn keys() -> AppKeys {
        AppKeys { google_api_key: None, google_project_number: None, google_client_id: Some("gid".into()), google_client_secret: Some("gsec".into()), microsoft_client_id: Some("mid".into()), dropbox_app_key: Some("dkey".into()),
            icloud_container: Some("iCloud.com.example.reaper".into()), icloud_api_token: Some("apitok".into()), icloud_environment: None }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    fn store(p: Provider, http: &Arc<MockHttp>, saved: &Arc<Mutex<Vec<CloudLink>>>, exp: u64) -> Arc<CloudStore> {
        let s = saved.clone();
        CloudStore::from_link(&link(p, exp), keys(), http.clone(), Arc::new(move |l| s.lock().unwrap().push(l))).unwrap()
    }
    const NAME: &str = "0123456789abcdef0123456789abcdef";

    /// A server's files (its bulletin, its comment boards) go in a folder of their own inside the
    /// Anarchia folder; one made before that is moved there once.
    #[tokio::test]
    async fn google_drive_server_files_go_in_their_own_folder() {
        const SERVER: &str = "00112233445566778899aabbccddeeff";
        const OLD: &str = "fedcba9876543210fedcba9876543210";
        let (http, saved) = (MockHttp::new(), Arc::new(Mutex::new(vec![])));
        let s = store(Provider::GoogleDrive, &http, &saved, now() + 3600);
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[{"id":"FOLDER1"}]}"#); // the Anarchia folder
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[]}"#); // nothing loose in My Drive
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[]}"#); // no server folder yet
        http.on("POST", "https://www.googleapis.com/drive/v3/files?fields=id", 200, r#"{"id":"SUB1"}"#);
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[]}"#); // the file isn't there yet
        http.on("POST", "https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart", 200, r#"{"id":"FILE1"}"#);
        s.put_text_in(SERVER, NAME, b"board").await.unwrap();
        let reqs = http.requests();
        let made = reqs.iter().find(|r| r.method == "POST" && r.url.starts_with("https://www.googleapis.com/drive/v3/files?fields=id")).expect("folder made");
        let body = String::from_utf8_lossy(&made.body);
        assert!(body.contains(SERVER) && body.contains(r#""parents":["FOLDER1"]"#), "the server's folder, inside Anarchia: {body}");
        assert!(reqs.iter().any(|r| r.url.contains("uploadType=multipart") && String::from_utf8_lossy(&r.body).contains(r#""parents":["SUB1"]"#)), "the file goes in the server's folder");
        // A file from before (in the Anarchia folder): moved into the server's folder, once.
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[{"id":"OLD1"}]}"#);
        http.on("PATCH", "https://www.googleapis.com/drive/v3/files/OLD1?addParents=SUB1&removeParents=FOLDER1", 200, "{}");
        http.on("PATCH", "https://www.googleapis.com/upload/drive/v3/files/OLD1", 200, "{}");
        http.on("PATCH", "https://www.googleapis.com/drive/v3/files/OLD1?fields=id", 200, "{}");
        s.put_text_in(SERVER, OLD, b"bulletin").await.unwrap();
        http.on("PATCH", "https://www.googleapis.com/upload/drive/v3/files/OLD1", 200, "{}");
        http.on("PATCH", "https://www.googleapis.com/drive/v3/files/OLD1?fields=id", 200, "{}");
        s.put_text_in(SERVER, OLD, b"bulletin 2").await.unwrap();
        let moves = http.requests().iter().filter(|r| r.url.contains("OLD1?addParents=SUB1")).count();
        assert_eq!(moves, 1, "moved once");
    }

    #[tokio::test]
    async fn google_drive_create_then_overwrite_same_file_and_share() {
        let (http, saved) = (MockHttp::new(), Arc::new(Mutex::new(vec![])));
        let s = store(Provider::GoogleDrive, &http, &saved, now() + 3600);
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[{"id":"FOLDER1"}]}"#); // the Anarchia folder
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[{"id":"LOOSE1","name":"aaaa.bin"},{"id":"OTHER","name":"holiday.jpg"}]}"#); // loose in My Drive
        http.on("PATCH", "https://www.googleapis.com/drive/v3/files/LOOSE1?addParents=FOLDER1&removeParents=root", 200, "{}");
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[]}"#); // not there yet
        http.on("POST", "https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart", 200, r#"{"id":"FILEid_123456"}"#);
        s.put(NAME, b"v1").await.unwrap();
        let reqs = http.requests();
        assert!(reqs.iter().any(|r| r.method == "PATCH" && r.url.contains("LOOSE1?addParents=FOLDER1")), "Anarchia's loose file moved into the folder");
        assert!(!reqs.iter().any(|r| r.url.contains("OTHER")), "anything that isn't Anarchia's is left alone");
        assert!(reqs.iter().any(|r| r.method == "POST" && String::from_utf8_lossy(&r.body).contains(r#""parents":["FOLDER1"]"#)), "new files go in the folder");
        http.on("PATCH", "https://www.googleapis.com/upload/drive/v3/files/FILEid_123456", 200, "{}");
        s.put(NAME, b"v2").await.unwrap();
        http.on("POST", "https://www.googleapis.com/drive/v3/files/FILEid_123456/permissions", 200, r#"{"id":"anyoneWithLink"}"#);
        let ep = s.share(NAME).await.unwrap();
        assert_eq!((ep.provider.as_str(), ep.locator.as_str()), ("gdrive", "FILEid_123456"));
        let reqs = http.requests();
        assert!(reqs.iter().all(|r| r.headers.iter().any(|(k, v)| k == "Authorization" && v == "Bearer AT")));
        let perm = reqs.iter().find(|r| r.url.contains("/permissions")).unwrap();
        assert!(String::from_utf8_lossy(&perm.body).contains(r#""type":"anyone""#) && String::from_utf8_lossy(&perm.body).contains(r#""role":"reader""#));
        assert!(saved.lock().unwrap().last().unwrap().secret.windows(13).any(|w| w == b"FILEid_123456"), "file id persisted to vault");
        http.on("DELETE", "https://www.googleapis.com/drive/v3/files/FILEid_123456", 204, "");
        s.remove(NAME).await.unwrap();
    }

    /// A new device (an imported account) finds the existing file by name: same file, same share
    /// link, and it can read it back.
    #[tokio::test]
    async fn google_drive_new_device_finds_the_same_file() {
        let (http, saved) = (MockHttp::new(), Arc::new(Mutex::new(vec![])));
        let s = store(Provider::GoogleDrive, &http, &saved, now() + 3600);
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[{"id":"FOLDER1"}]}"#); // the folder
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[]}"#); // nothing loose
        http.on("GET", "https://www.googleapis.com/drive/v3/files?q=", 200, r#"{"files":[{"id":"OLDfile_987"}]}"#);
        http.on("PATCH", "https://www.googleapis.com/upload/drive/v3/files/OLDfile_987", 200, "{}");
        s.put(NAME, b"v2").await.unwrap();
        assert!(!http.requests().iter().any(|r| r.method == "POST"), "no duplicate file");
        http.on("GET", "https://www.googleapis.com/drive/v3/files/OLDfile_987?alt=media", 200, "v2");
        assert_eq!(s.get(NAME).await.unwrap().as_deref(), Some(&b"v2"[..]));
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_first_and_401_retries_once() {
        let (http, saved) = (MockHttp::new(), Arc::new(Mutex::new(vec![])));
        let s = store(Provider::OneDrive, &http, &saved, 0); // expired
        http.on("POST", "https://login.microsoftonline.com/common/oauth2/v2.0/token", 200, r#"{"access_token":"NEW","expires_in":3600,"refresh_token":"RT2"}"#);
        http.on("PUT", "https://graph.microsoft.com/v1.0/me/drive/special/approot:/", 401, "");
        http.on("POST", "https://login.microsoftonline.com/common/oauth2/v2.0/token", 200, r#"{"access_token":"NEWER","expires_in":3600}"#);
        http.on("PUT", "https://graph.microsoft.com/v1.0/me/drive/special/approot:/", 201, "{}");
        s.put(NAME, b"x").await.unwrap();
        let r = http.requests();
        assert_eq!(r.len(), 4);
        assert!(String::from_utf8_lossy(&r[0].body).contains("grant_type=refresh_token&refresh_token=RT&client_id=mid"));
        assert!(r[3].headers.iter().any(|(_, v)| v == "Bearer NEWER"));
        assert!(String::from_utf8_lossy(&saved.lock().unwrap().last().unwrap().secret).contains("RT2"), "rotated refresh token kept");
    }

    #[tokio::test]
    async fn revoked_refresh_token_reports_auth() {
        let (http, saved) = (MockHttp::new(), Arc::new(Mutex::new(vec![])));
        let s = store(Provider::Dropbox, &http, &saved, 0);
        http.on("POST", "https://api.dropboxapi.com/oauth2/token", 400, r#"{"error":"invalid_grant"}"#);
        assert!(matches!(s.put(NAME, b"x").await, Err(BackupError::Auth)));
    }

    #[tokio::test]
    async fn dropbox_upload_overwrites_and_existing_link_is_reused() {
        let (http, saved) = (MockHttp::new(), Arc::new(Mutex::new(vec![])));
        let s = store(Provider::Dropbox, &http, &saved, now() + 3600);
        http.on("POST", "https://content.dropboxapi.com/2/files/upload", 200, "{}");
        s.put(NAME, b"x").await.unwrap();
        let arg = http.requests()[0].headers.iter().find(|(k, _)| k == "Dropbox-API-Arg").unwrap().1.clone();
        assert!(arg.contains(r#""mode":"overwrite""#) && arg.contains(&format!("/{NAME}.bin")));
        http.on("POST", "https://api.dropboxapi.com/2/sharing/create_shared_link_with_settings", 409,
            r#"{"error":{".tag":"shared_link_already_exists","shared_link_already_exists":{"metadata":{"url":"https://www.dropbox.com/scl/fi/abc/f.bin?rlkey=k&dl=0"}}}}"#);
        let ep = s.share(NAME).await.unwrap();
        assert_eq!(ep.locator, "https://www.dropbox.com/scl/fi/abc/f.bin?rlkey=k&dl=0");
        http.on("POST", "https://api.dropboxapi.com/2/files/delete_v2", 409, r#"{"error_summary":"path_lookup/not_found/"}"#);
        s.remove(NAME).await.unwrap();
    }

    #[test]
    fn reader_urls_are_built_and_foreign_links_refused() {
        let ep = |p: &str, l: &str| Endpoint { provider: p.into(), locator: l.into() };
        assert_eq!(CloudReader::download_url(&ep("gdrive", "FILEid_123456")).unwrap(), "https://drive.usercontent.google.com/download?id=FILEid_123456&export=download&confirm=t");
        assert_eq!(CloudReader::download_url(&ep("dropbox", "https://www.dropbox.com/scl/fi/abc/f.bin?rlkey=k&dl=0")).unwrap(), "https://dl.dropboxusercontent.com/scl/fi/abc/f.bin?rlkey=k&dl=1");
        assert!(CloudReader::download_url(&ep("onedrive", "https://1drv.ms/u/s!abc")).unwrap().starts_with("https://api.onedrive.com/v1.0/shares/u!aHR0cHM6Ly8xZHJ2Lm1zL3Uvcy"));
        for (p, l) in [("gdrive", "../../etc"), ("gdrive", "id&x=1"), ("dropbox", "https://evil.example/x"), ("onedrive", "https://localhost/x"), ("ftp", "x"), ("gdrive", "FILE id 1234")] {
            assert!(CloudReader::download_url(&ep(p, l)).is_err(), "{p} {l}");
        }
    }

    #[tokio::test]
    async fn reader_follows_https_redirects_and_maps_404() {
        let http = MockHttp::new();
        let r = CloudReader::new(http.clone());
        let ep = Endpoint { provider: "gdrive".into(), locator: "FILEid_123456".into() };
        http.on_redirect("GET", "https://drive.usercontent.google.com/download", "https://doc-0s.googleusercontent.com/f");
        http.on("GET", "https://doc-0s.googleusercontent.com/f", 200, "BYTES");
        assert_eq!(r.fetch(&ep, 1000).await.unwrap().unwrap(), b"BYTES");
        http.on("GET", "https://drive.usercontent.google.com/download", 404, "");
        assert!(r.fetch(&ep, 1000).await.unwrap().is_none());
        http.on_redirect("GET", "https://drive.usercontent.google.com/download", "http://plain.example.com/f");
        assert!(r.fetch(&ep, 1000).await.is_err(), "no downgrade to http");
        http.on_redirect("GET", "https://drive.usercontent.google.com/download", "https://127.0.0.1/admin");
        assert!(r.fetch(&ep, 1000).await.is_err(), "no redirect into private addresses");
        assert!(http.requests().iter().all(|q| !q.headers.iter().any(|(k, _)| k == "Authorization")), "reader never sends credentials");
    }
}
