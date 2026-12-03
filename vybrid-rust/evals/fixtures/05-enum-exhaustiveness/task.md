We added `Status::Cancelled` to the `ticket_flow` crate for tickets that the requester withdraws. I only got as far as adding the variant, and the crate no longer builds.

Please finish wiring it in. The behavior we want:

- Its label is `cancelled`, and that label parses back like every other one.
- A ticket can be cancelled from any state that is not already closed.
- A cancelled ticket is closed, exactly like a resolved one: it counts as closed on the board, it is not listed as open, and it never moves again.

Nothing else about the workflow should change. The public API and the existing tests must keep working, and the crate must stay dependency-free. Please explain what you changed and why.
