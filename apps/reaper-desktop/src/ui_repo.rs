//! A repository channel (📦): the git repository every follower keeps a copy of. Phase 1: follow it,
//! clone/push with your own git (desktop) against the local copy, browse branches, files and commits.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::human_size;
use crate::App;
use eframe::egui::{self, Color32};
use reaper_core::server::{ChannelId, ServerId};
use reaper_node::Node;

/// What's open in one repository channel (kept in egui's memory, per channel).
#[derive(Clone, Default)]
struct RepoUi { branch: String, path: String, file: Option<String>, commits: bool, activity: bool, editing: Option<(String, String)>, msg: String, new_name: String }

fn ago(t: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let s = (now - t).max(0);
    if s < 3600 { format!("{}m", s / 60) } else if s < 86_400 { format!("{}h", s / 3600) } else { format!("{}d", s / 86_400) }
}

impl App {
    pub fn repo_view(&mut self, ui: &mut egui::Ui, node: &Node, sid: ServerId, chan: &reaper_core::server::Channel) {
        let ch: ChannelId = chan.id;
        let name = chan.name.trim_start_matches(reaper_core::server::REPO_PREFIX).to_string();
        let id = egui::Id::new(("repo-ui", sid, ch));
        let mut st: RepoUi = ui.data(|d| d.get_temp(id)).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("📦 {name}")).strong().size(16.0).color(BRIGHT));
        });
        if !node.repo_following(sid, ch) {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new(tr("A git repository with no host: everyone who follows it keeps a full copy on their device, and new commits spread member to member over Tor.")).color(MUTED));
                ui.add_space(8.0);
                if ui.add(egui::Button::new(egui::RichText::new(format!("📥 {}", tr("Follow repository"))).color(Color32::WHITE)).fill(accent())).clicked() {
                    if let Err(e) = node.repo_follow(sid, ch, true) { self.toast(e.to_string()); }
                }
            });
            return;
        }
        // Clone / push with your own git, against the copy on this device.
        let path = node.repo_path(sid, ch);
        egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(tr("Your copy:")).small().color(MUTED));
                let url = format!("file:///{}", path.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
                ui.label(egui::RichText::new(&url).small().monospace());
                if ui.small_button(tr("Copy")).on_hover_text(tr("git clone / git push this address with your own git; Anarchia sends new commits to the others.")).clicked() { ui.ctx().copy_text(url.clone()); }
                if ui.small_button(tr("Stop following")).clicked() { let _ = node.repo_follow(sid, ch, false); }
                let n = node.repo_followers(sid, ch).len();
                ui.label(egui::RichText::new(if n == 0 { tr("No other followers online lately: new commits go out when someone else follows it.").to_string() } else { trf("Kept in step with {n} other followers.", &[("n", &n.to_string())]) }).small().color(DIM));
            });
        });
        let branches = node.repo_branches(sid, ch);
        let (size, full) = node.repo_size(sid, ch);
        if full { ui.label(egui::RichText::new(trf("Your copy is {size}, over the 200 MB limit: new commits aren't fetched any more.", &[("size", &human_size(size))])).small().color(DND)); }
        let conflicts = node.repo_conflicts(sid, ch);
        if !conflicts.is_empty() {
            egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(8.0).show(ui, |ui| {
                ui.label(egui::RichText::new(trf("{n} push(es) clashed with another one and were kept aside (nothing is lost). Merge them here, or with your git:", &[("n", &conflicts.len().to_string())])).small());
                ui.label(egui::RichText::new("git fetch anarchia 'refs/anarchia/conflicts/*:refs/remotes/conflicts/*'").monospace().small());
                for (n, id) in &conflicts {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("{n} → {}", &id[..7.min(id.len())])).small().color(MUTED));
                        let into = n.split_once('/').map(|x| x.1).unwrap_or("main").to_string();
                        if ui.small_button(trf("Merge into {branch}", &[("branch", &into)])).clicked() {
                            match node.repo_merge_conflict(sid, ch, n) {
                                Ok(reaper_node::git_local::Merged::Conflicts(files)) => self.toast(trf("Both sides changed the same lines in: {files}. Merge those with git.", &[("files", &files.join(", "))])),
                                Ok(reaper_node::git_local::Merged::AlreadyIn) => self.toast(tr("Already merged: the conflict branch was removed.").to_string()),
                                Ok(_) => self.toast(trf("Merged into {branch}: it goes to the other followers now.", &[("branch", &into)])),
                                Err(e) => self.toast(e.to_string()),
                            }
                        }
                    });
                }
            });
        }
        if st.branch.is_empty() { st.branch = branches.first().map(|b| b.0.clone()).unwrap_or_else(|| "main".into()); }
        // Editing a file in the app (phones / the VM have no git): commit it from here.
        if let Some((path, mut text)) = st.editing.clone() {
            ui.label(egui::RichText::new(trf("Editing {file} on {branch}", &[("file", &path), ("branch", &st.branch)])).strong());
            let h = (ui.available_height() - 80.0).max(120.0);
            egui::ScrollArea::vertical().id_source(("repo-edit", sid, ch)).max_height(h).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(&mut text).code_editor().desired_width(f32::INFINITY).desired_rows(20));
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut st.msg).hint_text(tr("What changed (commit message)")).desired_width(320.0));
                if ui.add(egui::Button::new(egui::RichText::new(tr("Commit")).color(Color32::WHITE)).fill(accent())).clicked() {
                    match node.repo_commit(sid, ch, &st.branch, &path, text.as_bytes(), &st.msg) {
                        Ok(_) => { st.editing = None; st.msg.clear(); self.toast(tr("Committed: it goes to the other followers now.").to_string()); }
                        Err(e) => self.toast(e.to_string()),
                    }
                    ui.data_mut(|d| d.insert_temp(id, st.clone()));
                    return;
                }
                if ui.button(tr("Cancel")).clicked() { st.editing = None; ui.data_mut(|d| d.insert_temp(id, st.clone())); return; }
            });
            if st.editing.is_some() { st.editing = Some((path, text)); }
            ui.data_mut(|d| d.insert_temp(id, st));
            return;
        }
        if branches.is_empty() {
            ui.add_space(16.0);
            ui.label(egui::RichText::new(tr("Empty so far. Push your first commit to the address above:")).color(MUTED));
            ui.label(egui::RichText::new("git remote add anarchia <address>\ngit push anarchia main").monospace().small());
            if node.may_post(sid, ch) && ui.button(format!("➕ {}", tr("Or start with a README here"))).clicked() {
                st.branch = "main".into();
                st.editing = Some(("README.md".into(), format!("# {name}\n")));
            }
            ui.data_mut(|d| d.insert_temp(id, st)); return;
        }
        if !branches.iter().any(|b| b.0 == st.branch) { st.branch = branches[0].0.clone(); st.path.clear(); st.file = None; }
        let tip = branches.iter().find(|b| b.0 == st.branch).map(|b| b.1.clone()).unwrap_or_default();
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_source(("repo-branch", sid, ch)).selected_text(format!("⎇ {}", st.branch)).show_ui(ui, |ui| {
                for (b, _) in &branches { if ui.selectable_label(*b == st.branch, b).clicked() { st.branch = b.clone(); st.path.clear(); st.file = None; } }
            });
            if ui.selectable_label(!st.commits && !st.activity, tr("Files")).clicked() { st.commits = false; st.activity = false; }
            if ui.selectable_label(st.commits, tr("Commits")).clicked() { st.commits = true; st.activity = false; }
            if ui.selectable_label(st.activity, tr("Activity")).clicked() { st.activity = true; st.commits = false; }
        });
        ui.separator();
        egui::ScrollArea::vertical().id_source(("repo-scroll", sid, ch)).auto_shrink([false, false]).show(ui, |ui| {
            if st.activity {
                let msgs = node.server_messages(sid, ch);
                if msgs.is_empty() { ui.label(egui::RichText::new(tr("No pushes yet.")).color(MUTED)); }
                for m in msgs.iter().rev().take(200) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(&m.author_name).strong());
                        ui.label(&m.body);
                        ui.label(egui::RichText::new(ago(m.sent_at as i64)).small().color(DIM));
                    });
                }
                return;
            }
            if st.commits {
                for c in node.repo_log(sid, ch, &tip, 200) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(&c.id[..7.min(c.id.len())]).monospace().small().color(DIM));
                        ui.label(egui::RichText::new(&c.summary).color(BRIGHT));
                        ui.label(egui::RichText::new(format!("{} · {}", c.author, ago(c.time))).small().color(MUTED));
                    });
                }
                return;
            }
            // Where I am: repo / dir / dir (each part goes back up).
            ui.horizontal_wrapped(|ui| {
                if ui.link(&name).clicked() { st.path.clear(); st.file = None; }
                let parts: Vec<String> = st.path.split('/').filter(|p| !p.is_empty()).map(String::from).collect();
                for (i, p) in parts.iter().enumerate() {
                    ui.label("/");
                    if ui.link(p).clicked() { st.path = parts[..=i].join("/"); st.file = None; }
                }
                if let Some(f) = &st.file { ui.label("/"); ui.label(egui::RichText::new(f).strong()); }
            });
            if let Some(f) = st.file.clone() {
                let full = if st.path.is_empty() { f.clone() } else { format!("{}/{}", st.path, f) };
                let bytes = node.repo_file(sid, ch, &tip, &full);
                if node.may_post(sid, ch) && ui.small_button(format!("✏ {}", tr("Edit"))).clicked() {
                    if let Some(t) = bytes.clone().and_then(|b| String::from_utf8(b).ok()) { st.editing = Some((full.clone(), t)); }
                    else { self.toast(tr("Only text files can be edited here.").to_string()); }
                }
                match bytes {
                    Some(bytes) if bytes.len() > 512 * 1024 => { ui.label(egui::RichText::new(trf("Too big to show here ({size}).", &[("size", &human_size(bytes.len() as u64))])).color(MUTED)); }
                    Some(bytes) => match String::from_utf8(bytes) {
                        Ok(text) => { ui.add(egui::Label::new(egui::RichText::new(text).monospace().size(12.5)).wrap(false)); }
                        Err(_) => { ui.label(egui::RichText::new(tr("A binary file.")).color(MUTED)); }
                    },
                    None => { ui.label(egui::RichText::new(tr("Not in this branch.")).color(MUTED)); st.file = None; }
                }
                return;
            }
            if node.may_post(sid, ch) {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut st.new_name).hint_text(tr("new-file.txt")).desired_width(180.0));
                    if ui.small_button(format!("➕ {}", tr("New file"))).clicked() && !st.new_name.trim().is_empty() {
                        let full = if st.path.is_empty() { st.new_name.trim().to_string() } else { format!("{}/{}", st.path, st.new_name.trim()) };
                        st.editing = Some((full, String::new()));
                        st.new_name.clear();
                    }
                });
            }
            let entries = node.repo_tree(sid, ch, &tip, &st.path).unwrap_or_default();
            let mut readme = None;
            for e in &entries {
                ui.horizontal(|ui| {
                    let icon = if e.dir { "📁" } else { "📄" };
                    if ui.link(format!("{icon} {}", e.name)).clicked() {
                        if e.dir { st.path = if st.path.is_empty() { e.name.clone() } else { format!("{}/{}", st.path, e.name) }; } else { st.file = Some(e.name.clone()); }
                    }
                    if !e.dir { ui.label(egui::RichText::new(human_size(e.size)).small().color(DIM)); }
                });
                if !e.dir && e.name.to_lowercase().starts_with("readme") { readme = Some(e.name.clone()); }
            }
            if let Some(r) = readme {
                let full = if st.path.is_empty() { r.clone() } else { format!("{}/{}", st.path, r) };
                if let Some(text) = node.repo_file(sid, ch, &tip, &full).and_then(|b| String::from_utf8(b).ok()) {
                    ui.add_space(10.0);
                    egui::Frame::none().fill(SIDEBAR).rounding(6.0).inner_margin(10.0).show(ui, |ui| {
                        ui.label(egui::RichText::new(&r).small().color(MUTED));
                        ui.label(text);
                    });
                }
            }
        });
        ui.data_mut(|d| d.insert_temp(id, st));
    }
}
