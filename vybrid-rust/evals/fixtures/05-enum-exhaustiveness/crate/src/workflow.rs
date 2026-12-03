use crate::status::Status;

/// Whether a ticket may move directly from `from` to `to`.
/// Any pair that is not listed is refused.
pub fn can_transition(from: Status, to: Status) -> bool {
    use Status::{Blocked, InProgress, Open, Resolved};

    matches!(
        (from, to),
        (Open, InProgress | Blocked)
            | (InProgress, Open | Blocked | Resolved)
            | (Blocked, Open | InProgress)
    )
}

/// The states reachable from `from` in one move, in board order.
pub fn next_states(from: Status) -> Vec<Status> {
    Status::ALL
        .into_iter()
        .filter(|to| can_transition(from, *to))
        .collect()
}
