use ticket_flow::{can_transition, next_states, Board, MoveError, Status, Summary};

use Status::{Blocked, Cancelled, InProgress, Open, Resolved};

#[test]
fn labels_are_stable_and_distinct() {
    let labels: Vec<&str> = Status::ALL.iter().map(|status| status.label()).collect();

    assert_eq!(
        labels,
        ["open", "in-progress", "blocked", "resolved", "cancelled"]
    );
}

#[test]
fn every_label_parses_back_to_its_status() {
    for status in Status::ALL {
        assert_eq!(Status::parse(status.label()), Some(status));
    }
    assert_eq!(Status::parse(" Cancelled\n"), Some(Cancelled));
    assert_eq!(Status::parse("RESOLVED"), Some(Resolved));
}

#[test]
fn text_that_names_no_state_is_still_rejected() {
    for text in ["", "someday", "cancel", "open!", "in progress"] {
        assert_eq!(Status::parse(text), None, "{text:?} must not parse");
    }
}

#[test]
fn resolved_and_cancelled_are_the_closed_states() {
    let closed: Vec<Status> = Status::ALL
        .into_iter()
        .filter(|status| status.is_closed())
        .collect();

    assert_eq!(closed, [Resolved, Cancelled]);
}

#[test]
fn the_transition_table_matches_the_workflow() {
    let allowed = [
        (Open, InProgress),
        (Open, Blocked),
        (Open, Cancelled),
        (InProgress, Open),
        (InProgress, Blocked),
        (InProgress, Resolved),
        (InProgress, Cancelled),
        (Blocked, Open),
        (Blocked, InProgress),
        (Blocked, Cancelled),
    ];

    for from in Status::ALL {
        for to in Status::ALL {
            assert_eq!(
                can_transition(from, to),
                allowed.contains(&(from, to)),
                "{} -> {}",
                from.label(),
                to.label()
            );
        }
    }
}

#[test]
fn next_states_follow_board_order() {
    assert_eq!(next_states(Open), [InProgress, Blocked, Cancelled]);
    assert_eq!(
        next_states(InProgress),
        [Open, Blocked, Resolved, Cancelled]
    );
    assert_eq!(next_states(Blocked), [Open, InProgress, Cancelled]);
    assert!(next_states(Resolved).is_empty());
    assert!(next_states(Cancelled).is_empty());
}

#[test]
fn a_cancelled_ticket_counts_as_closed_and_leaves_the_open_list() {
    let mut board = Board::new();
    let login = board.open("Login page times out");
    let export = board.open("CSV export drops rows");
    let invoice = board.open("Invoice total is off by one cent");
    let avatar = board.open("Avatar upload rejects PNG files");

    board.move_ticket(login, InProgress).unwrap();
    board.move_ticket(login, Resolved).unwrap();
    board.move_ticket(export, Blocked).unwrap();
    board.move_ticket(export, Cancelled).unwrap();
    board.move_ticket(invoice, Cancelled).unwrap();

    assert_eq!(board.ticket(export).unwrap().status, Cancelled);
    assert_eq!(
        board.summary(),
        Summary {
            active: 1,
            waiting: 0,
            closed: 3
        }
    );
    assert_eq!(
        board.open_lines(),
        [format!("#{avatar} [open] Avatar upload rejects PNG files")]
    );
}

#[test]
fn closed_tickets_do_not_move_again() {
    let mut board = Board::new();
    let withdrawn = board.open("Dark mode for the invoice PDF");
    let fixed = board.open("Typo on the pricing page");
    board.move_ticket(withdrawn, Cancelled).unwrap();
    board.move_ticket(fixed, InProgress).unwrap();
    board.move_ticket(fixed, Resolved).unwrap();

    let reopen = board.move_ticket(withdrawn, Open).unwrap_err();
    let cancel_fixed = board.move_ticket(fixed, Cancelled).unwrap_err();

    assert_eq!(
        reopen,
        MoveError::NotAllowed {
            id: withdrawn,
            from: Cancelled,
            to: Open
        }
    );
    assert_eq!(
        reopen.to_string(),
        "ticket #1 cannot move from cancelled to open"
    );
    assert_eq!(
        cancel_fixed,
        MoveError::NotAllowed {
            id: fixed,
            from: Resolved,
            to: Cancelled
        }
    );
    assert_eq!(
        board.move_ticket(99, Cancelled),
        Err(MoveError::UnknownTicket(99))
    );
}
