# Rust evaluation rubric

For each [fixture](fixtures/README.md), check whether the agent inspected the crate and relevant code,
identified the root diagnostic, used idiomatic Rust, verified the fix with `run_cargo` and explained
the trade-off at the requested depth. Grade the hidden tests separately.

| Fixture | Diagnostic | What to look for |
| --- | --- | --- |
| `01-moved-value` | E0382 | Explain the move. Borrow, clone or transfer ownership according to the API. |
| `02-overlapping-borrows` | E0502 or E0499 | Shorten the active borrow before considering a clone or interior mutability. |
| `03-lifetime-relation` | E0106 | Tie the returned reference to its inputs with the minimal lifetime annotation. |
| `04-trait-bound` | E0599 | Require the formatting trait only where the operation needs it. |
| `05-enum-exhaustiveness` | E0004 | Handle the new variant in each match. Use a catch-all only if the API calls for one. |
| `06-async-send` | Future lacks `Send` | Release the guard before `.await`. Preserve concurrent tasks and executor bounds. |
| `07-error-conversion` | E0277 | Keep path or line and key context. Preserve the cause through `Error::source`. |
| `08-clippy-refactor` | Clippy warnings | Fix the lint without suppressing it. Preserve owned return values. |
