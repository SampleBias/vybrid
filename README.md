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

| Command | Action |
| --- | --- |
| `/gitinit` | Initialize Git in the current directory |
| `/menu` | Configure providers, models, and Rust LSP |
| `/add <path>` | Add a file to the conversation |
| `/ut <task>` | Run a task with checks and independent review |
| `/mesh [task]` | Make this window Primary and open five Vybrid workers |
| `/dash` | Inspect and control the active mesh in Primary |
| `/control` | Attach a second Vybrid terminal to the active task in this Git worktree |
| `/chat <message>` | Chat with Primary, including between tasks |
| `/mesh cancel` | End the current task and keep the five workers available |
| `/mesh stop` | Close the workers and return to the ordinary prompt |
| `/new` | Start a fresh conversation |
| `/help` | Show all commands |
| `exit` | Quit |

For a task without interactive prompts: `vybrid run "Fix the failing build"`.

### Work with a mesh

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

Primary checks the plan before any worker writes. At least three assignments must be runnable immediately. A dependency chain can have at most two edges, and one assignment cannot hold up three others. File handoffs still require an explicit dependency and a fresh read.

A waiting or available worker can take one read-only review per cycle. The first reviewer runs a shared offline unit test preview in a private copy of the current Git snapshot. Other reviewers look for different risks and can call `run_targeted_test` with a test filter or integration target. Test previews have a 45-second Cargo budget and require a single Git repository without nested checkouts. Their results appear in the log and may predate later edits. Primary runs the full gates and starts a fresh verifier on the integrated changes. If verification is unavailable, Primary records an advisory self-review and keeps acceptance blocked.

An operational blocker gets a smaller attempt, then an available replacement or an ordered split by file when possible. A worker that needs a human decision reports `BLOCKED INPUT`. Existing edit permissions still require approval. Truncated drafts stay in the worker conversation as text. Three truncations or the configured round limit stop that attempt. Only a smaller file scope can continue automatically after those limits. Missing integration evidence and rejected candidates use the same repair budget (`VYBRID_UT_MAX_REPAIRS`, default 2). Review the remaining blocker when the budget runs out.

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
