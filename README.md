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

## Update

From the cloned `vybrid/vybrid-rust` directory:

```bash
git pull --ff-only
./install
```

[Advanced settings](vybrid-rust/.env.example) · [MIT License](LICENSE)
