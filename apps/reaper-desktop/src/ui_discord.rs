//! Importing Discord channels from files the user exported, and everything that shows what came from
//! there: old messages, old threads, files being saved, searching the old ones.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::human_size;
use crate::{App, Fit, Modal, View};
use eframe::egui::{self, Color32, Vec2};
use reaper_core::server::{ChannelId, ServerId};
use reaper_node::discord::{scan, Found, Imported, Into_, Kind, Plan, Progress, Scan};
use reaper_node::history::{Extra, SaveWhat, Small};
use reaper_node::{Node, Place, SearchHit};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const EXPORTER: &str = "https://github.com/Tyrrrz/DiscordChatExporter";
const RULES: &str = "https://support-dev.discord.com/hc/en-us/articles/8563934450327-Discord-Developer-Policy";

type Slot<T> = Arc<Mutex<Option<T>>>;
#[derive(Default)]
pub struct DiscordUi {
    paths: Vec<PathBuf>,
    media: Vec<PathBuf>,
    reading: Option<(Arc<Progress>, Slot<Scan>)>,
    found: Option<Scan>,
    /// One per found channel: take it, and where to.
    rows: Vec<(bool, Into_)>,
    server: Option<ServerId>,
    channel: Option<ChannelId>,
    name: String,
    links_only: bool,
    others: bool,
    others_mb: u32,
    running: Option<(Arc<Progress>, Slot<Result<Imported, String>>, u64)>,
    done: Option<Imported>,
    err: String,
    pub help: bool,
    #[cfg(test)]
    pub go: bool,
    resumed: bool,
    /// Old messages that match the search: what was searched, and the answer.
    search: Arc<Mutex<(String, Option<(Vec<SearchHit>, Option<(usize, usize)>)>)>>,
    search_stop: Option<Arc<AtomicBool>>,
    pulling: bool,
}

pub fn small() -> Small { Arc::new(crate::media_prep::small_face) }
/// A Discord name colour that can be read on this app's dark background.
pub fn readable(c: [u8; 3]) -> Color32 {
    let l = (c[0] as u32 * 3 + c[1] as u32 * 6 + c[2] as u32) / 10;
    if l >= 110 { return Color32::from_rgb(c[0], c[1], c[2]); }
    let up = |x: u8| (x as u32 + (140 - l)).min(255) as u8;
    Color32::from_rgb(up(c[0]), up(c[1]), up(c[2]))
}
/// Reactions, the pin and "(edited)" under an old message.
pub fn extras(ui: &mut egui::Ui, x: &Extra) {
    if x.reactions.is_empty() && !x.pinned && !x.edited { return; }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (e, n) in &x.reactions { egui::Frame::none().fill(ACTIVE).rounding(8.0).inner_margin(egui::Margin::symmetric(6.0, 1.0)).show(ui, |ui| ui.label(egui::RichText::new(format!("{e} {n}")).small().color(MUTED))); }
        if x.pinned { ui.label(egui::RichText::new(format!("📌 {}", tr("Pinned"))).small().color(DIM)); }
        if x.edited { ui.label(egui::RichText::new(tr("(edited)")).small().color(DIM)); }
    });
}
fn now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }
/// Just the day.
fn when(t: u64) -> String { if t == 0 { String::new() } else { crate::widgets::when_full(t).split(' ').nth(1).unwrap_or_default().to_string() } }

impl App {
    pub fn open_discord(&mut self, server: Option<ServerId>, channel: Option<ChannelId>) {
        if self.discord.running.is_none() {
            self.discord.server = server;
            self.discord.channel = channel;
            self.discord.done = None;
            self.discord.err.clear();
            self.discord_rows();
        }
        self.modal = Modal::ImportDiscord;
    }
    /// More exports (picked or dropped).
    pub fn discord_add(&mut self, files: Vec<PathBuf>) {
        if self.discord.running.is_some() { return; }
        for f in files { if !self.discord.paths.contains(&f) { self.discord.paths.push(f); } }
        self.discord_read();
    }
    fn discord_read(&mut self) {
        let d = &mut self.discord;
        if let Some((p, _)) = d.reading.take() { p.stop.store(true, Relaxed); }
        d.found = None; d.done = None; d.err.clear();
        if d.paths.is_empty() { return; }
        let (pr, slot): (Arc<Progress>, Slot<Scan>) = Default::default();
        d.reading = Some((pr.clone(), slot.clone()));
        let (paths, media, ctx) = (d.paths.clone(), d.media.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let r = scan(&paths, &media, now(), &pr);
            *slot.lock().unwrap() = Some(r);
            ctx.request_repaint();
        });
    }
    /// Where each found channel goes, to begin with.
    fn discord_rows(&mut self) {
        let d = &mut self.discord;
        let Some(f) = &d.found else { return };
        // Asked for one particular channel, and there's one export: that's where it goes.
        let one = f.channels.len() == 1;
        d.rows = f.channels.iter().map(|_| (true, match d.channel { Some(c) if one => Into_::Channel(c), _ => Into_::New })).collect();
        if d.name.is_empty() { d.name = f.channels.first().map(|c| c.guild_name.clone()).unwrap_or_default(); }
    }

    pub fn discord_modal(&mut self, ctx: &egui::Context, node: &Node) {
        // Reading or importing finished?
        if let Some(s) = self.discord.reading.as_ref().and_then(|r| r.1.lock().unwrap().take()) { self.discord.reading = None; self.discord.found = Some(s); self.discord_rows(); }
        if let Some(r) = self.discord.running.as_ref().and_then(|r| r.1.lock().unwrap().take()) {
            self.discord.running = None;
            self.dirty = true;
            match r {
                Ok(i) => {
                    if !self.discord.links_only { node.history_save_files(i.server, self.discord_what(), small()); }
                    self.discord.done = Some(i);
                    self.discord.found = None; self.discord.paths.clear(); self.discord.media.clear(); self.discord.rows.clear(); self.discord.name.clear();
                }
                Err(e) => self.discord.err = e,
            }
        }
        let mut open = true;
        egui::Window::new(tr("Import channels from Discord")).open(&mut open).collapsible(false).default_width(640.0).anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).fit(ctx).show(ctx, |ui| {
            if !crate::phone(ctx) { ui.set_max_width(640.0); }
            egui::ScrollArea::vertical().id_source("discord-import").auto_shrink([false, true]).max_height((ctx.screen_rect().height() - 120.0).max(200.0)).show(ui, |ui| self.discord_body(ui, node));
        });
        if !open { self.modal = Modal::None; }
    }
    fn discord_what(&self) -> SaveWhat { SaveWhat { other_max: if self.discord.others { (self.discord.others_mb.max(1) as u64) << 20 } else { 0 }, ..Default::default() } }

    fn discord_body(&mut self, ui: &mut egui::Ui, node: &Node) {
        if let Some((pr, _, total)) = &self.discord.running {
            ui.label(egui::RichText::new(tr("Importing…")).strong().color(BRIGHT));
            let n = pr.msgs.load(Relaxed);
            ui.add(egui::ProgressBar::new(n as f32 / (*total).max(1) as f32).text(trf("{n} of {total} messages", &[("n", &n.to_string()), ("total", &total.to_string())])));
            let f = pr.files.load(Relaxed);
            if f > 0 { ui.label(egui::RichText::new(trf("{n} files taken over", &[("n", &f.to_string())])).small().color(MUTED)); }
            if ui.button(tr("Cancel")).clicked() { pr.stop.store(true, Relaxed); }
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            return;
        }
        if let Some(i) = self.discord.done.clone() {
            ui.label(egui::RichText::new(format!("✔ {}", tr("Imported"))).strong().size(18.0).color(GREEN));
            ui.label(trf("{messages} messages in {channels} channels and {threads} threads.", &[("messages", &i.msgs.to_string()), ("channels", &i.channels.to_string()), ("threads", &i.threads.to_string())]));
            self.discord_job(ui, node, i.server);
            ui.label(egui::RichText::new(tr("Members get the old messages when they scroll up, from you or from any member who already has them. They need this version of Anarchia or newer.")).small().color(MUTED));
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(egui::RichText::new(tr("Open")).color(Color32::WHITE)).fill(accent())).clicked() {
                    let ch = node.history_root(i.server).and_then(|r| r.channels.iter().find(|c| c.parent.is_none() && c.count > 0).map(|c| c.id)).or_else(|| node.servers().into_iter().find(|s| s.id == i.server).and_then(|s| s.channels.first().map(|c| c.0.id))).unwrap_or_default();
                    self.view = View::Server(i.server, ch);
                    self.discord.done = None; self.modal = Modal::None; self.dirty = true;
                }
                if ui.button(tr("Import more")).clicked() { self.discord.done = None; }
            });
            return;
        }
        // 1. How it works.
        ui.label(tr("Export the channels you want with DiscordChatExporter (free, not made by us), then pick the files here. Anarchia never asks for your Discord login or token: Discord forbids that."));
        ui.horizontal_wrapped(|ui| {
            ui.hyperlink_to(format!("⬇ {}", tr("Get DiscordChatExporter")), EXPORTER);
            ui.hyperlink_to(tr("Discord's rules"), RULES);
            if ui.selectable_label(self.discord.help, tr("How do I export?")).clicked() { self.discord.help = !self.discord.help; }
        });
        if self.discord.help {
            egui::Frame::none().fill(RAIL).rounding(6.0).inner_margin(10.0).show(ui, |ui| {
                for (n, t) in [
                    tr("Make a bot in Discord's developer portal, switch on its \"Message Content Intent\", and add it to your server. Give its token to the exporter, not your own: Discord can close accounts that are used by programs."),
                    tr("In the exporter, pick the channels (as many as you like: each becomes a file) and the format JSON."),
                    tr("Tick \"Download assets\" to bring the pictures and files along. Without it there are only links, and Discord's links stop working after about a day."),
                    tr("Pick the .json files here. Leave the \"…_Files\" folders next to them."),
                ].into_iter().enumerate() { ui.horizontal_top(|ui| { ui.label(egui::RichText::new(format!("{}.", n + 1)).strong().color(BRIGHT)); ui.label(egui::RichText::new(t).color(MUTED)); }); }
            });
        }
        ui.add_space(6.0);
        if cfg!(any(target_os = "android", target_os = "ios")) {
            ui.colored_label(IDLE, tr("Importing works on a computer. Once it's done there, the channels are here too."));
            return;
        }
        ui.horizontal(|ui| {
            if ui.button(format!("📄 {}", tr("Choose exported files…"))).clicked() { if let Some(f) = crate::platform::FileDialog::new().set_title(tr("Choose exported files…")).add_filter("JSON", &["json"]).pick_files() { self.discord_add(f); } }
            if ui.button(format!("📁 {}", tr("Choose a folder…"))).clicked() { if let Some(f) = crate::platform::FileDialog::new().set_title(tr("Choose a folder…")).pick_folder() { self.discord_add(vec![f]); } }
            if !self.discord.paths.is_empty() && ui.button(tr("Clear")).clicked() { self.discord.paths.clear(); self.discord.media.clear(); self.discord.name.clear(); self.discord_read(); }
        });
        if let Some((pr, _)) = &self.discord.reading {
            ui.horizontal(|ui| { ui.spinner(); ui.label(trf("Reading… {n} messages so far", &[("n", &pr.msgs.load(Relaxed).to_string())])); });
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        if !self.discord.err.is_empty() { ui.colored_label(DND, &self.discord.err); }
        let Some(found) = self.discord.found.clone() else { return };
        for (p, why) in found.bad.iter().take(6) { ui.label(egui::RichText::new(format!("⚠ {}: {why}", p.file_name().unwrap_or_default().to_string_lossy())).small().color(IDLE)); }
        if found.bad.len() > 6 { ui.label(egui::RichText::new(trf("…and {n} more files that aren't channel exports", &[("n", &(found.bad.len() - 6).to_string())])).small().color(IDLE)); }
        if found.channels.is_empty() { if found.bad.is_empty() { ui.label(egui::RichText::new(tr("No exported channels in there (they end in .json).")).color(MUTED)); } return; }
        ui.separator();

        // 2. Which server.
        let me = node.my_id();
        let mine: Vec<_> = self.servers.iter().filter(|s| s.owner == me && !s.is_community && !s.is_group && s.anarchy.is_none()).cloned().collect();
        if self.discord.server.map_or(false, |s| !mine.iter().any(|m| m.id == s)) { self.discord.server = None; }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr("Into")).strong().color(BRIGHT));
            let cur = self.discord.server.and_then(|s| mine.iter().find(|m| m.id == s)).map_or(tr("A new server").to_string(), |s| s.name.clone());
            let before = self.discord.server;
            egui::ComboBox::from_id_source("discord-server").selected_text(cur).width(220.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.discord.server, None, tr("A new server"));
                for s in &mine { ui.selectable_value(&mut self.discord.server, Some(s.id), &s.name); }
            });
            if before != self.discord.server { self.discord.channel = None; for r in &mut self.discord.rows { r.1 = Into_::New; } }
            if self.discord.server.is_none() { ui.add(egui::TextEdit::singleline(&mut self.discord.name).hint_text(tr("Server name")).char_limit(48).desired_width(220.0)); }
        });
        ui.label(egui::RichText::new(tr("It's your server, whoever made the one on Discord. Everyone in it can read what you import, also from channels that were private.")).small().color(IDLE));
        ui.add_space(4.0);

        // 3. Which channels, and where each goes.
        let target = self.discord.server.and_then(|s| mine.iter().find(|m| m.id == s));
        let root = self.discord.server.and_then(|s| node.history_root(s));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(trf("{n} channels", &[("n", &found.channels.len().to_string())])).strong().color(BRIGHT));
            if found.channels.len() > 1 {
                if ui.small_button(tr("All")).clicked() { for r in &mut self.discord.rows { r.0 = true; } }
                if ui.small_button(tr("None")).clicked() { for r in &mut self.discord.rows { r.0 = false; } }
            }
        });
        egui::ScrollArea::vertical().id_source("discord-rows").max_height(230.0).auto_shrink([false, true]).show_rows(ui, 40.0, found.channels.len(), |ui, range| {
            for k in range {
                let f = &found.channels[k];
                let Some(row) = self.discord.rows.get_mut(k) else { continue };
                ui.horizontal(|ui| {
                    ui.set_height(36.0);
                    ui.checkbox(&mut row.0, "");
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(egui::Label::new(egui::RichText::new(title(f)).color(BRIGHT)).truncate(true));
                        let mut t = trf("{n} messages", &[("n", &f.msgs.to_string())]);
                        if f.last > 0 { t = format!("{t} · {} – {}", when(f.first), when(f.last)); }
                        let files = f.local.0 + f.web.0 + f.lost;
                        if files > 0 { t = format!("{t} · {}", trf("{n} files", &[("n", &files.to_string())])); }
                        ui.add(egui::Label::new(egui::RichText::new(t).small().color(DIM)).truncate(true));
                    });
                    if let Some(s) = target { ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let known = root.as_ref().and_then(|r| r.channels.iter().find(|c| c.discord == f.discord));
                        let name = |c: &ChannelId| s.channels.iter().find(|x| &x.0.id == c).map(|x| x.0.name.clone());
                        let auto = match known.and_then(|c| name(&c.id)) { Some(n) => trf("Update #{channel}", &[("channel", &n)]), None if known.is_some() => tr("Update it").into(), None if f.kind == Kind::Thread => tr("An old thread").into(), None => tr("A new channel").to_string() };
                        let cur = match row.1 { Into_::Channel(c) => name(&c).map_or(auto.clone(), |n| format!("#{n}")), Into_::New => auto.clone() };
                        egui::ComboBox::from_id_source(("discord-to", k)).selected_text(cur).width(170.0).show_ui(ui, |ui| {
                            ui.selectable_value(&mut row.1, Into_::New, auto);
                            if known.is_some() { return; }
                            for (c, _) in &s.channels {
                                if reaper_core::server::is_thread_channel(&c.name) || reaper_core::server::is_repo_channel(&c.name) { continue; }
                                // One Discord channel per channel: two would be mixed up.
                                if root.as_ref().map_or(false, |r| r.channels.iter().any(|x| x.id == c.id && x.count > 0)) { continue; }
                                ui.selectable_value(&mut row.1, Into_::Channel(c.id), format!("#{}", c.name));
                            }
                        });
                    }); }
                });
            }
        });
        let chosen: Vec<(Found, Into_)> = found.channels.iter().zip(&self.discord.rows).filter(|x| x.1 .0).map(|x| (x.0.clone(), x.1 .1)).collect();

        // 4. The files.
        let sum = |f: fn(&Found) -> u64| chosen.iter().map(|c| f(&c.0)).sum::<u64>();
        let (local, web, lost) = (sum(|f| f.local.0), sum(|f| f.web.0), sum(|f| f.lost));
        ui.separator();
        ui.label(egui::RichText::new(tr("Pictures and files")).strong().color(BRIGHT));
        if local > 0 { ui.label(egui::RichText::new(format!("✔ {}", trf("{n} came with the export ({size}). They stay on this computer and members get them from you.", &[("n", &local.to_string()), ("size", &human_size(sum(|f| f.local.1)))]))).color(MUTED)); }
        if lost > 0 {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(format!("⚠ {}", trf("{n} can't be had: the links have expired, or the files aren't next to the export. Export again with \"Download assets\" ticked to bring them.", &[("n", &lost.to_string())]))).color(IDLE));
                if ui.small_button(tr("The files are in another folder…")).clicked() { if let Some(f) = crate::platform::FileDialog::new().pick_folder() { self.discord.media.push(f); self.discord_read(); } }
            });
        }
        if web > 0 {
            ui.label(egui::RichText::new(trf("{n} are only links ({size}). Discord's links stop working after about a day.", &[("n", &web.to_string()), ("size", &human_size(sum(|f| f.web.1)))])).color(MUTED));
            ui.radio_value(&mut self.discord.links_only, false, tr("Save pictures, GIFs and sound up to 10 MB on this computer (recommended)")).on_hover_text(tr("Members get them from you or from each other. While nobody who has a file is online, it loads from its Discord link for as long as that works."));
            if !self.discord.links_only {
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.checkbox(&mut self.discord.others, tr("Also videos and other files, up to"));
                    if self.discord.others_mb == 0 { self.discord.others_mb = 50; }
                    ui.add_enabled(self.discord.others, egui::DragValue::new(&mut self.discord.others_mb).clamp_range(1..=2000).suffix(" MB"));
                });
            }
            ui.radio_value(&mut self.discord.links_only, true, tr("Only keep the links")).on_hover_text(tr("Takes no space, but after about a day the pictures and files are gone. Opening one connects to Discord (over Tor)."));
        } else if local == 0 && lost == 0 { ui.label(egui::RichText::new(tr("There are none in these channels.")).color(MUTED)); }
        ui.add_space(8.0);
        let named = self.discord.server.is_some() || !self.discord.name.trim().is_empty();
        #[cfg(test)]
        let go = std::mem::take(&mut self.discord.go);
        #[cfg(not(test))]
        let go = false;
        if ui.add_enabled(!chosen.is_empty() && named, egui::Button::new(egui::RichText::new(trf("Import {n} channels", &[("n", &chosen.len().to_string())])).color(Color32::WHITE)).fill(accent())).clicked() || go {
            let total = chosen.iter().map(|c| c.0.msgs).sum();
            // (Without any links there's nothing to download; people's pictures are links most of the time.)
            let plan = Plan { server: self.discord.server, new_name: self.discord.name.trim().into(), channels: chosen, media: self.discord.media.clone(), web: !self.discord.links_only };
            let (pr, slot): (Arc<Progress>, Slot<Result<Imported, String>>) = Default::default();
            self.discord.running = Some((pr.clone(), slot.clone(), total));
            self.discord.err.clear();
            let (n, ctx) = (node.clone(), self.ctx.clone());
            std::thread::spawn(move || {
                let r = n.import_discord(&plan, &small(), &pr).map_err(|e| e.to_string());
                *slot.lock().unwrap() = Some(r);
                ctx.request_repaint();
            });
        }
    }

    /// How saving the files is going (me, the owner).
    fn discord_job(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId) {
        let Some(j) = node.history_save_job(sid) else { return };
        ui.horizontal_wrapped(|ui| {
            if !j.finished {
                ui.spinner();
                ui.label(egui::RichText::new(trf("Saving the files from Discord: {done} of {total} ({size})", &[("done", &j.done.to_string()), ("total", &j.total.to_string()), ("size", &human_size(j.bytes))])).small().color(MUTED));
                if ui.small_button(tr("Stop")).clicked() { node.history_save_stop(sid); }
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            } else {
                if !j.error.is_empty() { ui.label(egui::RichText::new(format!("{}: {}", tr("Saving the files from Discord stopped"), j.error)).small().color(DND)); }
                else if j.total > 0 { ui.label(egui::RichText::new(trf("{n} files from Discord saved ({size}).", &[("n", &(j.done - j.failed).to_string()), ("size", &human_size(j.bytes))])).small().color(MUTED)); }
                if j.failed > 0 { ui.label(egui::RichText::new(trf("{n} couldn't be downloaded.", &[("n", &j.failed.to_string())])).small().color(IDLE)); }
                if (j.total > 0 || !j.error.is_empty()) && ui.small_button("✖").clicked() { node.history_save_dismiss(sid); }
            }
        });
    }
    pub fn discord_banner(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId) {
        // Saving that was cut short goes on once Tor is there.
        if !self.discord.resumed && self.tor_client.lock().unwrap().is_some() { self.discord.resumed = true; node.history_resume_saves(small()); }
        self.discord_job(ui, node, sid);
    }
    /// The channel's old threads.
    pub fn discord_threads(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: ChannelId) {
        let Some(root) = node.history_root(sid) else { return };
        let n = root.channels.iter().filter(|c| c.parent == Some(ch)).count();
        if n == 0 { return; }
        ui.menu_button(format!("💬 {}", trf("{n} old threads", &[("n", &n.to_string())])), |ui| {
            let all = node.history_threads(sid, ch);
            egui::ScrollArea::vertical().max_height(360.0).show_rows(ui, 22.0, all.len(), |ui, r| {
                ui.set_min_width(300.0);
                for t in &all[r] {
                    if ui.add(egui::Button::new(format!("{}  ({})", t.name, t.count)).wrap(false).frame(false)).on_hover_text(when(t.last)).clicked() { self.view = View::Server(sid, t.id); ui.close_menu(); }
                }
            });
        });
    }
    /// Reading an old part of the channel: how to get back.
    pub fn discord_newer(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, ch: ChannelId) {
        if !node.history_detached(sid, ch) { return; }
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr("You're looking at older messages.")).small().color(MUTED));
            if ui.small_button(tr("Load newer messages")).clicked() { self.msg_window += reaper_core::history::PAGE_MSGS; node.history_newer(sid, ch); }
            if ui.add(egui::Button::new(egui::RichText::new(tr("Jump to the newest")).small().color(Color32::WHITE)).fill(accent())).clicked() { self.jump_to = None; self.msg_window = crate::MSG_PAGE; node.history_latest(sid, ch); }
        });
    }

    // ---------------- search ----------------
    pub fn discord_search(&mut self, node: &Node, scope: Option<Place>) {
        if let Some(s) = self.discord.search_stop.take() { s.store(true, Relaxed); }
        let within = match scope { Some(Place::Dm(_)) => return, Some(Place::Channel(s, c)) => Some((s, c)), None => None };
        if !self.servers.iter().any(|s| within.map_or(true, |w| w.0 == s.id) && node.history_exists(s.id)) { *self.discord.search.lock().unwrap() = Default::default(); return; }
        let (key, q) = (self.search_ran.clone(), self.search_q.clone());
        let stop = Arc::new(AtomicBool::new(false));
        self.discord.search_stop = Some(stop.clone());
        let slot = self.discord.search.clone();
        *slot.lock().unwrap() = (key.clone(), None);
        let (n, ctx) = (node.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            // (Wait for the rest of the word.)
            std::thread::sleep(Duration::from_millis(250));
            if stop.load(Relaxed) { return; }
            let hits = n.history_search(&q, within, 300, &stop);
            let here = within.map(|w| n.history_here(w.0));
            let mut s = slot.lock().unwrap();
            if s.0 == key { s.1 = Some((hits, here)); }
            ctx.request_repaint();
        });
    }
    /// Adds what was found in the old messages, and says when not all of them are on this device.
    pub fn discord_search_ui(&mut self, ui: &mut egui::Ui, node: &Node, scope: Option<Place>) {
        if self.search_q.trim().is_empty() { return; }
        let here = {
            let mut s = self.discord.search.lock().unwrap();
            if s.0 != self.search_ran { return; }
            let Some((hits, here)) = &mut s.1 else { ui.horizontal(|ui| { ui.spinner(); ui.label(egui::RichText::new(tr("Searching the old Discord messages…")).small().color(DIM)); }); return };
            if !hits.is_empty() {
                self.search_hits.append(hits);
                self.search_hits.sort_by_key(|h| std::cmp::Reverse(h.sent_at));
            }
            *here
        };
        let (Some(Place::Channel(sid, _)), Some((a, b))) = (scope, here) else { return };
        if let Some((x, y)) = node.history_pulling(sid) {
            self.discord.pulling = true;
            ui.horizontal(|ui| { ui.spinner(); ui.label(egui::RichText::new(trf("Getting the old messages: {n} of {total} pages", &[("n", &x.to_string()), ("total", &y.to_string())])).small().color(DIM)); });
        } else if std::mem::take(&mut self.discord.pulling) { self.search_ran.clear(); // (search what came)
        } else if a < b {
            ui.label(egui::RichText::new(trf("Only {n}% of this server's old Discord messages are on this device.", &[("n", &(a * 100 / b.max(1)).to_string())])).small().color(IDLE));
            if ui.small_button(tr("Get all of them")).on_hover_text(tr("Text only. Pictures and files still come when you look at them.")).clicked() { node.history_get_all(sid); }
        }
    }
}
fn title(f: &Found) -> String {
    let n = match f.kind { Kind::Text => format!("# {}", f.name), Kind::Voice => format!("🔊 {}", f.name), Kind::Thread => format!("💬 {}", f.name) };
    let up = f.parent.as_ref().map(|p| p.1.clone()).unwrap_or_else(|| f.category.clone());
    if up.is_empty() { n } else { format!("{n}   ({up})") }
}
