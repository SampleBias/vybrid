# Working on Vybrid

Vybrid is a Rust coding assistant with interactive, headless and mesh modes.
Prioritize correctness, simple code and efficient use of model context.

## Start with the task

- Work from `vybrid-rust/`. Use the [source map](index.md) to find the relevant code.
- Identify the requested behavior and how to verify it. Check existing edits first.
- Fix the root cause with the smallest working change. For larger features, get
  one end-to-end path compiling before expanding it.
- Add or update tests as behavior changes. Never weaken a test to get a pass.
- Create task or activity files only when requested or already part of the project's workflow.

## Keep context small

- Search narrowly and read the relevant lines. Verify memory hints against live files.
- Reuse current evidence. After a failure, carry forward the diagnostic, applied
  changes and next step. Repeat a check when its inputs change.
- Preserve complete tool-call groups and fresh file ranges during compaction.
  Keep exit status, file labels and retrieval paths when shortening large outputs.

## Write maintainable Rust

- Follow nearby conventions. Prefer borrowing and explicit error handling.
  Justify new dependencies, cloning and abstractions. Fix warnings at the source.
- Keep `stdio` first in `src/main.rs` and `src/lib.rs` so closed output streams
  cannot abort a run. Flush prompts with `crate::stdio::flush_stdout()`.
- Keep credentials and message content out of metrics. Never print or commit secrets.

## Preserve execution boundaries

- Reuse `run_turn` in `src/main.rs` across entry points. Execute streamed calls
  only after receiving complete arguments. Keep writes ordered.
- Match advertised tool schemas to dispatch permissions. Enforce role checks
  even for unadvertised calls. Retain the verifier's read-only Cargo allowlist.
- Keep Primary responsible for credentials, model requests, Rust Analyzer and
  writes across five workers. Pin the model and authenticate each worker by
  slot, generation and task. Keep chat separate from worker control.
- Require explicit permission for protected edits. Transfer file ownership
  only through an ordered handoff and a fresh read by the new owner.
- Preserve one UT baseline across repairs. Check changed trees before releasing
  dependent work. UT always uses `Gate::ALL`. `VYBRID_GATES` controls interactive checks only.
- After all gates pass, run a fresh restricted verifier with an explicit model.
  Compare snapshots before and after verification.
- Preserve decision order in `lifecycle::assess`. Reject failed gates or reviews
  and critical or high findings. Block missing evidence before applying the score
  threshold. Acceptance means `READY_FOR_HUMAN_TESTING`.
- Use temporary Git indexes for snapshots, including nested repositories.
  The lifecycle must never stage, commit or push user changes.
- Use `lifecycle::finish_within` for timed Git and verifier processes. Keep them
  in the caller's process group so cancellation reaches their descendants.
- Change the [headless contract](evals/headless-run-contract.md),
  `tests/headless_run.rs` and `evals/run_bench.py` together when the interface changes.

## Verify and report

Run focused checks while iterating. For code changes, run the CI checks from this directory.

```sh
cargo fmt --check
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
python3 -m unittest discover -s evals/tests -v
```

After changes to lifecycle safeguards, also run `python3 evals/check_lifecycle_safeguards.py`.
Report the changes, checks run and remaining risks. Support performance claims
with [comparable measurements](evals/efficiency.md).
