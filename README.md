# Vybrid

Agentic Coding Harness from the Trenches built in Rust.

<p align="center">
  <img src="assets/vybrid-tui.png" alt="Vybrid in Agent Mode with Rust LSP connected and a prompt to fix a failing test" width="920" />
</p>

Edit code, run commands, and fix Rust diagnostics from your terminal.

## Install

Requires Linux, Git, [Rust/Cargo](https://rustup.rs/), a C compiler, pkg-config, and OpenSSL headers. On Debian/Ubuntu: `sudo apt install build-essential pkg-config libssl-dev`.

```bash
git clone https://github.com/SampleBias/vybrid.git
cd vybrid/vybrid-rust
./install
# If the installer added PATH to your shell startup config, open a new terminal.
vybrid
```

`./install.sh` runs the same installer. Both install the release binary to `~/.local/bin` so `vybrid` works from any directory.

## Setup

Open `/menu` to choose your provider and enter its settings:

- **Groq** (default): add a [Groq API key](https://console.groq.com/keys).
- **OpenRouter**: add an [OpenRouter API key](https://openrouter.ai/keys) and select a model.
- **LM Studio**: start its local server with a model loaded, then enter the server settings.

Settings are saved automatically. Optional Rust LSP support is available through `/menu` with `rust-analyzer` installed.

## Use

Start Vybrid in the project you want to work on, then describe your task:

```bash
cd /path/to/your/project
vybrid
```

Press **Enter** to send. **Shift+Enter** adds a line and expands the prompt as you type. If your terminal sends both keys identically, use **Ctrl+J** in regular chat or **Alt+Enter** in either chat. Multiline pastes stay together as one editable message.

Vybrid formats headings, bold text, lists, and inline code in the terminal. Fenced code blocks keep their original contents.

| Command | Action |
| --- | --- |
| `/gitinit` | Initialize Git in the current directory |
| `/menu` | Configure providers, models, and Rust LSP |
| `/reasoning` | Expand or collapse the latest reasoning panel in chat (**Ctrl+O**) |
| `/add <path>` | Add a file to the conversation |
| `/ut <task>` | Run a task with checks and independent review |
| `/review [requirements]` | Run the gates and launch a fresh verifier subagent on uncommitted changes |
| `/mesh [task]` | Make this window Primary and open five Vybrid workers (experimental) |
| `/dash` | Inspect and control the active mesh in Primary |
| `/control` | Attach a second Vybrid terminal to the active task in this Git worktree |
| `/chat <message>` | Chat with Primary, including between tasks |
| `/mesh cancel` | End the current task and keep the five workers available |
| `/mesh stop` | Close the workers and return to the ordinary prompt |
| `/new` | Start a fresh conversation |
| `/help` | Show all commands |
| `exit` | Quit |

For a task without interactive prompts, use `vybrid run` (plain) or `vybrid run --ut` (verified lifecycle).

### Headless runs: plain vs `--ut`

Both modes run the same Rust coding agent with a pre-injected compact project file map (in Git or Cargo repositories without a custom `index.md`) and read/edit batching. They differ in who verifies the change and decides when the task is complete:

```bash
# Fast single-agent run (model decides checks and when to stop)
vybrid run "Fix the failing build"

# Verified lifecycle (4 Cargo gates + fresh read-only verifier + repair loop)
vybrid run --ut "Fix the failing build"

# Verified lifecycle with a second model for the independent verifier
VYBRID_VERIFIER_MODEL=openai/gpt-4.1-mini vybrid run --ut "Fix the failing build"
```

| | `vybrid run` (plain) | `vybrid run --ut` (and `/ut <task>` in chat) |
| --- | --- | --- |
| **Workflow** | Single implementer turn; stops when the model finishes calling tools | Baseline Git snapshot → implementer → 4 Cargo gates → fresh read-only verifier subprocess → repair loop → acceptance decision |
| **Tools offered** | All 22 tools (`VYBRID_AUTO_REVIEW` defaults to `off` in headless mode) | 21 tools (`run_independent_review` is omitted because `--ut` owns verification) |
| **Mechanical gates** | Model chooses which `run_cargo` checks to run | Harness runs `cargo fmt --check`, `cargo check`, `cargo clippy`, and `cargo test` directly on the candidate tree |
| **Independent review** | Only if the model or user invokes `run_independent_review` / `/review` | Always spawns a separate `vybrid run --role verifier` process with a blank context, read-only tools, gate results, diff, and changed files |
| **Repair loop** | None beyond the single turn | On gate failure or verifier `FAIL`, feeds errors/findings back to the implementer for up to `VYBRID_UT_MAX_REPAIRS` turns (default `2`) |
| **Exit codes** | `0` completed, `1` error, `2` usage/config error | `0` `ACCEPT` (all 4 gates pass, verifier `PASS`, score ≥ 90), `1` `REJECT`/error, `2` usage/config error, `3` `BLOCKED` |
| **Best used for** | Lowest token spend, fastest turnaround, peer comparisons with other single-agent CLIs | Unattended/CI runs, harder constraints, or weaker models where automatic verify-and-repair matters more than raw speed |

**Tips for getting the best performance:**
- **Use plain mode when speed and token efficiency are the priority.** Plain mode avoids running all four Cargo gates and a second agent process after edits.
- **Use `--ut` with `VYBRID_VERIFIER_MODEL` set to a second model family when correctness confidence is the priority.** Without `VYBRID_VERIFIER_MODEL`, the verifier reuses the implementer's model, which can share the same blind spots on subtle requirement constraints.
- **Budget time and repairs for `--ut`.** Because `--ut` runs four Cargo gates plus a verifier process and up to two repair passes, tune `VYBRID_UT_MAX_REPAIRS` (default `2`) and `VYBRID_VERIFIER_TIMEOUT_SECS` (default `900`) to fit your job timeout.
- **Pass `--report <path>` in either mode** to write a structured JSON run report containing token usage, tool calls, gate results, and verifier findings.

When the provider sends a reasoning summary, it appears collapsed above `You>`. Press **Ctrl+O** while typing to toggle it without losing your draft. Use **PgUp** and **PgDn** for longer summaries. If the provider sends only the existing Thinking text, the panel is labeled **Thinking**. Toggling is local and leaves `/thinking` settings unchanged.

For ordinary chat, Groq and OpenRouter each have four optional routing tiers in `/menu`. With routing enabled, matching tiers use their shared model directly. The menu shows **Direct** and the configured fallback. Different tiers use a Jev decision on OpenRouter. Turning routing off uses the provider’s base model.

In ordinary chat on Unix, you can start with `Read src/lib.rs and src/fees.rs. How is the fee calculated?` or `Change BASE in src/fees.rs from 12 to 14.` Vybrid can read the named files locally and include their current contents in the first model request. This saves a separate request to decide which files to read. The shortcut covers up to four Git-tracked Rust source files or Cargo manifests with at most 6 KiB of content in total. Ranges, untracked files, links and larger reads use regular tools. Set `VYBRID_PRELOAD_READS=off` to leave all file reads to the model.

When the model requests a missing project index in a Git or Cargo project, ordinary chat can return a live map without writing `index.md`. Use `/index refresh` to save an index. The [efficiency guide](vybrid-rust/evals/efficiency.md#ordinary-interactive-chat) explains how to measure requests per ordinary chat turn separately from mesh and automated runs.

Vybrid keeps tool definitions stable across turns. Detailed Rust guides are available through `explain_rust_diagnostic` on demand. Its reference topics are `cargo`, `compile`, `diagnostics` and `review`.

If a response hits its output limit, Vybrid discards unfinished tool calls and keeps completed work. Direct routing can switch once to a distinct, available fallback. With different tiers, Jev can reassess the task once. If routing is off, unavailable, or the replacement also hits the limit, you can choose another model for this turn or stop. For LM Studio, enter the ID of another loaded model. Your saved settings stay unchanged. Headless runs never prompt and get at most one recovery attempt per turn.

### Work with a mesh

> **Mesh is experimental.** Review the changes your workers make before committing them.

<p align="center">
  <img src="assets/vybrid-mesh.png" alt="Vybrid Mesh dashboard while Primary plans the first wave, with five workers waiting and the mesh assembling" width="720" />
</p>

Vybrid 1.1.3 introduces mesh sessions. Start Vybrid inside a trusted Git checkout with a Cargo workspace. For a new project, enter `/gitinit` first. Use a Linux desktop with Rust Analyzer and a terminal that opens separate windows. Vybrid uses Foot on Wayland when installed at `/usr/bin/foot`, otherwise it tries `xdg-terminal-exec`. A custom launcher can be set with `VYBRID_MESH_TERMINAL`. Supply an absolute executable path that launches the given argument vector in a new window, preserving its working directory and environment.

```text
/mesh Add a --json option and cover it with tests.
/dash
```

Primary stays in your terminal. Each of the five windows starts in the same directory with its own conversation. All five participate in UT mode and share one Rust Analyzer. Primary assigns work, enforces file ownership and coordinates one set of checks and a fresh review of the combined change. The tools use paths relative to the Cargo workspace. Run this only in projects you trust, since Cargo and Rust Analyzer can execute project code.

Use **↑/↓** and **Enter** to inspect a worker. Press **g** to guide it, **p** to pause or resume, **r** to retry, **a** to reassign blocked work, or **l** to reconnect Rust Analyzer. **c** cancels the task and **s** stops the mesh. **q** or **Esc** returns to the prompt while work continues.

- Repeating `/mesh` shows status. Plain text starts the next task when idle and chats with Primary during a task. Use `/chat <message>` between tasks. Primary answers from live worker status, assignments and handoffs while the prompt stays available. Use `/mesh guide <id|all> <message>` to steer workers and `/mesh retry [id]` to retry missing or blocked workers. `/dashboard` is also supported.
- Choose Groq, OpenRouter or LM Studio in `/menu`. Each task keeps that exact model through planning, repairs and verification. Menu changes apply to the next task. Request concurrency defaults to five for cloud providers and one for LM Studio. Set `VYBRID_MESH_CONCURRENCY` to a value from 1 to 5 to tune it. Multiple agents can use more tokens.
- A new repository without commits uses its untracked files as the initial task baseline. Primary protects staged files and existing edits in committed repositories. Review the file before granting access with `/mesh allow <relative-path>` and retrying the blocked assignment. Cancel and stop leave applied edits in place. Review the diff and the task report under `~/.vybrid/evidence/mesh-*/`. Mesh never stages, commits or pushes changes.

### How a mesh keeps moving

Primary runs `cargo check --workspace --all-targets` before planning. If the build fails, it routes the diagnostic to one scoped writer. A small working scaffold can expose the next compiler error. Primary allows up to two baseline repair steps and stops early if the worker makes no change or the same diagnostic persists. It uses a private Git snapshot when Cargo needs to generate or update the lockfile.

Once the workspace compiles, Primary plans five assignments around the smallest working end-to-end change. At least three can start together. Dependency chains have at most two edges, and one assignment cannot hold up three others. Primary checks compilation and formatting on changed trees before releasing dependent work. A failed handoff uses the repair budget and leaves completed contributions in place.

Writers can extend a file they just created or edited. Primary checks the saved contents and detects intervening edits. Another worker taking over a file needs an explicit dependency and a fresh read. Primary records tree IDs, check results and bounded diagnostics in `mesh.json`. Repeating the same goal after an interruption can reuse short handoff notes when the project and tree still match. Primary checks the build again and requires fresh permission for protected edits.

With multiple model slots, one waiting worker can run a read-only review during the initial build. It previews unit tests offline in a private snapshot. Workers can also call `run_targeted_test` with a filter or integration target. Test previews have a 45-second Cargo budget and require a single Git repository without nested checkouts. Primary runs all four final gates and starts a fresh verifier on the integrated changes. If verification is unavailable, Primary records an advisory self-review and keeps acceptance blocked.

An operational blocker gets a smaller attempt, then an available replacement or an ordered split by file when possible. A worker that needs a human decision reports `BLOCKED INPUT`. Existing edit permissions still require approval. Workers retain a short text excerpt of each truncated draft. Three truncations or the configured round limit stop that attempt. Only a smaller file scope can continue automatically after those limits. Missing integration evidence and rejected candidates use the same repair budget (`VYBRID_UT_MAX_REPAIRS`, default 2). Review the remaining blocker when the budget runs out.

Guidance, retry and confirmed reassignment resume a paused task. Retry a blocked worker after giving guidance. Retrying a paused worker with a live assignment resumes it in place. Watch for a warning after one minute of drained pause or two minutes without progress. A drained pause or an idle wait for workers or intervention ends as **Stalled** after ten minutes. Review the saved changes and start a new task with `/mesh <goal>`.

### Keep Primary in the dashboard

Start a task with `/mesh <goal>` and open `/dash`. In a second terminal, run `vybrid` anywhere in the same Git worktree under the same Linux account. Enter `/control` to see the goal, live worker state and report path. One control terminal can attach at a time.

```text
/control
/status
/logs primary
/logs 2
What is blocking worker 2 and which assignments depend on it?
/mesh guide 2 Read the current file again and split the change into small edits.
/mesh retry 2
/detach
```

Questions use a separate conversation with the task’s model and include recent events. Status, logs and controls stay available while it answers. Use `/logs` for all sources. Primary keeps the last 256 timestamped events in the task’s `mesh.json` under `~/.vybrid/evidence/`. These include phases, worker assignments, tool results, blocked handoffs and recovery actions. A malformed handoff gets one tool-free correction attempt. If it still lacks evidence, the assignment stays blocked.

Use `/mesh pause`, `/mesh resume` or `/mesh lsp` to manage the running task. Review and confirm `/mesh allow <path>` or `/mesh reassign <from> <to>` in the control terminal. Only explicit commands steer the workers. Leave edits to Primary while the mesh is running. Detaching leaves the task running. Use Primary to cancel or stop. Each new task needs a fresh attachment.

## Update

From the cloned `vybrid/vybrid-rust` directory:

```bash
git pull --ff-only
./install
```

[Advanced settings](vybrid-rust/.env.example) · [MIT License](LICENSE)
