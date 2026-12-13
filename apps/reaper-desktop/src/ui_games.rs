//! Minigames in a chat (DM or server channel): the 🎮 button that starts one, and the game's card
//! (the board, who plays whom, Play / Resign). The rules and the replay live in
//! `reaper_core::games`; every move is a small hidden message in the same chat, so spectators
//! (everyone else in a server channel) see the board update as it's played.
use crate::i18n::{tr, trf};
use crate::theme::*;
use crate::App;
use eframe::egui::{self, pos2, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use reaper_core::games::{Game, GameKind, GameMsg, Op, Outcome, Step};
use reaper_core::identity::PublicId;
use reaper_core::server::{ChannelId, ServerId};
use reaper_node::Node;
use std::collections::HashMap;

/// Where a game is played.
#[derive(Clone, Copy, PartialEq)]
pub enum GameWhere { Dm(PublicId), Server(ServerId, ChannelId) }

const LIGHT: Color32 = Color32::from_rgb(0xe9, 0xd7, 0xb5);
const DARK: Color32 = Color32::from_rgb(0xb5, 0x88, 0x63);
const LAST: Color32 = Color32::from_rgba_premultiplied(0x9a, 0x9a, 0x20, 0x70);
const PICKED: Color32 = Color32::from_rgba_premultiplied(0x30, 0x70, 0xc0, 0x80);

impl App {
    /// Sends one game step to the chat it belongs to.
    pub fn send_game(&mut self, node: &Node, w: GameWhere, g: GameMsg) {
        let text = g.encode();
        match w {
            GameWhere::Dm(id) => {
                let (n, flash, ctx) = (node.clone(), self.flash.clone(), self.ctx.clone());
                self.rt.spawn(async move { if let Err(e) = n.send_text(id, &text, None).await { *flash.lock().unwrap() = e.to_string(); } ctx.request_repaint(); });
            }
            GameWhere::Server(s, c) => { if let Err(e) = node.send_server_message(s, c, &text) { self.toast(e.to_string()); } }
        }
        self.dirty = true;
    }

    /// The 🎮 button next to the message box: start a game here.
    pub fn game_button(&mut self, ui: &mut egui::Ui, node: &Node, w: GameWhere) {
        ui.menu_button(egui::RichText::new("🎮").size(16.0), |ui| {
            ui.label(egui::RichText::new(tr("Start a game")).strong());
            for k in GameKind::ALL {
                let icon = match k { GameKind::TicTacToe => "⭕", GameKind::Chess => "♞" };
                if ui.button(format!("{icon}  {}", tr(k.name()))).clicked() {
                    self.send_game(node, w, GameMsg { game: GameMsg::new_id(), op: Op::New(k) });
                    ui.close_menu();
                }
            }
            ui.label(egui::RichText::new(if matches!(w, GameWhere::Dm(_)) { tr("You go first. They click Play to join.") } else { tr("You go first. The first person to click Play plays you; everyone else here can watch.") }).small().color(DIM));
        }).response.on_hover_text(tr("Play a game"));
    }

    /// A game's card, shown where it was started. `steps`: all of its steps in this chat.
    pub fn game_card(&mut self, ui: &mut egui::Ui, node: &Node, w: GameWhere, gid: &str, steps: &[Step], names: &HashMap<PublicId, String>) {
        let Some(g) = Game::fold(steps) else { return };
        let me = node.my_id();
        let who = |p: Option<PublicId>| match p {
            Some(p) if p == me => tr("You").to_string(),
            Some(p) => names.get(&p).cloned().unwrap_or_else(|| tr("Someone").to_string()),
            None => tr("waiting for a player…").to_string(),
        };
        let my_seat = g.seat_of(&me);
        // A move I sent that hasn't come back yet: don't let me move twice.
        let pend_id = egui::Id::new(("game-pending", gid));
        let pending = ui.data(|d| d.get_temp::<(usize, std::time::Instant)>(pend_id)).map_or(false, |(n, t)| n == g.ply() as usize && t.elapsed().as_secs() < 15);
        let can_move = g.my_turn(&me) && !pending;
        egui::Frame::none().fill(SIDEBAR).rounding(8.0).inner_margin(10.0).show(ui, |ui| {
            ui.set_max_width(380.0);
            let (title, seats) = match g.kind {
                GameKind::TicTacToe => ("⭕ ".to_string() + tr("Tic-tac-toe"), ["X", "O"]),
                GameKind::Chess => ("♞ ".to_string() + tr("Chess"), [tr("white"), tr("black")]),
            };
            ui.label(egui::RichText::new(title).strong().size(16.0).color(BRIGHT));
            ui.label(egui::RichText::new(format!("{} ({})  {}  {} ({})", who(g.players[0]), seats[0], tr("vs"), who(g.players[1]), seats[1])).color(MUTED));
            // Who's on, or how it ended.
            let (status, col) = match g.outcome {
                Some(Outcome::Win(s)) => (if my_seat == Some(s) { tr("You won! 🎉").to_string() } else { trf("{name} won", &[("name", &who(g.players[s]))]) }, GREEN),
                Some(Outcome::Resigned(s)) => (if my_seat == Some(s) { tr("You resigned").to_string() } else { trf("{name} resigned", &[("name", &who(g.players[s]))]) }, IDLE),
                Some(Outcome::Draw) => (tr("Draw").to_string(), MUTED),
                None if g.players[g.turn()].is_none() => (tr("Waiting for someone to click Play").to_string(), MUTED),
                None => {
                    let check = if g.in_check() { format!(" — {}", tr("check!")) } else { String::new() };
                    if g.my_turn(&me) { (format!("{}{check}", tr("Your move")), GREEN) } else { (format!("{}{check}", trf("{name}'s move", &[("name", &who(g.players[g.turn()]))])), BRIGHT) }
                }
            };
            ui.label(egui::RichText::new(status).color(col));
            ui.add_space(4.0);
            let flip = my_seat == Some(1);
            let picked = match g.kind {
                GameKind::TicTacToe => ttt_board(ui, &g, can_move).map(|i| i.to_string()),
                GameKind::Chess => chess_board(ui, &g, gid, can_move, flip, my_seat),
            };
            if let Some(mv) = picked {
                ui.data_mut(|d| d.insert_temp(pend_id, (g.ply() as usize, std::time::Instant::now())));
                // With the whole board after the move, so it shows even if earlier messages are gone.
                let snap = g.snap_after(&mv);
                self.send_game(node, w, GameMsg { game: gid.to_string(), op: Op::Move { ply: g.ply(), mv, snap } });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if g.open_seat() && my_seat.is_none() {
                    if ui.add(egui::Button::new(egui::RichText::new(format!("▶ {}", tr("Play"))).color(Color32::WHITE)).fill(GREEN)).on_hover_text(tr("Take the free seat. If someone clicked first, you watch instead.")).clicked() {
                        self.send_game(node, w, GameMsg { game: gid.to_string(), op: Op::Join });
                    }
                }
                if my_seat.is_some() && g.outcome.is_none() && g.players[1].is_some() {
                    let ask = egui::Id::new(("game-resign", gid));
                    let asking = ui.data(|d| d.get_temp::<bool>(ask)).unwrap_or(false);
                    if !asking { if ui.button(tr("Resign")).clicked() { ui.data_mut(|d| d.insert_temp(ask, true)); } }
                    else {
                        ui.label(egui::RichText::new(tr("Give up this game?")).color(IDLE));
                        if ui.add(egui::Button::new(egui::RichText::new(tr("Resign")).color(Color32::WHITE)).fill(DND)).clicked() {
                            ui.data_mut(|d| d.remove::<bool>(ask));
                            self.send_game(node, w, GameMsg { game: gid.to_string(), op: Op::Resign { ply: g.ply() } });
                        }
                        if ui.button(tr("Cancel")).clicked() { ui.data_mut(|d| d.remove::<bool>(ask)); }
                    }
                }
                if my_seat.is_none() && !g.open_seat() && g.outcome.is_none() { ui.label(egui::RichText::new(format!("👁 {}", tr("Watching"))).small().color(DIM)); }
                if g.outcome.is_some() && ui.button(tr("Play again")).on_hover_text(tr("Starts a new game here.")).clicked() {
                    self.send_game(node, w, GameMsg { game: GameMsg::new_id(), op: Op::New(g.kind) });
                }
            });
        });
    }
}

/// Groups a chat's game steps by game: (author, sent at, message id, body) for every message.
pub fn games_in<'a>(msgs: impl Iterator<Item = (PublicId, u64, [u8; 16], &'a str)>) -> HashMap<String, Vec<Step>> { reaper_core::games::collect(msgs) }

/// The tic-tac-toe grid. Returns the cell I clicked (when it's my move).
fn ttt_board(ui: &mut egui::Ui, g: &Game, can_move: bool) -> Option<usize> {
    let size = 56.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size * 3.0), Sense::hover());
    let p = ui.painter_at(rect);
    let mut out = None;
    let last = g.last_move().map(|x| x.0);
    for i in 0..9 {
        let r = Rect::from_min_size(rect.min + Vec2::new((i % 3) as f32 * size, (i / 3) as f32 * size), Vec2::splat(size)).shrink(2.0);
        let resp = ui.interact(r, ui.id().with(("ttt", i)), if can_move && g.cell(i) == 0 { Sense::click() } else { Sense::hover() });
        let fill = if last == Some(i) { Color32::from_rgb(0x3a, 0x3d, 0x44) } else if resp.hovered() && can_move && g.cell(i) == 0 { ACTIVE } else { Color32::from_rgb(0x2b, 0x2d, 0x31) };
        p.rect_filled(r, 6.0, fill);
        let c = r.center();
        let k = size * 0.28;
        match g.cell(i) {
            1 => {
                let s = Stroke::new(5.0_f32, Color32::from_rgb(0x58, 0x9c, 0xf2));
                p.line_segment([c - Vec2::splat(k), c + Vec2::splat(k)], s);
                p.line_segment([c + Vec2::new(-k, k), c + Vec2::new(k, -k)], s);
            }
            2 => { p.circle_stroke(c, k, Stroke::new(5.0_f32, Color32::from_rgb(0xf2, 0xa6, 0x58))); }
            _ => {}
        }
        if resp.clicked() { out = Some(i); }
        if can_move && g.cell(i) == 0 { resp.on_hover_cursor(egui::CursorIcon::PointingHand); }
    }
    out
}

fn sq_of(uci: &str, at: usize) -> Option<usize> {
    let b = uci.as_bytes();
    let (f, r) = (*b.get(at)?, *b.get(at + 1)?);
    if !(b'a'..=b'h').contains(&f) || !(b'1'..=b'8').contains(&r) { return None; }
    Some((r - b'1') as usize * 8 + (f - b'a') as usize)
}

/// The chess board: click a piece, then where it goes (a pawn reaching the end asks what it
/// becomes). Returns the move to play.
fn chess_board(ui: &mut egui::Ui, g: &Game, gid: &str, can_move: bool, flip: bool, seat: Option<usize>) -> Option<String> {
    let sel_id = egui::Id::new(("game-sel", gid));
    let promo_id = egui::Id::new(("game-promo", gid));
    let mut sel: Option<usize> = ui.data(|d| d.get_temp(sel_id)).flatten();
    if !can_move { sel = None; }
    let targets: Vec<String> = sel.map(|s| g.moves_from(s)).unwrap_or_default();
    let size = ((ui.available_width().min(360.0)) / 8.0).floor().max(24.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size * 8.0), Sense::hover());
    let p = ui.painter_at(rect);
    let last = g.last_move();
    let mut out = None;
    let mut new_sel = sel;
    for rank in 0..8 {
        for file in 0..8 {
            let sq = rank * 8 + file;
            let (col, row) = if flip { (7 - file, rank) } else { (file, 7 - rank) };
            let r = Rect::from_min_size(rect.min + Vec2::new(col as f32 * size, row as f32 * size), Vec2::splat(size));
            p.rect_filled(r, 0.0, if (rank + file) % 2 == 1 { LIGHT } else { DARK });
            if last.map_or(false, |(a, b)| a == sq || b == sq) { p.rect_filled(r, 0.0, LAST); }
            if sel == Some(sq) { p.rect_filled(r, 0.0, PICKED); }
            if let Some((white, kind)) = g.piece(file, rank) { draw_piece(&p, r, white, kind); }
            let is_target = targets.iter().any(|m| sq_of(m, 2) == Some(sq));
            if is_target {
                if g.piece(file, rank).is_some() { p.circle_stroke(r.center(), size * 0.44, Stroke::new(3.0_f32, Color32::from_black_alpha(90))); }
                else { p.circle_filled(r.center(), size * 0.14, Color32::from_black_alpha(90)); }
            }
            let mine = g.piece(file, rank).map_or(false, |(w, _)| seat == Some(if w { 0 } else { 1 }));
            let resp = ui.interact(r, ui.id().with(("sq", gid, sq)), if can_move { Sense::click() } else { Sense::hover() });
            if can_move && (mine || is_target) { resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand); }
            if resp.clicked() {
                if is_target {
                    let m: Vec<&String> = targets.iter().filter(|m| sq_of(m, 2) == Some(sq)).collect();
                    if m.len() > 1 { ui.data_mut(|d| d.insert_temp(promo_id, m[0][..4].to_string())); }
                    else { out = Some(m[0].clone()); }
                    new_sel = None;
                } else if mine { new_sel = if sel == Some(sq) { None } else { Some(sq) }; }
                else { new_sel = None; }
            }
        }
    }
    ui.data_mut(|d| d.insert_temp(sel_id, new_sel));
    // A pawn reached the last rank: what does it become?
    if let Some(base) = ui.data(|d| d.get_temp::<String>(promo_id)) {
        ui.horizontal(|ui| {
            ui.label(tr("Promote to:"));
            for (c, name) in [('q', tr("Queen")), ('r', tr("Rook")), ('b', tr("Bishop")), ('n', tr("Knight"))] {
                if ui.button(name).clicked() { out = Some(format!("{base}{c}")); ui.data_mut(|d| d.remove::<String>(promo_id)); }
            }
            if ui.button("✖").clicked() { ui.data_mut(|d| d.remove::<String>(promo_id)); }
        });
    }
    if out.is_some() { ui.data_mut(|d| d.remove::<String>(promo_id)); }
    out
}

/// Chess pieces drawn as simple shapes (fonts with chess symbols aren't on every device).
enum Part { Circle(f32, f32, f32), Rect(f32, f32, f32, f32), Poly(Vec<(f32, f32)>) }

fn piece_parts(kind: char) -> Vec<Part> {
    use Part::*;
    let base = Rect(0.2, 0.78, 0.8, 0.88);
    let body = Poly(vec![(0.34, 0.80), (0.41, 0.46), (0.59, 0.46), (0.66, 0.80)]);
    match kind {
        'P' => vec![base, Poly(vec![(0.35, 0.80), (0.43, 0.48), (0.57, 0.48), (0.65, 0.80)]), Rect(0.37, 0.46, 0.63, 0.52), Circle(0.5, 0.34, 0.12)],
        'R' => vec![base, Rect(0.32, 0.36, 0.68, 0.80), Rect(0.26, 0.24, 0.74, 0.37), Rect(0.26, 0.14, 0.36, 0.25), Rect(0.45, 0.14, 0.55, 0.25), Rect(0.64, 0.14, 0.74, 0.25)],
        'B' => {
            let ell: Vec<(f32, f32)> = (0..20).map(|i| { let a = i as f32 / 20.0 * std::f32::consts::TAU; (0.5 + 0.14 * a.cos(), 0.38 + 0.18 * a.sin()) }).collect();
            vec![base, body, Poly(ell), Circle(0.5, 0.16, 0.055)]
        }
        'N' => vec![base, Poly(vec![(0.32, 0.80), (0.40, 0.42), (0.64, 0.28), (0.72, 0.80)]), Poly(vec![(0.22, 0.46), (0.44, 0.16), (0.66, 0.26), (0.46, 0.50)]), Poly(vec![(0.42, 0.22), (0.50, 0.07), (0.56, 0.22)])],
        'Q' => vec![base, body, Poly(vec![(0.28, 0.24), (0.72, 0.24), (0.62, 0.48), (0.38, 0.48)]), Circle(0.28, 0.20, 0.05), Circle(0.39, 0.15, 0.05), Circle(0.5, 0.12, 0.05), Circle(0.61, 0.15, 0.05), Circle(0.72, 0.20, 0.05)],
        _ => vec![base, body, Poly(vec![(0.32, 0.30), (0.68, 0.30), (0.60, 0.48), (0.40, 0.48)]), Rect(0.47, 0.06, 0.53, 0.31), Rect(0.39, 0.12, 0.61, 0.18)],
    }
}

fn draw_piece(p: &egui::Painter, r: Rect, white: bool, kind: char) {
    let (fill, line) = if white { (Color32::from_rgb(0xf8, 0xf4, 0xea), Color32::from_rgb(0x22, 0x22, 0x22)) } else { (Color32::from_rgb(0x2a, 0x2a, 0x2e), Color32::from_rgb(0xd8, 0xd8, 0xd8)) };
    let at = |x: f32, y: f32| -> Pos2 { pos2(r.min.x + x * r.width(), r.min.y + y * r.height()) };
    let parts = piece_parts(kind);
    let w = (r.width() * 0.05).max(1.5);
    // Outline first (every part a little bigger), then the fill on top: only the outer edge shows.
    for pass in 0..2 {
        let (c, grow) = if pass == 0 { (line, w) } else { (fill, 0.0) };
        for part in &parts {
            match part {
                Part::Circle(x, y, rad) => { p.circle_filled(at(*x, *y), rad * r.width() + grow, c); }
                Part::Rect(x0, y0, x1, y1) => { p.rect_filled(Rect::from_two_pos(at(*x0, *y0), at(*x1, *y1)).expand(grow), 2.0, c); }
                Part::Poly(pts) => { p.add(egui::Shape::convex_polygon(pts.iter().map(|(x, y)| at(*x, *y)).collect(), c, if grow > 0.0 { Stroke::new(grow * 2.0, c) } else { Stroke::NONE })); }
            }
        }
    }
    if kind == 'N' { p.circle_filled(at(0.47, 0.28), r.width() * 0.03, line); }
    if kind == 'B' { p.line_segment([at(0.46, 0.30), at(0.56, 0.42)], Stroke::new(w, line)); }
}
