---
name: rust-compile-fix-loop
description: Fix Rust compiler errors with structured Cargo diagnostics and verify each change.
---

# Rust compile and fix loop

1. Run `run_cargo` with `subcommand: "check"` and `diagnostic_format: "json"`.
   If the workspace is unfamiliar, use `rust_project_snapshot` to identify the target.
2. Find the first error that explains the others. Use `explain_rust_diagnostic` if needed.
3. Read the cited lines and nearby definitions with `read_file`.
4. Apply the smallest `edit_file` change that preserves the API and project conventions.
   Recheck after each fix and follow any newly exposed errors.
5. Once compilation passes, run the relevant tests or Clippy through `run_cargo`.
   Report the change, verification results and any remaining blocker.
