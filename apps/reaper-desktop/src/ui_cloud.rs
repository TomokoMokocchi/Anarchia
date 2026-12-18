//! Home → Cloud: every request the app makes to cloud storage (when, what, whether it worked, how
//! long since the last one), limits on how often it may talk to the cloud, "do it now" buttons,
//! and what gets kept in the cloud at all.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::human_size;
use crate::App;
use eframe::egui::{self, Color32};
use reaper_cloud::meter::{self, Kind};
use reaper_node::{CloudAction, Node};

fn ago(ms: u64, now_ms: u64) -> String {
    let s = now_ms.saturating_sub(ms) / 1000;
    if s < 60 { format!("{s}s") } else if s < 3600 { format!("{}m {}s", s / 60, s % 60) } else if s < 86_400 { format!("{}h {}m", s / 3600, (s % 3600) / 60) } else { format!("{}d", s / 86_400) }
}
fn gap(ms: u64) -> String { if ms < 1000 { format!("{ms} ms") } else if ms < 60_000 { format!("{:.1}s", ms as f64 / 1000.0) } else { format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000) } }
fn clock(ms: u64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms as i64).single().map(|t| t.format("%H:%M:%S").to_string()).unwrap_or_default()
}

impl App {
    pub fn cloud_view(&mut self, ui: &mut egui::Ui, node: &Node) {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        ui.label(egui::RichText::new(format!("☁ {}", tr("Cloud"))).strong().size(16.0).color(BRIGHT));
        let linked = node.cloud_link().map(|l| format!("{} ({})", l.account_label, l.provider));
        ui.label(egui::RichText::new(match &linked { Some(l) => trf("Linked: {who}", &[("who", l)]), None => tr("No cloud account linked (Settings → Cloud backup). Reading friends' and servers' shared files still shows here.").to_string() }).small().color(MUTED));
        ui.separator();
        egui::ScrollArea::vertical().id_source("cloud-scroll").auto_shrink([false, false]).show(ui, |ui| {
            self.cloud_stats(ui, now_ms);
            ui.add_space(6.0);
            egui::CollapsingHeader::new(egui::RichText::new(tr("Limits")).strong()).id_source("cloud-limits").default_open(true).show(ui, |ui| self.cloud_limits(ui, node));
            egui::CollapsingHeader::new(egui::RichText::new(tr("Do it now")).strong()).id_source("cloud-now").default_open(true).show(ui, |ui| self.cloud_buttons(ui, node));
            egui::CollapsingHeader::new(egui::RichText::new(tr("What's kept in the cloud")).strong()).id_source("cloud-what").default_open(false).show(ui, |ui| self.cloud_what(ui, node));
            egui::CollapsingHeader::new(egui::RichText::new(tr("Requests")).strong()).id_source("cloud-log").default_open(true).show(ui, |ui| self.cloud_log(ui, now_ms));
        });
    }

    fn cloud_stats(&mut self, ui: &mut egui::Ui, now_ms: u64) {
        let all = meter::entries();
        let last = all.last().map(|e| e.at_ms);
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(match last { Some(t) => trf("Last request {t} ago", &[("t", &ago(t, now_ms))]), None => tr("No requests yet this session").to_string() }).color(BRIGHT));
            if meter::paused() { ui.label(egui::RichText::new(tr("PAUSED")).strong().color(Color32::from_rgb(240, 178, 50))); }
        });
        egui::Grid::new("cloud-stats").num_columns(5).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in ["", "last minute", "last hour", "failed (hour)", "provider said slow down (hour)"] { ui.label(egui::RichText::new(if h.is_empty() { "" } else { tr(h) }).small().color(MUTED)); }
            ui.end_row();
            for (label, k) in [("Your account", Some(Kind::Account)), ("Reading shared files", Some(Kind::Public)), ("All", None)] {
                let (m, _, _) = meter::counts(k, 60);
                let (h, bad, lim) = meter::counts(k, 3600);
                ui.label(tr(label));
                ui.label(m.to_string());
                ui.label(h.to_string());
                ui.label(egui::RichText::new(bad.to_string()).color(if bad > 0 { DND } else { MUTED }));
                ui.label(egui::RichText::new(lim.to_string()).color(if lim > 0 { DND } else { MUTED }));
                ui.end_row();
            }
        });
        ui.label(egui::RichText::new(tr("Google Drive allows each account thousands of requests a minute; what can run out first is the app's shared daily quota across all its users. \"Provider said slow down\" counts the times it pushed back: if that number grows, lower the limits below.")).small().color(DIM));
    }

    fn cloud_limits(&mut self, ui: &mut egui::Ui, node: &Node) {
        let (mut a, mut p) = meter::limits();
        let fmt = |v: f64, _: std::ops::RangeInclusive<usize>| if v < 0.5 { tr("no limit").to_string() } else { format!("{v:.0} / min") };
        let ca = ui.add(egui::Slider::new(&mut a, 0..=300).text(tr("your account")).custom_formatter(fmt)).changed();
        let cp = ui.add(egui::Slider::new(&mut p, 0..=300).text(tr("reading shared files")).custom_formatter(fmt)).changed();
        if ca || cp { meter::set_limits(a, p); node.set_cloud_limits(a, p); }
        if (a > 0 && a < 20) || (p > 0 && p < 20) {
            ui.label(egui::RichText::new(tr("A limit this low makes everything through the cloud very slow (messages to offline friends, server updates, sign-in copy). Drag it all the way left for no limit.")).small().color(Color32::from_rgb(240, 178, 50)));
        }
        ui.label(egui::RichText::new(tr("Over the limit, requests wait for a free slot (nothing is dropped). Lower = gentler on the cloud, but uploads and new messages from people who are offline arrive later.")).small().color(DIM));
        let mut paused = meter::paused();
        if ui.checkbox(&mut paused, tr("Pause all cloud requests")).changed() { meter::set_paused(paused); }
    }

    fn cloud_buttons(&mut self, ui: &mut egui::Ui, node: &Node) {
        ui.horizontal_wrapped(|ui| {
            if ui.button(tr("⬆ Upload sign-in copy")).on_hover_text(tr("Your account copy for signing in on a new device (only if something changed). Whichever of your devices is online writes it; if several are, the first one.")).clicked() {
                if !node.upload_cloud_signin_now() { self.toast(tr("Another of your devices is online right now and writes it. If that one goes offline, this one takes over by itself.").to_string()); }
            }
            if ui.button(tr("⬆ Back up for friends")).on_hover_text(tr("The messages waiting for friends who are offline")).clicked() { node.cloud_action(CloudAction::UploadBackups); }
            if ui.button(tr("⇅ Sync GIFs")).clicked() { node.cloud_action(CloudAction::SyncGifs); }
            if ui.button(tr("⬇ Check friends' files")).on_hover_text(tr("Anything new from friends who are offline")).clicked() { node.cloud_action(CloudAction::ReadFriends); }
            if ui.button(tr("⬇ Check server files")).on_hover_text(tr("Hosts' server files and members' files")).clicked() { node.cloud_action(CloudAction::ReadServers); }
        });
        // Servers joined before the picker existed (or never connected): one Google window for all.
        let need = node.servers_needing_access();
        if !need.is_empty() && reaper_cloud::picker::available(&self.keys) {
            ui.add_space(4.0);
            let names: Vec<String> = need.iter().map(|(_, n, _)| n.trim_start_matches(reaper_core::server::COMMUNITY_PREFIX).to_string()).collect();
            ui.label(egui::RichText::new(trf("{n} of your servers can't use their host's Google Drive file yet ({list}).", &[("n", &need.len().to_string()), ("list", &names.join(", "))])).small().color(MUTED));
            let status = self.notice_busy.lock().unwrap().clone();
            match status {
                Some(s) => { ui.label(egui::RichText::new(s).small().color(MUTED)); }
                None => if ui.button(tr("Connect all of them (one Google window)")).clicked() {
                    let (n, keys, busy, ctx, web) = (node.clone(), self.keys.clone(), self.notice_busy.clone(), ui.ctx().clone(), self.web_cmd.clone());
                    *busy.lock().unwrap() = Some(tr("Waiting for you in the browser…").into());
                    self.rt.spawn(async move {
                        let files: Vec<String> = need.iter().map(|(_, _, f)| f.clone()).collect();
                        let res = async {
                            let store = crate::STORE.lock().unwrap().clone().ok_or(reaper_node::backup::BackupError::NotLinked)?;
                            let token = store.fresh_token().await?;
                            let p = reaper_cloud::picker::begin_pick_many(&keys, &token, &files).await?;
                            if crate::vm_no_browser() { *web.lock().unwrap() = Some(Some(p.url.clone())); ctx.request_repaint(); } else { crate::platform::open_sign_in(&ctx, &p.url); }
                            let r = p.finish_many(std::time::Duration::from_secs(300)).await;
                            crate::platform::close_sign_in();
                            r
                        }.await;
                        if crate::vm_no_browser() { *web.lock().unwrap() = Some(None); }
                        match res {
                            Ok(got) => {
                                for (sid, _, f) in &need { if got.contains(f) { n.remember_pick(f); n.notice_granted(*sid); } }
                                let left = need.iter().filter(|(_, _, f)| !got.contains(f)).count();
                                *busy.lock().unwrap() = if left == 0 { None } else { Some(trf("{n} weren't selected: try again for those.", &[("n", &left.to_string())])) };
                            }
                            Err(e) => { *busy.lock().unwrap() = Some(format!("{}: {e}", tr("Didn't work"))); }
                        }
                        ctx.request_repaint();
                    });
                }
            }
        }
        let at = node.cloud_signin_updated();
        if at > 0 {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            ui.label(egui::RichText::new(trf("Sign-in copy checked {t} ago (it's uploaded every 2 minutes when something changed)", &[("t", &ago(at * 1000, now * 1000))])).small().color(MUTED));
        }
    }

    fn cloud_what(&mut self, ui: &mut egui::Ui, node: &Node) {
        let pid = egui::Id::new("cloud-sync-pending");
        let mut s = ui.data(|d| d.get_temp::<reaper_node::CloudSync>(pid)).unwrap_or_else(|| node.cloud_sync());
        let before = s;
        ui.label(egui::RichText::new(tr("Always kept: your friends (names, pronouns, bios) and your own profile (name, picture, banner, bio, pronouns, name colour and font). The rest is up to you: less = smaller, faster uploads; a new device gets the rest from your friends and servers over time.")).small().color(MUTED));
        ui.checkbox(&mut s.servers, tr("Servers I'm in"));
        ui.add_enabled_ui(s.servers, |ui| {
            ui.indent("srv-sub", |ui| {
                ui.checkbox(&mut s.server_messages, tr("Server messages"));
                ui.checkbox(&mut s.threads, tr("Threads"));
            });
        });
        ui.checkbox(&mut s.dms, tr("Direct messages"));
        ui.checkbox(&mut s.friend_pics, tr("Friends' profile pictures"));
        ui.checkbox(&mut s.friend_banners, tr("Friends' banners"));
        ui.checkbox(&mut s.invites, tr("Unused friend codes"));
        let max = reaper_node::gifs::MAX_GIFS as u32;
        ui.add(egui::Slider::new(&mut s.gifs_max, 0..=max).text(tr("GIFs kept in the cloud (newest first)")).custom_formatter(move |v, _| if v < 0.5 { tr("none").to_string() } else if v as u32 >= max { tr("all").to_string() } else { format!("{v:.0}") }));
        let n = node.gifs().len();
        ui.label(egui::RichText::new(trf("You have {n} GIFs. Ones over the limit stay on this device only.", &[("n", &n.to_string())])).small().color(DIM));
        // Sliders change every frame while dragged: save when let go.
        if s != before { ui.data_mut(|d| d.insert_temp(pid, s)); }
        if !ui.ctx().input(|i| i.pointer.any_down()) {
            if let Some(p) = ui.data_mut(|d| d.remove_temp::<reaper_node::CloudSync>(pid)) { node.set_cloud_sync(p); }
        }
    }

    fn cloud_log(&mut self, ui: &mut egui::Ui, now_ms: u64) {
        let id = egui::Id::new("cloud-failed-only");
        let mut failed_only = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
        ui.horizontal(|ui| {
            if ui.checkbox(&mut failed_only, tr("Only failed")).changed() { ui.data_mut(|d| d.insert_temp(id, failed_only)); }
            if ui.small_button(tr("Clear")).clicked() { meter::clear(); }
        });
        let all = meter::entries();
        // Newest first, with the time since the request before it.
        let rows: Vec<(meter::Entry, Option<u64>)> = all.iter().enumerate().rev().map(|(i, e)| (e.clone(), i.checked_sub(1).map(|j| e.at_ms.saturating_sub(all[j].at_ms)))).filter(|(e, _)| !failed_only || !e.ok).collect();
        if rows.is_empty() { ui.label(egui::RichText::new(tr("Nothing yet.")).color(MUTED)); return; }
        egui::Grid::new("cloud-log-grid").striped(true).num_columns(8).spacing([10.0, 2.0]).show(ui, |ui| {
            for h in ["time", "ago", "after previous", "", "what", "result", "took", "size"] { ui.label(egui::RichText::new(if h.is_empty() { "" } else { tr(h) }).small().color(MUTED)); }
            ui.end_row();
            for (e, prev) in rows.iter().take(300) {
                ui.label(egui::RichText::new(clock(e.at_ms)).small().monospace());
                ui.label(egui::RichText::new(ago(e.at_ms, now_ms)).small());
                ui.label(egui::RichText::new(prev.map(gap).unwrap_or_default()).small().color(MUTED));
                ui.label(egui::RichText::new(if e.kind == Kind::Account { "👤" } else { "🌐" }).small()).on_hover_text(if e.kind == Kind::Account { tr("Your account") } else { tr("Reading a shared file (no account)") });
                ui.label(egui::RichText::new(e.what).small().color(BRIGHT)).on_hover_text(format!("{} {}{}", e.host, e.path, if e.waited_ms > 0 { format!("\n{}", trf("waited {t} for the limit", &[("t", &gap(e.waited_ms as u64))])) } else { String::new() }));
                let res = if e.ok { format!("✔ {}", e.status) } else if e.status == 0 { format!("✖ {}", tr("no answer")) } else { format!("✖ {}", e.status) };
                let r = ui.label(egui::RichText::new(res).small().color(if e.ok { Color32::from_rgb(87, 242, 135) } else if meter::is_rate_limited(e) { Color32::from_rgb(240, 178, 50) } else { DND }));
                if let Some(err) = &e.error { r.on_hover_text(err); }
                ui.label(egui::RichText::new(gap(e.ms as u64)).small().color(MUTED));
                ui.label(egui::RichText::new(human_size(e.bytes)).small().color(MUTED));
                ui.end_row();
            }
        });
        if rows.len() > 300 { ui.label(egui::RichText::new(trf("…and {n} older", &[("n", &(rows.len() - 300).to_string())])).small().color(DIM)); }
    }
}
