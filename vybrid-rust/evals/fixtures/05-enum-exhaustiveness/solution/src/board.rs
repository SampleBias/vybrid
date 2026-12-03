use std::fmt;

use crate::status::Status;
use crate::workflow::can_transition;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub id: u32,
    pub title: String,
    pub status: Status,
}

/// Ticket counts for the board header.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Someone on the team can work on these now.
    pub active: usize,
    /// Parked until someone outside the team responds.
    pub waiting: usize,
    /// Finished one way or another.
    pub closed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveError {
    UnknownTicket(u32),
    NotAllowed { id: u32, from: Status, to: Status },
}

impl fmt::Display for MoveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTicket(id) => write!(f, "no ticket #{id}"),
            Self::NotAllowed { id, from, to } => {
                write!(
                    f,
                    "ticket #{id} cannot move from {} to {}",
                    from.label(),
                    to.label()
                )
            }
        }
    }
}

impl std::error::Error for MoveError {}

#[derive(Debug, Default)]
pub struct Board {
    tickets: Vec<Ticket>,
}

impl Board {
    pub fn new() -> Self {
        Self::default()
    }

    /// Files a new ticket as open and returns its id.
    pub fn open(&mut self, title: &str) -> u32 {
        let id = self.tickets.len() as u32 + 1;
        self.tickets.push(Ticket {
            id,
            title: title.to_string(),
            status: Status::Open,
        });
        id
    }

    pub fn ticket(&self, id: u32) -> Option<&Ticket> {
        self.tickets.iter().find(|ticket| ticket.id == id)
    }

    /// Moves a ticket if the workflow allows it.
    pub fn move_ticket(&mut self, id: u32, to: Status) -> Result<(), MoveError> {
        let ticket = self
            .tickets
            .iter_mut()
            .find(|ticket| ticket.id == id)
            .ok_or(MoveError::UnknownTicket(id))?;
        if !can_transition(ticket.status, to) {
            return Err(MoveError::NotAllowed {
                id,
                from: ticket.status,
                to,
            });
        }
        ticket.status = to;
        Ok(())
    }

    pub fn summary(&self) -> Summary {
        let mut summary = Summary::default();
        for ticket in &self.tickets {
            match ticket.status {
                Status::Open | Status::InProgress => summary.active += 1,
                Status::Blocked => summary.waiting += 1,
                Status::Resolved | Status::Cancelled => summary.closed += 1,
            }
        }
        summary
    }

    /// One `#id [label] title` line per ticket that is not closed.
    pub fn open_lines(&self) -> Vec<String> {
        self.tickets
            .iter()
            .filter(|ticket| !ticket.status.is_closed())
            .map(|ticket| {
                format!(
                    "#{} [{}] {}",
                    ticket.id,
                    ticket.status.label(),
                    ticket.title
                )
            })
            .collect()
    }
}
