# Vybrid

Agentic Coding Harness from the Trenches built in Rust.

<p align="center">
  <img src="assets/vybrid-1.1.4-tui.png" alt="Vybrid 1.1.4 launch banner in Agent Mode" width="920" />
</p>

Vybrid is a native Rust command-line coding harness for editing repositories, running Cargo checks, and iterating with cloud or local LLMs directly from your terminal. It supports fast single-agent coding, an automated `--ut` lifecycle that runs four Cargo gates plus a fresh read-only verifier subprocess with repair loops, and an experimental 5-worker Mesh mode for parallel Rust development. Everything ships in a single 9.57 MB binary with minimal prompt overhead and no JavaScript or Python runtime.

## How Does Vybrid Stack Up Against the Competition?

Across 240 live Rust runs spanning **6 model families × 8 broken crates** graded with held-out hidden tests (DeepSeek V4.1 Flash, GLM 5.3 Flash, Qwen3 Coder Next, Kimi K2.7 Code, Anthropic Claude Haiku 5.5, and OpenAI GPT-5.6 Luna):

- **Smallest footprint & leanest context:** **9.57 MB** binary, **12.0 ms** startup, **27.1 MB** peak RSS, and **1,993** Request #1 tokens for 22 tools — 3.4×–9.6× less initial prompt overhead than OpenCode, Codex CLI, and Claude Code.
- **100% pass rate at a fraction of the tokens:** Plain `vybrid run` passed **48/48 (100%)** using **2.7× fewer tokens per pass than Claude Code** (52.5k vs. 142.6k) and **3.5× fewer than Codex CLI** (181.6k), while cutting total API spend by 49%–65%.
- **Wins on every model family — including home fields:** Plain Vybrid beat Claude Code on Anthropic's **Claude Haiku 5.5** (38.8k vs. 122.9k tokens/pass) and beat Codex CLI on OpenAI's **GPT-5.6 Luna** (26.6k vs. 61.8k), while verified `vybrid run --ut` also passed **48/48** with **0 wrong accepts** in 100.7k tokens/pass.

## Benchmarks (v1.1.4)

### Live 6-Model Comparison (`n = 48` runs per harness)

| Harness | Hidden Pass (`48`) | Mean Reqs | Tokens / Pass | Total Spend (48 runs) | Median Wall |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Vybrid (`plain`)** | **48/48 (100.0%)** | **7.7** | **52.5k** | **$0.314** | 25.5 s |
| **Vybrid (`--ut`)** | **48/48 (100.0%)** | 13.8 | **100.7k** | $0.711 | 49.8 s |
| Claude Code 2.1.356 | 47/48 (97.9%) | 8.7 | 142.6k | $0.612 | **24.5 s** |
| Codex CLI 0.179.0 | 48/48 (100.0%) | 12.9 | 181.6k | $0.910 | 36.2 s |
| Aider\* 0.86.2 (pre-loaded `src/`) | 38/48 (79.2%) | 2.5 | 12.4k | $0.253 | 26.6 s |

<p align="center">
  <img src="assets/benchmarks/v114-pooled-6models.png" alt="Pooled 6-model x 8-fixture Rust benchmark comparing Vybrid 1.1.4 against Claude Code, Codex CLI, and Aider" width="920" />
</p>

### Footprint, Startup, and First-Request Overhead

| Harness | Install Size | Startup (`--version`) | Peak RSS | Req #1 Overhead (`cl100k_base`) |
| --- | ---: | ---: | ---: | ---: |
| **Vybrid 1.1.4 (`plain` / `--ut`)** | **9.57 MB** | **12.0 ms** | **27.1 MB** | **1,993** (22 tools) / **2,240** (21 tools) |
| Codex CLI 0.179.0 (native) | 412.88 MB | 30.1 ms | 36.2 MB | 7,461 (8 tools) |
| Claude Code 2.1.356 (default) | 311.48 MB | 36.0 ms | 62.3 MB | 19,225 (12 tools) |
| OpenCode 1.17.12 | 159.81 MB | 556.0 ms | 345.8 MB | 6,716 (10 tools) |
| Aider 0.86.2 (Python venv) | 543.77 MB | 854.0 ms | 100.7 MB | 1,719 (no tools) |

<p align="center">
  <img src="assets/benchmarks/v114-footprint-and-overhead.png" alt="Install footprint, CLI startup latency, and Request #1 overhead for Vybrid 1.1.4 vs Codex CLI, Claude Code, OpenCode, and Aider" width="920" />
</p>

> **Full breakdown:** See the **[1.1.4 Benchmark Analysis](docs/benchmarks-1.1.4.md)** for the per-model 6-family chart and table (including Claude Haiku 5.5 and GPT-5.6 Luna), methodology, OpenCode and Aider\* comparator notes, and second-model `--ut` verifier results.

---

## Install & Setup

Requires Linux, Git, [Rust/Cargo](https://rustup.rs/), a C compiler, `pkg-config`, and OpenSSL headers (`sudo apt install build-essential pkg-config libssl-dev` on Debian/Ubuntu).

```bash
git clone https://github.com/SampleBias/vybrid.git
cd vybrid/vybrid-rust
./install
vybrid
```

`./install` installs the release binary to `~/.local/bin/vybrid`. Run `/menu` inside Vybrid to pick a provider (**Groq**, **OpenRouter**, or **LM Studio**), optional routing tiers, and **Rust LSP** (`rust-analyzer`).

## Interactive Mode

Start `vybrid` inside your project directory and type your task (**Enter** sends, **Shift+Enter** / **Ctrl+J** adds a newline, **Ctrl+O** toggles reasoning panels):

| Command | Action |
| --- | --- |
| `/menu` | Configure providers, models, routing tiers, and Rust LSP |
| `/ut <task>` | Run through 4 Cargo gates + fresh independent verifier + repair loop |
| `/review [requirements]` | Run gates and launch a fresh verifier subagent on uncommitted changes |
| `/add <path>` | Attach a file to the conversation |
| `/reasoning` | Toggle the latest reasoning summary (**Ctrl+O**) |
| `/mesh [task]` | Start or inspect a 5-worker Mesh session (see below) |
| `/dash` / `/control` | Open the Mesh dashboard or attach a second control terminal |
| `/chat <message>` | Talk to Primary between Mesh tasks |
| `/mesh cancel` · `/mesh stop` | Cancel the current Mesh task · close workers and exit Mesh |
| `/gitinit` · `/new` · `/help` · `exit` | Init Git · reset chat · list commands · quit |

## Headless Runs: Plain vs. `--ut`

Both headless modes inject a compact project file map (in Git/Cargo repos without a custom `index.md`) and batch independent reads/edits. They differ in who verifies the change:

```bash
# Fast single-agent run (model decides checks and when to stop)
vybrid run "Fix the failing build"

# Verified lifecycle (4 Cargo gates + fresh read-only verifier + repair loop)
vybrid run --ut "Fix the failing build"

# Verified lifecycle with a second model family for the independent verifier
VYBRID_VERIFIER_MODEL=openai/gpt-4.1-mini vybrid run --ut "Fix the failing build"
```

| | `vybrid run` (plain) | `vybrid run --ut` (and `/ut` in chat) |
| --- | --- | --- |
| **Workflow** | Single implementer turn; stops when the model finishes | Snapshot → implementer → 4 Cargo gates → fresh verifier subprocess → repair loop → decision |
| **Tools offered** | All 22 tools (`VYBRID_AUTO_REVIEW=off` by default) | 21 tools (`run_independent_review` omitted because `--ut` owns verification) |
| **Mechanical gates** | Model decides which `run_cargo` checks to run | Runs `cargo fmt --check`, `cargo check`, `cargo clippy`, and `cargo test` in code |
| **Independent review** | Only if explicitly invoked | Fresh `vybrid run --role verifier` subprocess (blank context, read-only tools, diff + changed files) |
| **Repair loop** | None beyond the turn | Feeds gate errors and findings back for up to `VYBRID_UT_MAX_REPAIRS` turns (default `2`) |
| **Exit codes** | `0` completed · `1` error · `2` usage | `0` `ACCEPT` (all 4 gates + `PASS` + score ≥ 90) · `1` `REJECT`/error · `2` usage · `3` `BLOCKED` |
| **Best for** | Fastest turnaround, lowest token cost, peer CLI comparisons | Unattended CI, strict contracts, or weaker models needing verify-and-repair |

Pass `--report <path>` for a JSON run report. Set `VYBRID_VERIFIER_MODEL` to a distinct model family to avoid same-model blind spots, and tune `VYBRID_UT_MAX_REPAIRS` (default `2`) or `VYBRID_VERIFIER_TIMEOUT_SECS` (default `900`) as needed.

## Mesh Mode (Experimental)

> **Experimental.** Review worker changes before committing. Mesh never stages, commits, or pushes.

<p align="center">
  <img src="assets/vybrid-mesh.png" alt="Vybrid Mesh dashboard while Primary plans the first wave, with five workers waiting and the mesh assembling" width="760" />
</p>

Mesh runs five coordinated UT-mode workers in separate terminal windows sharing one `rust-analyzer`, orchestrated by **Primary** in your main terminal. Primary verifies the baseline build, plans parallel file-scoped assignments, enforces file ownership and existing-edit protection, and runs all four final Cargo gates plus a fresh independent review over the combined change.

**Requirements:** A trusted Git + Cargo workspace on a Linux desktop with `rust-analyzer` and a multi-window terminal (auto-uses `/usr/bin/foot` on Wayland or `xdg-terminal-exec`; override with `VYBRID_MESH_TERMINAL`). For a fresh repo, run `/gitinit` first.

```text
/mesh Add a --json option and cover it with tests.
/dash
```

- **Dashboard keys (`/dash`):** **↑/↓** + **Enter** inspect a worker · **g** guide · **p** pause/resume · **r** retry · **a** reassign · **l** reconnect Rust Analyzer · **c** cancel task · **s** stop mesh · **q**/**Esc** return to prompt.
- **Second control terminal:** Open another `vybrid` in the same Git worktree and run `/control` to inspect `/status` and `/logs [primary|1-5]`, ask questions about the active run, steer with `/mesh guide <id|all> <msg>`, `/mesh retry [id]`, `/mesh pause`/`resume`, `/mesh allow <path>`, or `/mesh reassign <from> <to>`, and `/detach` without stopping workers.
- **Config & evidence:** Each task keeps the model chosen in `/menu` across planning, repairs, and verification. Tune concurrency (`1`–`5`, default `5` cloud / `1` LM Studio) with `VYBRID_MESH_CONCURRENCY`. Event logs (`mesh.json`) and task reports are saved under `~/.vybrid/evidence/mesh-*/`.

See the [1.1.3 archive](docs/archive/README-1.1.3.md#how-a-mesh-keeps-moving) for extended handoff, baseline repair, and stall-recovery internals.

## Update

```bash
cd vybrid/vybrid-rust
git pull --ff-only
./install
```

---

[1.1.4 Benchmark Analysis](docs/benchmarks-1.1.4.md) · [1.1.3 README Archive](docs/archive/README-1.1.3.md) · [Advanced Settings](vybrid-rust/.env.example) · [Efficiency Guide](vybrid-rust/evals/efficiency.md) · [MIT License](LICENSE)
