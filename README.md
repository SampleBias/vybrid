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
cargo install --locked --path . --root "$HOME/.local"
export PATH="$HOME/.local/bin:$PATH"
vybrid
```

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
| `/menu` | Configure providers, models, and Rust LSP |
| `/add <path>` | Add a file to the conversation |
| `/ut <task>` | Run a task with checks and independent review |
| `/new` | Start a fresh conversation |
| `/help` | Show all commands |
| `exit` | Quit |

For a task without interactive prompts: `vybrid run "Fix the failing build"`.

## Update

From the cloned `vybrid/vybrid-rust` directory:

```bash
git pull --ff-only
cargo install --locked --force --path . --root "$HOME/.local"
```

[Advanced settings](vybrid-rust/.env.example) · [MIT License](LICENSE)
