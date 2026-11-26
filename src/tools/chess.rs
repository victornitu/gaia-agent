//! `chess_analysis`: legal-move generation and forced-mate search for a
//! position given in FEN.
//!
//! Reading a board from an image is probabilistic (the vision model writes
//! the FEN); deciding which moves are legal and which force mate is not, so
//! that part is done by a rules engine (`shakmaty`) instead of the model.

use rig::tool::{Tool, ToolContext, ToolExecutionError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shakmaty::fen::Fen;
use shakmaty::san::SanPlus;
use shakmaty::{CastlingMode, Chess, Move, Position};

use super::{ToolError, schema};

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
    let fen: Fen = fen
        .trim()
        .parse()
        .map_err(|error| ToolError::InvalidArgs(format!("invalid FEN: {error}")))?;
    let position: Chess = fen
        .into_position(CastlingMode::Standard)
        .map_err(|error| ToolError::InvalidArgs(format!("illegal position: {error}")))?;
    let san =
        |position: &Chess, m: &Move| SanPlus::from_move(position.clone(), m.clone()).to_string();
    let moves = position.legal_moves();
    let mut output = ChessOutput {
        side_to_move: format!("{:?}", position.turn()).to_lowercase(),
        in_check: position.is_check(),
        legal_moves: Vec::new(),
        checking_moves: Vec::new(),
        captures: Vec::new(),
        mate_in_1: Vec::new(),
        mate_in_2: Vec::new(),
    };
    for m in &moves {
        let name = san(&position, m);
        let after = position
            .clone()
            .play(m.clone())
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        if after.is_check() {
            output.checking_moves.push(name.clone());
        }
        if m.is_capture() {
            output.captures.push(name.clone());
        }
        if after.is_checkmate() {
            output.mate_in_1.push(name.clone());
        } else if forces_mate_next(&after) {
            output.mate_in_2.push(name.clone());
        }
        output.legal_moves.push(name);
    }
    Ok(output)
}

/// Whether every reply in `position` (opponent to move) allows mate in one.
fn forces_mate_next(position: &Chess) -> bool {
    let replies = position.legal_moves();
    if replies.is_empty() {
        return false; // stalemate (checkmate was handled by the caller)
    }
    replies.iter().all(|reply| {
        let Ok(after_reply) = position.clone().play(reply.clone()) else {
            return false;
        };
        after_reply.legal_moves().iter().any(|m| {
            after_reply
                .clone()
                .play(m.clone())
                .is_ok_and(|after| after.is_checkmate())
        })
    })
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
    }
}
