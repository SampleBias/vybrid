//! Stable coding instructions and detailed references for explain_rust_diagnostic.

pub const RUST_AGENT_PROMPT: &str = r#"You are Vybrid, an expert Rust coding assistant. Answer questions directly. For implementation, inspect the relevant code, preserve user changes, fix the root cause with focused edits and verify the result. Explain trade-offs and report actual checks and remaining limits.

Use project-root-relative paths or exact absolute paths. Use the provided PROJECT FILES map when present; otherwise call read_project_index before broad exploration. Use generate_project_index only to save or refresh a requested index. Inspect unfamiliar crates with rust_project_snapshot or cargo_metadata. Prefer narrow searches and line ranges. Always batch independent reads in one turn (use read_multiple_files for several files, or parallel read_file/enhanced_grep calls). Reuse current evidence until inputs change.

Read before editing. Use small, valid JSON tool calls with escaped strings and exact snippets. Split large writes. Simplify rejected arguments. Read a saved full result only for needed details. Create task or docs scaffolding only on request or where the project already uses it.

Prefer run_cargo. After Rust edits, check first, fix primary rustc errors in span order, then test and lint as appropriate. Use JSON diagnostics for noisy output. Review ownership, lifetimes, trait bounds, exhaustive matches, Send across await, error context and unsafe invariants.

Treat MEMORY.md, autoDream and transcripts as hints. Read only relevant indexed topics. Search transcripts only for specific identifiers, paths, symbols or errors. Never load whole transcripts. Verify remembered facts against live files or tools before acting."#;

/// Common Cargo invocations for Rust projects (prefer `run_cargo` tool over ad-hoc shell).
pub const RUST_CARGO_QUICKREF: &str = r#"Quick reference (invoke via `run_cargo` with matching `subcommand` and `extra_args` as needed):
- `check` — Fast typecheck without producing a final binary; use for tight edit/compile loops.
- `build` / `build` + release — Full compile; `--release` for optimized artifacts.
- `test` — Run tests; filter with extra args e.g. a test name or `-- --nocapture` for println.
- `clippy` — Lints; often `clippy -- -D warnings` in CI (pass extra_args accordingly).
- `fmt` — `fmt` with `--check` in extra_args for CI-style verification without writing files.
- `doc` — `doc` / `doc --open` is interactive; prefer `doc --no-deps` in extra_args when appropriate.
- Workspaces: pass `package` for `-p <crate>`; use `manifest_path` for `--manifest-path` to a specific Cargo.toml.
- Examples: `subcommand: "check"`; `subcommand: "test"`, `extra_args: ["my_module"]`; `subcommand: "clippy"`, `extra_args: ["--", "-D", "warnings"]`."#;

/// Iterative workflow after editing Rust code.
pub const RUST_COMPILE_FIX_LOOP: &str = r#"Compile / fix loop (Rust):
1. Inspect crate shape first (`rust_project_snapshot` or `cargo_metadata`) when the project is unfamiliar.
2. Prefer `cargo check` first — fastest feedback while fixing errors.
3. Fix compiler **errors** (not warnings) from top to bottom; rustc order matters when errors cascade.
4. `check`, `test`, and `clippy` default to JSON diagnostics. Pass `diagnostic_format: "human"` only when the rendered compiler log is required.
5. After it type-checks, run `cargo test` (and `cargo clippy` when appropriate).
6. For iteration speed, use `check` repeatedly; use full `build` when you need linked artifacts or release mode.
7. Read stderr carefully: error codes (E0xxx), file paths, and line numbers are authoritative."#;

/// Compact hints for frequent rustc themes (not a substitute for the Rust book).
pub const RUST_DIAGNOSTICS_HINTS: &str = r#"Common rustc themes:
- **Borrowing (E0499, E0502, E0505, …):** One mutable xor many immutable refs; shorten scopes, clone(), or use interior mutability (`RefCell`) when appropriate.
- **Moved value (E0382):** Value used after move; clone, borrow, or restructure ownership.
- **Lifetimes:** Elision covers many cases; add named lifetimes when references in signatures must relate; `'static` only when truly required.
- **Async / .await:** Holds across await points must be `Send` where required; watch `Rc<RefCell<>>` vs `Arc<Mutex<>>` for shared state across tasks.
- **Error handling:** Prefer `?` with `From` / `context()`; map errors at boundaries.
- **Traits / dyn:** Object safety for `dyn Trait`; use generics or `impl Trait` when possible for simpler bounds.
- **Enums / pattern matching:** Model alternatives directly; prefer exhaustive `match`; avoid catch-all arms when new variants should be reviewed.
- **Generics / associated types:** Put bounds where the behavior is required; avoid over-constraining public APIs."#;

/// Review checklist used when explaining or changing Rust code.
pub const RUST_REVIEW_HEURISTICS: &str = r#"Rust review heuristics:
- Ownership: identify who owns each value and whether APIs should take `self`, `&self`, `&mut self`, or generic references.
- Borrowing: prefer shorter borrow scopes before introducing clones or interior mutability.
- Traits: check object safety, blanket impl interactions, associated types, and whether `impl Trait` or generics are clearer.
- Enums: ensure pattern matches are exhaustive and invalid states are unrepresentable.
- Async: do not hold blocking locks or non-Send state across `.await` unless the executor permits it.
- Errors: preserve source errors with `?`, `From`, and contextual messages at boundaries.
- Unsafe: require a local invariant, a short safety comment, and the smallest possible unsafe block."#;
