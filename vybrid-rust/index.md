<!-- vybrid-generated-index -->
# Vybrid source map

Paths are relative to `vybrid-rust/`.

## Entry points

- Interactive loop and shared turns — `src/main.rs`
- CLI arguments and headless runs — `src/cli.rs`, `src/headless.rs`
- Provider clients and routing — `src/client/`, `src/config.rs`
- Terminal output — `src/ui/`, `src/stdio.rs`

## Mesh and verification

- Primary and workers — `src/mesh/session.rs`, `src/mesh/worker.rs`
- Assignments and checks — `src/mesh/plan.rs`, `src/mesh/plan/checkpoint.rs`
- File ownership — `src/mesh/workspace.rs`
- UT gates and acceptance — `src/ut.rs`, `src/lifecycle.rs`
- Tool permissions — `src/role.rs`

## Tools and context

- Schemas and dispatch — `src/tools/definitions.rs`, `src/tools/executor.rs`
- Independent review subagent — `src/tools/review.rs`
- Rust Analyzer — `src/lsp.rs`
- History and memory — `src/conversation.rs`, `src/compaction.rs`, `src/memory.rs`
- Skill discovery — `src/skills.rs`

## Tests

- CLI and mesh — `tests/headless_run.rs`, `tests/mesh/`
- Benchmarks — [evaluation guide](evals/efficiency.md)
