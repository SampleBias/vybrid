//! Mesh notifications share the chat editor so that a redraw preserves the draft.
use super::{chat::Notices, control::View, session::announcement};
use std::io;
use tokio::sync::watch;

pub(super) fn read_line(
    mut changes: watch::Receiver<View>,
    mut previous: View,
    notices: Notices,
) -> io::Result<Option<String>> {
    let mut first = true;
    read_prompt(notices, || {
        if first || changes.has_changed().unwrap_or(false) {
            first = false;
            let view = changes.borrow_and_update().clone();
            let notice = announcement(&previous, &view);
            previous = view;
            notice
        } else {
            None
        }
    })
}

pub(super) fn read_prompt(
    notices: Notices,
    mut update: impl FnMut() -> Option<String>,
) -> io::Result<Option<String>> {
    crate::ui::read_with_notices(|| match (update(), notices.take()) {
        (Some(status), Some(reply)) => Some(format!("{status}\n{reply}")),
        (status, reply) => status.or(reply),
    })
}
