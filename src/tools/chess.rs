//! `chess_analysis`: legal-move generation and forced-mate search for a
//! position given in FEN.
//!
//! Reading a board from an image is probabilistic (the vision model writes
//! the FEN); deciding which moves are legal and which force mate is not, so
//! that part is done by a rules engine instead of the model. The rules come
//! from `cozy-chess` (MIT): FEN parsing and validation, legal-move
//! generation including castling, en passant and promotion, and check
//! detection. Move names (SAN) and the mate search are this module's own.

use cozy_chess::{Board, Color, Move, Piece, Square};
use rig::tool::{Tool, ToolContext, ToolExecutionError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ToolError, schema};

/// Positions played during the mate-in-2 search before it gives up. The
/// worst legal position needs about ten million; real ones need far fewer.
const MAX_SEARCH_NODES: u64 = 2_000_000;

#[derive(Clone, Copy)]
pub struct ChessAnalysis;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChessArgs {
    /// Position in Forsyth–Edwards Notation, including the side to move,
    /// e.g. `rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1`.
    pub fen: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct ChessOutput {
    pub side_to_move: String,
    pub in_check: bool,
    pub legal_moves: Vec<String>,
    pub checking_moves: Vec<String>,
    pub captures: Vec<String>,
    /// Moves that deliver immediate checkmate.
    pub mate_in_1: Vec<String>,
    /// Moves after which every reply allows mate next move.
    pub mate_in_2: Vec<String>,
    /// False if the mate-in-2 search hit its node budget; `mate_in_2` is
    /// then incomplete.
    pub search_complete: bool,
}

impl ChessAnalysis {
    pub const NAME_STR: &'static str = "chess_analysis";
}

impl Tool for ChessAnalysis {
    const NAME: &'static str = Self::NAME_STR;
    type Args = ChessArgs;
    type Output = ChessOutput;
    type Error = ToolError;

    fn description(&self) -> String {
        "Analyse a chess position given as FEN: legal moves in SAN, checks, captures, and forced \
         mates in 1 and 2 found by exhaustive search. Transcribe the board carefully (rank 8 first, \
         from a-file to h-file) and double-check piece placement before trusting the result."
            .to_owned()
    }

    fn parameters(&self) -> serde_json::Value {
        schema::<ChessArgs>()
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_execution_error()
    }

    async fn call(&self, _: &mut ToolContext, args: ChessArgs) -> Result<ChessOutput, ToolError> {
        // The search is CPU-bound; keep it off the async workers.
        tokio::task::spawn_blocking(move || analyse(&args.fen))
            .await
            .map_err(|error| ToolError::Failed(error.to_string()))?
    }
}

pub fn analyse(fen: &str) -> Result<ChessOutput, ToolError> {
    let fen = fen.trim();
    if fen.len() > 120 {
        return Err(ToolError::InvalidArgs("FEN is too long".to_owned()));
    }
    // Board::from_fen validates the position too: kings, pawns on the back
    // rank, castling rights, the side not to move being in check.
    let board = Board::from_fen(fen, false)
        .map_err(|error| ToolError::InvalidArgs(format!("invalid or illegal FEN: {error}")))?;
    let mut output = ChessOutput {
        side_to_move: match board.side_to_move() {
            Color::White => "white",
            Color::Black => "black",
        }
        .to_owned(),
        in_check: !board.checkers().is_empty(),
        legal_moves: Vec::new(),
        checking_moves: Vec::new(),
        captures: Vec::new(),
        mate_in_1: Vec::new(),
        mate_in_2: Vec::new(),
        search_complete: true,
    };
    let mut nodes = 0;
    let moves = legal_moves(&board);
    for &mv in &moves {
        let name = san(&board, mv, &moves);
        let after = played(&board, mv);
        if !after.checkers().is_empty() {
            output.checking_moves.push(name.clone());
        }
        if is_capture(&board, mv) {
            output.captures.push(name.clone());
        }
        if is_checkmate(&after) {
            output.mate_in_1.push(name.clone());
        } else {
            match forces_mate_next(&after, &mut nodes) {
                Some(true) => output.mate_in_2.push(name.clone()),
                Some(false) => {}
                None => output.search_complete = false,
            }
        }
        output.legal_moves.push(name);
    }
    Ok(output)
}

fn legal_moves(board: &Board) -> Vec<Move> {
    let mut moves = Vec::new();
    board.generate_moves(|piece_moves| {
        moves.extend(piece_moves);
        false
    });
    moves
}

fn played(board: &Board, mv: Move) -> Board {
    let mut after = board.clone();
    after.play_unchecked(mv);
    after
}

fn has_moves(board: &Board) -> bool {
    board.generate_moves(|_| true)
}

fn is_checkmate(board: &Board) -> bool {
    !board.checkers().is_empty() && !has_moves(board)
}

/// Whether every reply in `board` (opponent to move) allows mate in one.
/// `None` once the node budget is spent.
fn forces_mate_next(board: &Board, nodes: &mut u64) -> Option<bool> {
    let replies = legal_moves(board);
    if replies.is_empty() {
        return Some(false); // stalemate (checkmate was handled by the caller)
    }
    for reply in replies {
        let after_reply = played(board, reply);
        let mut mates = false;
        for mv in legal_moves(&after_reply) {
            *nodes += 1;
            if *nodes > MAX_SEARCH_NODES {
                return None;
            }
            if is_checkmate(&played(&after_reply, mv)) {
                mates = true;
                break;
            }
        }
        if !mates {
            return Some(false);
        }
    }
    Some(true)
}

/// cozy-chess encodes castling as the king capturing its own rook.
fn is_castle(board: &Board, mv: Move) -> bool {
    board.piece_on(mv.from) == Some(Piece::King)
        && board.color_on(mv.to) == Some(board.side_to_move())
}

fn is_capture(board: &Board, mv: Move) -> bool {
    if is_castle(board, mv) {
        return false;
    }
    let opponent = !board.side_to_move();
    board.color_on(mv.to) == Some(opponent)
        || (board.piece_on(mv.from) == Some(Piece::Pawn) && mv.from.file() != mv.to.file())
}

fn letter(piece: Piece) -> &'static str {
    match piece {
        Piece::Pawn => "",
        Piece::Knight => "N",
        Piece::Bishop => "B",
        Piece::Rook => "R",
        Piece::Queen => "Q",
        Piece::King => "K",
    }
}

fn file_char(square: Square) -> char {
    char::from(square.file()).to_ascii_lowercase()
}

fn rank_char(square: Square) -> char {
    char::from(square.rank())
}

/// Standard algebraic notation for a legal move, with `+` or `#`.
fn san(board: &Board, mv: Move, legal: &[Move]) -> String {
    let piece = board.piece_on(mv.from).unwrap_or(Piece::Pawn);
    let mut name = String::new();
    if is_castle(board, mv) {
        name.push_str(if mv.to.file() > mv.from.file() {
            "O-O"
        } else {
            "O-O-O"
        });
    } else {
        name.push_str(letter(piece));
        if piece == Piece::Pawn {
            if is_capture(board, mv) {
                name.push(file_char(mv.from));
            }
        } else {
            // Disambiguate between pieces of the same kind reaching `to`.
            let rivals: Vec<Square> = legal
                .iter()
                .filter(|other| {
                    other.to == mv.to
                        && other.from != mv.from
                        && board.piece_on(other.from) == Some(piece)
                        && !is_castle(board, **other)
                })
                .map(|other| other.from)
                .collect();
            if !rivals.is_empty() {
                if rivals.iter().all(|from| from.file() != mv.from.file()) {
                    name.push(file_char(mv.from));
                } else if rivals.iter().all(|from| from.rank() != mv.from.rank()) {
                    name.push(rank_char(mv.from));
                } else {
                    name.push(file_char(mv.from));
                    name.push(rank_char(mv.from));
                }
            }
        }
        if is_capture(board, mv) {
            name.push('x');
        }
        name.push(file_char(mv.to));
        name.push(rank_char(mv.to));
        if let Some(promotion) = mv.promotion {
            name.push('=');
            name.push_str(letter(promotion));
        }
    }
    let after = played(board, mv);
    if is_checkmate(&after) {
        name.push('#');
    } else if !after.checkers().is_empty() {
        name.push('+');
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_mate_in_one() {
        // Fool's mate: black to move plays Qh4#.
        let output = analyse("rnbqkbnr/pppp1ppp/8/4p3/6P1/5P2/PPPPP2P/RNBQKBNR b KQkq - 0 2")
            .expect("valid");
        assert_eq!(output.side_to_move, "black");
        assert_eq!(output.mate_in_1, vec!["Qh4#".to_owned()]);
    }

    #[test]
    fn finds_mate_in_two() {
        // Two-rook ladder: 1.Rb7 (or 1.Ra7) Kg8 2.R(a|b)8#. No mate in one exists.
        let output = analyse("7k/8/8/8/8/8/R7/1R4K1 w - - 0 1").expect("valid");
        assert!(output.mate_in_1.is_empty(), "{output:?}");
        assert!(output.mate_in_2.contains(&"Rb7".to_owned()), "{output:?}");
        assert!(output.mate_in_2.contains(&"Ra7".to_owned()), "{output:?}");
    }

    #[test]
    fn back_rank_mate_in_one() {
        let output = analyse("6k1/5ppp/8/8/8/8/5PPP/3R2K1 w - - 0 1").expect("valid");
        assert_eq!(output.mate_in_1, vec!["Rd8#".to_owned()]);
    }

    #[test]
    fn rejects_bad_fen() {
        assert!(analyse("not a fen").is_err());
        assert!(
            analyse("8/8/8/8/8/8/8/8 w - - 0 1").is_err(),
            "no kings is illegal"
        );
        // Black in check is legal with black to move, impossible with
        // white to move.
        assert!(analyse("4k3/8/8/8/8/8/8/4R1K1 b - - 0 1").is_ok());
        assert!(analyse("4k3/8/8/8/8/8/8/4R1K1 w - - 0 1").is_err());
        // Pawns on the back rank, and two white kings.
        assert!(analyse("P3k3/8/8/8/8/8/8/6K1 w - - 0 1").is_err());
        assert!(analyse("4k3/8/8/8/8/8/8/K5K1 w - - 0 1").is_err());
        assert!(analyse(&"8/".repeat(40)).is_err());
    }

    #[test]
    fn the_starting_position_has_twenty_moves() {
        let output =
            analyse("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1").expect("valid");
        assert_eq!(output.legal_moves.len(), 20);
        assert!(output.legal_moves.contains(&"Nf3".to_owned()));
        assert!(output.legal_moves.contains(&"e4".to_owned()));
        assert!(!output.legal_moves.contains(&"e5".to_owned()), "illegal");
        assert!(!output.in_check);
        assert!(output.captures.is_empty() && output.mate_in_1.is_empty());
        assert!(output.search_complete);
    }

    #[test]
    fn special_moves_are_named_in_san() {
        // Both castles, with the path clear.
        let output = analyse("r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1").expect("valid");
        assert!(output.legal_moves.contains(&"O-O".to_owned()), "{output:?}");
        assert!(output.legal_moves.contains(&"O-O-O".to_owned()));
        // No castling through an attacked square (f1 attacked by the rook on f8).
        let output = analyse("k4r2/8/8/8/8/8/8/4K2R w K - 0 1").expect("valid");
        assert!(
            !output.legal_moves.contains(&"O-O".to_owned()),
            "{output:?}"
        );
        // En passant.
        let output = analyse("4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 1").expect("valid");
        assert!(output.captures.contains(&"exd6".to_owned()), "{output:?}");
        // Promotion, with check.
        let output = analyse("4k3/1P6/8/8/8/8/8/4K3 w - - 0 1").expect("valid");
        assert!(
            output.legal_moves.contains(&"b8=Q+".to_owned()),
            "{output:?}"
        );
        assert!(output.legal_moves.contains(&"b8=N".to_owned()));
        // Disambiguation: two knights can reach d2.
        let output = analyse("4k3/8/8/8/8/8/8/1N2KN2 w - - 0 1").expect("valid");
        assert!(
            output.legal_moves.contains(&"Nbd2".to_owned()),
            "{output:?}"
        );
        assert!(output.legal_moves.contains(&"Nfd2".to_owned()));
        assert!(
            output.legal_moves.contains(&"Ne3".to_owned()),
            "only one knight reaches e3"
        );
        // Two rooks on one file: disambiguated by rank.
        let output = analyse("4k3/8/8/R7/8/8/8/R3K3 w - - 0 1").expect("valid");
        assert!(
            output.legal_moves.contains(&"R5a3".to_owned()),
            "{output:?}"
        );
        assert!(output.legal_moves.contains(&"R1a3".to_owned()));
    }

    #[test]
    fn checks_captures_and_check_evasion() {
        // Black is in check from the rook and must respond.
        let output = analyse("4k3/8/8/8/8/8/8/4R1K1 b - - 0 1").expect("valid");
        assert!(output.in_check);
        assert!(
            output.legal_moves.iter().all(|m| m.starts_with('K')),
            "{output:?}"
        );
        let output = analyse("4k3/8/8/3p4/3Q4/8/8/6K1 w - - 0 1").expect("valid");
        assert!(output.captures.contains(&"Qxd5".to_owned()), "{output:?}");
        assert!(
            output.checking_moves.contains(&"Qe3+".to_owned()),
            "{output:?}"
        );
        assert!(!output.checking_moves.contains(&"Qc4".to_owned()));
    }

    #[test]
    fn stalemate_has_no_moves_and_no_mate() {
        let output = analyse("k7/2Q5/1K6/8/8/8/8/8 b - - 0 1").expect("valid");
        assert!(output.legal_moves.is_empty());
        assert!(!output.in_check);
        // Qb7 would be mate; Qc8 stalemate-adjacent positions are not mates.
        let output = analyse("k7/8/1K6/8/8/8/8/2Q5 w - - 0 1").expect("valid");
        assert!(output.mate_in_1.contains(&"Qc8#".to_owned()), "{output:?}");
    }

    /// The position with the most legal moves known (218): the search stays
    /// bounded by its node budget.
    #[test]
    fn the_search_is_bounded() {
        let started = std::time::Instant::now();
        let output =
            analyse("R6R/3Q4/1Q4Q1/4Q3/2Q4Q/Q4Q2/pp1Q4/kBNN1KB1 w - - 0 1").expect("valid");
        assert_eq!(output.legal_moves.len(), 218);
        assert!(!output.mate_in_1.is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
    }

    #[test]
    fn results_are_deterministic() {
        let fen = "r1bqkb1r/pppp1ppp/2n2n2/4p2Q/2B1P3/8/PPPP1PPP/RNB1K1NR w KQkq - 4 4";
        let first = analyse(fen).expect("valid");
        assert_eq!(first.mate_in_1, vec!["Qxf7#".to_owned()]);
        assert_eq!(first, analyse(fen).expect("valid"));
    }
}
