/// Lifecycle state of a support ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    Open,
    InProgress,
    /// Waiting on someone outside the team.
    Blocked,
    Resolved,
    /// Withdrawn by the requester before it was resolved.
    Cancelled,
}

impl Status {
    /// Every state, in the order the board lists them.
    pub const ALL: [Status; 5] = [
        Status::Open,
        Status::InProgress,
        Status::Blocked,
        Status::Resolved,
        Status::Cancelled,
    ];

    /// The stable text form used in exports and the command line.
    pub fn label(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::InProgress => "in-progress",
            Status::Blocked => "blocked",
            Status::Resolved => "resolved",
            Status::Cancelled => "cancelled",
        }
    }

    /// Parses a label, ignoring case and surrounding whitespace.
    /// Text that names no state gives `None`.
    pub fn parse(text: &str) -> Option<Status> {
        match text.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Status::Open),
            "in-progress" => Some(Status::InProgress),
            "blocked" => Some(Status::Blocked),
            "resolved" => Some(Status::Resolved),
            "cancelled" => Some(Status::Cancelled),
            _ => None,
        }
    }

    /// A closed ticket is finished and takes no further moves.
    pub fn is_closed(self) -> bool {
        matches!(self, Status::Resolved | Status::Cancelled)
    }
}
