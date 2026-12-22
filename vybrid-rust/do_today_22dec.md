# Do today — 22 Dec

Work list from a review of ordinary chat for speed, accuracy, and token use.
Measurements are from this checkout on 22 Dec 2026.

## 1. Long file reads stop near the top

A read of `src/main.rs` does not show the whole file.

| How it is read | Bytes shown | Share of the file | Last line the model sees |
|---|---|---|---|
| Named-file preload (`6 KiB`) | 6,144 of 109,742 | 5.6% | line 198, still inside startup |
| Normal `read_file` (`12 KiB`) | 12,288 of 109,742 | 11.2% | line 370, still in the `/index` command |
| The turn loop | | | `run_turn` is at line 560 |
| The tool runner | | | line 1701 |

The same 12 KiB cap covers 18% of `src/lifecycle.rs` and 20% of `src/mesh/plan.rs`.
The reply says `more: true` and gives a `next_byte`, so the model can ask for the next page.
Each page is another model request. A wrong answer is easy if it stops on page one, because that page is startup and menu commands.

The preload shortcut is shorter. `MAX_BYTES` in `src/requested_files.rs` is `6 * 1024`, and it only runs for a very specific sentence such as `Read src/main.rs`. `What is in src/main.rs?` is intentionally skipped.

**Work:** when a file is larger than 12 KiB, take a line or symbol hint instead of always returning the first page.

## 2. Check and test are both ordered, then done one at a time

Two instructions disagree.

The standing prompt says to check first, fix compile errors, and only then test. Every ordinary chat turn also adds this line in `src/main.rs`:

```text
Batch independent tools in one reply. For example, request cargo check and cargo test together as two run_cargo calls. Wait for results before dependent actions.
```

If the model obeys that second line, both commands are already ordered. The runner still does them one after another, because `run_cargo` is not in the parallel allowlist in `is_read_only_tool` (`src/tools/executor.rs`). A round runs together only when every tool in it is on that list. One `run_cargo` makes the whole round wait in line.

Test still starts after a failed check, because nothing looks at the first result before starting the second. Two cargo jobs also should not share one `target/` folder at the same time.

**Work:** stop telling the model to order check and test together. Keep "check first, then test."

## 3. Old questions get glued back onto later requests

Every user message is pinned forever. `add_task_message` in `src/conversation.rs` stores it under `task_history:{id}`.

The active budget is 36,000 estimated tokens (`chars / 4`). Tool output stays inline until 24 KiB. A few large reads fill the budget. Older pages drop off, then every pinned question is copied back in after the compaction marker. Those copies change on every new question, so the provider cannot reuse the cached prefix for that part.

A successful model summary can drop the old questions. The local fallback cannot: it calls the same planner with "keep the tasks." That summary itself is another model call, up to 20 seconds, and the turn may try it three times.

On this machine the project-docs and memory blocks are empty, so they add almost nothing. The caps are still 8,000 characters of docs and 4,000 of the memory index, pasted in whenever those files exist.

**Work:** stop reattaching every old user message after the history window slides.

## 4. Different model tiers wait for a referee first

If the four routing tiers are not the same model, every turn calls Jev before any answer. That call allows 8 seconds (`DECISION_TIMEOUT` in `src/client/jev.rs`).

Identical tiers skip it and pick the shared model locally. The catalog check after a real decision is cached for 6 hours. The referee call is not.

**Work:** keep matching tiers on the direct path. Decide whether a repeated Jev call is worth 8 seconds on every later turn.

## 5. Cargo defaults to the long human log

`diagnostic_format` defaults to `"human"` in `src/tools/cargo.rs`. The short "Rust diagnostic summary" is built only for `json`. A human `cargo test` log is large, gets cut to an 8 KiB head-and-tail preview once it passes 24 KiB, and the real error can sit in the missing middle.

The `run_cargo` schema also does not mark `subcommand` as required, so an empty cargo call is accepted by the provider and then fails inside the tool, which costs another round.

**Work:** default check, test, and clippy to the JSON summary, and mark `subcommand` required.

## Already in good shape

- The system prompt is about 1,450 characters, roughly 360 tokens. Longer Rust guides stay out of it until `explain_rust_diagnostic` is asked.
- Tool definitions are built once and reused so the prefix can stay cached.
- Read-only tools such as file reads and search do run together.
- This repo's index walk stays under its 300-file ceiling: 164 files qualify, and none are dropped.

## Suggested order

1. Remove the "batch cargo check and cargo test" hint.
2. Teach large-file reads to start at a requested line or symbol.
3. Stop reattaching the full task history after the window slides.
4. Default compiler cargo commands to the JSON diagnostic summary.
5. Revisit the per-turn Jev wait when the four tiers differ.
