//! Account export (Settings > My Account) and import (start screen > "I already have an account"),
//! plus picking files on phones (Android's picker answers later, so picks are polled).
//! See reaper_node::account for what's in an export and why it needs the cloud + passphrase.
use crate::i18n::{tr, trf};
use crate::platform::{self, PickKind};
use crate::theme::*;
use crate::App;
use eframe::egui::{self, Color32};
use reaper_cloud::{CloudStore, Provider};
use reaper_node::account::{export_header, read_account_export, ExportHeader, ImportedAccount};
use reaper_node::backup::CloudLink;
use reaper_node::Node;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a pending phone file pick is for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickFor { ImportFile, QrImage, Gif, SyncQr, Avatar, Banner, Media }

#[derive(Default)]
pub struct ExportState {
    pub opts: reaper_node::account::ExportOptions,
    pub open: bool, pub new_pass: bool, pub cur: String, pub p1: String, pub p2: String, pub msg: String,
    pub busy: bool, pub done: Arc<Mutex<Option<Result<Vec<u8>, String>>>>,
}

#[derive(Default)]
pub struct ImportState {
    pub file: Option<(PathBuf, Vec<u8>, ExportHeader)>, pub pass: String, pub running: bool,
    pub status: Arc<Mutex<String>>, pub url: Arc<Mutex<Option<String>>>, pub url_opened: bool,
    pub result: Arc<Mutex<Option<Result<(ImportedAccount, CloudLink), String>>>>,
}

/// Where Tor keeps this device's onion-service key (the Tor address), relative to the data folder.
const TOR_KEYS: &str = "tor/state/keystore";

/// The Tor address key files, to put in an export.
pub fn tor_key_files(data: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, d: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { walk(base, &p, out); }
            // Only the address key itself (ks_hs_id...): the rest is short-lived and tied to state
            // that doesn't move.
            else if !p.file_name().map_or(false, |n| n.to_string_lossy().starts_with("ks_hs_id")) { continue; }
            else if let (Ok(rel), Ok(b)) = (p.strip_prefix(base), std::fs::read(&p)) {
                if b.len() <= 64 * 1024 { out.push((rel.to_string_lossy().replace('\\', "/"), b)); }
            }
        }
    }
    let mut v = vec![];
    walk(data, &data.join(TOR_KEYS), &mut v);
    v
}

impl App {
    /// Phones: a file pick finished: use it.
    pub fn poll_picks(&mut self, node: Option<&Node>) {
        let Some(what) = self.picking else { return };
        let Some(res) = platform::poll_pick() else { self.ctx.request_repaint_after(Duration::from_millis(300)); return };
        self.picking = None;
        let Some(p) = res else { return };
        match what {
            PickFor::ImportFile => self.load_import_file(&p),
            PickFor::QrImage => if let Some(n) = node { self.use_qr_image(n, &p) },
            PickFor::Gif => if let Some(n) = node { self.import_gif_file(n, &p) },
            PickFor::SyncQr => self.use_sync_qr(&p),
            PickFor::Media => self.media_picked(p),
            PickFor::Avatar => if let Some(n) = node { self.apply_profile_pic(n, false, &p) },
            PickFor::Banner => if let Some(n) = node { self.apply_profile_pic(n, true, &p) },
        }
    }

    // ------------------------------- export -------------------------------

    pub fn export_section(&mut self, ui: &mut egui::Ui, node: &Node) {
        ui.add_space(14.0);
        ui.label(egui::RichText::new(tr("Export account")).strong().size(16.0));
        ui.label(egui::RichText::new(tr("A small file to sign in on another device: your identity, Tor address, friends, servers and cloud links. No messages or pictures (they come back from your friends and servers). The file only works together with your passphrase AND your cloud account: whoever imports it has to sign in to the same cloud.")).small().color(MUTED));
        let link = node.cloud_link();
        let Some(link) = link else {
            ui.label(egui::RichText::new(tr("Link a cloud service first (Cloud backups): part of the export's key is kept there.")).small().color(IDLE));
            if ui.button(tr("Go to Cloud backups")).clicked() { self.settings_tab = crate::STab::Cloud; self.settings_page_open = true; }
            return;
        };
        let cloud = Provider::from_id(&link.provider).map(|p| p.label()).unwrap_or("your cloud");
        if !self.exp.open {
            if ui.button(format!("📦 {}", tr("Export account…"))).clicked() { self.exp = crate::account_ui::ExportState { open: true, ..Default::default() }; }
            return;
        }
        egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(10.0).show(ui, |ui| {
            ui.label(egui::RichText::new(tr("Always included: your name, picture, banner, pronouns, About Me and profile card.")).small().color(MUTED));
            ui.label(egui::RichText::new(tr("Also include (anything left out still comes back from your cloud, servers and friends after importing; chat history only comes back if it's in the file):")).small().color(MUTED));
            ui.checkbox(&mut self.exp.opts.dms, tr("Direct messages (your DM history)"));
            ui.checkbox(&mut self.exp.opts.server_chats, tr("Server chats (messages in channels)"));
            ui.checkbox(&mut self.exp.opts.threads, tr("Threads (and your chats in them)"));
            ui.checkbox(&mut self.exp.opts.server_pics, tr("Server data: members' pictures and cards"));
            ui.checkbox(&mut self.exp.opts.friend_pics, tr("Friends' pictures, banners and profile cards (font, name colour…)"));
            ui.add_space(4.0);
            ui.label(egui::RichText::new(trf("Your current passphrase will protect this file (together with a secret kept in your {cloud}). If it's short or you use it elsewhere, set a stronger one just for this export.", &[("cloud", cloud)])).small().color(IDLE));
            ui.radio_value(&mut self.exp.new_pass, false, tr("Use my current passphrase"));
            ui.radio_value(&mut self.exp.new_pass, true, tr("Use a new, stronger passphrase for this file"));
            if self.exp.new_pass {
                ui.add(egui::TextEdit::singleline(&mut self.exp.p1).password(true).hint_text(tr("New passphrase (12+ characters)")).desired_width(f32::INFINITY));
                ui.add(egui::TextEdit::singleline(&mut self.exp.p2).password(true).hint_text(tr("Repeat it")).desired_width(f32::INFINITY));
                ui.label(egui::RichText::new(tr("You'll need this one (not your current passphrase) to import the file.")).small().color(MUTED));
            } else {
                ui.add(egui::TextEdit::singleline(&mut self.exp.cur).password(true).hint_text(tr("Your current passphrase")).desired_width(f32::INFINITY));
            }
            if !self.exp.msg.is_empty() { ui.label(egui::RichText::new(&self.exp.msg).small().color(DND)); }
            ui.horizontal(|ui| {
                if self.exp.busy { ui.spinner(); ui.label(tr("Exporting…")); }
                else {
                    if ui.add(egui::Button::new(egui::RichText::new(tr("Export")).color(Color32::WHITE)).fill(accent())).clicked() {
                        let pass = if self.exp.new_pass {
                            if self.exp.p1.chars().count() < 12 { self.exp.msg = tr("Use at least 12 characters.").into(); None }
                            else if self.exp.p1 != self.exp.p2 { self.exp.msg = tr("The two passphrases don't match.").into(); None }
                            else { Some(self.exp.p1.clone()) }
                        } else if !node.check_passphrase(&self.exp.cur) { self.exp.msg = tr("Wrong passphrase.").into(); None } else { Some(self.exp.cur.clone()) };
                        if let Some(pass) = pass {
                            self.exp.msg.clear(); self.exp.busy = true;
                            let (n, files, slot, ctx, opts) = (node.clone(), tor_key_files(&self.data_dir), self.exp.done.clone(), ui.ctx().clone(), self.exp.opts);
                            self.rt.spawn(async move { let r = n.export_account_with(&pass, files, opts).await.map_err(|e| e.to_string()); *slot.lock().unwrap() = Some(r); ctx.request_repaint(); });
                        }
                    }
                    if ui.button(tr("Cancel")).clicked() { self.exp = Default::default(); }
                }
            });
        });
        let done = self.exp.done.lock().unwrap().take();
        match done {
            Some(Ok(bytes)) => {
                self.exp.busy = false;
                let name: String = format!("{}.anarchia-account", self.my_name.chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect::<String>());
                match platform::save_file_as(&name, &bytes, "Anarchia account", "anarchia-account") {
                    Ok(Some(at)) => { self.toast(trf("Account exported to {file}. Keep it safe; it needs your passphrase and cloud to work.", &[("file", &at)])); self.exp = Default::default(); }
                    Ok(None) => {}
                    Err(e) => self.exp.msg = e,
                }
            }
            Some(Err(e)) => { self.exp.busy = false; self.exp.msg = e; }
            None => {}
        }
    }

    // ------------------------------- import -------------------------------

    fn load_import_file(&mut self, p: &Path) {
        match std::fs::read(p) {
            Ok(b) => match export_header(&b) {
                Some(h) => { self.imp.file = Some((p.to_path_buf(), b, h)); self.u_err.clear(); }
                None => self.u_err = tr("That isn't an Anarchia account export.").into(),
            },
            Err(e) => self.u_err = e.to_string(),
        }
    }

    pub fn import_section(&mut self, ui: &mut egui::Ui) {
        ui.label(egui::RichText::new(tr("Import an account file")).strong().size(18.0));
        ui.label(egui::RichText::new(tr("Made on your old device with Settings > My Account > Export account. You'll sign in to the cloud account that device used, and type the export's passphrase.")).small().color(MUTED));
        ui.add_space(4.0);
        let Some((_, _, h)) = self.imp.file.clone() else {
            if ui.add_sized([ui.available_width(), 30.0], egui::Button::new(format!("📂 {}", tr("Choose the account file…")))).clicked() {
                match platform::start_pick(PickKind::AnyFile, &tr("Choose your .anarchia-account file")) {
                    Some(Some(p)) => self.load_import_file(&p),
                    Some(None) => {}
                    None => self.picking = Some(PickFor::ImportFile),
                }
            }
            return;
        };
        let cloud = Provider::from_id(&h.provider).map(|p| p.label()).unwrap_or("?");
        ui.label(trf("Account: {name} · cloud: {cloud}", &[("name", &h.name), ("cloud", cloud)]));
        if !self.imp.running {
            ui.add(egui::TextEdit::singleline(&mut self.imp.pass).password(true).hint_text(tr("The export's passphrase")).desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(trf("Sign in to {cloud} and import", &[("cloud", cloud)])).color(Color32::WHITE)).fill(accent())).clicked() { self.start_import(); }
                if ui.button(tr("Other file")).clicked() { self.imp = Default::default(); }
            });
            return;
        }
        let status = self.imp.status.lock().unwrap().clone();
        ui.horizontal(|ui| { if !status.contains(':') { ui.spinner(); } ui.label(&status); });
        if let Some(url) = self.imp.url.lock().unwrap().clone() {
            // Open the sign-in page once (the VM: Anarchia's own small browser window).
            if !self.imp.url_opened {
                self.imp.url_opened = true;
                if crate::vm_no_browser() { *self.web_cmd.lock().unwrap() = Some(Some(url.clone())); } else { platform::open_sign_in(ui.ctx(), &url); }
            }
            if ui.button(tr("Open the sign-in page again")).clicked() { platform::open_sign_in(ui.ctx(), &url); }
        }
        let res = self.imp.result.lock().unwrap().take();
        match res {
            Some(Ok((imp, link))) => self.open_imported(imp, link),
            Some(Err(e)) => { self.imp.running = false; self.u_err = e; *self.web_cmd.lock().unwrap() = Some(None); }
            None => {}
        }
    }

    fn start_import(&mut self) {
        let Some((_, file, h)) = self.imp.file.clone() else { return };
        if self.imp.pass.chars().count() < 8 { self.u_err = tr("Type the export's passphrase.").into(); return; }
        let Some(p) = Provider::from_id(&h.provider).filter(|p| *p != Provider::ICloud) else { self.u_err = tr("This export's cloud can't be used for importing yet.").into(); return };
        self.u_err.clear();
        self.imp.running = true; self.imp.url_opened = false;
        let (status, url, result, keys, dir, pass, ctx) = (self.imp.status.clone(), self.imp.url.clone(), self.imp.result.clone(), self.keys.clone(), self.data_dir.clone(), self.imp.pass.clone(), self.ctx.clone());
        *status.lock().unwrap() = tr("Connecting to Tor…").into();
        self.rt.spawn(async move {
            let set = |m: String| { *status.lock().unwrap() = m; ctx.request_repaint(); };
            let r: Result<(ImportedAccount, CloudLink), String> = async {
                // A temporary Tor client (its own folder): the account's Tor address comes later.
                let client = reaper_tor::TorTransport::client_only(&dir.join("tor-import")).await.map_err(|e| e.to_string())?;
                let http: Arc<dyn reaper_node::backup::Http> = Arc::new(reaper_tor::TorHttp::new(client));
                let pending = reaper_cloud::oauth::begin_link(p, &keys).await.map_err(|e| e.to_string())?;
                *url.lock().unwrap() = Some(pending.url.clone());
                set(trf("Sign in to {cloud} in the browser…", &[("cloud", p.label())]));
                let link = pending.finish(http.clone(), Duration::from_secs(600)).await.map_err(|e| e.to_string());
                platform::close_sign_in();
                let link = link?;
                set(tr("Reading the export's key from your cloud…").into());
                let store = CloudStore::from_link(&link, keys.clone(), http, Arc::new(|_| {})).ok_or("couldn't use that cloud account")?;
                let imp = read_account_export(&file, &pass, store.as_ref()).await.map_err(|e| e.to_string())?;
                set(tr("Opening your account…").into());
                Ok((imp, link))
            }.await;
            *result.lock().unwrap() = Some(r.map_err(|e| format!("{}: {e}", tr("Import failed"))));
            ctx.request_repaint();
        });
    }

    /// Put the imported account in place (Tor key first, so the old Tor address comes back) and start.
    fn open_imported(&mut self, imp: ImportedAccount, link: CloudLink) {
        *self.web_cmd.lock().unwrap() = Some(None);
        for (rel, bytes) in &imp.files {
            // Only the Tor key folder and the member-picture cache, nothing that could climb out.
            let allowed = rel.starts_with(&format!("{TOR_KEYS}/")) || (rel.starts_with("cache/members/") && rel.matches('/').count() == 2);
            if !allowed || rel.split('/').any(|c| c == ".." || c.is_empty()) { continue; }
            let p = self.data_dir.join(rel);
            if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
            let _ = std::fs::write(&p, bytes);
        }
        self.u_pass = self.imp.pass.clone();
        let pass = std::mem::take(&mut self.imp.pass);
        self.imp = Default::default();
        self.open_from_bundle(imp.bundle, &pass, Some(link));
    }

    // ------------------------------- QR on phones -------------------------------

    /// "Read a QR image": desktop opens a file; phones choose between the camera and a screenshot.
    /// The link/move screen: read the other device's QR code (phones: camera or screenshot).
    pub fn sync_qr_buttons(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if crate::phone(ui.ctx()) || cfg!(target_os = "android") {
                if ui.button(format!("📷 {}", tr("Scan with camera"))).clicked() {
                    if platform::start_pick(PickKind::Camera, "").is_none() { self.picking = Some(PickFor::SyncQr); }
                }
                if ui.button(format!("🖼 {}", tr("Choose a screenshot"))).clicked() {
                    match platform::start_pick(PickKind::Image, &tr("Choose a QR code image")) { Some(Some(p)) => self.use_sync_qr(&p), Some(None) => {}, None => self.picking = Some(PickFor::SyncQr) }
                }
            } else if ui.button(format!("📷 {}", tr("Read a QR image"))).clicked() {
                if let Some(Some(p)) = platform::start_pick(PickKind::Image, &tr("Choose a QR code image")) { self.use_sync_qr(&p); }
            }
        });
    }
    fn use_sync_qr(&mut self, p: &std::path::Path) {
        match crate::qr::read(p) {
            Ok(t) if reaper_core::sync::is_transfer_string(&t) => { self.u_sync = t; self.u_err.clear(); }
            Ok(_) => self.u_err = tr("That QR code isn't from Link another device / Move to a new device.").into(),
            Err(e) => self.u_err = e,
        }
    }
    pub fn qr_buttons(&mut self, ui: &mut egui::Ui, node: &Node) {
        if crate::phone(ui.ctx()) || cfg!(target_os = "android") {
            if ui.button(format!("📷 {}", tr("Scan with camera"))).clicked() {
                if platform::start_pick(PickKind::Camera, "").is_none() { self.picking = Some(PickFor::QrImage); }
            }
            if ui.button(format!("🖼 {}", tr("Choose a screenshot"))).clicked() {
                match platform::start_pick(PickKind::Image, &tr("Choose a QR code image")) { Some(Some(p)) => self.use_qr_image(node, &p), Some(None) => {}, None => self.picking = Some(PickFor::QrImage) }
            }
        } else if ui.button(format!("📷 {}", tr("Read a QR image"))).on_hover_text(tr("Open a screenshot or photo of a friend code or server invite QR")).clicked() {
            if let Some(Some(p)) = platform::start_pick(PickKind::Image, &tr("Choose a QR code image")) { self.use_qr_image(node, &p); }
        }
    }
}
