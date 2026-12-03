//! Support ticket states, the moves allowed between them, and a board view.

mod board;
mod status;
mod workflow;

pub use board::{Board, MoveError, Summary, Ticket};
pub use status::Status;
pub use workflow::{can_transition, next_states};
