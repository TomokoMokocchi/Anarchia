//! Start screen: "Sign in with Google Drive / OneDrive / Dropbox". If that cloud has an Anarchia
//! account (Settings > Cloud backups > "Sign in with this cloud"), this device joins it as a new
//! device; if not, the user picks a name and a new account is made with that cloud linked.
//! Either way the data on this device is protected by a passphrase of its own.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::{platform, App, Gate};
use eframe::egui::{self, Color32};
use reaper_cloud::{CloudStore, Provider};
use reaper_node::backup::CloudLink;
use reaper_node::cloud_account::CloudCopy;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Found = Result<(Option<CloudCopy>, CloudLink), String>;

#[derive(Default)]
pub struct CloudSignIn {
    pub provider: Option<Provider>,
    pub running: bool,
    pub status: Arc<Mutex<String>>,
    pub url: Arc<Mutex<Option<String>>>,
    pub url_opened: bool,
    pub result: Arc<Mutex<Option<Found>>>,
    /// Signed in: the (still locked) account found there (None = none yet), and the sign-in.
    pub done: Option<(Option<CloudCopy>, CloudLink)>,
    pub name: String, pub pass: String, pub pass2: String,
    /// The account's passphrase (the one used on the other device): unlocks the copy.
    pub account_pass: String,
    /// Use the account's passphrase on this device too.
    pub same_pass: bool,
}

impl App {
    /// "Or sign in with your cloud" buttons, under "Create your profile".
    pub(crate) fn cloud_signin_buttons(&mut self, ui: &mut egui::Ui) {
        // Only the clouds this build has app keys for (iCloud can't read files back yet).
        let clouds: Vec<Provider> = self.keys.available().into_iter().filter(|p| *p != Provider::ICloud).collect();
        if clouds.is_empty() { return; }
        ui.add_space(6.0);
        ui.label(egui::RichText::new(tr("Or sign in with your cloud storage")).small().color(MUTED));
        ui.label(egui::RichText::new(format!("🕶 {}", tr("Use an ALT cloud account (a pseudonym, not your real name/email): the provider knows who you are, and your account name shows on any file comment. Never link your personal cloud if you want to stay anonymous."))).small().color(IDLE));
        for p in clouds {
            if ui.add_sized([ui.available_width(), 28.0], egui::Button::new(format!("☁ {}", trf("Sign in with {cloud}", &[("cloud", p.label())])))).clicked() { self.start_cloud_signin(p); }
        }
    }

    /// While signing in, and after: replaces the "Create your profile" box.
    pub(crate) fn cloud_signin_active(&self) -> bool { self.csi.running || self.csi.done.is_some() }

    pub(crate) fn cloud_signin_ui(&mut self, ui: &mut egui::Ui) {
        let cloud = self.csi.provider.map(|p| p.label()).unwrap_or("?");
        if let Some(r) = self.csi.result.lock().unwrap().take() {
            self.csi.running = false;
            *self.web_cmd.lock().unwrap() = Some(None);
            match r { Ok(d) => self.csi.done = Some(d), Err(e) => self.u_err = e }
        }
        if self.csi.running {
            ui.label(egui::RichText::new(trf("Sign in with {cloud}", &[("cloud", cloud)])).strong().size(18.0));
            let status = self.csi.status.lock().unwrap().clone();
            ui.horizontal(|ui| { ui.spinner(); ui.label(&status); });
            if let Some(url) = self.csi.url.lock().unwrap().clone() {
                if !self.csi.url_opened {
                    self.csi.url_opened = true;
                    if crate::vm_no_browser() { *self.web_cmd.lock().unwrap() = Some(Some(url.clone())); } else { platform::open_sign_in(ui.ctx(), &url); }
                }
                if ui.button(tr("Open the sign-in page again")).clicked() { platform::open_sign_in(ui.ctx(), &url); }
            }
            return;
        }
        let Some((found, _)) = self.csi.done.as_ref() else { return };
        let have_account = found.is_some();
        match have_account {
            true => {
                ui.label(egui::RichText::new(tr("Your account is here")).strong().size(18.0));
                ui.label(egui::RichText::new(trf("Found your Anarchia account in {cloud}. It's locked with your account's passphrase: type the one you use on your other device. This device then joins your account as one more device (your other devices keep working).", &[("cloud", cloud)])).small().color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.csi.account_pass).password(true).hint_text(tr("Your account passphrase (from your other device)")).desired_width(f32::INFINITY));
                ui.checkbox(&mut self.csi.same_pass, tr("Use the same passphrase on this device"));
            }
            false => {
                ui.label(egui::RichText::new(tr("Create your profile")).strong().size(18.0));
                ui.label(egui::RichText::new(trf("There's no Anarchia account in this {cloud} yet. Pick a name: your new account is linked to it, so you can sign in with it on your other devices.", &[("cloud", cloud)])).small().color(MUTED));
                // The usual reason when someone does have an account: it was never saved there.
                egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                    ui.label(egui::RichText::new(trf("Already have an account on another device? It isn't saved in this {cloud} yet: on that device open Settings > Cloud backups, tick \"Sign in with {cloud} on new devices\" and wait for \"Saved\". Then press Back and sign in again. (Or use \"I already have an account on another device\" to link it with a code.)", &[("cloud", cloud)])).small().color(IDLE));
                });
                ui.add(egui::TextEdit::singleline(&mut self.csi.name).hint_text(tr("Display name")).desired_width(f32::INFINITY));
            }
        }
        if !(have_account && self.csi.same_pass) {
            ui.add(egui::TextEdit::singleline(&mut self.csi.pass).password(true).hint_text(tr("Passphrase for this device (8+)")).desired_width(f32::INFINITY));
            ui.add(egui::TextEdit::singleline(&mut self.csi.pass2).password(true).hint_text(tr("Repeat passphrase")).desired_width(f32::INFINITY));
        }
        ui.label(egui::RichText::new(tr("This passphrase protects the data on this device; you type it each time you open Anarchia here. There's no reset.")).small().color(IDLE));
        let label = if have_account { tr("Open my account") } else { tr("Create profile") };
        if ui.add_sized([ui.available_width(), 32.0], egui::Button::new(egui::RichText::new(label).color(Color32::WHITE)).fill(accent())).clicked() { self.finish_cloud_signin(); }
        if ui.link(tr("Back")).clicked() { self.csi = Default::default(); self.u_err.clear(); }
    }

    fn start_cloud_signin(&mut self, p: Provider) {
        self.u_err.clear();
        self.csi = CloudSignIn { provider: Some(p), running: true, same_pass: true, ..Default::default() };
        let (status, url, result, keys, dir, ctx) = (self.csi.status.clone(), self.csi.url.clone(), self.csi.result.clone(), self.keys.clone(), self.data_dir.clone(), self.ctx.clone());
        *status.lock().unwrap() = tr("Connecting to Tor…").into();
        self.rt.spawn(async move {
            let set = |m: String| { *status.lock().unwrap() = m; ctx.request_repaint(); };
            let r: Found = async {
                // A temporary Tor client: this device's own Tor address comes once the profile exists.
                let client = reaper_tor::TorTransport::client_only(&dir.join("tor-import")).await.map_err(|e| e.to_string())?;
                let http: Arc<dyn reaper_node::backup::Http> = Arc::new(reaper_tor::TorHttp::new(client));
                let pending = reaper_cloud::oauth::begin_link(p, &keys).await.map_err(|e| e.to_string())?;
                *url.lock().unwrap() = Some(pending.url.clone());
                set(trf("Sign in to {cloud} in the browser…", &[("cloud", p.label())]));
                let link = pending.finish(http.clone(), Duration::from_secs(600)).await.map_err(|e| e.to_string());
                platform::close_sign_in();
                let link = link?;
                set(tr("Looking for your account…").into());
                let store = CloudStore::from_link(&link, keys.clone(), http, Arc::new(|_| {})).ok_or("couldn't use that cloud account")?;
                let found = reaper_node::cloud_account::fetch_cloud_account(store.as_ref()).await.map_err(|e| e.to_string())?;
                Ok((found, link))
            }.await;
            *result.lock().unwrap() = Some(r.map_err(|e| format!("{}: {e}", tr("Sign-in failed"))));
            ctx.request_repaint();
        });
    }

    fn finish_cloud_signin(&mut self) {
        self.u_err.clear();
        let new_account = self.csi.done.as_ref().map_or(false, |d| d.0.is_none());
        if !new_account && self.csi.same_pass { self.csi.pass = self.csi.account_pass.clone(); self.csi.pass2 = self.csi.account_pass.clone(); }
        if self.csi.pass.chars().count() < 8 { self.u_err = tr("Use a passphrase of at least 8 characters.").into(); return; }
        if self.csi.pass != self.csi.pass2 { self.u_err = tr("The two passphrases don't match.").into(); return; }
        // Unlock the copy first (a wrong account passphrase leaves everything as it is).
        let bundle = match self.csi.done.as_ref().and_then(|d| d.0.as_ref()) {
            Some(copy) => match reaper_node::cloud_account::open_cloud_account(copy, &self.csi.account_pass) { Ok(b) => Some(b), Err(e) => { self.u_err = e.to_string(); return; } },
            None => None,
        };
        if new_account && (self.csi.name.trim().is_empty() || self.csi.name.chars().count() > 64) { self.u_err = tr("Pick a display name (1-64 characters).").into(); return; }
        let Some((_, link)) = self.csi.done.take() else { return };
        let pass = std::mem::take(&mut self.csi.pass);
        let account_pass = std::mem::take(&mut self.csi.account_pass);
        match bundle {
            // An account from the cloud: open it as a new device, keep it signed in to that cloud.
            Some(bundle) => {
                self.u_pass = pass.clone();
                self.open_from_bundle(bundle, &pass, Some(link));
            }
            // A new account, with that cloud linked from the start.
            None => {
                self.gate = Gate::Create;
                self.u_name = self.csi.name.trim().to_string();
                self.u_pass = pass.clone();
                self.u_pass2 = pass.clone();
                self.pending_cloud = Some(link);
                self.unlock();
            }
        }
        if self.node().is_some() {
            // Keep the copy locked with the account passphrase (a new account: the one just chosen).
            if let Some(n) = self.node() {
                if new_account { let _ = n.set_cloud_signin(true, Some(&pass)); } else { n.keep_cloud_signin(&account_pass); }
            }
            self.csi = Default::default();
        } else {
            // Didn't open (the error is shown): let them try again.
            self.csi.done = None;
        }
    }
}
