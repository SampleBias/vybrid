# Vybrid 1.1.4 Benchmark Analysis

**Commit:** `769671e` · **Date:** December 2026 · **Scope:** Linux footprint, first-request wire overhead, and 240 live coding runs across 6 model families and 8 Rust fixtures.

## Summary

We evaluated Vybrid 1.1.4 (`769671e`) against four CLI coding agents on Linux: Claude Code 2.1.356, Codex CLI 0.179.0, OpenCode 1.17.12, and Aider 0.86.2.

- **Local footprint and wire overhead:** Vybrid ships as a **9.57 MB** native Rust binary with **12.0 ms** median startup, **27.1 MB** median peak RSS, and **1,993** baseline first-request tokens for 22 tools in plain mode (**2,240** tokens for 21 tools in `--ut` mode), compared with 159.8–543.8 MB installs, 30.1–854.0 ms startups, and 6,716–19,225 first-request tokens for OpenCode, Codex CLI, and Claude Code.
- **Pooled 6-model live benchmark (`n = 48` runs per harness):** Plain Vybrid passed **48/48 (100.0%)** using **52.5k tokens per verified pass** ($0.314 total OpenRouter spend, 25.5 s median wall time) — **2.7x fewer tokens** and **49% lower spend** than Claude Code (47/48, 142.6k tokens/pass, $0.612, 24.5 s), and **3.5x fewer tokens** and **65% lower spend** than Codex CLI (48/48, 181.6k tokens/pass, $0.910, 36.2 s).
- **Home-field model tests:** Plain Vybrid and `vybrid-ut` both outperformed Claude Code on Anthropic's **Claude Haiku 5.5** (38.8k and 71.7k vs. 122.9k tokens/pass) and outperformed Codex CLI on OpenAI's **GPT-5.6 Luna** (26.6k and 33.5k vs. 61.8k tokens/pass).
- **Verified lifecycle (`vybrid run --ut`):** Passed **48/48 (100.0%)** with **0 wrong accepts** across 43 completed `ACCEPT` decisions while using **100.7k tokens/pass** — still 29% fewer tokens per pass than Claude Code while running four Cargo gates and a fresh read-only verifier subprocess on every task.

These results cover eight small, dependency-free Rust crates evaluated with one trial per model and harness. The single-fixture margin between 48/48 and 47/48 is within single-trial variation; the consistent separation across all six model families lies in footprint, startup latency, initial prompt overhead, token efficiency, API spend, and automated verification.

---

## Harness Modes: Plain `vybrid run` vs. Verified `vybrid run --ut`

Both headless modes use the same Rust coding agent, pre-injected compact project file map (in Git/Cargo repos without a custom `index.md`), and read/edit batching guidance. They differ in who checks the candidate patch and decides when the task is complete:

- **Plain mode (`vybrid run`):** Single-agent coding loop and direct architectural peer to Claude Code and Codex CLI. Offers all 22 tools with `VYBRID_AUTO_REVIEW=off` by default. The model chooses which Cargo checks to run and exits `0` when it finishes (`1` on error, `2` on usage error).
- **Verified lifecycle (`vybrid run --ut`):** Wraps the implementer in an automated verify-and-repair loop. Captures the baseline Git tree, runs the implementer with 21 tools (`run_independent_review` is omitted because `--ut` owns verification), hashes the candidate tree, runs all four mechanical Cargo gates directly (`cargo fmt --check`, `cargo check`, `cargo clippy`, `cargo test`), and spawns a separate read-only `vybrid run --role verifier` subprocess with an empty context, gate outputs, Git diff, bounded file listing, and numbered changed files. `ACCEPT` (exit `0`) requires all four gates passing, verifier `PASS`, and score ≥ 90. Failures feed concrete errors/findings back to the implementer for up to `VYBRID_UT_MAX_REPAIRS` turns (default `2`). Final rejection exits `1`; `BLOCKED` exits `3`.

---

## Evaluation Setup and Controls

### Footprint and First-Request Wire Overhead

- **Install size:** Total on-disk bytes required to run each CLI (compiled binary for Vybrid and OpenCode, native binary plus package tree for Codex CLI and Claude Code, and installed Python venv for Aider).
- **Startup and RSS:** Medians across six repeated `--version` runs per CLI on Linux (kernel 4.19.0-gVisor).
- **First-request overhead:** Exact HTTP payload sent to a local mock server when starting on a clean Git checkout of `01-moved-value`, tokenized with `cl100k_base` over system prompt, JSON tool schemas, and harness wrapper text (excluding the `task.md` task prompt).

### Live 240-Run Multi-Model Rust Benchmark

- **Fixtures (8 dependency-free Rust crates):** `01-moved-value`, `02-overlapping-borrows`, `03-lifetime-relation`, `04-trait-bound`, `05-enum-exhaustiveness`, `06-async-send`, `07-error-conversion`, and `08-clippy-refactor`.
- **Isolation and accounting:** Every run received a fresh Git copy, an isolated `CARGO_TARGET_DIR`, the identical `task.md` prompt, and routed all LLM traffic through a single local accounting proxy to OpenRouter (`VYBRID_RUST_LSP_ENABLED=false` for Vybrid). After exit, an independent grader applied held-out hidden tests absent during execution.
- **Six models (one per family, 1 trial per fixture × harness):**
  1. `deepseek/deepseek-v4.1-flash-1214` (DeepSeek V4.1 Flash)
  2. `z-ai/glm-5.3-flash` (GLM 5.3 Flash)
  3. `qwen/qwen3-coder-next` (Qwen3 Coder Next)
  4. `moonshotai/kimi-k2.7-code` (Kimi K2.7 Code)
  5. `anthropic/claude-haiku-5.5` (Claude Haiku 5.5)
  6. `openai/gpt-5.6-luna` (GPT-5.6 Luna)
- **Comparator notes:**
  - **Aider\* (`pre-loaded src`):** Aider lacks an autonomous shell/file-discovery loop, so every Aider run was pre-loaded with all `src/*.rs` files and given `--auto-test --test-cmd "cargo test --all-targets"`. Its token counts are therefore not directly comparable to autonomous harnesses.
  - **OpenCode 1.17.12:** Timed out on 3 of 4 models during the `01-moved-value` smoke gate after sitting idle for 147.6–165.5 s with no model request in flight (the lone passing run took 165.0 s for 5 requests, and a follow-up `"lsp": false` run still timed out). OpenCode is included in footprint, startup, and Request #1 wire measurements and excluded from the live score table.
  - **Timeouts:** For the four open-weight models, `vybrid-plain`, Claude Code, Codex CLI, and Aider ran with a 180 s per-fixture timeout on `c5684d5` (plain mode has identical code between `c5684d5` and `769671e`); all 48 `vybrid-ut` runs and all Claude Haiku 5.5 and GPT-5.6 Luna runs executed on shipped commit `769671e` with a 240 s timeout.

---

## Results

### 1. Footprint, Startup Latency, and First-Request Wire Overhead

| Harness | Install Size (MB) | Median Startup (ms) | Median Peak RSS (MB) | Req #1 Tools | Req #1 Overhead (tokens) | Req #1 Payload (bytes) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Vybrid 1.1.4 (`plain`)** | **9.57** | **12.0** | **27.1** | 22 | **1,993** | 10,379 |
| **Vybrid 1.1.4 (`--ut`)** | **9.57** | **12.0** | **27.1** | 21 | **2,240** | 11,528 |
| Codex CLI 0.179.0 (native) | 412.88 | 30.1 | 36.2 | 8 | 7,461 | 37,949 |
| Codex CLI 0.179.0 (npm wrapper) | 412.88 | 75.7 | 121.1 | 8 | 7,461 | 37,949 |
| Claude Code 2.1.356 (default) | 311.48 | 36.0 | 62.3 | 12 | 19,225 | 88,814 |
| OpenCode 1.17.12 | 159.81 | 556.0 | 345.8 | 10 | 6,716 | 31,241 |
| Aider 0.86.2 (venv, no tools) | 543.77 | 854.0 | 100.7 | 0 | 1,719 | 7,698 |

![Vybrid 1.1.4 footprint, startup latency, and Request #1 overhead](../assets/benchmarks/v114-footprint-and-overhead.png)

Even with 22 tool definitions, a pre-injected compact project file list, and batching instructions included on Request #1, plain Vybrid sends 1,993 baseline tokens (10.4 KB), compared with 6,716 tokens for OpenCode, 7,461 for Codex CLI, and 19,225 for Claude Code. Because multi-turn agent loops resend the system prompt and tool schemas on every request, this 3.4x to 9.6x reduction in prefix size compounds directly across the full task.

### 2. Pooled Live Results Across All Six Model Families (`n = 48` per Harness)

| Harness | Hidden Pass (`48`) | Pass Rate | Timeouts | Mean Requests | Tokens / Verified Pass | Total Spend (48 runs) | Median Wall (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Vybrid (`plain`)** | **48/48** | **100.0%** | **0** | **7.7** | **52.5k** | **$0.314** | 25.5 |
| **Vybrid (`--ut`)** | **48/48** | **100.0%** | 2\* | 13.8 | **100.7k** | $0.711 | 49.8 |
| Claude Code | 47/48 | 97.9% | 0 | 8.7 | 142.6k | $0.612 | **24.5** |
| Codex CLI | **48/48** | **100.0%** | 0 | 12.9 | 181.6k | $0.910 | 36.2 |
| Aider\* (pre-loaded src) | 38/48 | 79.2% | 5 | 2.5 | 12.4k | $0.253 | 26.6 |

*\*In `vybrid-ut`, all 43 completed `ACCEPT` decisions passed hidden tests (0 wrong accepts). Two runs (1 Qwen3 Coder Next, 1 Kimi K2.7 Code) hit the 240 s timeout during verification after the patch already passed hidden tests, and 2 DeepSeek V4.1 Flash runs returned `BLOCKED` on verifier formatting while passing hidden tests.*

![Pooled 6-model x 8-fixture Rust benchmark](../assets/benchmarks/v114-pooled-6models.png)

### 3. Per-Model Breakdown (`n = 8` Rust Fixtures per Harness)

| Model | Vybrid (`plain`) | Vybrid (`--ut`) | Claude Code | Codex CLI | Aider\* (pre-loaded) |
| --- | --- | --- | --- | --- | --- |
| **DeepSeek V4.1 Flash** | **8/8** · 62.3k · $0.018 · 14.4 s | **8/8** · 110.3k · $0.032 · 46.2 s | **8/8** · 73.1k · $0.015 · 10.8 s | **8/8** · 166.0k · $0.024 · 34.0 s | 7/8 · 11.4k · $0.009 · 23.4 s |
| **GLM 5.3 Flash** | **8/8** · 78.9k · $0.058 · 45.4 s | **8/8** · 118.9k · $0.106 · 75.7 s | **8/8** · 121.9k · $0.045 · 22.9 s | **8/8** · 177.2k · $0.050 · 47.0 s | 7/8 · 19.8k · $0.059 · 40.3 s |
| **Qwen3 Coder Next** | **8/8** · 81.9k · $0.064 · 32.9 s | **8/8** · 203.6k · $0.158 · 76.6 s | 7/8 · 227.5k · $0.137 · 35.5 s | **8/8** · 351.2k · $0.235 · 93.3 s | 5/8 · 9.5k · $0.015 · 35.3 s |
| **Kimi K2.7 Code** | **8/8** · **26.8k** · $0.108 · 25.8 s | **8/8** · **66.2k** · $0.292 · 97.2 s | **8/8** · 119.5k · $0.283 · 40.0 s | **8/8** · 208.1k · $0.441 · 93.4 s | 6/8 · 9.1k · $0.125 · 101.4 s |
| **Claude Haiku 5.5** | **8/8** · **38.8k** · $0.041 · **13.0 s** | **8/8** · **71.7k** · $0.079 · 30.4 s | **8/8** · 122.9k · $0.037 · 15.5 s | **8/8** · 125.5k · $0.114 · 21.6 s | 6/8 · 16.7k · $0.023 · 21.3 s |
| **GPT-5.6 Luna** | **8/8** · **26.6k** · **$0.026** · **16.4 s** | **8/8** · **33.5k** · **$0.044** · 26.4 s | **8/8** · 201.3k · $0.095 · 24.8 s | **8/8** · 61.8k · $0.046 · 18.6 s | 7/8 · 7.2k · $0.023 · 20.8 s |

![Per-model pass rate and token efficiency across six model families](../assets/benchmarks/v114-by-model-6models.png)

- **Anthropic Claude Haiku 5.5 (Claude Code home field):** Plain Vybrid passed 8/8 in **38.8k tokens/pass and 13.0 s**, versus **122.9k tokens/pass (3.2x more tokens) and 15.5 s** for Claude Code. `vybrid-ut` returned 8/8 `ACCEPT` in 71.7k tokens/pass (42% fewer tokens than Claude Code). Claude Code's total spend was slightly lower ($0.037 vs. $0.041 for plain Vybrid) solely because Claude Code sent Anthropic `cache_control` breakpoints and received 85.4% cached prompt reads (839.8k of 983.2k tokens), while OpenAI-chat clients (Vybrid, Codex, Aider) received 0% cache reads on Anthropic via OpenRouter.
- **OpenAI GPT-5.6 Luna (Codex CLI home field):** Plain Vybrid passed 8/8 in **26.6k tokens/pass ($0.026, 16.4 s)** versus **61.8k tokens/pass ($0.046, 18.6 s)** for Codex CLI and **201.3k tokens/pass ($0.095, 24.8 s, 24 HTTP errors)** for Claude Code. Even `vybrid-ut` returned 8/8 `ACCEPT` in **33.5k tokens/pass ($0.044)** — cheaper and 46% fewer tokens than Codex CLI on OpenAI's own model.

---

## Engineering Changes Driving Vybrid 1.1.4

1. **Pre-injected compact project map and headless read batching (`066714c`):** A deterministic, timestamp-free project file map (≤60 files, ≤2,000 chars, +143 first-request tokens) plus headless read/edit batching cut requests by 16–56% and tokens per pass by 7–76% across a 64-run paired A/B (`openai/gpt-4.1-mini` and `qwen/qwen3-coder-30b-a3b-instruct`). Across the four open-weight models in the 1.1.4 matrix, `read_project_index` dropped to **0.00 calls/run** and `read_multiple_files` rose to **1.00–1.43 calls/run**.
2. **Inlined candidate context and gate skipping for the UT verifier (`2919912`):** Passing exact succeeded Cargo gate commands, a bounded file listing, and numbered changed files inside the verifier prompt cut verifier requests by 54% (5.00 → 2.29) and eliminated redundant verifier `run_cargo` calls (2.86 → 0.00) on `openai/gpt-4.1-mini` (10.91 → 6.12 requests on completed `qwen/qwen3-coder` runs).
3. **Hiding `run_independent_review` in UT-managed turns (`769671e`):** Saved 72 tool-schema tokens per request and eliminated 0.29–1.00 wasted `run_independent_review` calls per `--ut` run (0.00 across all 32 re-tested runs).
4. **Bounded transient 5xx and transport retries (`ed30325`):** Retries `408`/`500`/`502`/`503`/`504`/`529` and stream resets up to three times with exponential backoff without mutating conversation history, preserving prompt caches. Verified via live proxy `502` fault injection (`01-moved-value` recovered cleanly instead of aborting on request 2).

---

## When `--ut` and `VYBRID_VERIFIER_MODEL` Pay Off

Because all six modern models passed 8/8 in plain mode on these small crates, two controlled experiments show where `--ut` provides direct correctness value:

- **Rescuing weaker single-pass runs:** On earlier `qwen/qwen3-coder` runs over the same eight fixtures, plain Vybrid passed 6/8 while `vybrid-ut` recovered failing patches via its gate and repair loop to pass 8/8.
- **Breaking same-model blind spots:** On a compiled-binary probe across 7 saved failing `04-trait-bound` patches (violating a subtle trait-bound scoping requirement) and 3 passing patches, same-model `qwen/qwen3-coder` missed 7/7 bad patches (3/3 good passed), whereas setting `VYBRID_VERIFIER_MODEL=openai/gpt-4.1-mini` ($0.40/M input) caught **4/7 bad patches** with **3/3 good passed** and **0.00** verifier `run_cargo` calls.

---

## Limitations and Next Opportunities

- **Suite scope:** Covers eight small, dependency-free Rust crates at one trial per model and harness. Multi-crate workspaces, large dependency graphs, long-horizon refactors, and Rust LSP workflows are not measured here.
- **Anthropic prompt-cache headers:** Adding optional Anthropic `cache_control` breakpoints on OpenRouter Claude routes would close the caching gap observed on Claude Haiku 5.5 (currently 0% cache reads vs. Claude Code's 85.4%).
- **Verification timeouts:** Give `--ut` runs 240–300 s timeouts or configure a fast `VYBRID_VERIFIER_MODEL` so late repair-and-verify cycles do not get cut off.
- **Back to the README:** [Vybrid 1.1.4 README](../README.md) · [1.1.3 README Archive](archive/README-1.1.3.md)
