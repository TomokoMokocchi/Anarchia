//! Looking at files where there's no file manager (the live USB and the VM), and extracting zips.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::widgets::human_size;
use crate::{App, Modal};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// What `open_path` / `show_in_folder` asked for; the window picks it up.
static ASK: Mutex<Option<PathBuf>> = Mutex::new(None);
pub fn ask(p: &Path) { *ASK.lock().unwrap() = Some(p.to_path_buf()); if let Some(c) = crate::REPAINT.lock().unwrap().as_ref() { c.request_repaint(); } }
/// There's no file manager to hand files to.
pub fn built_in() -> bool { std::env::var_os("ANARCHIA_KIOSK").is_some_and(|v| !v.is_empty()) }

struct Entry { path: PathBuf, name: String, dir: bool, size: u64 }
#[derive(Default)]
pub struct Files {
    open: bool, dir: PathBuf, picked: Option<PathBuf>, list: Vec<Entry>, err: String, jump: bool, sure: bool,
    job: Option<Job>,
}
struct Job { name: String, done: Arc<AtomicU64>, result: Arc<Mutex<Option<Result<PathBuf, String>>>> }

impl Files {
    pub fn window_open(&self) -> bool { self.open }
    fn go(&mut self, dir: &Path) {
        self.dir = dir.to_path_buf(); self.picked = None; self.sure = false; self.err.clear(); self.list.clear();
        match std::fs::read_dir(dir) {
            Ok(rd) => {
                self.list = rd.flatten().take(10_000).filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') { return None; }
                    let m = std::fs::metadata(e.path()).ok()?;
                    Some(Entry { path: e.path(), name, dir: m.is_dir(), size: m.len() })
                }).collect();
                self.list.sort_by_key(|e| (!e.dir, e.name.to_lowercase()));
            }
            Err(e) => self.err = e.to_string(),
        }
    }
}

impl App {
    /// Extract a zip next to itself, then show the new folder.
    pub fn extract_zip(&mut self, p: &Path) {
        if self.files.job.is_some() { return; }
        let job = Job { name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), done: Default::default(), result: Default::default() };
        let (p, done, slot, ctx) = (p.to_path_buf(), job.done.clone(), job.result.clone(), self.ctx.clone());
        std::thread::spawn(move || { let r = crate::unzip::extract(&p, &done); *slot.lock().unwrap() = Some(r); ctx.request_repaint(); });
        self.files.job = Some(job);
    }
    /// "Extract" next to a zip (and how far it is).
    pub fn extract_button(&mut self, ui: &mut egui::Ui, p: &Path) {
        if !crate::unzip::is_zip(p) { return; }
        if self.files.job.is_some() { ui.spinner(); } else if ui.small_button(tr("Extract")).clicked() { self.extract_zip(p); }
    }

    pub fn files_window(&mut self, ctx: &egui::Context) {
        let r = self.files.job.as_ref().and_then(|j| j.result.lock().unwrap().take());
        if let Some(r) = r {
            self.files.job = None;
            match r { Ok(dir) => crate::ui_chat::open_path(&dir), Err(e) => self.toast(e) }
        }
        if self.files.job.is_some() { ctx.request_repaint_after(std::time::Duration::from_millis(200)); }
        let mut raise = false;
        let ask = ASK.lock().unwrap().take();
        if let Some(p) = ask {
            if p.is_dir() { self.files.go(&p); } else if let Some(d) = p.parent() { self.files.go(d); self.files.picked = Some(p.clone()); self.files.jump = true; }
            self.files.open = true; raise = true;
        }
        if !self.files.open { return; }
        let mut open = true;
        let (mut go, mut act): (Option<PathBuf>, Option<(PathBuf, bool)>) = (None, None);
        let shown = egui::Window::new(tr("Files")).open(&mut open).collapsible(false).default_size([680.0, 460.0]).show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(up) = self.files.dir.parent() { if ui.button("⬆").on_hover_text(tr("Up one folder")).clicked() { go = Some(up.to_path_buf()); } }
                if ui.button("⟳").on_hover_text(tr("Refresh")).clicked() { go = Some(self.files.dir.clone()); }
                if ui.button(tr("Downloads")).clicked() { go = Some(crate::browser::downloads_dir(&self.data_dir)); }
                if ui.button(tr("Received files")).clicked() { let d = self.settings.attachments_dir.clone(); let _ = std::fs::create_dir_all(&d); go = Some(d); }
            });
            ui.add(egui::Label::new(egui::RichText::new(self.files.dir.display().to_string()).small().color(MUTED)).truncate(true));
            ui.separator();
            let h = (ui.available_height() - 44.0).max(120.0);
            egui::ScrollArea::vertical().max_height(h).auto_shrink([false, false]).show(ui, |ui| {
                if !self.files.err.is_empty() { ui.colored_label(DND, &self.files.err); }
                else if self.files.list.is_empty() { ui.label(egui::RichText::new(tr("This folder is empty.")).color(MUTED)); }
                let mut picked = None;
                for e in &self.files.list {
                    let on = self.files.picked.as_ref() == Some(&e.path);
                    let icon = if e.dir { "📁" } else if crate::unzip::is_zip(&e.path) { "📦" } else { "📄" };
                    ui.horizontal(|ui| {
                        let r = ui.selectable_label(on, format!("{icon} {}", crate::i18n::display(&e.name)));
                        if on && self.files.jump { r.scroll_to_me(Some(egui::Align::Center)); }
                        if r.double_clicked() { if e.dir { go = Some(e.path.clone()); } else { act = Some((e.path.clone(), false)); } }
                        else if r.clicked() { picked = Some(e.path.clone()); }
                        if !e.dir { ui.label(egui::RichText::new(human_size(e.size)).small().color(DIM)); }
                    });
                }
                self.files.jump = false;
                if picked.is_some() { self.files.picked = picked; self.files.sure = false; }
            });
            ui.separator();
            ui.horizontal(|ui| {
                if let Some(j) = &self.files.job {
                    ui.spinner();
                    ui.label(trf("Extracting {name}… {size}", &[("name", &j.name), ("size", &human_size(j.done.load(Relaxed)))]));
                } else if let Some(p) = self.files.picked.clone() {
                    let dir = p.is_dir();
                    if crate::unzip::is_zip(&p) { if ui.button(tr("Extract")).clicked() { act = Some((p.clone(), false)); } }
                    else if ui.button(tr("Open")).clicked() { if dir { go = Some(p.clone()); } else { act = Some((p.clone(), false)); } }
                    if !dir {
                        let t = if self.files.sure { tr("Really delete?") } else { tr("Delete") };
                        if ui.button(egui::RichText::new(t).color(DND)).clicked() { if self.files.sure { act = Some((p, true)); } else { self.files.sure = true; } }
                    }
                } else { ui.label(egui::RichText::new(tr("Choose a file or folder.")).small().color(MUTED)); }
            });
        });
        if let (true, Some(w)) = (raise, &shown) { ctx.move_to_top(w.response.layer_id); }
        if let Some(d) = go { self.files.go(&d); }
        match act {
            Some((p, true)) => { if let Err(e) = std::fs::remove_file(&p) { self.toast(e.to_string()); } let d = self.files.dir.clone(); self.files.go(&d); }
            Some((p, false)) => self.open_file_here(&p),
            None => {}
        }
        if !open { self.files.open = false; }
    }
    fn open_file_here(&mut self, p: &Path) {
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if crate::unzip::is_zip(p) { self.extract_zip(p); }
        else if ["png", "jpg", "jpeg", "gif", "webp"].contains(&ext.as_str()) { self.files.open = false; self.modal = Modal::Image(p.to_path_buf()); }
        else if ["html", "htm"].contains(&ext.as_str()) && self.world.is_some() { let (w, f) = (self.world.clone().unwrap(), self.flash.clone()); w.add_game(p.to_path_buf(), f); }
        else { self.toast(tr("Anarchia can't show this kind of file. You can still send it to someone.")); }
    }
}
