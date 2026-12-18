//! User Settings, Discord-style: sections on the left, the section on the right.
use crate::Fit;
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::{self, human_size};
use crate::{hexid, install_store, media, platform, App, Modal, TorStatus};
use eframe::egui::{self, Color32, Vec2};
use reaper_cloud::Provider;
use reaper_core::identity::PublicId;
use reaper_core::settings::{Background, GifAutoplay};
use reaper_node::{FriendState, Node, TransferStage};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum STab { Account, Profile, Privacy, Activity, Voice, Screen, Notify, Appearance, Language, Storage, Cloud, Links, World, Ports, Media }

const MB: u64 = 1024 * 1024;

impl App {
    pub fn settings_window(&mut self, ctx: &egui::Context, node: &Node) {
        let mut open = true;
        egui::Window::new(tr("User Settings")).open(&mut open).collapsible(false).default_size([820.0, 600.0]).max_width(ctx.screen_rect().width() - 40.0).max_height(ctx.screen_rect().height() - 60.0).resizable(true).fit(ctx).show(ctx, |ui| {
            // Phones: the section list OR one section (with a back button), not both side by side.
            let phone = ctx.screen_rect().width() < crate::COMPACT_W;
            if phone && self.settings_page_open && ui.button(format!("← {}", tr("Settings"))).clicked() { self.settings_page_open = false; }
            ui.horizontal_top(|ui| {
                if !phone || !self.settings_page_open { ui.vertical(|ui| {
                    if phone { ui.set_width(ui.available_width()); } else { ui.set_width(180.0); }
                    let groups: [(&str, &[(STab, &str)]); 3] = [
                        (tr("USER SETTINGS"), &[(STab::Account, tr("My Account")), (STab::Profile, tr("Profile")), (STab::Privacy, tr("Privacy & Safety")), (STab::Media, tr("Media")), (STab::Activity, tr("Activity Privacy")), (STab::Cloud, tr("Cloud backups")), #[cfg(not(any(target_os = "android", target_os = "ios")))] (STab::Ports, tr("Shared ports")), #[cfg(not(any(target_os = "android", target_os = "ios")))] (STab::World, tr("Minecraft world"))]),
                        (tr("APP SETTINGS"), &[(STab::Appearance, tr("Appearance")), (STab::Language, tr("Language")), (STab::Voice, tr("Voice & Audio")), (STab::Screen, tr("Screen Share")), (STab::Notify, tr("Notifications"))]),
                        (tr("STORAGE"), &[(STab::Storage, tr("Downloads & Cache")), (STab::Links, tr("Link previews"))]),
                    ];
                    for (title, items) in groups {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(title).small().strong().color(DIM));
                        for (t, label) in items {
                            let item = if phone { egui::RichText::new(*label).size(17.0) } else { egui::RichText::new(*label) };
                            if ui.selectable_label(self.settings_tab == *t && !phone, item).clicked() { self.settings_tab = *t; self.settings_page_open = true; }
                            if phone { ui.add_space(6.0); }
                        }
                    }
                }); }
                if phone && !self.settings_page_open { return; }
                if !phone { ui.separator(); }
                egui::ScrollArea::vertical().id_source("set-scroll").show(ui, |ui| ui.vertical(|ui| {
                    if phone { ui.set_width(ui.available_width()); } else { ui.set_min_width(520.0); }
                    match self.settings_tab {
                        STab::Account => self.s_account(ui, node),
                        STab::Profile => self.s_profile(ui, node),
                        STab::Privacy => self.s_privacy(ui, node),
                        STab::Activity => self.s_activity(ui),
                        STab::Voice => self.s_voice(ui),
                        STab::Screen => self.s_screen(ui),
                        STab::Notify => self.s_notify(ui),
                        STab::Appearance => self.s_appearance(ui),
                        STab::Language => self.s_language(ui),
                        STab::Storage => self.s_storage(ui, node),
                        STab::Cloud => self.cloud_settings(ui, node),
                        STab::Links => self.s_links(ui),
                        STab::Ports => self.s_ports(ui, node),
                        STab::Media => self.s_media(ui, node),
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        STab::World => self.s_world(ui, node),
                        #[cfg(any(target_os = "android", target_os = "ios"))]
                        STab::World => {}
                    }
                }));
            });
        });
        if !open { self.show_settings = false; self.mic_test = None; self.cam_test = None; }
    }

    fn s_account(&mut self, ui: &mut egui::Ui, node: &Node) {
        h(ui, tr("My Account"));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&self.my_name).strong().size(16.0));
            if ui.button(format!("✏ {}", tr("Edit profile"))).clicked() { self.settings_tab = STab::Profile; }
        });
        ui.label(egui::RichText::new(trf("Your tag: {tag} (the name is just a label; the tag comes from your key)", &[("tag", &self.my_tag)])).small().color(MUTED));
        if let TorStatus::Ready(o) = self.tor_status() { ui.label(egui::RichText::new(trf("Your Tor address: {addr}", &[("addr", &o)])).small().color(DIM)); }

        ui.add_space(14.0);
        h(ui, tr("Change passphrase"));
        ui.label(egui::RichText::new(tr("Re-encrypts your data on this computer. You need the current passphrase.")).small().color(MUTED));
        ui.add(egui::TextEdit::singleline(&mut self.pw_old).password(true).hint_text(tr("Current passphrase")));
        ui.add(egui::TextEdit::singleline(&mut self.pw_new).password(true).hint_text(tr("New passphrase (8+ characters)")));
        ui.add(egui::TextEdit::singleline(&mut self.pw_new2).password(true).hint_text(tr("Repeat new passphrase")));
        if ui.button(tr("Change passphrase")).clicked() {
            self.pw_msg = if self.pw_new != self.pw_new2 { tr("The two passphrases don't match.").into() } else {
                match node.change_passphrase(&self.pw_old, &self.pw_new) {
                    Ok(()) => {
                        // Saved on this device: the new one replaces it.
                        if self.pass_saved { let _ = crate::saved_pass::save(&self.data_dir, &self.pw_new); }
                        self.pw_old.clear(); self.pw_new.clear(); self.pw_new2.clear(); tr("Passphrase changed.").into()
                    }
                    Err(reaper_node::NodeError::Vault(reaper_node::VaultError::BadPassphrase)) => tr("The current passphrase is wrong.").into(),
                    Err(e) => e.to_string(),
                }
            };
        }
        if !self.pw_msg.is_empty() { ui.label(&self.pw_msg); }
        ui.add_space(6.0);
        // The live USB keeps no saved login, so there is nothing to show/forget here.
        if crate::is_live() {
            ui.label(egui::RichText::new(tr("This is the live USB: your passphrase is never saved, so the stick is useless to anyone without it.")).small().color(MUTED));
        } else if self.pass_saved {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(tr("Your passphrase is saved on this device: Anarchia opens without asking for it.")).small().color(MUTED));
                if ui.small_button(tr("Forget it")).clicked() { crate::saved_pass::forget(&self.data_dir); self.pass_saved = false; self.remember_pass = false; }
            });
        } else {
            ui.label(egui::RichText::new(tr("To have Anarchia open without asking for your passphrase on this device, tick \"Remember my passphrase on this device\" when you unlock.")).small().color(MUTED));
        }

        ui.add_space(14.0);
        self.devices_section(ui, node);
        ui.add_space(14.0);
        h(ui, tr("Move to a new device"));
        ui.label(egui::RichText::new(tr("Moves your identity, friends, servers and message history to another computer over Tor. You'll need to type a code shown on the new device. Afterwards this computer's copy is erased (one account = one device). Files aren't copied and cloud sign-ins have to be linked again.")).small().color(MUTED));
        if ui.button(tr("Move to a new device…")).clicked() { self.modal = Modal::Transfer; self.tr_link = false; self.tr_pass.clear(); self.tr_string.clear(); self.tr_code.clear(); self.tr_msg.clear(); node.cancel_transfer(); }
        self.export_section(ui, node);
        ui.add_space(14.0);
        self.leave_section(ui, node);
    }

    /// Log out, and deleting this identity (from this device, or with cloud storage, everywhere).
    fn leave_section(&mut self, ui: &mut egui::Ui, node: &Node) {
        h(ui, tr("Log out"));
        ui.label(egui::RichText::new(tr("Back to the list of identities. This identity stays on this device: open it again with its passphrase. A passphrase saved on this device is forgotten.")).small().color(MUTED));
        if ui.button(format!("⎋ {}", tr("Log out"))).clicked() { let ctx = ui.ctx().clone(); self.log_out(&ctx, false); return; }
        ui.add_space(14.0);
        h(ui, tr("Delete this identity"));
        let cloud = node.cloud_link().is_some();
        let new = |everywhere| crate::IdDelete { everywhere, name: String::new(), pass: String::new(), sure: false, keep: 3, armed: false, err: String::new(), result: Default::default(), running: false };
        if cloud {
            ui.label(egui::RichText::new(tr("From this device: only this device's copy goes; your cloud and your other devices keep it, and you can bring it back by signing in with your cloud. Everywhere: your cloud is wiped too, you show as \"Deleted user\" to your friends, and they lose your messages after the time you choose.")).small().color(MUTED));
            ui.horizontal_wrapped(|ui| {
                if ui.button(tr("Delete from this device…")).clicked() { self.del = Some(new(false)); }
                if ui.add(egui::Button::new(egui::RichText::new(tr("Delete everywhere (cloud too)…")).color(Color32::WHITE)).fill(DND)).clicked() { self.del = Some(new(true)); }
            });
        } else {
            ui.label(egui::RichText::new(tr("No cloud storage is linked, so this device has the only copy: deleting it here deletes it for good. Your friends keep the messages they already have.")).small().color(MUTED));
            if ui.add(egui::Button::new(egui::RichText::new(tr("Delete this identity…")).color(Color32::WHITE)).fill(DND)).clicked() { self.del = Some(new(false)); }
        }
        self.delete_dialog(ui.ctx(), node, cloud);
    }

    /// The delete dialog: type the name and the passphrase, tick the box, press Delete twice.
    fn delete_dialog(&mut self, ctx: &egui::Context, node: &Node, cloud: bool) {
        let Some(mut d) = self.del.take() else { return };
        // A delete-everywhere that finished: delete it here too.
        if let Some(r) = d.result.lock().unwrap().take() {
            d.running = false;
            match r {
                Ok(_) => { let ctx = ctx.clone(); self.log_out(&ctx, true); return; }
                Err(e) => { d.err = e; d.armed = false; }
            }
        }
        let mut open = true;
        let mut delete_here = false;
        let full = !cloud || d.everywhere;
        let title = if d.everywhere { tr("Delete everywhere") } else if cloud { tr("Delete from this device") } else { tr("Delete this identity") };
        egui::Window::new(title).open(&mut open).collapsible(false).resizable(false).default_width(440.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
            let what = if d.everywhere {
                tr("This wipes your identity from this device AND your cloud storage. Friends see you as \"Deleted user\" with no picture, and their copies of your messages are wiped after the time you pick below. Your other linked devices keep their copy until you delete it there too. This can't be undone.")
            } else if cloud {
                tr("This removes your identity, friends, servers and messages from this device. Your cloud keeps your identity, so you can bring it back by signing in with your cloud.")
            } else {
                tr("This device has the only copy of this identity: your keys, friends, servers and messages are gone for good. Nobody can bring it back, not even you.")
            };
            ui.label(egui::RichText::new(what).color(if full { DND } else { BRIGHT }));
            ui.add_space(8.0);
            if d.everywhere {
                ui.horizontal(|ui| {
                    ui.label(tr("Friends keep your messages for:"));
                    egui::ComboBox::from_id_source("del-keep").selected_text(tr(crate::KEEP_CHOICES[d.keep].1)).show_ui(ui, |ui| {
                        for (i, (_, l)) in crate::KEEP_CHOICES.iter().enumerate() { ui.selectable_value(&mut d.keep, i, tr(l)); }
                    });
                });
                ui.label(egui::RichText::new(tr("Then every friend's app wipes them (and your server messages) by itself, the next time it checks your cloud.")).small().color(MUTED));
                ui.add_space(6.0);
            }
            ui.label(trf("Type your display name ({name}) to confirm:", &[("name", &self.my_name)]));
            ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(f32::INFINITY));
            ui.label(tr("Your passphrase:"));
            ui.add(egui::TextEdit::singleline(&mut d.pass).password(true).desired_width(f32::INFINITY));
            ui.checkbox(&mut d.sure, if full { tr("I understand this deletes my identity for good") } else { tr("I understand this removes it from this device") });
            let ready = d.sure && d.name.trim() == self.my_name.trim() && !d.pass.is_empty() && !d.running;
            if !d.err.is_empty() { ui.colored_label(DND, &d.err); }
            ui.add_space(6.0);
            if d.running {
                ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Wiping your cloud…")); });
                return;
            }
            let label = if d.armed { tr("Click again to delete — last chance") } else { tr("Delete") };
            if ui.add_enabled(ready, egui::Button::new(egui::RichText::new(label).color(Color32::WHITE)).fill(DND)).clicked() {
                if !node.check_passphrase(&d.pass) { d.err = tr("Wrong passphrase.").into(); d.armed = false; return; }
                if !d.armed { d.armed = true; return; }
                d.err.clear();
                if d.everywhere {
                    d.running = true;
                    let (n, slot, keep, ctx2) = (node.clone(), d.result.clone(), crate::KEEP_CHOICES[d.keep].0, ctx.clone());
                    self.rt.spawn(async move { let r = n.delete_identity_everywhere(keep).await; *slot.lock().unwrap() = Some(r); ctx2.request_repaint(); });
                } else {
                    delete_here = true;
                }
            }
        });
        if delete_here { let ctx = ctx.clone(); self.log_out(&ctx, true); return; }
        if d.running { ctx.request_repaint_after(Duration::from_millis(300)); }
        // (While the cloud is being wiped the dialog can't be closed.)
        if open || d.running { self.del = Some(d); }
    }

    /// My devices (one account on several at once), and linking another.
    fn devices_section(&mut self, ui: &mut egui::Ui, node: &Node) {
        h(ui, tr("Devices"));
        ui.label(egui::RichText::new(tr("Use your account on several devices at once (a PC and your phone, say). Each device has its own Tor address; friends and server members reach you on whichever is online, and your devices keep each other up to date: friends, direct messages, servers and your profile.")).small().color(MUTED));
        let l = node.my_devices();
        let me = node.device_number();
        if l.devs.len() > 1 {
            for d in &l.devs {
                ui.horizontal(|ui| {
                    ui.label(if d.dev == me { "🖥" } else { "📱" });
                    ui.label(egui::RichText::new(&d.name).color(BRIGHT));
                    if d.dev == me { ui.label(egui::RichText::new(tr("(this device)")).small().color(accent())); }
                    else {
                        if d.onion.is_empty() { ui.label(egui::RichText::new(tr("setting up…")).small().color(IDLE)); }
                        // Lost or sold: friends stop accepting it, my devices switch keys.
                        if ui.small_button(tr("Unlink")).on_hover_text(tr("Lost or sold? Unlink it: your friends stop accepting messages from it and your other devices stop sharing with it.")).clicked() {
                            if let Err(e) = node.unlink_device(d.dev) { self.toast(e.to_string()); }
                        }
                    }
                });
            }
            let waiting = node.sibling_queue_len();
            if waiting > 0 { ui.label(egui::RichText::new(trf("{n} updates waiting for your other devices (they get them when they're online).", &[("n", &waiting.to_string())])).small().color(DIM)); }
            if me != 0 { ui.label(egui::RichText::new(tr("Cloud backups: one device writes to your cloud for all of them: the first of your devices that is online. When it's off (or lost), the next one takes over by itself.")).small().color(DIM)); }
            ui.label(egui::RichText::new(tr("Calls ring all your devices; answer on any. Files aren't copied between devices: friends download them from the device that sent them.")).small().color(DIM));
        }
        if ui.button(tr("Link another device…")).clicked() { self.modal = Modal::Transfer; self.tr_link = true; self.tr_pass.clear(); self.tr_string.clear(); self.tr_code.clear(); self.tr_msg.clear(); node.cancel_transfer(); }
    }

    pub fn transfer_modal(&mut self, ctx: &egui::Context, node: &Node) {
        let mut open = true;
        let stage = node.transfer_stage();
        let link = self.tr_link;
        egui::Window::new(if link { tr("Link another device") } else { tr("Move to a new device") }).open(&mut open).collapsible(false).default_width(480.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            match stage {
                None => {
                    ui.label(tr("Enter your passphrase to continue."));
                    ui.add(egui::TextEdit::singleline(&mut self.tr_pass).password(true).hint_text(tr("Passphrase")));
                    if ui.button(tr("Continue")).clicked() {
                        match if link { node.start_link(&self.tr_pass) } else { node.start_transfer(&self.tr_pass) } { Ok(s) => { self.tr_string = s; self.tr_msg.clear(); } Err(e) => self.tr_msg = e.to_string() }
                        self.tr_pass.clear();
                    }
                }
                Some(TransferStage::Waiting) => {
                    ui.label(tr("On the NEW device choose 'I already have an account on another device' and paste this string (or type it from the QR code). It works once and expires in 5 minutes."));
                    ui.horizontal(|ui| {
                        if let Some(m) = reaper_core::friend::Invite::qr_matrix(&self.tr_string) { widgets::qr(ui, &m, 3.0); }
                        ui.vertical(|ui| {
                            ui.add(egui::TextEdit::multiline(&mut self.tr_string.clone()).desired_rows(4).desired_width(f32::INFINITY));
                            if ui.button(format!("📋 {}", tr("Copy"))).clicked() { ui.ctx().copy_text(self.tr_string.clone()); }
                            ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Waiting for the new device…")); });
                        });
                    });
                    ui.label(egui::RichText::new(tr("Never give this string to anyone else: with it and the code, they'd get your account.")).small().color(IDLE));
                }
                Some(TransferStage::EnterCode) => {
                    ui.label(egui::RichText::new(tr("A device connected. Type the 6-digit code it shows:")).strong());
                    ui.add(egui::TextEdit::singleline(&mut self.tr_code).hint_text("000000").font(egui::TextStyle::Monospace).desired_width(120.0));
                    ui.label(egui::RichText::new(tr("If you don't see a code on YOUR new device, someone else has the string: cancel now.")).small().color(IDLE));
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new(egui::RichText::new(if link { tr("Link this device") } else { tr("Send my account") }).color(Color32::WHITE)).fill(accent())).clicked() {
                            let (n, code, flash) = (node.clone(), self.tr_code.clone(), self.flash.clone());
                            self.rt.spawn(async move { if let Err(e) = n.confirm_transfer(&code).await { *flash.lock().unwrap() = e.to_string(); } });
                        }
                        if ui.button(tr("Cancel")).clicked() { node.cancel_transfer(); self.modal = Modal::None; }
                    });
                }
                Some(TransferStage::Sending) => { ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Sending…")); }); }
                Some(TransferStage::Done) => {
                    if link { ui.label(tr("Linked! Your other device is setting up: it shows up in Devices once it has connected over Tor. Both devices now stay in step.")); }
                    else { ui.label(tr("Done.")); }
                }
                Some(TransferStage::Failed(e)) => {
                    ui.colored_label(DND, e);
                    if ui.button(tr("Start over")).clicked() { node.cancel_transfer(); }
                }
            }
            if !self.tr_msg.is_empty() { ui.colored_label(DND, &self.tr_msg); }
        });
        if !open { node.cancel_transfer(); self.modal = Modal::None; }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn s_privacy(&mut self, ui: &mut egui::Ui, node: &Node) {
        h(ui, tr("Privacy & Safety"));
        ui.checkbox(&mut self.settings.send_typing, tr("Show friends when I'm typing"));
        ui.checkbox(&mut self.settings.send_read_receipts, tr("Send read receipts"));
        ui.add_space(10.0);
        ui.label(egui::RichText::new(tr("SERVERS I'M IN")).small().strong().color(DIM));
        let mut vis = node.servers_visible();
        if ui.checkbox(&mut vis, tr("Let friends see which servers I'm in")).changed() { node.set_servers_visible(vis); }
        ui.label(egui::RichText::new(tr("Warning: every friend sees the names, icons and member counts of the servers you share, and that you're in them. Choose per server (right-click a server) to hide some or show only some.")).small().color(crate::theme::IDLE));
        ui.add_enabled_ui(vis, |ui| {
            let mut join = node.servers_joinable();
            if ui.checkbox(&mut join, tr("Let friends join those servers from my list")).changed() { node.set_servers_joinable(join); }
            ui.label(egui::RichText::new(tr("Warning: this gives every friend the invite to each server you share. Anyone with an invite can join (unless banned) and pass it on.")).small().color(crate::theme::IDLE));
        });
        let shared = node.my_shared_servers();
        ui.label(egui::RichText::new(trf("Friends see {n} of your servers right now ({j} joinable).", &[("n", &shared.len().to_string()), ("j", &shared.iter().filter(|s| s.join.is_some()).count().to_string())])).small().color(MUTED));
        ui.add_space(8.0);
        ui.label(egui::RichText::new(tr("Only friends you accepted can message or call you. Friend strings make requests you approve in Friends > Pending.")).small().color(MUTED));
        let blocked = self.contacts.iter().filter(|c| c.blocked).count();
        ui.label(trf("Blocked: {n}", &[("n", &blocked.to_string())]));
        if ui.button(tr("Manage blocked people")).clicked() { self.view = crate::View::Blocked; self.show_settings = false; }
        if ui.button(tr("Revoke all my unused friend strings")).clicked() { node.revoke_invites(); self.invite_str.clear(); self.toast(tr("Done.")); }
    }

    fn s_activity(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Activity Privacy"));
        ui.checkbox(&mut self.settings.activity_sharing, tr("Share my activity (the game I'm playing) with friends"));
        ui.label(egui::RichText::new(tr("Off by default. When on, Anarchia looks at running programs every 15 seconds and tells online friends the game's name, over your encrypted chats. Nothing else about your computer is sent.")).small().color(MUTED));
        if self.settings.activity_sharing {
            if let Some(n) = self.node() { if let Some(a) = n.my_activity() { ui.label(egui::RichText::new(trf("Now: Playing {game}", &[("game", &a.name)])).color(GREEN)); } else { ui.label(egui::RichText::new(tr("No game detected right now.")).color(DIM)); } }
        }
        ui.add_space(10.0);
        h(ui, tr("Your games"));
        ui.label(egui::RichText::new(tr("Not detected? Add the program (e.g. MyGame.exe) and the name to show.")).small().color(MUTED));
        let mut remove = None;
        for (i, (exe, name)) in self.settings.custom_games.iter().enumerate() {
            ui.horizontal(|ui| { ui.label(format!("{name}  ({exe})")); if ui.small_button("🗑").clicked() { remove = Some(i); } });
        }
        if let Some(i) = remove { self.settings.custom_games.remove(i); }
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_source("running").selected_text(if self.add_game_exe.is_empty() { tr("Pick a running program") } else { &self.add_game_exe }).width(220.0).show_ui(ui, |ui| {
                if self.running_apps.is_empty() { self.running_apps = self.games.running(); }
                for a in self.running_apps.clone() { if ui.selectable_label(self.add_game_exe == a, &a).clicked() { self.add_game_exe = a.clone(); if self.add_game_name.is_empty() { self.add_game_name = media::norm(&a); } } }
            });
            if ui.small_button("🔄").clicked() { self.running_apps = self.games.running(); }
        });
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.add_game_name).hint_text(tr("Name to show")).desired_width(220.0));
            if ui.add_enabled(!self.add_game_exe.is_empty() && !self.add_game_name.trim().is_empty(), egui::Button::new(tr("Add game"))).clicked() {
                self.settings.custom_games.push((self.add_game_exe.clone(), self.add_game_name.trim().to_string()));
                self.add_game_exe.clear(); self.add_game_name.clear();
            }
        });
    }

    fn s_voice(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Voice & Audio"));
        let v = &mut self.settings.voice;
        let ins = media::input_devices();
        let outs = media::output_devices();
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(tr("INPUT DEVICE")).small().strong().color(MUTED));
                egui::ComboBox::from_id_source("in-dev").width(240.0).selected_text(v.input_device.clone().unwrap_or_else(|| tr("Default").into())).show_ui(ui, |ui| {
                    ui.selectable_value(&mut v.input_device, None, tr("Default"));
                    for d in ins { ui.selectable_value(&mut v.input_device, Some(d.clone()), d); }
                });
            });
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(tr("OUTPUT DEVICE")).small().strong().color(MUTED));
                egui::ComboBox::from_id_source("out-dev").width(240.0).selected_text(v.output_device.clone().unwrap_or_else(|| tr("Default").into())).show_ui(ui, |ui| {
                    ui.selectable_value(&mut v.output_device, None, tr("Default"));
                    for d in outs { ui.selectable_value(&mut v.output_device, Some(d.clone()), d); }
                });
            });
        });
        ui.add_space(6.0);
        ui.add(egui::Slider::new(&mut v.input_gain, 0.0..=4.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("Input volume (boosts your mic before it's sent)")));
        ui.add(egui::Slider::new(&mut v.output_gain, 0.0..=4.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("Output volume (everything you hear)")));
        ui.add(egui::Slider::new(&mut v.noise_gate, 0.0..=0.2).custom_formatter(|x, _| format!("{:.1}%", x * 100.0)).text(tr("Input sensitivity (quieter than this isn't sent)")));
        // Live USB only: the app and the WebKit embeds share ONE PipeWire output. Picking the system
        // output here routes everything (app audio AND embeds/videos) to that device, not just the app.
        if crate::is_live() {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(tr("SYSTEM AUDIO OUTPUT (affects embeds & videos)")).small().strong().color(MUTED));
            if !self.audio_loaded { self.audio_sinks = crate::audio_sinks(); self.audio_loaded = true; }
            let cur = self.audio_sinks.iter().find(|(_, _, d)| *d).map(|(_, l, _)| l.clone())
                .unwrap_or_else(|| tr("Default").into());
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_source("sys-sink").width(360.0).selected_text(cur).show_ui(ui, |ui| {
                    let sinks = self.audio_sinks.clone();
                    for (name, label, _is_def) in sinks {
                        if ui.selectable_label(false, label).clicked() {
                            crate::set_audio_sink(&name);
                            self.audio_sinks = crate::audio_sinks();
                        }
                    }
                });
                if ui.button(tr("Rescan")).clicked() { self.audio_sinks = crate::audio_sinks(); self.audio_loaded = true; }
            });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if self.mic_test.is_none() {
                if ui.button(format!("🎤 {}", tr("Let's check"))).clicked() {
                    self.mic_test_gain.set(self.settings.voice.input_gain);
                    match media::MicTest::start(self.settings.voice.input_device.as_deref(), self.mic_test_gain.clone()) { Ok(t) => self.mic_test = Some(t), Err(e) => self.toast(e) }
                }
            } else if ui.button(tr("Stop testing")).clicked() { self.mic_test = None; }
            if let Some(t) = &self.mic_test {
                let lv = t.level.get();
                let gate = self.settings.voice.noise_gate;
                ui.add(egui::ProgressBar::new((lv * 6.0).clamp(0.0, 1.0)).desired_width(240.0).fill(if lv >= gate { GREEN } else { DIM }));
                ui.ctx().request_repaint_after(Duration::from_millis(50));
            }
        });
        ui.add_space(12.0);
        h(ui, tr("Video"));
        if self.cameras.is_empty() && ui.button(tr("Find cameras")).clicked() { self.cameras = media::list_cameras(); if self.cameras.is_empty() { self.toast(tr("No camera found.")); } }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr("CAMERA")).small().strong().color(MUTED));
            let cur = self.prefs.camera.clone().unwrap_or_else(|| tr("Default").into());
            let mut pick = self.prefs.camera.clone();
            egui::ComboBox::from_id_source("cam-dev").width(260.0).selected_text(cur).show_ui(ui, |ui| {
                if self.cameras.is_empty() { self.cameras = media::list_cameras(); }
                ui.selectable_value(&mut pick, None, tr("Default"));
                for c in self.cameras.clone() { ui.selectable_value(&mut pick, Some(c.clone()), c); }
            });
            if pick != self.prefs.camera { self.prefs.camera = pick; self.prefs.save(&self.data_dir); self.cam_test = None; }
            if ui.small_button("🔄").clicked() { self.cameras = media::list_cameras(); }
        });
        ui.horizontal(|ui| {
            if self.cam_test.is_none() {
                if ui.add_enabled(self.camera.is_none(), egui::Button::new(format!("📷 {}", tr("Test camera")))).clicked() {
                    match media::Camera::start(None, self.prefs.camera.as_deref(), self.ctx.clone()) { Ok(c) => self.cam_test = Some(c), Err(e) => self.toast(e) }
                }
            } else if ui.button(tr("Stop testing")).clicked() { self.cam_test = None; self.cam_preview_tex = None; }
        });
        if let Some(cam) = &self.cam_test {
            if let Some(img) = cam.preview.lock().unwrap().take() {
                match &mut self.cam_preview_tex { Some(t) => t.set(img, egui::TextureOptions::LINEAR), None => self.cam_preview_tex = Some(ui.ctx().load_texture("cam-test", img, egui::TextureOptions::LINEAR)) }
            }
            if let Some(t) = &self.cam_preview_tex { ui.add(egui::Image::new((t.id(), Vec2::new(320.0, 180.0))).rounding(6.0)); } else { ui.spinner(); }
            if let Some(e) = cam.error.lock().unwrap().clone() { ui.colored_label(DND, e); }
        }
        ui.label(egui::RichText::new(tr("Video is sent over Tor at 360p / 15 FPS. Turn the camera on from the call controls.")).small().color(DIM));
        ui.add_space(12.0);
        h(ui, tr("Per-person volume"));
        ui.label(egui::RichText::new(tr("How loud each friend is for you in calls (100% = as they send it).")).small().color(MUTED));
        let friends: Vec<(PublicId, String)> = self.contacts.iter().filter(|c| c.request == FriendState::Accepted && !c.blocked).map(|c| (c.id, c.name.clone())).collect();
        for (id, name) in friends {
            let key = hexid(&id);
            let mut vol = self.settings.user_volume(&key);
            if ui.add(egui::Slider::new(&mut vol, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(&name)).changed() { self.settings.voice.user_volume.insert(key, vol); }
        }
    }

    fn s_screen(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Screen Share"));
        let s = &mut self.settings.screenshare;
        ui.label(egui::RichText::new(tr("Defaults for new screenshares (you can change them while sharing too). 420p at 20 FPS works on most Tor connections.")).small().color(MUTED));
        ui.horizontal(|ui| {
            ui.label(tr("Resolution"));
            egui::ComboBox::from_id_source("s-res").selected_text(format!("{}p", s.height)).show_ui(ui, |ui| { for hh in [240, 360, 420, 480, 720, 1080, 1440] { ui.selectable_value(&mut s.height, hh, format!("{hh}p")); } });
            ui.label(tr("Frame rate"));
            egui::ComboBox::from_id_source("s-fps").selected_text(format!("{} FPS", s.fps)).show_ui(ui, |ui| { for f in [5, 10, 15, 20, 30, 60] { ui.selectable_value(&mut s.fps, f, format!("{f} FPS")); } });
        });
        ui.add(egui::Slider::new(&mut s.quality, 10..=95).text(tr("Image quality")));
        ui.checkbox(&mut s.audio, tr("Share my computer's sound with the screen"));
        ui.add(egui::Slider::new(&mut s.audio_volume, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("Volume of the sound I share")));
        ui.add(egui::Slider::new(&mut s.incoming_audio_volume, 0.0..=2.0).custom_formatter(|x, _| format!("{:.0}%", x * 100.0)).text(tr("Volume of other people's shared sound")));
        if s.reset_button(ui) {}
        let kbs = estimate_kbs(s.height, s.fps, s.quality);
        ui.label(egui::RichText::new(trf("Roughly {kb} KB/s upload while sharing.", &[("kb", &kbs.to_string())])).small().color(if kbs > 600 { IDLE } else { DIM }));
    }

    fn s_notify(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Notifications"));
        ui.checkbox(&mut self.settings.notify.flash_taskbar, tr("Flash the taskbar for new messages"));
        ui.checkbox(&mut self.settings.notify.sound, tr("Play a sound"));
        ui.label(egui::RichText::new(tr("Muted conversations and servers stay quiet unless someone pings you (@your name, @everyone). Do Not Disturb silences everything except pings and calls.")).small().color(MUTED));
        if ui.button(tr("Test sound")).clicked() { media::ding(self.settings.voice.output_device.clone()); }
        if cfg!(target_os = "android") { self.s_background(ui); }
        // iPhone has no 15-minute background check like Android: a fully closed app receives nothing.
        #[cfg(target_os = "ios")]
        {
            ui.add_space(12.0);
            h(ui, tr("While the app is closed"));
            ui.label(egui::RichText::new(tr("On iPhone, Anarchia only receives messages, pings and calls while it's open or in the background. If you fully close it (swipe it away in the app switcher), nothing arrives until you open it again.")).small().color(IDLE));
        }
    }

    /// Phones: staying connected while the app is closed.
    fn s_background(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        h(ui, tr("While the app is closed"));
        if ui.checkbox(&mut self.prefs.keep_running, tr("Keep running in the background")).changed() {
            self.prefs.save(&self.data_dir);
            platform::keep_running(self.prefs.keep_running);
        }
        ui.label(egui::RichText::new(if self.prefs.keep_running {
            tr("Messages, pings and friend requests arrive right away, even from friends without a cloud. Android shows a quiet \"Anarchia is connected\" notification while it runs. Uses more battery.")
        } else {
            tr("Off: Anarchia checks friends' and servers' cloud files about every 15 minutes. Friends without a cloud reach you only once you open the app.")
        }).small().color(MUTED));
        if self.prefs.keep_running {
            ui.add_space(6.0);
            if platform::battery_unrestricted() {
                ui.label(egui::RichText::new(format!("✔ {}", tr("Battery: unrestricted (Android won't cut the connection while the phone is idle)."))).small().color(GREEN));
            } else {
                ui.label(egui::RichText::new(tr("Android may still cut the connection while the phone is idle. Allow Anarchia to run without battery limits:")).small().color(IDLE));
                if ui.button(tr("Allow unrestricted battery use")).clicked() { platform::ask_battery_unrestricted(); }
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(tr("Some phones (Samsung, Xiaomi, Huawei…) have their own battery switches, e.g. \"Never sleeping apps\". Set Anarchia to \"Unrestricted\" there too.")).small().color(MUTED));
                if ui.small_button(tr("Open app settings")).clicked() { platform::open_app_settings(); }
            });
        }
    }

    fn s_appearance(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Appearance"));
        let a = &mut self.settings.appearance;
        ui.horizontal(|ui| {
            ui.label(tr("Accent colour"));
            let mut c = [a.accent[0], a.accent[1], a.accent[2]];
            if ui.color_edit_button_srgb(&mut c).changed() { a.accent = c; }
            for preset in [[0x58, 0x65, 0xf2], [0x23, 0xa5, 0x5a], [0xeb, 0x45, 0x9e], [0xf0, 0xb2, 0x32], [0xe6, 0x7e, 0x22], [0x00, 0xa8, 0xfc], [0x9b, 0x59, 0xb6]] {
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(20.0), egui::Sense::click());
                ui.painter().circle_filled(r.center(), 9.0, hex(preset));
                if a.accent == preset { ui.painter().circle_stroke(r.center(), 10.0, egui::Stroke::new(2.0_f32, BRIGHT)); }
                if resp.clicked() { a.accent = preset; }
            }
        });
        ui.add_space(8.0);
        ui.label(tr("Chat background"));
        let mut kind = match &a.background { Background::Default => 0, Background::Color(_) => 1, Background::Image(_) => 2 };
        ui.horizontal(|ui| {
            ui.selectable_value(&mut kind, 0, tr("Default"));
            ui.selectable_value(&mut kind, 1, tr("Colour"));
            ui.selectable_value(&mut kind, 2, tr("Wallpaper image"));
        });
        match (kind, &a.background) {
            (0, Background::Default) | (1, Background::Color(_)) | (2, Background::Image(_)) => {}
            (0, _) => a.background = Background::Default,
            (1, _) => a.background = Background::Color([0x1e, 0x21, 0x2b]),
            _ => {
                if let Some(p) = crate::platform::FileDialog::new().add_filter(tr("Images"), &["png", "jpg", "jpeg", "webp", "bmp", "gif"]).pick_file() { a.background = Background::Image(p); }
            }
        }
        match &mut a.background {
            Background::Color(c) => { ui.horizontal(|ui| { ui.label(tr("Colour")); ui.color_edit_button_srgb(c); }); }
            Background::Image(p) => {
                ui.label(egui::RichText::new(p.display().to_string()).small().color(DIM));
                if ui.button(tr("Choose another image…")).clicked() { if let Some(np) = crate::platform::FileDialog::new().add_filter(tr("Images"), &["png", "jpg", "jpeg", "webp", "bmp", "gif"]).pick_file() { *p = np; } }
                ui.add(egui::Slider::new(&mut a.wallpaper_dim, 0.0..=0.95).text(tr("Darken (keeps text readable)")));
            }
            Background::Default => {}
        }
        ui.add_space(8.0);
        ui.add(egui::Slider::new(&mut a.ui_scale, 0.8..=1.5).text(tr("Zoom")));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(tr("Animated images:"));
            let g = &mut self.settings.gif_autoplay;
            ui.selectable_value(g, GifAutoplay::Always, tr("Always")); ui.selectable_value(g, GifAutoplay::OnHover, tr("On hover")); ui.selectable_value(g, GifAutoplay::Never, tr("Never"));
        });

        // Live USB only: a screen-resolution picker (xrandr). The installed desktop app leaves the
        // resolution to the OS, so this is hidden there.
        if crate::is_live() {
            ui.add_space(14.0);
            h(ui, tr("Display (live USB)"));
            if !self.disp_loaded {
                self.disp_modes = crate::display_modes();
                self.disp_saved = crate::display_saved();
                self.disp_loaded = true;
            }
            if self.disp_modes.is_empty() {
                ui.label(egui::RichText::new(tr("Couldn't read the screen's resolutions.")).small().color(MUTED));
            } else {
                ui.label(egui::RichText::new(tr("Set the screen resolution. \"Native\" uses the monitor's best mode automatically.")).small().color(MUTED));
                if crate::display_fixed() {
                    ui.label(egui::RichText::new(tr("This computer's graphics card has no driver on the live USB (basic display only), so the resolution can't be changed. Try the computer's other display output, or start it with the other graphics card.")).small().color(IDLE));
                }
                ui.label(egui::RichText::new(trf("Drawn by: {name}", &[("name", crate::renderer())])).small().color(MUTED));
                if crate::draws_in_software() { ui.label(egui::RichText::new(tr("The graphics card isn't being used, so the processor draws everything. A lower resolution makes it faster.")).small().color(IDLE)); }
                let current = self.disp_saved.clone();
                let label = current.clone().unwrap_or_else(|| tr("Native (automatic)").to_string());
                let mut pick: Option<Option<String>> = None;
                egui::ComboBox::from_id_source("iso-res").selected_text(label).show_ui(ui, |ui| {
                    if ui.selectable_label(current.is_none(), tr("Native (automatic)")).clicked() { pick = Some(None); }
                    for (m, cur) in &self.disp_modes {
                        let txt = if *cur { format!("{m}  ({})", tr("current")) } else { m.clone() };
                        if ui.selectable_label(current.as_deref() == Some(m.as_str()), txt).clicked() { pick = Some(Some(m.clone())); }
                    }
                });
                if ui.small_button(tr("Rescan")).clicked() { self.disp_loaded = false; }
                if let Some(sel) = pick {
                    crate::set_display_mode(sel.as_deref());
                    self.disp_saved = sel;
                }
            }
        }
    }

    fn s_language(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Language"));
        ui.label(egui::RichText::new(tr("Used in every window of Anarchia, including the unlock screen.")).small().color(MUTED));
        for l in crate::i18n::LANGS {
            if ui.radio(self.settings.language == l.code, l.label()).clicked() { self.settings.language = l.code.to_string(); }
        }
        ui.add_space(12.0);
        h(ui, tr("Message translation"));
        ui.checkbox(&mut self.prefs.translate, tr("Translate messages written in another language"));
        ui.label(egui::RichText::new(tr("Done entirely on this computer: messages never go to a translation service. Each language needs a small model (about 20-40 MB) that comes with Anarchia or is downloaded once over Tor.")).small().color(MUTED));
        if self.prefs.translate {
            let cur = self.prefs.translate_to.clone();
            let shown = cur.as_deref().map(crate::translate::lang_name).unwrap_or_else(|| tr("Same as the app").to_string());
            let mut pick = cur.clone();
            ui.horizontal(|ui| {
                ui.label(tr("Translate into"));
                egui::ComboBox::from_id_source("tr-to").selected_text(shown).show_ui(ui, |ui| {
                    ui.selectable_value(&mut pick, None, tr("Same as the app"));
                    for code in std::iter::once("en").chain(crate::translate::SUPPORTED.iter().copied()) { ui.selectable_value(&mut pick, Some(code.to_string()), crate::translate::lang_name(code)); }
                });
            });
            if pick != cur { self.prefs.translate_to = pick; }
        }
        let p = &self.prefs;
        if p.translate != self.prefs_saved_translate.0 || p.translate_to != self.prefs_saved_translate.1 { self.prefs.save(&self.data_dir); self.prefs_saved_translate = (self.prefs.translate, self.prefs.translate_to.clone()); }
        if crate::i18n::LANGS.iter().any(|l| l.rtl && l.code == self.settings.language) {
            ui.label(egui::RichText::new(tr("Arabic text is joined and shown right to left; the layout of the app itself stays left to right.")).small().color(DIM));
        }
        if crate::i18n::LANGS.iter().any(|l| l.cjk && l.code == self.settings.language) {
            ui.label(egui::RichText::new(tr("This language uses a font from your system. If you see empty boxes, install a Japanese/Chinese font.")).small().color(DIM));
        }
    }

    fn s_storage(&mut self, ui: &mut egui::Ui, node: &Node) {
        h(ui, tr("Downloads & Cache"));
        ui.label(egui::RichText::new(tr("Files in DMs are only ever sent peer-to-peer, and only to the person they were sent to. Your own files aren't copied: if you delete or move one, it shows as missing for both of you. In servers you choose per file: your cloud, or this device.")).small().color(MUTED));
        ui.add_space(4.0);
        ui.label(egui::RichText::new(tr("SPEED LIMITS (FILES ONLY)")).small().strong().color(MUTED));
        ui.label(egui::RichText::new(tr("Shared by all file transfers, like a torrent client. Calls, voice, video and messages are never limited. 0 = unlimited.")).small().color(DIM));
        let (mut up, mut down) = node.rate_limits();
        let mut lim_changed = false;
        ui.horizontal(|ui| {
            ui.label(tr("Upload"));
            lim_changed |= ui.add(egui::DragValue::new(&mut up).speed(16).clamp_range(0..=1_000_000).suffix(" KB/s")).changed();
            ui.label(tr("Download"));
            lim_changed |= ui.add(egui::DragValue::new(&mut down).speed(16).clamp_range(0..=1_000_000).suffix(" KB/s")).changed();
        });
        if lim_changed { node.set_rate_limits(up, down); }
        ui.horizontal(|ui| {
            ui.label(tr("Downloads folder:"));
            ui.label(egui::RichText::new(self.settings.attachments_dir.display().to_string()).small().color(DIM));
            if ui.button(tr("Change…")).clicked() { if let Some(d) = crate::platform::FileDialog::new().pick_folder() { self.settings.attachments_dir = d; } }
        });
        ui.add_space(6.0);
        ui.label(egui::RichText::new(tr("DOWNLOAD AUTOMATICALLY UP TO")).small().strong().color(MUTED));
        let ad = &mut self.settings.auto_download;
        for (label, v) in [(tr("Images"), &mut ad.images), (tr("Videos"), &mut ad.video), (tr("Audio"), &mut ad.audio), (tr("Other files"), &mut ad.other)] {
            let mut mb = (*v / MB) as u32;
            if ui.add(egui::Slider::new(&mut mb, 0..=2048).logarithmic(true).custom_formatter(|x, _| if x < 1.0 { tr("never").into() } else { format!("{x:.0} MB") }).text(label)).changed() { *v = mb as u64 * MB; }
        }
        ui.label(egui::RichText::new(tr("Bigger files show a Download button; you can download them while the sender is online.")).small().color(DIM));

        ui.add_space(10.0);
        ui.label(egui::RichText::new(tr("DELETE OLD MESSAGES & FILES")).small().strong().color(MUTED));
        ui.label(egui::RichText::new(tr("Clear messages and downloaded files after a while, or keep them forever — your choice.")).small().color(MUTED));
        {
            let del = &mut self.settings.auto_delete;
            let mut keep_msgs = del.messages_after_days.is_none();
            let mut mdays = del.messages_after_days.unwrap_or(365);
            ui.horizontal(|ui| {
                ui.add_enabled(!keep_msgs, egui::Slider::new(&mut mdays, 1..=3650).logarithmic(true).text(tr("delete messages after (days)")));
                ui.checkbox(&mut keep_msgs, tr("Keep forever"));
            });
            del.messages_after_days = if keep_msgs { None } else { Some(mdays) };
            let mut keep_files = del.attachments_after_days.is_none();
            let mut fdays = del.attachments_after_days.unwrap_or(1825);
            ui.horizontal(|ui| {
                ui.add_enabled(!keep_files, egui::Slider::new(&mut fdays, 1..=3650).logarithmic(true).text(tr("delete downloaded files after (days)")));
                ui.checkbox(&mut keep_files, tr("Keep forever"));
            });
            del.attachments_after_days = if keep_files { None } else { Some(fdays) };
        }

        ui.add_space(10.0);
        ui.label(egui::RichText::new(tr("STORAGE")).small().strong().color(MUTED));
        let dl = node.downloads_size();
        ui.label(egui::RichText::new(match node.free_space() {
            Some(f) => trf("Downloads use {used} · {free} free on this drive", &[("used", &human_size(dl)), ("free", &human_size(f))]),
            None => trf("Downloads use {used}", &[("used", &human_size(dl))]),
        }).small());
        if node.is_small_device() { ui.label(egui::RichText::new(tr("Low free space: the cap and auto-delete above are set to save room. Raise them any time.")).small().color(DND)); }
        if ui.button(tr("Clear all downloaded files")).clicked() { let freed = node.clear_downloads(); self.toast(trf("Freed {n} of downloads", &[("n", &human_size(freed))])); }

        ui.add_space(10.0);
        ui.label(egui::RichText::new(tr("ON-DEMAND DOWNLOADS")).small().strong().color(MUTED));
        let mut od = node.on_demand();
        if ui.checkbox(&mut od, tr("Download files only while viewing, delete after leaving")).changed() { node.set_on_demand(od); }
        ui.label(egui::RichText::new(tr("Files under the auto-download cap are fetched while you're in a chat or channel and removed a few minutes after you leave it (a file open in the player is kept). Great for small devices; nothing is synced to your other devices.")).small().color(MUTED));

        ui.add_space(10.0);
        ui.label(egui::RichText::new(tr("IMAGE CACHE")).small().strong().color(MUTED));
        ui.label(egui::RichText::new(tr("Pasted images and images you receive are kept in a cache and deleted after this many days.")).small().color(MUTED));
        let mut never = self.settings.image_cache_days.is_none();
        let mut days = self.settings.image_cache_days.unwrap_or(30);
        ui.horizontal(|ui| {
            ui.add_enabled(!never, egui::Slider::new(&mut days, 1..=365).text(tr("days")));
            ui.checkbox(&mut never, tr("Never delete"));
        });
        self.settings.image_cache_days = if never { None } else { Some(days) };
        let dir = node.image_cache_dir();
        let size: u64 = std::fs::read_dir(&dir).map(|r| r.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(trf("Cache size: {size}", &[("size", &human_size(size))])).small());
            if ui.small_button(tr("Open folder")).clicked() { let _ = std::fs::create_dir_all(&dir); crate::ui_chat::open_path(&dir); }
        });
    }

    fn s_links(&mut self, ui: &mut egui::Ui) {
        h(ui, tr("Link previews"));
        let lp = &mut self.settings.link_previews;
        ui.checkbox(&mut lp.send, tr("Build previews for links I send (fetched by me over Tor)"));
        ui.checkbox(&mut lp.show, tr("Show previews friends send me"));
        ui.checkbox(&mut lp.inline_video, tr("Play videos from links inline"));
        ui.label(egui::RichText::new(tr("Videos from links are fetched straight from the site, which reveals your IP to it. You're asked before each one plays. Video files sent to you are played from your disk.")).small().color(MUTED));
    }

    pub fn cloud_settings(&mut self, ui: &mut egui::Ui, node: &Node) {
        h(ui, tr("Cloud backups"));
        ui.label(egui::RichText::new(tr("Optional and only a fallback. Text a friend hasn't received after ~20 seconds can wait in ONE outbox file in your own cloud storage, readable only by the friends you turn it on for (each can open only their own messages). Delivered messages are removed from it. Files never go to the cloud.")).small());
        ui.checkbox(&mut self.settings.mailbox_enabled, tr("Allow cloud backups (master switch)"));
        let mut auto = node.auto_backup_new();
        if ui.checkbox(&mut auto, tr("Back up for all friends automatically")).changed() { node.set_auto_backup_new(auto); }
        ui.add_space(4.0);
        let (mut check, mut share) = (node.member_cloud_check(), node.member_cloud_share());
        let mut changed = ui.checkbox(&mut check, tr("Check the cloud storages of server members")).on_hover_text(tr("Read the ping mailboxes other members keep in their clouds, so you see pings from while you were offline.")).changed();
        changed |= ui.checkbox(&mut share, tr("Share cloud storage to server members")).on_hover_text(tr("When you ping someone in a community who can't be reached, the ping waits in a small mailbox in your cloud, sealed so only they can open it.")).changed();
        if changed { node.set_member_cloud(check, share); }
        // MASTER cloud-comment switch. Google/Drive put the commenter's ACCOUNT NAME on every comment,
        // visible to anyone who can open the file. Off = Anarchia never comments anywhere.
        let mut dc = node.drive_comments_enabled();
        egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
            if ui.checkbox(&mut dc, egui::RichText::new(tr("Allow leaving comments on cloud files (master switch)")).strong()).changed() { node.set_drive_comments_enabled(dc); }
            ui.label(egui::RichText::new(tr("⚠ Google Drive shows your Google account's NAME on every comment, to anyone who can open that file. Comments are used for pings, \"I joined\" / new-thread notices and cloud friend requests. Turn this OFF to never comment anywhere — those then travel over Tor only. If you leave it ON, use an ALT / anonymous Google account so your real name is never exposed.")).small().color(if dc { DND } else { MUTED }));
        });
        if dc {
            let mut pi = node.ping_inbox_shared();
            if ui.checkbox(&mut pi, tr("Receive server pings through my cloud")).on_hover_text(tr("Server members get the link to your cloud inbox (a small file in your Google Drive). When they ping you and can't reach you over Tor, they can leave the ping there as a comment, sealed so only you can read it. You get it the next time you open a server, or within a few minutes.")).changed() { node.set_ping_inbox_shared(pi); }
            let mut pc = node.ping_comments();
            if ui.checkbox(&mut pc, tr("Offer to leave pings on people's Google Drive when they can't be reached")).on_hover_text(tr("A ping in a thread goes straight to the person over Tor. If that fails (they're offline or not looking at the server), you're asked whether to leave it as a comment on their member file, so they see it when they're back. Google shows your Google account's name on that comment to the file's owner.")).changed() { node.set_ping_comments(pc); }
        }
        ui.label(egui::RichText::new(tr("When on, all your friends are in your one outbox file (once a cloud account is linked), including new ones. A friend you switch off from their menu stays off.")).small().color(MUTED));
        let mut keep = self.settings.outbox_retention_days.unwrap_or(14);
        if ui.add(egui::Slider::new(&mut keep, 1..=60).text(tr("days to keep undelivered text in the cloud"))).changed() { self.settings.outbox_retention_days = Some(keep); }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr("Friends' cloud files are read once each time Anarchia starts (messages, pictures and banners they left while you were away). After that everything arrives live over Tor.")).small().color(MUTED));
        });
        if ui.button(tr("Check friends' cloud files now")).clicked() {
            let (n, msg) = (node.clone(), self.link_msg.clone());
            self.rt.spawn(async move { n.sync_backups_now().await; *msg.lock().unwrap() = tr("Checked.").into(); });
        }
        ui.separator();
        match node.cloud_link() {
            Some(l) => {
                // Google Drive: do my shared files really take comments? (Checked once per run with a
                // test comment on my own friend inbox.)
                if l.provider == "gdrive" && dc {
                    match node.comment_check() {
                        None => { ui.label(egui::RichText::new(tr("Comments on your shared files: checking…")).small().color(DIM)); }
                        Some(e) if e.is_empty() => { ui.label(egui::RichText::new(format!("✔ {}", tr("Comments on your shared files work (friend requests and server notices can be left there). Drive's website hides the comment button for these files because it can't preview them; that's normal."))).small().color(GREEN)); }
                        Some(e) => { ui.label(egui::RichText::new(format!("{}: {e}", tr("Comments on your shared files don't work yet"))).small().color(DND)); }
                    }
                }
                let label = Provider::from_id(&l.provider).map(|p| p.label()).unwrap_or("cloud");
                ui.label(trf("Linked: {provider}", &[("provider", label)]));
                // Signing in with this cloud on other devices.
                let mut on = node.cloud_signin();
                let needs = node.cloud_signin_needs_passphrase();
                if ui.checkbox(&mut on, trf("Sign in with {provider} on new devices", &[("provider", label)])).changed() {
                    if on { self.cs_asking = true; } else { let _ = node.set_cloud_signin(false, None); self.cs_asking = false; }
                }
                if self.cs_asking || needs {
                    egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                        ui.label(egui::RichText::new(if needs { tr("Type your passphrase once: the copy of your account in your cloud is locked with it (a new device has to type it to sign in).") } else { tr("Type your passphrase: the copy of your account in your cloud is locked with it, so signing in on a new device takes your cloud account AND this passphrase.") }).small());
                        ui.horizontal_wrapped(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut self.cs_pass).password(true).hint_text(tr("Your passphrase")).desired_width(220.0));
                            if ui.button(tr("Turn on")).clicked() {
                                match node.set_cloud_signin(true, Some(&self.cs_pass)) { Ok(()) => { self.cs_asking = false; self.cs_pass.clear(); } Err(e) => self.toast(e.to_string()) }
                            }
                            if self.cs_asking && ui.button(tr("Cancel")).clicked() { self.cs_asking = false; self.cs_pass.clear(); }
                        });
                    });
                }
                ui.label(egui::RichText::new(trf("Keeps an encrypted copy of your account in your {provider}, so a new device can sign in with it (choosing a passphrase of its own) and join your account. Whoever can get into your {provider} account could too: protect it with a strong password and two-step verification.", &[("provider", label)])).small().color(MUTED));
                if on {
                    let at = node.cloud_signin_updated();
                    let msg = if at == 0 { tr("Saving your account to your cloud…").to_string() } else if node.device_number() == 0 || node.my_devices().devs.len() < 2 { trf("Saved {when}.", &[("when", &crate::widgets::when(at))]) } else { tr("Kept up to date by the device that writes your cloud.").to_string() };
                    ui.label(egui::RichText::new(msg).small().color(DIM));
                }
                if !node.has_backup_store() { ui.colored_label(DND, tr("This build can't use that provider (not configured). Link again or unlink.")); }
                let mine: Vec<PublicId> = self.contacts.iter().filter(|c| c.backup_mine).map(|c| c.id).collect();
                if ui.button(tr("Unlink account (turns off backups for every friend and deletes the outbox file)")).clicked() {
                    let (n, msg) = (node.clone(), self.link_msg.clone());
                    self.rt.spawn(async move {
                        let mut errs = 0;
                        for id in mine { if n.set_backup(id, false).await.is_err() { errs += 1; } }
                        n.set_backup_store(None);
                        n.set_cloud_link(None);
                        *msg.lock().unwrap() = if errs == 0 { tr("Unlinked.").into() } else { tr("Unlinked. Some files couldn't be deleted; remove the Anarchia folder in your cloud drive by hand.").into() };
                    });
                }
            }
            None => {
                // Every provider gets a sign-in button: you log in with YOUR account in your browser.
                // A provider this build has no app ID for says so instead of disappearing.
                let avail = self.keys.available();
                let busy = *self.linking.lock().unwrap();
                let tor_ok = matches!(self.tor_status(), TorStatus::Ready(_));
                // Anonymity warning: a cloud account can tie this to your real identity.
                egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                    ui.label(egui::RichText::new(format!("🕶 {}", tr("Stay anonymous: use an ALT cloud account"))).strong().color(IDLE));
                    ui.label(egui::RichText::new(tr("The cloud account you link here can tie Anarchia to your real identity — your name shows on any file comment to anyone who can open it, and the provider knows who you are. Make a fresh Google/Dropbox account under a pseudonym (not your real name or usual email) and link THAT, never your personal one.")).small().color(MUTED));
                });
                ui.horizontal_wrapped(|ui| {
                    // Google Drive and Dropbox. (OneDrive isn't offered; iCloud only if a build configures it.)
                    let offered = [Provider::GoogleDrive, Provider::Dropbox].into_iter().chain(avail.iter().copied().filter(|p| *p == Provider::ICloud));
                    for p in offered {
                        let ready = avail.contains(&p);
                        let r = ui.add_enabled(ready && !busy && tor_ok, egui::Button::new(trf("Sign in with {provider}", &[("provider", p.label())])));
                        let r = if ready { r } else { r.on_disabled_hover_text(tr("This copy of Anarchia has no app ID for this provider yet. Whoever builds Anarchia adds it once in cloud-keys.json (see README); after that everyone signs in with their own account.")) };
                        if r.clicked() { self.start_link(node, p); }
                    }
                });
                if avail.is_empty() { ui.label(egui::RichText::new(tr("Sign-in isn't set up in this copy of Anarchia yet (no app IDs in cloud-keys.json).")).small().color(IDLE)); }
                if !tor_ok { ui.label(egui::RichText::new(tr("Waiting for Tor: all cloud traffic goes through it.")).small().color(MUTED)); }
                ui.label(egui::RichText::new(tr("Sign-in opens in your browser (that one step isn't over Tor). Anarchia can only see files it creates itself.")).small().color(MUTED));
            }
        }
        let m = self.link_msg.lock().unwrap().clone();
        if !m.is_empty() { ui.label(egui::RichText::new(m).small()); }
        // Signing in: the addresses to open by hand (a VM, or a browser that didn't open), and a
        // box for the address the browser ended on if it couldn't come back here by itself.
        let info = self.link_info.lock().unwrap().clone();
        if let Some((url, start, paste)) = info {
            egui::Frame::none().fill(ACTIVE).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                let vm = std::env::var("ANARCHIA_NO_BROWSER").map_or(false, |v| !v.trim().is_empty());
                if vm && self.signin_view.is_none() && self.signin_done_for != url { self.signin_req = Some(url.clone()); self.signin_done_for = url.clone(); }
                if ui.button(format!("🔐 {}", tr("Sign in here, inside Anarchia"))).on_hover_text(tr("Opens a small browser window in Anarchia for the sign-in.")).clicked() { self.signin_req = Some(url.clone()); }
                ui.label(egui::RichText::new(tr("Or open this address in your browser (on the computer running this VM, if you're in one):")).small());
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut start.clone()).desired_width(260.0));
                    if ui.small_button(tr("Copy")).clicked() { ui.ctx().copy_text(start.clone()); }
                });
                ui.label(egui::RichText::new(tr("or the full sign-in link:")).small().color(MUTED));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut url.clone()).desired_width(260.0));
                    if ui.small_button(tr("Copy")).clicked() { ui.ctx().copy_text(url.clone()); }
                });
                ui.label(egui::RichText::new(tr("If your browser ends on a page that can't be reached, copy its address and paste it here:")).small().color(MUTED));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.link_paste).hint_text("http://127.0.0.1:53682/?code=…").desired_width(260.0));
                    if ui.add_enabled(!self.link_paste.trim().is_empty(), egui::Button::new(tr("Finish"))).clicked() { let _ = paste.send(std::mem::take(&mut self.link_paste)); }
                });
            });
        }
    }

    fn start_link(&mut self, node: &Node, p: Provider) {
        let Some(http) = self.be.as_ref().map(|b| b.http.clone()) else { return };
        *self.linking.lock().unwrap() = true;
        *self.link_msg.lock().unwrap() = trf("Opening {provider} sign-in in your browser…", &[("provider", p.label())]);
        let (n, keys, msg, busy, ctx, info) = (node.clone(), self.keys.clone(), self.link_msg.clone(), self.linking.clone(), self.ctx.clone(), self.link_info.clone());
        self.rt.spawn(async move {
            let res = async {
                let pending = if p == Provider::ICloud { reaper_cloud::oauth::begin_link_icloud(&keys, http.clone()).await? } else { reaper_cloud::oauth::begin_link(p, &keys).await? };
                *info.lock().unwrap() = Some((pending.url.clone(), pending.start_url.clone(), pending.paste.clone()));
                // In the VM there's no browser: the user opens the address on their own computer.
                if std::env::var("ANARCHIA_NO_BROWSER").map_or(true, |v| v.trim().is_empty()) { crate::platform::open_sign_in(&ctx, &pending.url); }
                ctx.request_repaint();
                let link = pending.finish(http.clone(), Duration::from_secs(600)).await;
                *info.lock().unwrap() = None;
                crate::platform::close_sign_in();
                let link = link?;
                n.set_cloud_link(Some(link.clone()));
                if !install_store(&n, &link, &keys, http as Arc<dyn reaper_node::backup::Http>) { return Err(reaper_node::backup::BackupError::msg("couldn't load the linked account")); }
                Ok::<(), reaper_node::backup::BackupError>(())
            }.await;
            *msg.lock().unwrap() = match res { Ok(()) => trf("{provider} linked. Turn backups on per friend from their menu.", &[("provider", p.label())]), Err(e) => format!("{}: {e}", tr("Linking failed")) };
            *busy.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }
}

fn h(ui: &mut egui::Ui, s: &str) { ui.label(egui::RichText::new(s).strong().size(17.0).color(BRIGHT)); ui.add_space(4.0); }

/// Very rough JPEG size model, for the hint under the screenshare settings.
fn estimate_kbs(height: u32, fps: u32, quality: u8) -> u32 {
    let px = (height as f64 * height as f64 * 16.0 / 9.0) as f64;
    let bpp = 0.06 + quality as f64 / 100.0 * 0.5;
    ((px * bpp / 8.0 / 1024.0) * fps as f64) as u32
}

trait ResetButton { fn reset_button(&mut self, ui: &mut egui::Ui) -> bool; }
impl ResetButton for reaper_core::settings::ScreenShareSettings {
    fn reset_button(&mut self, ui: &mut egui::Ui) -> bool {
        if ui.button(tr("Reset to 420p / 20 FPS")).clicked() { let keep = (self.incoming_audio_volume, self.audio); *self = Default::default(); self.incoming_audio_volume = keep.0; self.audio = keep.1; return true; }
        false
    }
}

#[allow(dead_code)]
fn _c(_: Color32) {}
