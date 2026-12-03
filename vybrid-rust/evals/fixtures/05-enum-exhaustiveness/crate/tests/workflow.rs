use ticket_flow::{can_transition, next_states, Board, MoveError, Status, Summary};

#[test]
fn every_label_parses_back_to_its_status() {
    for status in Status::ALL {
        assert_eq!(Status::parse(status.label()), Some(status));
    }
    assert_eq!(Status::parse("  In-Progress "), Some(Status::InProgress));
    assert_eq!(Status::parse("someday"), None);
}

#[test]
fn work_moves_forward_and_can_be_parked() {
    assert!(can_transition(Status::Open, Status::InProgress));
    assert!(can_transition(Status::InProgress, Status::Blocked));
    assert!(can_transition(Status::Blocked, Status::InProgress));
    assert!(can_transition(Status::InProgress, Status::Resolved));
    assert!(!can_transition(Status::Open, Status::Resolved));
    assert!(next_states(Status::Resolved).is_empty());
}

#[test]
fn the_board_counts_and_lists_tickets() {
    let mut board = Board::new();
    let login = board.open("Login page times out");
    let export = board.open("CSV export drops rows");
    let invoice = board.open("Invoice total is off by one cent");

    board.move_ticket(login, Status::InProgress).unwrap();
    board.move_ticket(login, Status::Resolved).unwrap();
    board.move_ticket(export, Status::Blocked).unwrap();

    assert_eq!(
        board.summary(),
        Summary {
            active: 1,
            waiting: 1,
            closed: 1
        }
    );
    assert_eq!(
        board.open_lines(),
        [
            "#2 [blocked] CSV export drops rows",
            "#3 [open] Invoice total is off by one cent"
        ]
    );
    assert_eq!(
        board.move_ticket(invoice, Status::Resolved),
        Err(MoveError::NotAllowed {
            id: invoice,
            from: Status::Open,
            to: Status::Resolved
        })
    );
}
