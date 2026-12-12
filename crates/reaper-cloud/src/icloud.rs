//! iCloud via CloudKit Web Services (Apple has no iCloud Drive API for other platforms).
//!
//! Setup (once, by whoever ships the app; see README): an Apple developer account, a CloudKit
//! container, record type `ReaperOutbox` with one Asset field `file` (no queryable indexes, so
//! records can't be listed), security roles World: read, Authenticated: create, Creator: write, and
//! an API token whose sign-in callback is `http://127.0.0.1:53682/`.
//!
//! * Writing: the user signs in with their Apple ID once (browser); CloudKit hands back a web auth
//!   token. Uploads are asset uploads (max 15 MB) attached to a record named with the random
//!   outbox name, in the PUBLIC database, so friends can read it without an Apple ID.
//! * Reading: `records/lookup` with only the API token, then download the asset URL.
//! Everything goes through the injected `Http` (Tor in the app).
use crate::{json_of, CloudStore, MAX_JSON};
use reaper_node::backup::{BackupError, Http, HttpRequest};
use serde_json::{json, Value};

pub const RECORD_TYPE: &str = "ReaperOutbox";
const FIELD: &str = "file";
const BASE: &str = "https://api.apple-cloudkit.com/database/1";

#[derive(Clone, Debug, PartialEq)]
pub struct Ck { pub container: String, pub token: String, pub env: String }

/// CloudKit wants '+', '/', '=' escaped in tokens.
pub(crate) fn esc(s: &str) -> String { s.replace('%', "%25").replace('+', "%2B").replace('/', "%2F").replace('=', "%3D").replace('&', "%26") }
fn ok_id(s: &str) -> bool { !s.is_empty() && s.len() <= 200 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)) }

impl Ck {
    pub fn url(&self, op: &str, web_token: Option<&str>) -> String {
        let mut u = format!("{BASE}/{}/{}/public/{op}?ckAPIToken={}", self.container, self.env, esc(&self.token));
        if let Some(w) = web_token { u.push_str(&format!("&ckWebAuthToken={}", esc(w))); }
        u
    }
    pub fn users_current(&self, web_token: Option<&str>) -> String { self.url("users/current", web_token) }
}

/// Locator sent to friends: everything needed to read the record with no account.
pub fn locator(ck: &Ck, record: &str) -> String { format!("{}|{}|{}|{}", ck.container, ck.env, ck.token, record) }
pub fn parse_locator(l: &str) -> Option<(Ck, String)> {
    let p: Vec<&str> = l.split('|').collect();
    if p.len() != 4 || !ok_id(p[0]) || !(p[1] == "production" || p[1] == "development") || !ok_id(p[3]) { return None; }
    if p[2].is_empty() || p[2].len() > 200 || p[2].bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'|') { return None; }
    Some((Ck { container: p[0].into(), env: p[1].into(), token: p[2].into() }, p[3].into()))
}

fn ck_err(what: &str, status: u16, j: &Value) -> BackupError {
    let code = j["serverErrorCode"].as_str().or_else(|| j["records"][0]["serverErrorCode"].as_str()).unwrap_or("");
    if status == 401 || status == 421 || code == "AUTHENTICATION_REQUIRED" || code == "AUTHENTICATION_FAILED" { return BackupError::Auth; }
    BackupError::msg(format!("iCloud {what} failed (HTTP {status} {code})"))
}

impl CloudStore {
    pub(crate) fn ck(&self) -> Result<Ck, BackupError> { self.keys.icloud().ok_or_else(|| BackupError::msg("iCloud isn't configured in this build")) }
    fn web_token(&self) -> String { self.secret.lock().unwrap().access.clone() }
    /// CloudKit may rotate the web auth token in a response: keep the newest.
    fn take_rotated(&self, j: &Value) {
        if let Some(t) = j["ckWebAuthToken"].as_str() { self.secret.lock().unwrap().access = t.into(); self.persist(); }
    }

    pub(crate) async fn ck_put(&self, name: &str, data: &[u8]) -> Result<(), BackupError> {
        let ck = self.ck()?;
        // 1. ask for an upload URL for the asset field
        let body = json!({ "tokens": [{ "recordType": RECORD_TYPE, "fieldName": FIELD, "recordName": name }] }).to_string();
        let r = self.http.send(HttpRequest::new("POST", ck.url("assets/upload", Some(&self.web_token()))).header("Content-Type", "application/json").body(body), MAX_JSON).await?;
        let j = json_of(&r);
        if !r.ok() { return Err(ck_err("upload request", r.status, &j)); }
        self.take_rotated(&j);
        let url = j["tokens"][0]["url"].as_str().ok_or_else(|| BackupError::msg("iCloud: no upload URL"))?.to_string();
        if !url.starts_with("https://") { return Err(BackupError::msg("iCloud: bad upload URL")); }
        // 2. upload the bytes
        let r = self.http.send(HttpRequest::new("POST", url).header("Content-Type", "application/octet-stream").body(data.to_vec()), MAX_JSON).await?;
        let j = json_of(&r);
        if !r.ok() { return Err(ck_err("upload", r.status, &j)); }
        let single = j["singleFile"].clone();
        if single.is_null() { return Err(BackupError::msg("iCloud: upload returned no receipt")); }
        // 3. point the record's asset field at it (create or replace, same record name = same link)
        let body = json!({ "operations": [{ "operationType": "forceReplace", "record": { "recordName": name, "recordType": RECORD_TYPE, "fields": { FIELD: { "value": single } } } }] }).to_string();
        let r = self.http.send(HttpRequest::new("POST", ck.url("records/modify", Some(&self.web_token()))).header("Content-Type", "application/json").body(body), MAX_JSON).await?;
        let j = json_of(&r);
        if !r.ok() || j["records"][0]["serverErrorCode"].is_string() { return Err(ck_err("save", r.status, &j)); }
        self.take_rotated(&j);
        Ok(())
    }

    /// Every record of mine (names), for deleting an identity.
    pub(crate) async fn ck_list(&self) -> Result<Vec<String>, BackupError> {
        let ck = self.ck()?;
        let (mut out, mut marker): (Vec<String>, Option<String>) = (vec![], None);
        for _ in 0..200 {
            let mut q = json!({ "query": { "recordType": RECORD_TYPE }, "desiredKeys": [], "resultsLimit": 200 });
            if let Some(m) = &marker { q["continuationMarker"] = json!(m); }
            let r = self.http.send(HttpRequest::new("POST", ck.url("records/query", Some(&self.web_token()))).header("Content-Type", "application/json").body(q.to_string()), MAX_JSON).await?;
            let j = json_of(&r);
            if !r.ok() { return Err(ck_err("list", r.status, &j)); }
            self.take_rotated(&j);
            out.extend(j["records"].as_array().into_iter().flatten().filter_map(|x| x["recordName"].as_str().map(String::from)));
            marker = j["continuationMarker"].as_str().map(String::from);
            if marker.is_none() { break; }
        }
        Ok(out)
    }

    pub(crate) async fn ck_remove(&self, name: &str) -> Result<(), BackupError> {
        let ck = self.ck()?;
        let body = json!({ "operations": [{ "operationType": "forceDelete", "record": { "recordName": name } }] }).to_string();
        let r = self.http.send(HttpRequest::new("POST", ck.url("records/modify", Some(&self.web_token()))).header("Content-Type", "application/json").body(body), MAX_JSON).await?;
        let j = json_of(&r);
        let code = j["records"][0]["serverErrorCode"].as_str().unwrap_or("");
        if r.ok() && (code.is_empty() || code == "NOT_FOUND") { return Ok(()); }
        Err(ck_err("delete", r.status, &j))
    }
}

/// Read a friend's record with no account: lookup, then download the asset.
pub(crate) async fn fetch(http: &dyn Http, locator: &str, max: usize) -> Result<Option<Vec<u8>>, BackupError> {
    let (ck, rec) = parse_locator(locator).ok_or_else(|| BackupError::msg("friend sent an invalid backup link"))?;
    let body = json!({ "records": [{ "recordName": rec }], "desiredKeys": [FIELD] }).to_string();
    let r = http.send(HttpRequest::new("POST", ck.url("records/lookup", None)).header("Content-Type", "application/json").body(body), MAX_JSON).await?;
    let j = json_of(&r);
    if !r.ok() { return Err(ck_err("lookup", r.status, &j)); }
    let rec0 = &j["records"][0];
    if rec0["serverErrorCode"].as_str() == Some("NOT_FOUND") { return Ok(None); }
    let url = rec0["fields"][FIELD]["value"]["downloadURL"].as_str().ok_or_else(|| BackupError::msg("iCloud: record has no file"))?.replace("${f}", "outbox.bin");
    if !url.starts_with("https://") { return Err(BackupError::msg("iCloud: bad download URL")); }
    reaper_core::linkpreview::check_public_url(&url).map_err(|_| BackupError::msg("iCloud: download URL isn't public"))?;
    let r = http.send(HttpRequest::new("GET", url), max).await?;
    match r.status { 200..=299 => Ok(Some(r.body)), 404 | 410 => Ok(None), s => Err(BackupError::msg(format!("iCloud download failed (HTTP {s})"))) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{keys, MockHttp};
    use crate::{CloudReader, Provider, Secret};
    use reaper_node::backup::{BackupReader, BackupStore, CloudLink};
    use std::sync::{Arc, Mutex};

    const NAME: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn upload_share_read_delete() {
        let http = MockHttp::new();
        let saved = Arc::new(Mutex::new(vec![]));
        let s2 = saved.clone();
        let secret = Secret { access: "WEB+TOK/1=".into(), refresh: String::new(), expires_at: u64::MAX, files: Default::default() };
        let link = CloudLink { provider: "icloud".into(), account_label: "iCloud".into(), secret: serde_json::to_vec(&secret).unwrap() };
        let store = CloudStore::from_link(&link, keys(), http.clone(), Arc::new(move |l| s2.lock().unwrap().push(l))).unwrap();
        let base = "https://api.apple-cloudkit.com/database/1/iCloud.com.example.reaper/production/public/";
        http.on("POST", &format!("{base}assets/upload"), 200, r#"{"tokens":[{"recordName":"x","fieldName":"file","url":"https://p01-ckdatabasews.icloud.com/upload/abc"}]}"#);
        http.on("POST", "https://p01-ckdatabasews.icloud.com/upload/abc", 200, r#"{"singleFile":{"receipt":"R","size":3,"fileChecksum":"C"}}"#);
        http.on("POST", &format!("{base}records/modify"), 200, r#"{"records":[{"recordName":"x"}],"ckWebAuthToken":"ROTATED"}"#);
        store.put(NAME, b"abc").await.unwrap();
        let reqs = http.requests();
        assert!(reqs[0].url.contains("ckAPIToken=apitok&ckWebAuthToken=WEB%2BTOK%2F1%3D"), "{}", reqs[0].url);
        assert!(String::from_utf8_lossy(&reqs[2].body).contains(r#""receipt":"R""#) && String::from_utf8_lossy(&reqs[2].body).contains("forceReplace"));
        assert!(String::from_utf8_lossy(&saved.lock().unwrap().last().unwrap().secret).contains("ROTATED"));

        let ep = store.share(NAME).await.unwrap();
        assert_eq!(ep.provider, Provider::ICloud.id());
        let reader = CloudReader::new(http.clone());
        http.on("POST", &format!("{base}records/lookup"), 200, r#"{"records":[{"recordName":"x","fields":{"file":{"value":{"downloadURL":"https://cvws.icloud-content.com/B/abc/${f}?o=1"}}}}]}"#);
        http.on("GET", "https://cvws.icloud-content.com/B/abc/outbox.bin", 200, "abc");
        assert_eq!(reader.fetch(&ep, 1000).await.unwrap(), Some(b"abc".to_vec()));
        let lookup = http.requests().into_iter().find(|r| r.url.contains("records/lookup")).unwrap();
        assert!(!lookup.url.contains("ckWebAuthToken"), "readers need no account");
        http.on("POST", &format!("{base}records/lookup"), 200, r#"{"records":[{"recordName":"x","serverErrorCode":"NOT_FOUND"}]}"#);
        assert_eq!(reader.fetch(&ep, 1000).await.unwrap(), None);

        http.on("POST", &format!("{base}records/modify"), 200, r#"{"records":[{"recordName":"x","serverErrorCode":"NOT_FOUND"}]}"#);
        store.remove(NAME).await.unwrap();
        http.on("POST", &format!("{base}assets/upload"), 421, r#"{"serverErrorCode":"AUTHENTICATION_REQUIRED"}"#);
        assert!(matches!(store.put(NAME, b"x").await, Err(BackupError::Auth)));
    }

    #[test]
    fn locator_validation() {
        let ck = Ck { container: "iCloud.a.b".into(), token: "t0k".into(), env: "production".into() };
        let l = locator(&ck, NAME);
        assert_eq!(parse_locator(&l), Some((ck, NAME.to_string())));
        assert!(parse_locator("iCloud.a|production|tok|../x").is_none());
        assert!(parse_locator("evil.com/x|production|tok|abc").is_none());
        assert!(parse_locator("a|staging|tok|abc").is_none());
    }
}
