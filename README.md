<p align="center">
  <img src="assets/vybrid-banner.png" alt="Vybrid — Agentic Coding Harness from the Trenches built in Rust" width="800" />
</p>

# Vybrid

Agentic Coding Harness from the Trenches built in Rust.

**Repository:** [github.com/SampleBias/vybrid](https://github.com/SampleBias/vybrid)

## Features

- **Multi-Provider LLM**: Groq (default), [OpenRouter](https://openrouter.ai/) (400+ cloud models), or local [LM Studio](https://lmstudio.ai/)
- **Jev model routing**: Optional routing for Groq and OpenRouter that asks [Jev](https://openrouter.ai/docs/guides/community/jev) what kind of task you sent, then chooses a preparation, coding, or quick response model from that provider. See [Jev model routing](#jev-model-routing)
- **Agent Mode**: Full AI Engineer with file operations, shell commands, and web search
- **Agent Skills**: Pi-compatible [Agent Skills](https://agentskills.io/specification) — on-demand `SKILL.md` workflows discovered from `~/.vybrid/skills/`, `.vybrid/skills/`, and shared `~/.agents/skills/` paths
- **Context Compaction**: `/compact` summarizes older conversation history via the LLM to free context; passive overflow compaction still applies automatically during long sessions
- **Three-Layer Memory**: Compact `MEMORY.md` index, on-demand topic files, and searchable raw transcripts with optional autoDream consolidation
- **Project Index**: `index.md` navigation via `/index` and `read_project_index` / `generate_project_index` tools
- **Project Docs**: Persistent `.vybrid/docs.md` context via `/docs` commands
- **Thinking Levels**: `/thinking` to show or set GPT-OSS reasoning effort (`low` / `medium` / `high`)
- **Rust-Aware Diagnostics**: Structured Cargo/rustc summaries for ownership, traits, enums, lifetimes, async, and clippy feedback
- **Optional Rust LSP**: Connect to `rust-analyzer` for live diagnostics, hover, definitions, references, symbols, completions, code actions, and formatting edits
- **Persistent Shell**: Interactive shell mode with state persistence and filesystem path autocomplete
- **Function Calling**: Tools for file operations, code search, Cargo, rustc explanations, Rust project snapshots, memory, and optional LSP queries

## Requirements

- Linux (Ubuntu 20.04+ recommended)
- Rust 1.70+ (for building from source)
- Optional: [`rust-analyzer`](https://rust-analyzer.github.io/) for Rust LSP integration
- One of:
  - **[Groq](https://console.groq.com/)** API key ([`openai/gpt-oss-120b`](https://console.groq.com/docs/model/openai/gpt-oss-120b)), or
  - **[OpenRouter](https://openrouter.ai/)** API key (access to hundreds of models via one OpenAI-compatible API), or
  - **[LM Studio](https://lmstudio.ai/)** with the [local server](https://lmstudio.ai/docs/developer/core/server) running and a model loaded (OpenAI-compatible API — see below)

## Installation

### From Source

```bash
git clone https://github.com/SampleBias/vybrid.git
cd vybrid/vybrid-rust

# Build release version
cargo build --release

# Binary will be at target/release/vybrid
```

### Install on PATH (recommended)

From `vybrid-rust/`, use the install script so the `vybrid` command stays in sync with your checkout (avoids an old `~/.local/bin/vybrid` from a previous build):

```bash
chmod +x install.sh   # once
./install.sh
```

This builds `--release` and copies to `~/.local/bin/vybrid`. Override the destination with `INSTALL_DEST=/path/to/vybrid ./install.sh` if needed.

Ensure `~/.local/bin` comes **before** any other directory that might contain another `vybrid`:

```bash
export PATH="$HOME/.local/bin:$PATH"
```

After `git pull`, run `./install.sh` again.

### Copy Binary (manual)

```bash
cp target/release/vybrid ~/.local/bin/
# Or system-wide:
# sudo cp target/release/vybrid /usr/local/bin/
```

## Configuration

Keys are loaded from **`~/.vybrid/.env`** first, then **`vybrid-rust/.env`** (project wins if both define the same variable). When you save via **`/menu`**, both files are updated so you only configure once and can run Vybrid from **any directory**. Use **`/menu`** or create the files manually:

```bash
# LLM backend: groq (default), openrouter, or lmstudio
# VYBRID_LLM_PROVIDER=groq

# --- Groq (cloud) ---
GROQ_API_KEY=your_api_key_here
# Optional: override model (default is openai/gpt-oss-120b)
# GROQ_MODEL=openai/gpt-oss-120b
# Optional: verified fallback when the primary model would wait or is unavailable
# GROQ_RATE_LIMIT_FALLBACK_MODEL=openai/gpt-oss-20b
# Optional: Jev chooses among Groq models. Requires OPENROUTER_API_KEY for decisions.
# VYBRID_GROQ_JEV_ROUTING=off
# VYBRID_GROQ_JEV_MODEL_PREP=openai/gpt-oss-120b
# VYBRID_GROQ_JEV_MODEL_CODE=openai/gpt-oss-20b
# VYBRID_GROQ_JEV_MODEL_CODE_HARD=openai/gpt-oss-120b
# VYBRID_GROQ_JEV_MODEL_QUICK=openai/gpt-oss-20b
# Optional: sampling temperature 0.0–2.0 (default 0.3; low improves tool-call reliability)
# VYBRID_TEMPERATURE=0.3
# Optional: GPT-OSS reasoning effort low|medium|high (unset = provider default, medium).
# `low` is noticeably faster/cheaper for tool-heavy agent loops.
# VYBRID_REASONING_EFFORT=low
# Optional: Groq service tier auto|on_demand|flex|performance (default auto)
# VYBRID_GROQ_SERVICE_TIER=auto

# --- OpenRouter (multi-provider cloud) — set VYBRID_LLM_PROVIDER=openrouter ---
# OPENROUTER_API_KEY=your_openrouter_api_key_here
# OPENROUTER_MODEL=openai/gpt-4o-mini
# Optional Jev routing (off by default). On OpenRouter turns, Jev picks a tier model.
# OPENROUTER_MODEL stays the fallback when Jev is unsure, times out, or the tier id is stale.
# VYBRID_JEV_ROUTING=off
# VYBRID_JEV_MODEL_PREP=~anthropic/claude-opus-latest
# VYBRID_JEV_MODEL_CODE=moonshotai/kimi-k2.7-code
# VYBRID_JEV_MODEL_CODE_HARD=openai/gpt-5.3-codex
# VYBRID_JEV_MODEL_QUICK=~google/gemini-flash-latest

# --- LM Studio (local) — set VYBRID_LLM_PROVIDER=lmstudio and fill these ---
# LM_STUDIO_BASE_URL=http://127.0.0.1:1234/v1
# LM_STUDIO_API_KEY=lm-studio
# LM_STUDIO_MODEL=your-loaded-model-id

# Optional: SerpAPI for Google Search
SERPAPI_KEY=your_serpapi_key_here

# Optional: lifecycle gates and verifier (/ut, vybrid run --ut)
# VYBRID_GATES=fmt,check,clippy,test
# VYBRID_VERIFIER_MODEL=
# VYBRID_UT_MAX_REPAIRS=2

# Optional: Rust LSP (rust-analyzer)
# VYBRID_RUST_LSP_ENABLED=false
# VYBRID_RUST_LSP_COMMAND=rust-analyzer
# VYBRID_RUST_LSP_ROOT=/path/to/workspace
```

### Active provider (`VYBRID_LLM_PROVIDER`) and coexisting credentials

- **`VYBRID_LLM_PROVIDER`** is `groq` (default), `openrouter`, or `lmstudio`. It selects **which backend handles chat**; only one runs at a time.
- You can keep **Groq**, **OpenRouter**, and **LM Studio** settings in the same `~/.vybrid/.env` and `vybrid-rust/.env`. They do not overwrite each other. Switching the active provider (via **`/menu`** or editing **`VYBRID_LLM_PROVIDER`**) only changes **which** profile is used, not the stored keys for the other backends.

If you run a compiled binary from a different path, set **`VYBRID_ROOT`** to the `vybrid-rust` directory so Vybrid can find `.env`.

Create a Groq key in the [Groq Console](https://console.groq.com/keys). For OpenRouter, get a key at [openrouter.ai/keys](https://openrouter.ai/keys) and pick a model via **`/menu`** (see [OpenRouter (cloud, multi-provider)](#openrouter-cloud-multi-provider)). For LM Studio, use **`/menu`** → **LM Studio** or set the variables above; see [LM Studio (local, offline)](#lm-studio-local-offline).

### Groq (cloud)

Run **`/menu` → Groq → Select model** to browse recommended coding models, search by model ID/name, or browse by model author. The picker fetches the authenticated Groq catalog from `https://api.groq.com/openai/v1/models`. Selecting a model saves `GROQ_MODEL` in both env files. It does not switch the active provider; use **Switch to Groq** when needed.

Vybrid reuses the Groq catalog in memory and on disk for up to six hours from the last successful fetch. Disk catalogs live under `~/.vybrid/cache/groq_*.json` and are scoped to the Groq credential without storing it. With Jev and Compound off, a turn can start on the configured model while a missing or expired catalog loads in the background. Catalog-verified fallback is available on subsequent turns once the catalog is ready. Jev and Compound wait for a catalog when enabled. **Advanced settings → Refresh model catalog** forces a fresh lookup. A corrupt or unwritable cache does not prevent a fresh API lookup.

Recommended, search, and author views include active chat models with verified support for local function calling. The advanced catalog also displays speech, moderation, inactive, and unknown models, marks them as unsuitable or unverified for coding, and prevents selecting them. Groq's list endpoint does not advertise tool capability; compatibility is maintained explicitly in `src/client/groq_models.rs`. New model IDs need verification before they appear as coding choices.

Groq Jev routing is configured under **Groq → Advanced settings**. Add an **OpenRouter key for Jev decisions**, choose **Set Jev tier models**, then **Turn Jev routing on**. Jev decisions are billed through OpenRouter, while all chat requests use your Groq API key and Groq endpoint. With just a Groq key, model search and manual selection work normally.

### OpenRouter (cloud, multi-provider)

Vybrid talks to [OpenRouter](https://openrouter.ai/) through its **OpenAI-compatible** API at `https://openrouter.ai/api/v1/chat/completions` — the same chat flow as Groq and LM Studio, with access to hundreds of models from Anthropic, OpenAI, Google, Meta, DeepSeek, and others.

1. Create an API key at [openrouter.ai/keys](https://openrouter.ai/keys).
2. Run **`/menu`** → **OpenRouter (multi-provider models)** → **Add or update OpenRouter API key**.
3. Run **`/menu`** → **OpenRouter** → **Select model** and choose how to browse:
   - **Recommended for coding** — popular programming models that support tool calling (~30–50 items; best default)
   - **Search by name** — e.g. `claude`, `gpt-4`, `qwen`
   - **Browse by provider** — Anthropic, OpenAI, Google, etc.
   - **Advanced: full catalog** — complete OpenRouter list (models without tool support are marked `[no tools]`)
4. Run **`/menu`** → **OpenRouter** → **Switch to OpenRouter** (or set **`VYBRID_LLM_PROVIDER=openrouter`**).

Model lists are fetched live from OpenRouter and cached under `~/.vybrid/cache/` for six hours. Use **Refresh model catalog** in the OpenRouter submenu to force a refetch.

Manual `.env` example:

```bash
VYBRID_LLM_PROVIDER=openrouter
OPENROUTER_API_KEY=your_openrouter_api_key_here
OPENROUTER_MODEL=anthropic/claude-sonnet-4
```

Vybrid only sends tool calls to models that support the `tools` parameter. The recommended picker filters to tool-capable models automatically.

### Jev model routing

Jev routing is optional for Groq and OpenRouter, with independent toggles and tier models. Both are off until enabled. LM Studio uses its selected local model directly.

[Jev](https://openrouter.ai/docs/guides/community/jev) (`~typesafe/jev-latest`) is a decision model. Vybrid sends it the user task and four typed questions through the OpenRouter Decisions API (`POST https://openrouter.ai/api/alpha/decisions`), using `OPENROUTER_API_KEY`. Jev returns a task kind, a difficulty score, and probabilities. Vybrid maps these to a tool-capable model from the active provider's tier settings. That model handles the turn's tool rounds and compaction, with Groq's separate availability/rate-limit fallback policy still applying. The judgment is printed in the terminal and is not added to the conversation, so it does not spend chat-model context.

#### Turn it on

1. Select OpenRouter and set `OPENROUTER_MODEL`. That pinned model is the fallback.
2. Run **`/menu`** → **OpenRouter** → **Turn Jev routing on**, or set **`VYBRID_JEV_ROUTING=on`**.
3. Optional: **`/menu`** → **OpenRouter** → **Set Jev tier models**, or set the four `VYBRID_JEV_MODEL_*` variables below.

```bash
VYBRID_LLM_PROVIDER=openrouter
OPENROUTER_API_KEY=your_openrouter_api_key_here
OPENROUTER_MODEL=anthropic/claude-sonnet-4
VYBRID_JEV_ROUTING=on
```

#### Where a prompt goes

For Groq, enable **`/menu` → Groq → Advanced settings → Turn Jev routing on**, or set:

```bash
VYBRID_LLM_PROVIDER=groq
GROQ_API_KEY=your_groq_api_key_here
GROQ_MODEL=openai/gpt-oss-120b
OPENROUTER_API_KEY=your_openrouter_api_key_here
VYBRID_GROQ_JEV_ROUTING=on
```

Groq tier defaults are independently configurable through the Groq model picker:

| Tier | Env variable | Default Groq model |
| --- | --- | --- |
| Prep | `VYBRID_GROQ_JEV_MODEL_PREP` | `openai/gpt-oss-120b` |
| Code | `VYBRID_GROQ_JEV_MODEL_CODE` | `openai/gpt-oss-20b` |
| Code-hard | `VYBRID_GROQ_JEV_MODEL_CODE_HARD` | `openai/gpt-oss-120b` |
| Quick | `VYBRID_GROQ_JEV_MODEL_QUICK` | `openai/gpt-oss-20b` |

```mermaid
flowchart TD
  prompt[You send a task]
  provider{Active provider}
  localModel[LM Studio model]
  jevOn{Jev enabled for active provider?}
  pinned[Pinned GROQ_MODEL or OPENROUTER_MODEL]
  decisions["Jev: one OpenRouter Decisions API call"]
  policy[Choose a tier from the active provider's models]
  loop[Agent tool loop on active provider]

  prompt --> provider
  provider -->|LM Studio| localModel --> loop
  provider -->|Groq or OpenRouter| jevOn
  jevOn -->|"off, timeout, or low confidence"| pinned --> loop
  jevOn -->|on| decisions --> policy --> loop
```

The `You>` prompt still shows before Jev runs, so it does not name the routed model. After you press Enter, Vybrid prints one line:

```text
jev → code-hard openai/gpt-5.3-codex
```

A fallback is yellow, for example `jev → pinned anthropic/claude-sonnet-4 (low confidence)`. After the reply, the token line ends with the same model id.

#### What Jev is asked

One request, four questions, about the latest user message. If that message is 80 characters or shorter, the previous user task is included so a follow-up such as "do it" can be classified. Longer messages are classified on their own. The task text sent to Jev is capped at 6,000 characters, and the previous task at 2,000. The decision times out after 8 seconds.

| Question | Kind | What it measures |
| --- | --- | --- |
| `task_kind` | choice | plan, implement, debug, refactor, review, research, explain, or chat |
| `complexity` | score | trivial, routine, involved, or architectural |
| `deep_preparation` | yes/no probability | the approach, root cause, or design still has to be discovered |
| `consequence` | yes/no probability | a wrong change could cause broad regressions, breakage, security issues, or data loss |

#### Which model is selected

```mermaid
flowchart TD
  kind{Task kind}
  prep[Prep model]
  codeCheck{Hard coding work?}
  codeModel[Code model]
  codeHard[Code-hard model]
  explainCheck{Hard to explain?}
  quick[Quick model]
  pinnedModel[Pinned model for active provider]

  kind -->|"plan, review, or research"| prep
  kind -->|"implement, debug, or refactor"| codeCheck
  codeCheck -->|routine| codeModel
  codeCheck -->|"involved, deep preparation, or high risk"| codeHard
  kind -->|explain or chat| explainCheck
  explainCheck -->|simple| quick
  explainCheck -->|complex or deep preparation| prep
  kind -->|"confidence below 0.45 or unrecognized"| pinnedModel
```

Coding work is hard when complexity is at least halfway from routine toward involved (score 1.5 or higher), deep preparation is at least 0.65, or consequence is at least 0.70. Explain and chat escalate to the prep model only for that complexity or deep-preparation bar. High consequence alone does not move a chat or explanation off the quick model. Plan, review, and research always use the prep model.

| Tier | Env variable | Default model | Used for |
| --- | --- | --- | --- |
| Prep | `VYBRID_JEV_MODEL_PREP` | `~anthropic/claude-opus-latest` | Planning, review, research, and hard explanations |
| Code | `VYBRID_JEV_MODEL_CODE` | `moonshotai/kimi-k2.7-code` | Routine implement, debug, and refactor work |
| Code-hard | `VYBRID_JEV_MODEL_CODE_HARD` | `openai/gpt-5.3-codex` | Involved or architectural coding, high-risk changes, or coding that still needs deep preparation |
| Quick | `VYBRID_JEV_MODEL_QUICK` | `~google/gemini-flash-latest` | Chat and simple explanations |

For OpenRouter, a concrete model id is checked against its cached catalog. If it is missing or cannot take tools, Vybrid uses `OPENROUTER_MODEL`. IDs starting with `~` are OpenRouter aliases and are accepted without that catalog check. If the OpenRouter catalog request fails, the tier model is still used.

For Groq, every tier ID must be active in the Groq catalog and verified for local tool calling. OpenRouter aliases are invalid on Groq. If discovery fails, the tier is unavailable/incompatible, the decision key is missing, or Jev fails, Vybrid uses `GROQ_MODEL`. Low confidence and unknown task kinds also use the pinned model for either provider.

Groq's availability/rate-limit fallback validates candidates against the same catalog, preferring `GROQ_RATE_LIMIT_FALLBACK_MODEL`, then the pinned Groq model, then the supported GPT-OSS alternatives. It skips the current model and incompatible or absent IDs. Without a verified alternative, Vybrid waits/retries on the current model. This replaces the retired default Qwen fallback with `openai/gpt-oss-20b`. Legacy Compound routing is disabled by default and requires both configured IDs to be active in the catalog when explicitly enabled; it never takes local tools away from an active coding turn.

### LM Studio (local, offline)

Vybrid talks to LM Studio’s **OpenAI-compatible** HTTP API ([docs](https://lmstudio.ai/docs/developer/openai-compat)): same `POST /v1/chat/completions` flow as Groq, with base URL typically `http://127.0.0.1:1234/v1` (port is configurable in LM Studio under **Developer → Local Server**).

1. In LM Studio, load a model and start the local server ([server overview](https://lmstudio.ai/docs/developer/core/server)).
2. Set **`VYBRID_LLM_PROVIDER=lmstudio`**.
3. Set **`LM_STUDIO_MODEL`** to the **exact model identifier** of the loaded model (must match what LM Studio exposes for chat).
4. Set **`LM_STUDIO_BASE_URL`** if you are not using the default host/port (default in Vybrid is `http://127.0.0.1:1234/v1`).
5. **API key**: If the server has **Require authentication** off, you can use a placeholder (Vybrid defaults to `lm-studio`). If authentication is on (LM Studio 0.4.0+), create a token under **Developer → Server Settings → Manage Tokens** and set **`LM_STUDIO_API_KEY`**; requests use `Authorization: Bearer` as in the [authentication docs](https://lmstudio.ai/docs/developer/core/authentication).

Use **`/menu`** to save these to `~/.vybrid/.env` and `vybrid-rust/.env`. Use **`/menu`** → **Groq** → **Switch to Groq** when you want to return to Groq.

Keep real keys out of version control: `.env` and `.env.*` are listed in the repo `.gitignore` (only `.env.example` is meant to be committed as a template).

### Rust LSP (rust-analyzer)

Vybrid can optionally start and talk to **`rust-analyzer`** over the Language Server Protocol (LSP). This is separate from the LLM provider: Groq, OpenRouter, or LM Studio still handles chat, while `rust-analyzer` provides editor-grade Rust intelligence when enabled.

The LSP is **off by default**. If `VYBRID_RUST_LSP_ENABLED=true`, Vybrid starts connecting in the background so the prompt can accept input before `rust-analyzer` is ready. The status line updates on the next prompt. If auto-connect fails, Vybrid shows an error indicator and the rest of the app remains usable. Disconnecting or restarting from the Rust LSP menu cancels any startup connection still in progress.

#### Install rust-analyzer

On Arch Linux:

```bash
sudo pacman -S --needed rust-analyzer
```

With rustup:

```bash
rustup component add rust-analyzer
```

Verify it is available:

```bash
command -v rust-analyzer
rust-analyzer --version
```

If `command -v rust-analyzer` prints nothing, Vybrid will not be able to connect until you install it or configure `VYBRID_RUST_LSP_COMMAND` with the full path to the binary.

#### Connect from /menu

1. Start Vybrid from your project workspace.
2. Run **`/menu`**.
3. Choose **“Rust LSP (rust-analyzer)”**.
4. Choose **“Connect now”**.
5. Confirm the prompt status line changes from `○ rust-lsp off` to `● rust-lsp connected`.

The Rust LSP submenu also supports:

- **Connect now**: Starts `rust-analyzer` for the configured workspace root.
- **Disconnect**: Shuts down the LSP process and clears cached diagnostics.
- **Restart**: Stops and reconnects the LSP.
- **Show status**: Prints the current state, command, workspace root, and any error message.
- **Enable/disable auto-connect**: Persists `VYBRID_RUST_LSP_ENABLED`.
- **Configure rust-analyzer command**: Persists `VYBRID_RUST_LSP_COMMAND`; use this if the binary is not on `PATH`.
- **Configure workspace root**: Persists `VYBRID_RUST_LSP_ROOT`; leave empty to use the current directory at runtime.

#### Status indicator

Vybrid shows the Rust LSP state in the main prompt status line, next to the context meter:

- `○ rust-lsp off` - LSP is disabled or disconnected.
- `◌ rust-lsp connecting` - Vybrid is starting and initializing `rust-analyzer`.
- `● rust-lsp connected` - LSP is ready and LSP-backed tools can be used.
- `× rust-lsp error` - Connection failed or the LSP reader encountered an error. Use `/menu` → “Rust LSP (rust-analyzer)” → “Show status” for details.

#### Rust LSP config keys

- **`VYBRID_RUST_LSP_ENABLED`**: `true` or `false`; controls startup auto-connect.
- **`VYBRID_RUST_LSP_COMMAND`**: Command used to spawn the server, usually `rust-analyzer`. You can set an absolute path if needed.
- **`VYBRID_RUST_LSP_ROOT`**: Optional workspace root. If empty or unset, Vybrid uses the current directory when it connects.

Example:

```bash
VYBRID_RUST_LSP_ENABLED=true
VYBRID_RUST_LSP_COMMAND=rust-analyzer
VYBRID_RUST_LSP_ROOT=/home/me/projects/my-rust-app
```

## Usage

```bash
# Run Vybrid
./vybrid

# Or if installed to PATH
vybrid
```

### Startup

Vybrid starts directly in **Agent Mode** with all tools available. The context meter sits above the framed `You>` prompt. Long prompts and pasted text wrap as you type.

When Jev routing is enabled, `jev` shows the elapsed time while it selects a model. A violet-to-pink glyph animation runs while Vybrid waits for the model. If the provider streams thinking text, it appears in an open-sided box. The answer begins at `Assistant>`. Piped sessions use plain prompts and responses.

### Agent Mode Commands

Run **`/help`** in the REPL for the full list. Example:

<p align="center">
  <img src="assets/vybrid-help-menu.png" alt="Vybrid /help menu showing general, project docs, skills, and context commands" width="920" />
</p>

#### General

| Command | Description |
|---------|-------------|
| `exit`, `quit` | Exit Vybrid |
| `!` | Enter persistent shell mode |
| `!<cmd>` | Execute single shell command |
| `/add <path>` | Add file to conversation |
| `/pwd` | Show current directory |
| `/tools` | List available AI tools |
| `/new` | Start new conversation |
| `/help` | Show help |
| `/menu` | Setup menu: Groq, OpenRouter, LM Studio, SerpAPI, Rust LSP (saved to `~/.vybrid/.env` and `vybrid-rust/.env`) |
| `/index` | Show, refresh, or print path for compact project `index.md` |
| `/thinking` | Show or set reasoning effort: `/thinking low\|medium\|high\|default` |
| `clear` | Clear screen |

#### Project docs

| Command | Description |
|---------|-------------|
| `/docs` | Show current project docs (`.vybrid/docs.md`) |
| `/docs add <file>` | Append docs from a file |
| `/docs read` | Enter docs interactively |
| `/docs clear` | Clear project docs |

#### Skills

| Command | Description |
|---------|-------------|
| `/skills` | List discovered skills |
| `/skills reload` | Rescan skill directories and refresh the system prompt |
| `/skills path` | Show skill search paths |
| `/skill:<name> [args]` | Load a skill into the conversation |
| `/skills load <name> [args]` | Same as `/skill:<name>` |

#### Context

| Command | Description |
|---------|-------------|
| `/compact [focus]` | Summarize older messages to free context (requires a configured LLM) |

#### Lifecycle

| Command | Description |
|---------|-------------|
| `/ut <task>` | Implement the task, run the gates, have a separate verifier review the diff, then accept, reject or block |

### Agent Skills

Vybrid implements the [Agent Skills standard](https://agentskills.io/specification). Skills are directories with a `SKILL.md` file (YAML frontmatter + instructions). At startup, only **names and descriptions** are injected into the system prompt; the agent loads full instructions on demand with `read_file` or when you run `/skill:<name>`.

**Search paths** (first match wins on name collisions):

| Scope | Path |
|-------|------|
| Global | `~/.vybrid/skills/` |
| Global (shared) | `~/.agents/skills/` |
| Global (skillz library) | `~/skillz_library/skills/` |
| Project | `.vybrid/skills/` under the project root |
| Project (shared) | `.agents/skills/` walking up from the current directory |

Copy the example skill from [`vybrid-rust/skills/rust-compile-fix-loop/`](vybrid-rust/skills/rust-compile-fix-loop/) into one of those directories, then run **`/skills reload`**.

If `~/skillz_library/skills/` exists, Vybrid discovers its `packet`, `patrs`, `amark`, `vers`, `qc`, and `ut-mode` skills automatically. Run `/skills` to list discovered skills, `/skills path` to check the search paths, and `/skills reload` after changing the library. Activate one explicitly with `/skill:packet` or `/skills load ut-mode`, optionally followed by task details. The agent can also select skills when their descriptions match the task. Earlier search paths take precedence when names collide. Explicitly activated skills appear in yellow with an `(active)` label in `/skills` until `/new` starts a new conversation. Automatic skill selection by the agent is not tracked by this indicator.

Minimal `SKILL.md` shape:

```markdown
---
name: my-skill
description: What this skill does and when the agent should use it.
---

# Instructions

Steps, scripts, and references go here.
```

### Context compaction

Long agent sessions can fill the context window. Vybrid handles this in two ways:

1. **Automatic** — At the request budget, Vybrid tries up to three bounded summaries of older history, aiming to leave 25% headroom. The original task, latest user request, loaded skills, and current project context remain available. If summarization is unavailable, a window of complete tool-call/result groups is used. A group is never split to satisfy the soft history budget.
2. **Manual** — Run **`/compact`** (optional focus text) to summarize a complete older range while preserving recent messages. Only the range supplied to the model is removed, and empty, incomplete, or expanding summaries leave history unchanged. Large histories may require another `/compact`. Example: `/compact preserve compiler errors and files still being edited`.

The `ctx` meter shows estimated active history, including retained task/context anchors. It is not an exact provider token count or the total stored transcript size. Tools and output reservations also consume the model's context window.

### Verified tasks (`/ut`) and gates

`/ut <task>` runs a task through a lifecycle that Vybrid enforces in code. The model does not decide whether its own work is accepted.

1. **Baseline.** Vybrid records the working tree as a git tree object, using a temporary index so your index and commits are untouched. Submodules and other git repositories nested in the project are recorded the same way, each with its own tree.
2. **Implement.** The agent works on the task with the full tool set.
3. **Gates.** Vybrid itself runs `cargo fmt --all --check`, `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`. Exit codes decide the result. Clippy and tests are skipped when the project does not compile. The lifecycle always runs all four, whatever `VYBRID_GATES` says.
4. **Verify.** When the gates pass, Vybrid starts a second Vybrid process as the verifier. It gets a fresh context (the requirements, the gate results and the diff) and a read-only tool set. Of Cargo it may run `check`, `test`, `build`, `clippy`, `metadata`, `tree` and `fmt --check`, with options from a fixed list. It ends with `VERDICT: PASS`, `FAIL` or `BLOCKED` and one `FINDING:` line per defect.
5. **Decide.** A failed gate, a `FAIL` verdict, or a critical or high finding gives `REJECT`. Otherwise any missing evidence gives `BLOCKED`. Otherwise the score must reach 90 for `ACCEPT`. The score starts at 100 and loses 25, 10, 4 or 1 points for each critical, high, medium or low finding, limited by its category's share (correctness 25, Rust safety 25, testing 15, maintainability 15, security 10, reliability 10).
6. **Repair.** After a `REJECT`, the failing gate output and the findings go back to the implementer, for at most two repair turns.

`BLOCKED` covers every case where the evidence is incomplete: the directory is not a git work tree, the implementer changed no files (checked before the gates run, and the gates are then skipped), a gate could not run (for example Clippy is not installed), the verifier's reply did not follow the format, the verifier process failed or timed out, or the working tree changed while the verifier ran. Blocked runs get no score.

`ACCEPT` means the gates passed and the verifier found the requirements met. It moves the task to `READY_FOR_HUMAN_TESTING`, never to complete: you still test the change, and nothing is committed or pushed. The verifier is a language model reading a diff, so its `PASS` is evidence and not proof. By default it runs on the implementer's model, including one set with `--model`, in a fresh context. Set `VYBRID_VERIFIER_MODEL` to review with a different model. The report labels the review `same-model-fresh-context` or `different-model` by comparing the two model IDs. Each run writes `lifecycle.json` and the verifier's log under `~/.vybrid/evidence/<run id>/`.

The verifier's tool list keeps it from editing files, but a build script or a test it runs can still write to the project. The guarantee is the comparison of the working tree before and after the review: any visible change gives `BLOCKED`.

The candidate snapshot covers tracked and untracked files, in the project's repository and in every repository nested in it. It leaves out files git ignores, the `target` directory at a repository top or the project root, and `.vybrid/`. Its limits:

- Changes to ignored files are not reviewed, and a change to one during the review is not detected.
- A file marked `assume-unchanged` in the git index is not re-read, so edits to it are missed. A `skip-worktree` file that exists on disk makes the snapshot fail, and the run ends `BLOCKED`.
- A nested repository with no commit cannot be recorded, and neither can one that has files but has lost its git directory. Both end `BLOCKED`.
- Each snapshot stores the files it reads as unreachable objects in `.git/objects`. `git gc` removes them.

In the interactive session, outside `/ut`, Vybrid runs the gates once after any turn in which a file-editing tool changed a file, when the current directory has a `Cargo.toml`. A failure is printed and added to the conversation for your next message. No extra model request is made. Edits made through a shell command do not start the gates, and neither does `vybrid run` without `--ut`.

| Variable | Default | Meaning |
|----------|---------|---------|
| `VYBRID_GATES` | `fmt,check,clippy,test` | Comma-separated gates to run after an interactive turn's edits, or `off`. It does not change the lifecycle's gates. |
| `VYBRID_VERIFIER_MODEL` | unset | Model ID for the verifier on the active provider. |
| `VYBRID_UT_MAX_REPAIRS` | `2` | Repair turns allowed after a rejection. |
| `VYBRID_VERIFIER_TIMEOUT_SECS` | `900` | Time limit for one verifier process. |

At its time limit the verifier is killed together with the processes it started, such as a `cargo test` that is still running, so none of them keeps the build lock. This works on Unix; elsewhere only the verifier itself is killed. A git command the lifecycle runs is ended the same way after 300 seconds, and the run is then `BLOCKED`.

### Headless runs (`vybrid run`)

`vybrid run` executes one task without prompts, for scripts, CI and benchmarks.

```bash
vybrid run "Fix the failing test in src/parser.rs"
echo "Add a --json flag to the status command" | vybrid run --ut --report run.json
```

| Option | Meaning |
|--------|---------|
| `TASK` | Task text. Read from stdin when omitted or `-`. |
| `--ut` | Run the task through the lifecycle above. |
| `--model <ID>` | Use this model for the run, including the `--ut` verifier unless `VYBRID_VERIFIER_MODEL` is set. Nothing is saved, and Jev routing is off for the run. |
| `--max-rounds <N>` | Tool-round limit for each turn. At the limit the model is asked for a tool-free summary. |
| `--report <PATH>` | Write a JSON run report. |
| `--role <ROLE>` | `implementer` (default) or `verifier`. The lifecycle uses `verifier` for its review process. |

Exit codes: `0` the agent loop finished (with `--ut`: `ACCEPT`), `1` agent or provider error (with `--ut`: `REJECT`), `2` usage or configuration error, `3` `BLOCKED` (`--ut` only). On a plain run, exit code `0` says the loop finished. It does not say the patch is correct.

Options go after `run`. Commands that tools start get an empty standard input, so none can wait for input. A report path that cannot be written is a usage error before the first model request.

Standard output and standard error carry progress for a person. If either is closed during a run, for example by `vybrid run ... | head`, the run continues, the report is still written and the exit code is the same. The interactive session treats a closed output stream the same way and keeps reading its input.

The report holds the final message, the status, the model the last turn started on, and a ledger for the run: requests, prompt, cached and completion tokens, and calls, failures, returned bytes and time for each tool. `tokens_all_agents` adds the tokens of every verifier process, including one that ended in an error. With `--ut` the report also carries the lifecycle decision, score, gates and review. The field list is in [the run contract](vybrid-rust/evals/headless-run-contract.md).

Token totals are a lower bound in three cases. Requests whose usage the provider did not report are counted in `usage_missing_requests` and add zero. A verifier that is killed at its time limit reports no tokens. With Jev routing on, the routing requests are not in the ledger, and a model switch during a turn is not shown in `model`.

### Tool performance and local metrics

Project documentation and the memory index are injected as snapshots: unchanged content is reused, and revisions are appended when it changes. Read-only filesystem work uses up to four blocking workers; mutating tool batches retain their execution order.

File reads default to 12 KiB, support line ranges and `start_byte` continuation, and share cached contents and line offsets. The cache has a 32 MiB allocation budget and skips files larger than 1 MiB. Large files are read through bounded buffers. Multi-file reads budget each file separately and handle up to 32 paths per call, explicitly reporting additional paths that need a later batch.

Large command logs stream to `~/.vybrid/progress/tool-results/`. The model receives a head/tail preview with the exit status and exact log paths. Cargo JSON mode returns compiler summaries and program output, retaining raw events in a file. Requested file ranges are not shortened again based on tool-round depth.

Groq fallback preserves local-tool access while a coding task is active. Compound routes are only eligible for an explicitly tool-free wrap-up. Open Rust LSP documents are synchronized after edits before further queries.

Set `VYBRID_METRICS_FILE=/absolute/path/to/metrics.jsonl` to enable an optional local log. It records every request attempt, reported prompt/cached/completion tokens, compaction calls, elapsed times, and task/tool identifiers. Missing provider usage is recorded as unknown, not zero. Prompts, responses, API keys, and tool arguments are excluded. Metrics are disabled by default; see [the evaluation procedure](vybrid-rust/evals/efficiency.md) for comparisons.

### Project memory

Vybrid keeps long-term hints in `.vybrid/memory/` without loading everything every turn:

- **`MEMORY.md`** — Compact index of pointers (snapshot refreshed when it changes)
- **`topics/<name>.md`** — Detailed topic files, read via `read_memory_topic` when relevant
- **Raw transcripts** — Stored under `~/.vybrid/messages/`; search with `search_memory_transcripts` for specific paths, symbols, or error codes

After enough completed sessions, **autoDream** may consolidate recent transcripts into `topics/autodream.md`. Treat all memory as hints — verify against live project tools before acting.

### `/menu` setup

The setup menu is organized by provider so long model lists stay manageable:

| Submenu | What it configures |
|---------|-------------------|
| **Groq** | API key, model search/selection, catalog refresh, Jev toggle and tier models, OpenRouter decision key, switch active provider |
| **OpenRouter** | API key, tiered model picker, switch provider, refresh model cache |
| **LM Studio** | Local server URL, API token, model id |
| **SerpAPI** | Google search key for the `google_search` tool |
| **Rust LSP** | `rust-analyzer` connect, auto-connect, workspace root |

OpenRouter’s model picker defaults to **Recommended for coding** (popular, tool-capable programming models). Use search, browse-by-provider, or the full catalog when you need something specific.

### Persistent Shell Mode

Type `!` to enter persistent shell mode. Directory changes persist while you are in shell mode, regular Bash commands like `ls`, `pwd`, and `cargo test` continue to work, and pressing <kbd>Tab</kbd> autocompletes filesystem paths.

### Available Tools

The AI can use these tools automatically:

- **File Operations**: `read_file`, `read_multiple_files`, `create_file`, `create_multiple_files`, `edit_file`
- **Shell**: `execute_bash_command`
- **Rust**: `run_cargo`, `cargo_metadata`, `rust_project_snapshot`, `explain_rust_diagnostic`
- **Rust LSP**: `rust_lsp_query` when `rust-analyzer` is connected
- **Search**: `enhanced_grep`, `google_search`
- **Memory**: `list_memory_topics`, `read_memory_topic`, `search_memory_transcripts`
- **Project index**: `read_project_index`, `generate_project_index`
- **Project**: `create_project_structure`, `get_current_todo_items`, `mark_todo_complete`

## Project Structure

```
vybrid-rust/
├── Cargo.toml          # Dependencies and project config
├── skills/             # Example Agent Skills (copy to ~/.vybrid/skills/ or .vybrid/skills/)
├── src/
│   ├── main.rs         # Entry point and slash commands
│   ├── menu.rs         # /menu setup (Groq, OpenRouter, LM Studio, SerpAPI, LSP)
│   ├── config.rs       # Configuration management
│   ├── conversation.rs # Conversation history, compaction, context pruning
│   ├── memory.rs       # Three-layer memory and autoDream consolidation
│   ├── skills.rs       # Agent Skills discovery and loading
│   ├── project_index.rs # index.md generation
│   ├── lsp.rs          # Optional rust-analyzer LSP client
│   ├── project_docs.rs # Project-specific docs context
│   ├── rust_agent_reference.rs # Rust workflow and diagnostic guidance
│   ├── ui.rs           # Banner, status indicators, and loading animation
│   ├── ui/             # Interactive prompt and streamed response rendering
│   ├── client/
│   │   ├── groq.rs     # OpenAI-compatible chat client (Groq, OpenRouter, LM Studio)
│   │   ├── groq_models.rs # Groq catalog, coding compatibility, search, and cache
│   │   └── openrouter.rs # OpenRouter models catalog API
│   ├── tools/
│   │   ├── definitions.rs  # Tool schemas
│   │   ├── executor.rs     # Tool dispatcher
│   │   ├── memory.rs       # Memory tool handlers
│   │   ├── cargo.rs        # Structured Cargo and diagnostics
│   │   ├── rust.rs         # rustc explanations and project snapshots
│   │   ├── file_ops.rs     # File operations
│   │   ├── shell.rs        # Shell execution
│   │   ├── grep.rs         # Code search
│   │   ├── search.rs       # Google search
│   │   └── project.rs      # Project structure
│   └── shell/
│       └── persistent.rs   # Persistent shell
```

## Rust Diagnostic Workflow

For Rust projects, Vybrid is expected to inspect crate shape with `rust_project_snapshot` or `cargo_metadata`, run `run_cargo` for `check`, `test`, `clippy`, and `fmt`, and use `diagnostic_format=json` when compiler output needs structured summaries. `explain_rust_diagnostic` can expand rustc codes such as `E0382`, `E0499`, and `E0502`.

When the Rust LSP is connected, Vybrid can also use `rust_lsp_query` for lower-latency editor intelligence:

- **`status`**: Report whether `rust-analyzer` is off, connecting, connected, or in an error state.
- **`diagnostics`**: Return diagnostics published by `rust-analyzer`, optionally scoped to one Rust file.
- **`hover`**: Ask for type, symbol, and documentation information at a file position.
- **`definition`**: Resolve the definition location for a symbol.
- **`references`**: Find symbol references, including declarations.
- **`document_symbols`**: List symbols in a Rust source file.
- **`completion`**: Request completions at a file position.
- **`code_actions`**: Request available code actions at a file position.
- **`formatting`**: Ask `rust-analyzer` for formatting text edits.

LSP results are bounded before being returned to the model, files are opened lazily only when queried, and LSP request timeouts prevent a stuck server from hanging the REPL. The compiler-backed tools still matter: use `run_cargo` for authoritative build/test/clippy verification, and use the LSP as a fast, contextual assistant while editing.

## Verification

```bash
cd vybrid-rust
cargo fmt --check
cargo test
cargo clippy -- -D warnings
python3 evals/check_lifecycle_safeguards.py   # after changing the lifecycle
```

`tests/headless_run.rs` starts the built binary against a scripted local provider and runs real Cargo gates on a generated crate, so it needs git, rustfmt and Clippy. It makes no external API calls.

## Data Directory

- **API keys**: mirrored in **`~/.vybrid/.env`** and **`vybrid-rust/.env`** (same values; use from any cwd)

Vybrid also stores runtime data in `~/.vybrid/`:

- `messages/` — Session transcripts (searchable via memory tools)
- `progress/` — Tool result offloads and request progress
- `evidence/` — Lifecycle reports and verifier logs from `/ut` and `vybrid run --ut`
- `cache/` — OpenRouter model catalog cache
- `skills/` — Optional global Agent Skills (also `.vybrid/skills/` per project)

## Changelog

### Unreleased

- **`vybrid run`**: headless single-task runs with a JSON run report, a per-run token and tool ledger, and exit codes for scripts.
- **`/ut` and `vybrid run --ut`**: a lifecycle enforced in code. Vybrid runs the Cargo gates itself, a separate read-only verifier process reviews the diff, and acceptance is decided from gate results and structured findings.
- **Post-edit gates**: after a turn that edited files, Vybrid runs the gates and adds any failure to the conversation.
- **Evaluation**: eight graded fixtures with hidden tests and `evals/run_bench.py`, which reports tokens per verified pass.

### 1.1.2

- Framed the chat prompt so its lower rule follows wrapped input and paste.
- Added a violet border around streamed thinking text and updated the model loader with a violet-to-pink gradient.
- Updated the startup banner to “Agentic Coding Harness from the Trenches built in Rust.”

### 1.1.1

- **Harness efficiency and correctness**: Task-preserving compaction, project-context snapshots, UTF-8-safe streaming and previews, bounded file/log handling, corrected grep limits, synchronized LSP edits, capability-preserving fallback, and optional local attempt/usage metrics.

- **Agent Skills**: Pi-compatible `SKILL.md` discovery, progressive system-prompt disclosure, `/skills` management commands, and `/skill:<name>` loading. Example skill: `vybrid-rust/skills/rust-compile-fix-loop/`.
- **`/compact`**: Manual LLM summarization of older conversation history to free context while preserving recent messages.
- README: `/help` menu screenshot and expanded command, skills, memory, and compaction documentation.

### 1.1.0

- **OpenRouter**: Added as a third LLM provider with live model catalog, cached lists, tiered `/menu` picker (recommended, search, provider, full catalog), and `OPENROUTER_API_KEY` / `OPENROUTER_MODEL` env support.
- **`/menu`**: Reorganized into provider submenus (Groq, OpenRouter, LM Studio, SerpAPI, Rust LSP) with scrollable model selection.
- Rust LSP: added optional `rust-analyzer` integration through `/menu`, prompt status indicator, persisted LSP settings, and the `rust_lsp_query` tool.
- README: documented **`VYBRID_LLM_PROVIDER`** and keeping Groq + LM Studio credentials in the same env files.
- CLI: spinner label is **`groq`**, **`openrouter`**, or **`local`** (LM Studio) depending on the active provider.

## License

MIT License

## Credits

Default inference uses [Groq](https://groq.com/) with [`openai/gpt-oss-120b`](https://console.groq.com/docs/model/openai/gpt-oss-120b) ([OpenAI-compatible API](https://console.groq.com/docs/openai)). You can instead use [OpenRouter](https://openrouter.ai/) for access to hundreds of cloud models, or a local model via [LM Studio](https://lmstudio.ai/) ([OpenAI compatibility](https://lmstudio.ai/docs/developer/openai-compat)).
