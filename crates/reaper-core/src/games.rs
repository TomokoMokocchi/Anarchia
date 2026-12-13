//! Minigames played inside a chat (a DM or a server channel): tic-tac-toe and chess.
//!
//! A game is a run of ordinary messages, so it uses the normal delivery (offline, cloud, server
//! sync) and everyone in the chat sees it — spectators included. Each message carries one step:
//! the game starting, someone taking the free seat ("Play"), a move, or a resignation. Every
//! client replays the steps with [`Game::fold`] and gets the same board: moves carry their ply
//! number (so clocks that disagree can't reorder them), illegal or out-of-turn moves are ignored,
//! and the first person (after the starter) to click Play gets the second seat.
//!
//! The first line of each message is readable text, so an older app shows something sensible.
use crate::identity::PublicId;
use cozy_chess::{Board, Color, GameStatus, Piece, Square};

const TAG: &str = "anarchia-game1:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameKind { TicTacToe, Chess }
impl GameKind {
    pub const ALL: [GameKind; 2] = [GameKind::TicTacToe, GameKind::Chess];
    pub fn name(self) -> &'static str { match self { GameKind::TicTacToe => "Tic-tac-toe", GameKind::Chess => "Chess" } }
    fn code(self) -> &'static str { match self { GameKind::TicTacToe => "ttt", GameKind::Chess => "chess" } }
    fn from_code(s: &str) -> Option<GameKind> { match s { "ttt" => Some(GameKind::TicTacToe), "chess" => Some(GameKind::Chess), _ => None } }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Starts the game; its author takes the first seat (X / white).
    New(GameKind),
    /// Takes the free seat, if it's still free.
    Join,
    /// A move: `ply` is how many moves were on the board before it. Tic-tac-toe: the cell 0-8.
    /// Chess: UCI (`e2e4`, `e7e8q`, castling as `e1g1`).
    Move { ply: u32, mv: String },
    /// Gives up, with `ply` moves on the board.
    Resign { ply: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameMsg { pub game: String, pub op: Op }

impl GameMsg {
    /// A new game id (8 hex characters).
    pub fn new_id() -> String { let b: [u8; 4] = rand::random(); b.iter().map(|x| format!("{x:02x}")).collect() }
    /// The message text: a readable line, then the machine line.
    pub fn encode(&self) -> String {
        let tail = match &self.op {
            Op::New(k) => format!("new:{}", k.code()),
            Op::Join => "join".to_string(),
            Op::Move { ply, mv } => format!("move:{ply}:{mv}"),
            Op::Resign { ply } => format!("resign:{ply}"),
        };
        format!("{}\n{TAG}{}:{tail}", self.notice(), self.game)
    }
    /// The step in a message, if it is one.
    pub fn find(body: &str) -> Option<GameMsg> {
        let line = body.lines().find_map(|l| l.trim().strip_prefix(TAG))?;
        let mut p = line.split(':');
        let game = p.next()?.to_string();
        if game.is_empty() || game.len() > 16 || !game.chars().all(|c| c.is_ascii_hexdigit()) { return None; }
        let op = match p.next()? {
            "new" => Op::New(GameKind::from_code(p.next()?)?),
            "join" => Op::Join,
            "move" => {
                let ply = p.next()?.parse().ok()?;
                let mv = p.next()?.to_string();
                if mv.is_empty() || mv.len() > 6 || !mv.chars().all(|c| c.is_ascii_alphanumeric()) { return None; }
                Op::Move { ply, mv }
            }
            "resign" => Op::Resign { ply: p.next()?.parse().ok()? },
            _ => return None,
        };
        Some(GameMsg { game, op })
    }
    /// Only the starting message shows in the chat (as the board); the other steps are hidden.
    pub fn hidden(&self) -> bool { !matches!(self.op, Op::New(_)) }
    /// Short readable text (notifications, older apps, chat previews).
    pub fn notice(&self) -> String {
        match &self.op {
            Op::New(k) => format!("🎮 Started a game of {}. Click Play to join!", k.name()),
            Op::Join => "🎮 Joined the game".to_string(),
            Op::Move { mv, .. } => format!("🎮 Played {mv}"),
            Op::Resign { .. } => "🎮 Resigned".to_string(),
        }
    }
}

/// A hidden game step (a move, a Play click, a resignation): not shown or counted as a message.
pub fn is_step(body: &str) -> bool { body.contains(TAG) && GameMsg::find(body).map_or(false, |g| g.hidden()) }

/// One step as stored in the chat: who sent it, when, and the message id (tie-break).
#[derive(Clone, Debug)]
pub struct Step { pub author: PublicId, pub at: u64, pub id: [u8; 16], pub op: Op }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The seat (0 or 1) that won.
    Win(usize),
    Draw,
    /// The seat (0 or 1) that resigned.
    Resigned(usize),
}

#[derive(Clone, Debug)]
pub struct Game {
    pub kind: GameKind,
    pub players: [Option<PublicId>; 2],
    /// The moves played, in order.
    pub moves: Vec<String>,
    pub outcome: Option<Outcome>,
    pub started_at: u64,
    ttt: [u8; 9],
    chess: Board,
    last: Option<(u8, u8)>,
}

impl Game {
    fn start(kind: GameKind, creator: PublicId, at: u64) -> Game {
        Game { kind, players: [Some(creator), None], moves: vec![], outcome: None, started_at: at, ttt: [0; 9], chess: Board::default(), last: None }
    }

    /// Replays one game's steps (any order) into its board. None without a valid start.
    pub fn fold(steps: &[Step]) -> Option<Game> {
        let mut s: Vec<&Step> = steps.iter().collect();
        s.sort_by(|a, b| (a.at, a.id).cmp(&(b.at, b.id)));
        let (kind, first) = s.iter().find_map(|x| if let Op::New(k) = x.op { Some((k, *x)) } else { None })?;
        let mut g = Game::start(kind, first.author, first.at);
        let creator = first.author;
        g.players[1] = s.iter().find(|x| x.op == Op::Join && x.author != creator).map(|x| x.author);
        loop {
            if g.outcome.is_some() { break; }
            let ply = g.moves.len() as u32;
            // A resignation at this point (by either player) ends it.
            if let Some(x) = s.iter().find(|x| x.op == (Op::Resign { ply }) && g.seat_of(&x.author).is_some()) {
                g.outcome = Some(Outcome::Resigned(g.seat_of(&x.author).unwrap()));
                break;
            }
            let seat = g.turn();
            let Some(who) = g.players[seat] else { break };
            let next = s.iter().find_map(|x| match &x.op {
                Op::Move { ply: p, mv } if *p == ply && x.author == who && g.legal(mv) => Some(mv.clone()),
                _ => None,
            });
            match next { Some(mv) => g.apply(&mv), None => break }
        }
        Some(g)
    }

    /// Whose turn it is: seat 0 (X / white) or 1.
    pub fn turn(&self) -> usize { self.moves.len() % 2 }
    pub fn seat_of(&self, id: &PublicId) -> Option<usize> { self.players.iter().position(|p| p.as_ref() == Some(id)) }
    /// Someone can still take the second seat.
    pub fn open_seat(&self) -> bool { self.players[1].is_none() && self.outcome.is_none() }
    /// `me` may move now.
    pub fn my_turn(&self, me: &PublicId) -> bool { self.outcome.is_none() && self.players[self.turn()].as_ref() == Some(me) }

    /// The move is legal now (ignoring whose turn it is).
    pub fn legal(&self, mv: &str) -> bool {
        if self.outcome.is_some() { return false; }
        match self.kind {
            GameKind::TicTacToe => mv.parse::<usize>().map_or(false, |i| i < 9 && self.ttt[i] == 0 && mv.len() == 1),
            GameKind::Chess => cozy_chess::util::parse_uci_move(&self.chess, mv).map_or(false, |m| self.chess.is_legal(m)),
        }
    }

    fn apply(&mut self, mv: &str) {
        match self.kind {
            GameKind::TicTacToe => {
                let i: usize = mv.parse().unwrap();
                self.ttt[i] = 1 + self.turn() as u8;
                self.last = Some((i as u8, i as u8));
                self.moves.push(mv.to_string());
                const LINES: [[usize; 3]; 8] = [[0, 1, 2], [3, 4, 5], [6, 7, 8], [0, 3, 6], [1, 4, 7], [2, 5, 8], [0, 4, 8], [2, 4, 6]];
                if let Some(l) = LINES.iter().find(|l| self.ttt[l[0]] != 0 && self.ttt[l[0]] == self.ttt[l[1]] && self.ttt[l[1]] == self.ttt[l[2]]) {
                    self.outcome = Some(Outcome::Win(self.ttt[l[0]] as usize - 1));
                } else if self.ttt.iter().all(|&c| c != 0) { self.outcome = Some(Outcome::Draw); }
            }
            GameKind::Chess => {
                let m = cozy_chess::util::parse_uci_move(&self.chess, mv).unwrap();
                // Castling is stored king-takes-rook; show it as the king's move.
                let to = cozy_chess::util::display_uci_move(&self.chess, m).to_string();
                let to_sq: Square = to[2..4].parse().unwrap_or(m.to);
                self.last = Some((m.from as u8, to_sq as u8));
                let mover = self.turn();
                self.chess.play(m);
                self.moves.push(mv.to_string());
                match self.chess.status() {
                    GameStatus::Won => self.outcome = Some(Outcome::Win(mover)),
                    GameStatus::Drawn => self.outcome = Some(Outcome::Draw),
                    GameStatus::Ongoing => if insufficient_material(&self.chess) { self.outcome = Some(Outcome::Draw) },
                }
            }
        }
    }

    /// Tic-tac-toe cell 0-8: 0 empty, 1 X, 2 O.
    pub fn cell(&self, i: usize) -> u8 { self.ttt.get(i).copied().unwrap_or(0) }
    /// Chess square (file 0-7 = a-h, rank 0-7 = 1-8): (white, piece letter K Q R B N P).
    pub fn piece(&self, file: usize, rank: usize) -> Option<(bool, char)> {
        let sq = Square::index(rank * 8 + file);
        let p = self.chess.piece_on(sq)?;
        let c = self.chess.color_on(sq)?;
        let ch = match p { Piece::King => 'K', Piece::Queen => 'Q', Piece::Rook => 'R', Piece::Bishop => 'B', Piece::Knight => 'N', Piece::Pawn => 'P' };
        Some((c == Color::White, ch))
    }
    /// The last move's squares (chess: from, to as rank*8+file; tic-tac-toe: the cell twice).
    pub fn last_move(&self) -> Option<(usize, usize)> { self.last.map(|(a, b)| (a as usize, b as usize)) }
    /// Chess: the side to move is in check.
    pub fn in_check(&self) -> bool { self.kind == GameKind::Chess && !self.chess.checkers().is_empty() }
    /// Chess: where the piece on `from` (rank*8+file) can go, as UCI moves (castling as the king's
    /// two-square move; promotions listed once per piece).
    pub fn moves_from(&self, from: usize) -> Vec<String> {
        if self.kind != GameKind::Chess || self.outcome.is_some() { return vec![]; }
        let mut out = vec![];
        let sq = Square::index(from);
        self.chess.generate_moves_for(sq.bitboard(), |pm| {
            for m in pm { out.push(cozy_chess::util::display_uci_move(&self.chess, m).to_string()); }
            false
        });
        out
    }
}

/// Only kings, or king and one bishop/knight against a king: nobody can win.
fn insufficient_material(b: &Board) -> bool {
    let heavy = b.pieces(Piece::Pawn) | b.pieces(Piece::Rook) | b.pieces(Piece::Queen);
    heavy.is_empty() && (b.pieces(Piece::Bishop) | b.pieces(Piece::Knight)).len() <= 1
}

/// Groups chat messages into games: (game id, steps), from every message body that is a step.
pub fn collect<'a>(msgs: impl Iterator<Item = (PublicId, u64, [u8; 16], &'a str)>) -> std::collections::HashMap<String, Vec<Step>> {
    let mut out: std::collections::HashMap<String, Vec<Step>> = Default::default();
    for (author, at, id, body) in msgs {
        if let Some(g) = GameMsg::find(body) { out.entry(g.game).or_default().push(Step { author, at, id, op: g.op }); }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn id(n: u8) -> PublicId { PublicId([n; 32]) }
    fn st(author: u8, at: u64, op: Op) -> Step { Step { author: id(author), at, id: [at as u8; 16], op } }
    fn mv(ply: u32, m: &str) -> Op { Op::Move { ply, mv: m.into() } }

    #[test]
    fn messages_round_trip() {
        for op in [Op::New(GameKind::Chess), Op::New(GameKind::TicTacToe), Op::Join, mv(3, "e7e8q"), Op::Resign { ply: 4 }] {
            let g = GameMsg { game: "ab12cd34".into(), op };
            assert_eq!(GameMsg::find(&g.encode()), Some(g.clone()));
        }
        assert_eq!(GameMsg::find("hello"), None);
        assert_eq!(GameMsg::find("anarchia-game1:zz:join"), None);
    }

    #[test]
    fn tic_tac_toe_first_to_join_plays_and_wins() {
        let steps = vec![
            st(1, 1, Op::New(GameKind::TicTacToe)),
            st(3, 3, Op::Join), st(2, 2, Op::Join), // Bo (2) clicked first
            st(1, 4, mv(0, "0")), st(3, 5, mv(1, "4")), // Cy isn't playing: ignored
            st(2, 6, mv(1, "3")), st(1, 7, mv(2, "1")), st(2, 8, mv(3, "4")),
            st(1, 9, mv(4, "2")), st(2, 10, mv(5, "8")), // after X won: ignored
        ];
        let g = Game::fold(&steps).unwrap();
        assert_eq!(g.players, [Some(id(1)), Some(id(2))]);
        assert_eq!(g.moves, ["0", "3", "1", "4", "2"]);
        assert_eq!(g.outcome, Some(Outcome::Win(0)));
    }

    #[test]
    fn ply_numbers_beat_clocks_and_bad_moves_are_ignored() {
        // Bo's clock is behind: his reply is stamped before Ann's move, but its ply puts it after.
        let steps = vec![
            st(1, 10, Op::New(GameKind::Chess)), st(2, 11, Op::Join),
            st(1, 20, mv(0, "e2e4")), st(2, 15, mv(1, "e7e5")),
            st(1, 30, mv(2, "e4e5")), // illegal (blocked): ignored
            st(1, 31, mv(2, "g1f3")),
            st(2, 32, mv(3, "a7a5")), st(2, 33, mv(3, "b7b5")), // two answers: the first counts
        ];
        let g = Game::fold(&steps).unwrap();
        assert_eq!(g.moves, ["e2e4", "e7e5", "g1f3", "a7a5"]);
        assert_eq!(g.turn(), 0);
        assert!(g.my_turn(&id(1)) && !g.my_turn(&id(2)));
    }

    #[test]
    fn chess_mate_castle_and_resign() {
        let mut steps = vec![st(1, 1, Op::New(GameKind::Chess)), st(2, 2, Op::Join)];
        for (i, m) in ["f2f3", "e7e5", "g2g4", "d8h4"].iter().enumerate() { steps.push(st(if i % 2 == 0 { 1 } else { 2 }, 10 + i as u64, mv(i as u32, m))); }
        let g = Game::fold(&steps).unwrap();
        assert_eq!(g.outcome, Some(Outcome::Win(1)), "fool's mate");
        assert!(g.in_check());

        let mut steps = vec![st(1, 1, Op::New(GameKind::Chess)), st(2, 2, Op::Join)];
        for (i, m) in ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "e1g1"].iter().enumerate() { steps.push(st(if i % 2 == 0 { 1 } else { 2 }, 10 + i as u64, mv(i as u32, m))); }
        let g = Game::fold(&steps).unwrap();
        assert_eq!(g.moves.len(), 7, "castling accepted");
        assert_eq!(g.piece(6, 0), Some((true, 'K')));
        assert_eq!(g.piece(5, 0), Some((true, 'R')));
        { let mut m = g.moves_from(Square::D7 as usize); m.sort(); assert_eq!(m, ["d7d5", "d7d6"], "black to move: their d-pawn"); }
        assert!(g.moves_from(Square::D2 as usize).is_empty(), "not white's turn");
        steps.push(st(2, 50, Op::Resign { ply: 7 }));
        assert_eq!(Game::fold(&steps).unwrap().outcome, Some(Outcome::Resigned(1)));
        // A spectator can't resign for them.
        steps.pop(); steps.push(st(3, 50, Op::Resign { ply: 7 }));
        assert_eq!(Game::fold(&steps).unwrap().outcome, None);
    }

    #[test]
    fn no_second_player_yet_stops_after_first_move() {
        let steps = vec![st(1, 1, Op::New(GameKind::TicTacToe)), st(1, 2, mv(0, "4")), st(1, 3, mv(1, "0"))];
        let g = Game::fold(&steps).unwrap();
        assert_eq!(g.moves, ["4"]);
        assert!(g.open_seat());
        assert_eq!(Game::fold(&[st(1, 1, Op::Join)]).map(|g| g.moves.len()), None);
    }
}
