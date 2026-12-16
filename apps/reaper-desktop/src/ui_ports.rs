//! Share a web page or another program running on this computer over Tor (Settings > Shared ports),
//! and the question before an .onion link opens.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::App;
use eframe::egui;
use reaper_node::{FriendState, Node};
use reaper_tor::share::{listening, Share};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Entry {
    port: u16,
    #[serde(default)]
    name: String,
    /// Makes the address: a new one gives a new address.
    id: String,
    /// A web page: friends get a link that opens in their browser tab.
    web: bool,
}
enum Run { Starting, On(Share), Failed(String) }

#[derive(Default)]
pub struct Ports {
    list: Option<Vec<Entry>>,
    running: Arc<Mutex<HashMap<String, Run>>>,
    /// Ports with a program on them, looked at every few seconds while the page is open.
    live: Arc<Mutex<HashMap<u16, bool>>>,
    looked: Option<Instant>,
    port: String,
    name: String,
    not_web: bool,
}

fn new_id() -> String { format!("{:016x}", rand::random::<u64>()) }
fn link(e: &Entry, onion: &str) -> String { if e.web { format!("http://{onion}/") } else { format!("{onion}:{}", e.port) } }

/// The .onion site a link goes to, if it goes to one.
pub fn onion_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") { return None; }
    let auth = rest.split(|c| matches!(c, '/' | '?' | '#' | '\\')).next()?;
    let host = auth.rsplit('@').next()?.split(':').next()?.trim_end_matches('.').to_ascii_lowercase();
    host.ends_with(".onion").then_some(host)
}

impl App {
    fn ports_file(&self) -> std::path::PathBuf { self.data_dir.join("shared-ports.json") }
    fn save_ports(&self) {
        if let Some(Ok(b)) = self.ports.list.as_ref().map(serde_json::to_vec) { if let Err(e) = std::fs::write(self.ports_file(), b) { tracing::warn!("shared ports: {e}"); } }
    }
    fn start_port(&self, e: &Entry) {
        let Some(client) = self.tor_client.lock().unwrap().clone() else { return };
        let (run, e, ctx) = (self.ports.running.clone(), e.clone(), self.ctx.clone());
        run.lock().unwrap().insert(e.id.clone(), Run::Starting);
        self.rt.spawn(async move {
            let r = Share::start(&client, &e.id, e.port).await;
            let mut all = run.lock().unwrap();
            // (Stopped again in the meantime: then it ends here.)
            if let Some(slot) = all.get_mut(&e.id) { *slot = match r { Ok(s) => Run::On(s), Err(e) => Run::Failed(e.to_string()) }; }
            ctx.request_repaint();
        });
    }

    #[cfg(test)]
    pub fn share_for_test(&mut self, port: u16) { let e = Entry { port, name: "Test page".into(), id: new_id(), web: true }; self.ports.list = Some(vec![e.clone()]); self.start_port(&e); }
    #[cfg(test)]
    pub fn shared_for_test(&self) -> Option<(String, bool)> {
        let e = self.ports.list.as_ref()?.first()?;
        match self.ports.running.lock().unwrap().get(&e.id)? { Run::On(s) => Some((link(e, &s.onion), s.reachable())), Run::Failed(x) => panic!("{x}"), Run::Starting => None }
    }

    pub fn s_ports(&mut self, ui: &mut egui::Ui, node: &Node) {
        if self.ports.list.is_none() { self.ports.list = Some(std::fs::read(self.ports_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()); }
        let small = |s: &str| egui::RichText::new(s).small().color(MUTED);
        ui.label(egui::RichText::new(tr("Shared ports")).strong().size(16.0).color(BRIGHT));
        ui.label(tr("Let friends open a web page or program that runs on this computer. No router settings: it goes through Tor, and your IP address stays hidden."));
        ui.add_space(4.0);
        ui.colored_label(IDLE, tr("Anyone who has the link can use it, not only the friend you send it to. Share only things that are safe for strangers, or that ask for a password."));
        let ready = self.tor_client.lock().unwrap().is_some();
        if !ready { ui.horizontal(|ui| { ui.spinner(); ui.label(tr("Connecting to Tor…")); }); }

        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            let p = &mut self.ports;
            ui.label(tr("Port"));
            ui.add(egui::TextEdit::singleline(&mut p.port).desired_width(60.0).hint_text("8080"));
            ui.label(tr("Name"));
            ui.add(egui::TextEdit::singleline(&mut p.name).desired_width(140.0).char_limit(40));
            let mut web = !p.not_web;
            if ui.checkbox(&mut web, tr("It's a web page")).changed() { p.not_web = !web; }
            let port = p.port.trim().parse::<u16>().ok().filter(|n| *n > 0);
            if ui.add_enabled(port.is_some() && ready, egui::Button::new(tr("Share"))).clicked() {
                let e = Entry { port: port.unwrap_or(1), name: p.name.trim().to_string(), id: new_id(), web };
                p.port.clear(); p.name.clear();
                if let Some(l) = &mut p.list { l.push(e.clone()); }
                self.save_ports();
                self.start_port(&e);
            }
        });
        ui.separator();

        let list = self.ports.list.clone().unwrap_or_default();
        if self.ports.looked.map_or(true, |t| t.elapsed() > Duration::from_secs(3)) {
            self.ports.looked = Some(Instant::now());
            for port in list.iter().map(|e| e.port) { let (live, ctx) = (self.ports.live.clone(), self.ctx.clone()); self.rt.spawn(async move { let ok = listening(port).await; live.lock().unwrap().insert(port, ok); ctx.request_repaint(); }); }
        }
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        if list.is_empty() { ui.label(small(tr("Nothing shared yet."))); }
        for e in &list {
            enum S { Off, Starting, On(String, bool, usize), Failed(String) }
            let s = match self.ports.running.lock().unwrap().get(&e.id) { None => S::Off, Some(Run::Starting) => S::Starting, Some(Run::Failed(x)) => S::Failed(x.clone()), Some(Run::On(s)) => S::On(s.onion.clone(), s.reachable(), s.open()) };
            let on = !matches!(s, S::Off | S::Failed(_));
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(if e.name.is_empty() { format!("127.0.0.1:{}", e.port) } else { format!("{} · {}", e.name, e.port) }).strong());
                match &s {
                    S::Off => { ui.colored_label(MUTED, tr("Off")); }
                    S::Starting => { ui.spinner(); ui.label(tr("Starting…")); }
                    S::On(_, false, _) => { ui.spinner(); ui.label(tr("Announcing the address, this takes about a minute…")); }
                    S::On(_, true, n) => { ui.colored_label(GREEN, format!("● {}", tr("Shared"))); ui.label(small(&trf("{n} connections", &[("n", &n.to_string())]))); }
                    S::Failed(x) => { ui.colored_label(DND, x); }
                }
            });
            if on && self.ports.live.lock().unwrap().get(&e.port) == Some(&false) { ui.colored_label(IDLE, trf("Nothing is running on port {n} on this computer yet, so friends can't open it.", &[("n", &e.port.to_string())])); }
            if let S::On(onion, _, _) = &s {
                let l = link(e, onion);
                ui.add(egui::Label::new(egui::RichText::new(&l).monospace().small()).wrap(true));
                if !e.web { ui.label(small(tr("Friends need a program that can connect through Tor for this one."))); }
                ui.horizontal(|ui| {
                    if ui.button(tr("Copy link")).clicked() { ui.ctx().copy_text(l.clone()); self.toast(tr("Copied")); }
                    ui.menu_button(tr("Send to a friend"), |ui| {
                        let friends: Vec<_> = self.contacts.iter().filter(|c| c.request == FriendState::Accepted && !c.blocked).map(|c| (c.id, c.name.clone())).collect();
                        if friends.is_empty() { ui.label(tr("No friends yet.")); }
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| for (id, name) in friends {
                            if ui.button(&name).clicked() {
                                let (n, text, flash, ctx) = (node.clone(), if e.name.is_empty() { l.clone() } else { format!("{}: {l}", e.name) }, self.flash.clone(), self.ctx.clone());
                                self.rt.spawn(async move { if let Err(e) = n.send_text(id, &text, None).await { *flash.lock().unwrap() = e.to_string(); ctx.request_repaint(); } });
                                self.toast(trf("Sent to {name}", &[("name", &name)]));
                                ui.close_menu();
                            }
                        });
                    });
                });
            }
            ui.horizontal(|ui| {
                if on { if ui.button(tr("Stop sharing")).clicked() { self.ports.running.lock().unwrap().remove(&e.id); } }
                else if ui.add_enabled(ready, egui::Button::new(tr("Share"))).clicked() { self.start_port(e); }
                let (mut gone, mut fresh) = (false, false);
                fresh |= ui.button(tr("New link")).on_hover_text(tr("Makes a new address. The old link stops working for everyone.")).clicked();
                gone |= ui.button(tr("Remove")).clicked();
                if gone || fresh {
                    self.ports.running.lock().unwrap().remove(&e.id);
                    let mut again = None;
                    if let Some(l) = &mut self.ports.list {
                        if fresh { if let Some(x) = l.iter_mut().find(|x| x.id == e.id) { x.id = new_id(); again = Some(x.clone()); } } else { l.retain(|x| x.id != e.id); }
                    }
                    self.save_ports();
                    if let Some(x) = again.filter(|_| on) { self.start_port(&x); }
                }
            });
            ui.separator();
        }
        ui.label(small(tr("Sharing stops when you exit Anarchia. The links stay the same when you share again.")));
    }

    /// A link to an .onion page was clicked: ask, then open it in Anarchia's own browser (over Tor;
    /// other browsers can't open these).
    pub fn onion_question(&mut self, ctx: &egui::Context) {
        if let Some(u) = ctx.output_mut(|o| { let hit = o.open_url.as_ref().map_or(false, |u| onion_host(&u.url).is_some()); if hit { o.open_url.take() } else { None } }) { self.onion_ask = Some(u.url); }
        let Some(url) = self.onion_ask.clone() else { return };
        let host = onion_host(&url).unwrap_or_default();
        let (mut open, mut go, mut no) = (true, false, false);
        egui::Window::new(tr("Open this onion page?")).open(&mut open).collapsible(false).resizable(false).default_width(440.0).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.add(egui::Label::new(egui::RichText::new(&host).monospace()).wrap(true));
            ui.add_space(6.0);
            ui.label(tr("It opens in Anarchia's own browser, through Tor. Whoever runs the page doesn't see your IP address, but sees what you type or upload there. Only open it if you trust the person who sent it."));
            if cfg!(any(target_os = "android", target_os = "ios")) { ui.label(tr("Phones can't show onion pages inside Anarchia yet. Copy the link into Tor Browser.")); }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if !cfg!(any(target_os = "android", target_os = "ios")) && ui.button(egui::RichText::new(tr("Open page")).strong()).clicked() { go = true; }
                if ui.button(tr("Copy link")).clicked() { ui.ctx().copy_text(url.clone()); no = true; }
                if ui.button(tr("Cancel")).clicked() { no = true; }
            });
        });
        if go { self.browser_open_tab = Some(url); self.show_settings = false; self.view = crate::View::Browser; self.dirty = true; }
        if go || no || !open { self.onion_ask = None; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn onion_links_are_seen() {
        for u in ["http://abc.onion", "HTTPS://ABC.Onion:8080/x?y", "http://abc.onion./", "http://google.com@abc.onion/", "http://www.abc.onion#a"] { assert!(onion_host(u).is_some(), "{u}"); }
        for u in ["https://example.com/abc.onion", "https://abc.onion.example.com", "ftp://abc.onion", "https://example.com?u=http://abc.onion"] { assert!(onion_host(u).is_none(), "{u}"); }
    }
}
