// Declared first: its macros replace `println!` and its siblings in every module below.
#[macro_use]
mod stdio;

mod cli;
mod client;
mod compaction;
mod config;
mod conversation;
mod headless;
mod lifecycle;
mod lsp;
mod memory;
mod menu;
#[cfg(unix)]
mod mesh;
mod metrics;
mod process_tree;
mod project_context;
mod project_docs;
mod project_index;
mod recovery;
#[cfg(unix)]
mod requested_files;
mod role;
mod rust_agent_reference;
mod shell;
mod skills;
mod tools;
mod ui;
mod ut;

use anyhow::Result;
use console::style;
use dialoguer::Confirm;
use futures::StreamExt;
use std::borrow::Cow;
use std::io;
use std::process::ExitCode;

use crate::client::groq::{GroqClient, Message, Tool, ToolCall, Usage};
use crate::client::groq_models::{self, GroqModel};
use crate::client::jev;
use crate::compaction::{Compaction, Compactor};
use crate::config::{Config, LlmProvider};
use crate::conversation::{Conversation, ToolResultWindow};
use crate::lsp::RustLspManager;
use crate::memory::{AutoDreamOutcome, MemoryStore};
#[cfg(unix)]
use crate::mesh::execute_tool_outcome;
use crate::project_docs::ProjectDocs;
use crate::role::AgentRole;
use crate::skills::SkillRegistry;
use crate::tools::definitions::get_all_tools;
#[cfg(not(unix))]
use crate::tools::executor::execute_tool_outcome;
use crate::tools::executor::{is_read_only_tool, tool_edits_files, ToolOutcome, ToolRuntime};

#[tokio::main]
async fn main() -> ExitCode {
    #[cfg(unix)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--mesh-cargo")
    {
        return match mesh::supervise_cargo().await {
            Ok(exit) => exit,
            Err(error) => {
                eprintln!("Mesh Cargo: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(unix)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--mesh-worker")
    {
        return match mesh::entry().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Vybrid mesh worker: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    let command = match cli::parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("vybrid: {message}\n\n{}", cli::USAGE);
            return ExitCode::from(headless::EXIT_USAGE);
        }
    };
    let run_args = match command {
        cli::Command::Version => {
            println!("vybrid {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        cli::Command::Help => {
            println!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        cli::Command::Run(args) => Some(args),
        cli::Command::Interactive => None,
    };

    #[cfg(unix)]
    if let Some(path) = std::env::var_os("VYBRID_MESH_VERIFIER") {
        if let Some(args) = run_args.filter(|args| args.role == AgentRole::Verifier) {
            return match mesh::verify(path.into(), args).await {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("Mesh review: {error:#}");
                    ExitCode::FAILURE
                }
            };
        }
        return ExitCode::from(headless::EXIT_USAGE);
    }
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            ui::print_error(&format!("Configuration error: {}", e));
            eprintln!("\nCould not initialize config directories or environment.");
            return match run_args {
                Some(_) => ExitCode::from(headless::EXIT_USAGE),
                None => ExitCode::FAILURE,
            };
        }
    };

    if let Some(args) = run_args {
        return headless::run(config, args).await;
    }

    ui::display_banner();
    match run_agent_mode(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}

/// Run agent mode - interactive AI assistant
async fn run_agent_mode(mut config: Config) -> Result<()> {
    ui::display_mode_header();
    ui::display_cwd();

    let mut client = config.build_chat_client();
    let rust_lsp = RustLspManager::new(
        config.rust_lsp_command.clone(),
        config.rust_lsp_root.clone(),
    );

    if config.rust_lsp_enabled {
        rust_lsp
            .start_at_launch(
                config.rust_lsp_command.clone(),
                menu::resolve_rust_lsp_root(&config),
            )
            .await;
    }

    if client.is_none() {
        let tip = match config.llm_provider {
            LlmProvider::Groq => "No Groq API key found. After you add keys once, they are saved to ~/.vybrid/.env and vybrid-rust/.env (kept in sync) so Vybrid works from any directory.",
            LlmProvider::LmStudio => "LM Studio is selected but chat is not configured (set LM_STUDIO_MODEL to your loaded model id, start the local server, and use /menu). Keys are saved to ~/.vybrid/.env and vybrid-rust/.env.",
            LlmProvider::OpenRouter => "OpenRouter is selected but chat is not configured (add OPENROUTER_API_KEY and pick a model via /menu). Keys are saved to ~/.vybrid/.env and vybrid-rust/.env.",
        };
        println!("{}", style(tip).dim());
        println!();
        if let Ok(true) = Confirm::new()
            .with_prompt("Open setup menu to add API keys now?")
            .default(true)
            .interact()
        {
            if let Err(e) = menu::handle_menu(&mut config, &mut client, &rust_lsp).await {
                ui::print_error(&format!("{}", e));
            }
        }
        if client.is_none() {
            println!(
                "{}",
                style(format!(
                    "Tip: run /menu when ready — keys are written to:\n  {}\n  {}",
                    config.global_env_file_path.display(),
                    config.env_file_path.display()
                ))
                .dim()
            );
            println!();
        }
    }

    let project_docs = ProjectDocs::new();
    let mut memory_store = MemoryStore::new(config.messages_dir.clone());
    let mut skill_registry = SkillRegistry::discover();
    let mut conversation = Conversation::new(&build_system_prompt(&skill_registry));
    let mut prompt = ui::ChatPrompt::primary()?;
    let lifecycle_settings = lifecycle::Settings::from_env().unwrap_or_else(|message| {
        ui::print_error(&format!("{message}. Using the default lifecycle settings."));
        lifecycle::Settings::default()
    });
    let review_ctx = std::sync::Arc::new(tools::review::ReviewContext::new(
        config.vybrid_dir.join("evidence"),
        config.active_model_id(),
        &lifecycle_settings,
    ));
    let mut tool_runtime = ToolRuntime {
        rust_lsp: Some(rust_lsp.clone()),
        memory: Some(memory_store.clone()),
        file_read_cache: Default::default(),
        output_store: tools::output::ToolOutputStore::new(config.progress_dir.clone()),
        task_id: None,
        role: AgentRole::Implementer,
        interactive_chat: false,
        review: Some(review_ctx.clone()),
        ut_managed: false,
    };
    let turn_options = TurnOptions {
        interactive: true,
        max_rounds: None,
    };

    loop {
        let rust_lsp_status = rust_lsp.status().await;
        ui::print_context_status_line(
            conversation.estimate_active_tokens(),
            config.context_token_budget,
            config.max_completion_tokens,
            &config.active_model_id(),
            config.reasoning_effort.as_deref(),
            &rust_lsp_status,
        );
        // Let Tokio service the LSP and other tasks while the terminal waits for input.
        let input = match tokio::task::block_in_place(|| prompt.read_line()) {
            Ok(Some(line)) => line,
            Ok(None) => break, // EOF
            Err(e) => {
                ui::print_error(&format!("Input error: {}", e));
                continue;
            }
        };

        let input = input.trim();

        if input.is_empty() {
            continue;
        }

        if input.eq_ignore_ascii_case("/control") {
            #[cfg(unix)]
            if let Err(error) = mesh::attach().await {
                ui::print_error(&format!("Control: {error:#}"));
            }
            #[cfg(not(unix))]
            println!("Mesh requires a Linux desktop.");
            continue;
        }
        if input.eq_ignore_ascii_case("/dash") || input.eq_ignore_ascii_case("/dashboard") {
            println!("Start a mesh with /mesh or /mesh <task>, then open /dash.");
            continue;
        }
        if input.split_whitespace().next() == Some("/chat") {
            println!("Start a mesh with /mesh to chat with Primary using /chat.");
            continue;
        }
        if let Some(goal) = input
            .strip_prefix("/mesh")
            .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
        {
            #[cfg(unix)]
            match mesh::run(
                &mut config,
                &mut client,
                &rust_lsp,
                &mut conversation,
                &lifecycle_settings,
                goal.trim(),
            )
            .await
            {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => ui::print_error(&format!("Mesh: {error:#}")),
            }
            #[cfg(not(unix))]
            println!("Mesh requires a Linux desktop.");
            tool_runtime.file_read_cache = Default::default();
            continue;
        }

        // Handle special commands
        match input.to_lowercase().as_str() {
            "exit" | "quit" => {
                println!("{}", style("Goodbye!").cyan());
                break;
            }
            "clear" => {
                ui::clear_screen();
                ui::display_banner();
                ui::display_mode_header();
                ui::display_cwd();
                continue;
            }
            "/pwd" | "pwd" => {
                ui::display_cwd();
                continue;
            }
            "/tools" => {
                show_available_tools();
                continue;
            }
            "/help" => {
                show_help();
                continue;
            }
            "/gitinit" => {
                match std::env::current_dir() {
                    Ok(cwd) => match lifecycle::git(&cwd, &["init"], None).await {
                        Ok(output) => {
                            ui::print_success(output.trim());
                            sync_session_after_directory_change(
                                &mut memory_store,
                                &mut tool_runtime,
                            );
                        }
                        Err(e) => ui::print_error(&format!("{e:#}")),
                    },
                    Err(e) => ui::print_error(&format!("Could not find current directory: {e}")),
                }
                continue;
            }
            "/menu" => {
                if let Err(e) = menu::handle_menu(&mut config, &mut client, &rust_lsp).await {
                    ui::print_error(&format!("{}", e));
                }
                continue;
            }
            "/new" => {
                conversation.clear_keeping_system();
                prompt.clear_reasoning();
                review_ctx.clear_directory_state();
                println!("{}", style("Started new conversation").green());
                continue;
            }
            "/reasoning" => {
                if !prompt.toggle_reasoning() {
                    ui::print_info("No reasoning summary is available for the last turn.");
                }
                continue;
            }
            "!" => {
                if let Err(e) = shell::enter_shell_mode() {
                    ui::print_error(&format!("Shell mode error: {}", e));
                }
                sync_session_after_directory_change(&mut memory_store, &mut tool_runtime);
                ui::display_cwd();
                continue;
            }
            _ => {}
        }

        // Handle /docs command
        if input.starts_with("/docs") {
            handle_docs_command(input, &project_docs);
            continue;
        }

        if input.starts_with("/thinking") {
            handle_thinking_command(input, &mut config, &mut client);
            continue;
        }

        if input.starts_with("/index") {
            handle_index_command(input);
            continue;
        }

        if input.starts_with("/skills") {
            handle_skills_command(input, &mut skill_registry, &mut conversation);
            continue;
        }

        if let Some(skill_input) = input.strip_prefix("/skill:") {
            handle_skill_load_command(skill_input, &skill_registry, &mut conversation);
            continue;
        }

        if input.starts_with("/compact") {
            let mut compactor = Compactor::new(config.progress_dir.clone());
            if let Err(error) =
                handle_compact_command(input, client.as_ref(), &mut conversation, &mut compactor)
                    .await
            {
                ui::print_error(&format!("Could not compact history: {error:#}"));
            }
            continue;
        }

        // Handle single shell commands (!command)
        if let Some(cmd) = input.strip_prefix('!') {
            let cmd = cmd.trim();
            if let Some(path) = parse_bang_cd_command(cmd) {
                match project_context::change_working_directory(path) {
                    Ok(new_cwd) => {
                        sync_session_after_directory_change(&mut memory_store, &mut tool_runtime);
                        println!(
                            "{}",
                            style(format!(
                                "Changed to: {}",
                                project_context::format_path_for_display(&new_cwd)
                            ))
                            .dim()
                        );
                        ui::display_cwd();
                    }
                    Err(e) => ui::print_error(&format!("{}", e)),
                }
                continue;
            }
            match tools::shell::execute_bash(cmd, None, None).await {
                Ok(output) => println!("{}", output),
                Err(e) => ui::print_error(&format!("Command failed: {}", e)),
            }
            continue;
        }

        // Handle /add command
        if let Some(path) = input.strip_prefix("/add ") {
            match tools::file_ops::read_file(path) {
                Ok(content) => {
                    conversation.add_user_message(&format!(
                        "I'm adding this file to our conversation:\n\n{}",
                        content
                    ));
                    println!(
                        "{}",
                        style(format!("Added '{}' to conversation", path)).green()
                    );
                }
                Err(e) => ui::print_error(&format!("Failed to read '{}': {}", path, e)),
            }
            continue;
        }

        let manual_review = input
            .strip_prefix("/review")
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            .map(str::trim);

        let ut_task = match input.strip_prefix("/ut") {
            Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
                let task = rest.trim();
                if task.is_empty() {
                    println!(
                        "{}",
                        style("Usage: /ut <task>: implement, run the gates, verify independently, then decide.").dim()
                    );
                    continue;
                }
                Some(task)
            }
            _ => None,
        };

        let Some(ref c) = client else {
            let msg = match config.llm_provider {
                LlmProvider::Groq => format!(
                    "No Groq API key. Use /menu — keys are saved to {} and {}.",
                    config.global_env_file_path.display(),
                    config.env_file_path.display()
                ),
                LlmProvider::LmStudio => format!(
                    "LM Studio is not ready (model id, server, or API token). Use /menu — settings: {} and {}.",
                    config.global_env_file_path.display(),
                    config.env_file_path.display()
                ),
                LlmProvider::OpenRouter => format!(
                    "OpenRouter is not ready (API key or model). Use /menu — settings: {} and {}.",
                    config.global_env_file_path.display(),
                    config.env_file_path.display()
                ),
            };
            ui::print_error(&msg);
            continue;
        };

        tool_runtime.interactive_chat = ut_task.is_none() && manual_review.is_none();
        tool_runtime.ut_managed = ut_task.is_some();
        let mut turn_context = TurnContext {
            config: &config,
            conversation: &mut conversation,
            tool_runtime: &mut tool_runtime,
            project: Some(ProjectMemory {
                docs: &project_docs,
                store: &memory_store,
            }),
        };

        if let Some(requirements) = manual_review {
            prompt
                .capture(ut::run_manual_review(&mut turn_context, requirements))
                .await;
            println!();
            continue;
        }

        if let Some(task) = ut_task {
            let run = prompt
                .capture(ut::run(
                    &mut turn_context,
                    c,
                    task,
                    turn_options,
                    &lifecycle_settings,
                ))
                .await;
            turn_context.tool_runtime.ut_managed = false;
            ut::print_report(&run.report);
            println!();
            continue;
        }

        let root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        review_ctx.begin_turn(&root, input).await;
        let turn = prompt
            .capture(run_turn(&mut turn_context, c, input, turn_options))
            .await;
        match turn.result {
            Ok(()) => {
                let last_reply = turn_context
                    .conversation
                    .messages
                    .last()
                    .filter(|message| message.role == "assistant")
                    .and_then(|message| message.content.clone());
                ut::post_turn_checks(
                    &mut turn_context,
                    &lifecycle_settings,
                    turn.edited,
                    true,
                    last_reply.as_deref(),
                )
                .await;
            }
            Err(e) => ui::print_error(&format!("AI error: {}", e)),
        }

        println!();
    }

    rust_lsp.disconnect().await?;
    run_autodream_idle_consolidation(&memory_store);

    Ok(())
}

/// Project documentation and memory offered to the model as turn context.
#[derive(Clone, Copy)]
struct ProjectMemory<'a> {
    docs: &'a ProjectDocs,
    store: &'a MemoryStore,
}

/// Session state that an agent turn reads and updates.
struct TurnContext<'a> {
    config: &'a Config,
    conversation: &'a mut Conversation,
    tool_runtime: &'a mut ToolRuntime,
    /// `None` gives the model only the task text, as the verifier needs.
    project: Option<ProjectMemory<'a>>,
}

#[derive(Clone, Copy)]
struct TurnOptions {
    /// Whether the turn may ask the user to extend rounds or switch models.
    interactive: bool,
    /// Overrides `VYBRID_MAX_TOOL_ROUNDS` when set.
    max_rounds: Option<u32>,
}

struct TurnReport {
    ledger: metrics::Ledger,
    /// Model the turn started on, after routing. A rate-limit fallback during
    /// the turn is not reflected.
    model: String,
    /// A file-editing tool succeeded during the turn.
    edited: bool,
    result: Result<()>,
}

/// Run one agent turn: add the task, route the model, and loop until the model
/// stops calling tools.
async fn run_turn(
    ctx: &mut TurnContext<'_>,
    client: &GroqClient,
    input: &str,
    options: TurnOptions,
) -> TurnReport {
    let config = ctx.config;
    let task_metrics = metrics::TaskMetrics::for_turn(ctx.tool_runtime.interactive_chat);
    if let Some(project) = ctx.project {
        let mut context = inject_project_context("", project.docs, project.store);
        if !ctx.tool_runtime.interactive_chat && !project_index::index_path().exists() {
            if let Some(map) = project_index::compact_project_map() {
                context.push_str("\n\n---\n\n");
                context.push_str(&map);
            }
        }
        context.push_str("\n\n");
        context.push_str(interactive_batch_hint());
        if ctx.conversation.set_context_snapshot(
            "project",
            &format!("[Vybrid project context snapshot]\n{context}"),
        ) {
            record_latest_memory_message(project.store, ctx.conversation);
        }
    }
    ctx.conversation.add_task_message(input);
    if let Some(project) = ctx.project {
        record_latest_memory_message(project.store, ctx.conversation);
        // Keep file data separate from the pinned task, Jev inputs and transcript.
        #[cfg(unix)]
        if ctx.tool_runtime.interactive_chat && config.preload_reads {
            requested_files::attach(
                input,
                ctx.conversation,
                ctx.tool_runtime.role,
                config.context_token_budget,
                &task_metrics,
            )
            .await;
        }
    }
    // Process with AI
    let mut turn_state = TurnState::new(config);
    turn_state.interactive = options.interactive;
    if let Some(max_rounds) = options.max_rounds {
        turn_state.max_rounds = max_rounds;
    }
    ctx.tool_runtime.task_id = Some(task_metrics.id.clone());
    let mut task_client = client.with_task_id(&task_metrics.id);
    let pinned = pinned_turn(ctx.tool_runtime);
    let tiers = if pinned {
        None
    } else {
        config.active_jev_tiers()
    };
    let groq_catalog = if !pinned && matches!(config.llm_provider, LlmProvider::Groq) {
        let api_key = config.groq_api_key.as_deref().unwrap_or("");
        let cached = groq_models::models_for_turn(api_key);
        if cached.is_none() && (tiers.is_some() || config.compound_enabled) {
            let mut spinner = ui::SpinnerGuard::status("models");
            let catalog = groq_models::fetch_models(api_key, false).await.ok();
            spinner.finish().await;
            catalog
        } else {
            cached
        }
    } else {
        None
    };
    if let Some(tiers) = tiers {
        task_client = route_cloud_turn(
            config,
            ctx.conversation,
            task_client,
            &tiers,
            groq_catalog.as_deref(),
        )
        .await;
    }
    let fallback = groq_models::fallback_model(
        groq_catalog.as_deref(),
        &config.groq_rate_limit_fallback_model,
        &config.groq_model,
        task_client.model(),
    );
    let has_alternative = !pinned && fallback != task_client.model();
    if matches!(config.llm_provider, LlmProvider::Groq) && !has_alternative {
        task_client = task_client.with_rate_limit_wait();
    }
    let mut route_state = RouteState::new(
        matches!(config.llm_provider, LlmProvider::Groq) && has_alternative,
        fallback,
        config.groq_compound_model.clone(),
        config.groq_compound_mini_model.clone(),
        config.compound_enabled
            && groq_catalog.as_ref().is_some_and(|models| {
                [
                    &config.groq_compound_model,
                    &config.groq_compound_mini_model,
                ]
                .iter()
                .all(|id| models.iter().any(|m| m.active && &m.id == *id))
            }),
    )
    .with_tools(turn_tools(ctx.tool_runtime));
    let initial_model = task_client.model().to_owned();
    if let Some(review_ctx) = ctx.tool_runtime.review.as_ref() {
        review_ctx.set_implementer_model(&initial_model);
    }
    let response = process_ai_response(
        &mut task_client,
        ctx.conversation,
        ctx.tool_runtime,
        0,
        config,
        &mut route_state,
        &mut turn_state,
    );
    #[cfg(unix)]
    let result = mesh::supervise_response(response).await;
    #[cfg(not(unix))]
    let result = response.await;
    TurnReport {
        ledger: task_metrics.finish(result.is_ok()),
        model: initial_model,
        edited: turn_state.edited,
        result,
    }
}

fn pinned_turn(runtime: &ToolRuntime) -> bool {
    #[cfg(unix)]
    if mesh::active() {
        return true;
    }
    runtime.role == AgentRole::Verifier && std::env::var_os("VYBRID_MESH_VERIFIER").is_some()
}

fn turn_tools(runtime: &ToolRuntime) -> &'static [Tool] {
    let tools = runtime.role.tools_for_ut(runtime.ut_managed);
    #[cfg(unix)]
    let tools = mesh::tools(tools);
    tools
}

/// Resolve the initial model. A completion limit can trigger one reassessment.
async fn route_cloud_turn(
    config: &Config,
    conversation: &mut Conversation,
    client: GroqClient,
    tiers: &jev::TierModels,
    groq_catalog: Option<&[GroqModel]>,
) -> GroqClient {
    let direct = tiers.shared_model().is_some();
    let latest = if direct {
        String::new()
    } else {
        conversation.latest_task_text().unwrap_or_default()
    };
    if !direct {
        if let Some(reused) = jev::reuse_route(&latest, conversation.last_route()) {
            let choice = if matches!(config.llm_provider, LlmProvider::Groq) {
                match groq_catalog {
                    Some(catalog) => jev::apply_groq_catalog(reused, Some(catalog), client.model()),
                    None => reused,
                }
            } else {
                reused
            };
            conversation.set_last_route(choice.clone());
            print_route(tiers, &choice, true);
            return client.with_model(choice.model);
        }
    }
    let previous = if direct {
        None
    } else {
        conversation.previous_task_text()
    };
    let mut spinner = ui::SpinnerGuard::status(if direct { "models" } else { "jev" });
    let api_key = config.openrouter_api_key.as_deref().unwrap_or("");
    let routed = if matches!(config.llm_provider, LlmProvider::Groq) {
        jev::classify_turn(api_key, &latest, previous.as_deref(), tiers, client.model())
            .await
            .map(|choice| jev::apply_groq_catalog(choice, groq_catalog, client.model()))
    } else {
        jev::route_turn(api_key, &latest, previous.as_deref(), tiers, client.model()).await
    };
    spinner.finish().await;
    match routed {
        Ok(choice) => {
            if !direct {
                conversation.set_last_route(choice.clone());
            }
            print_route(tiers, &choice, false);
            client.with_model(choice.model)
        }
        Err(error) => {
            println!(
                "{}",
                style(format!(
                    "jev → pinned {} ({})",
                    client.model(),
                    jev::brief_error(&error)
                ))
                .yellow()
            );
            if !direct {
                conversation.set_last_route(jev::RouteChoice {
                    label: "pinned",
                    model: client.model().to_string(),
                    note: Some("decision failed"),
                });
            }
            client
        }
    }
}

fn print_route(tiers: &jev::TierModels, choice: &jev::RouteChoice, reused: bool) {
    if reused {
        println!(
            "{}",
            style(format!(
                "reused → {} {} (follow-up)",
                choice.label, choice.model
            ))
            .dim()
        );
        return;
    }
    if choice.is_fallback() {
        let line = if tiers.shared_model().is_some() {
            format!(
                "fallback → {} ({})",
                choice.model,
                choice.note.unwrap_or("shared model unavailable")
            )
        } else {
            choice.status_line()
        };
        println!("{}", style(line).yellow());
    } else {
        println!("{}", style(choice.status_line()).dim());
    }
}

/// After `!` shell mode or `!cd`, rebind memory to the new project and drop stale file cache.
fn sync_session_after_directory_change(
    memory_store: &mut MemoryStore,
    tool_runtime: &mut ToolRuntime,
) {
    if memory_store.sync_project_root() {
        tool_runtime.memory = Some(memory_store.clone());
        println!(
            "{}",
            style("Project context updated for the new directory.").dim()
        );
    }
    tool_runtime.file_read_cache = Default::default();
    if let Some(review_ctx) = tool_runtime.review.as_ref() {
        review_ctx.clear_directory_state();
    }
}

fn parse_bang_cd_command(cmd: &str) -> Option<&str> {
    let cmd = cmd.trim();
    if cmd == "cd" {
        return Some("");
    }
    cmd.strip_prefix("cd ").map(str::trim)
}

fn run_autodream_idle_consolidation(memory_store: &MemoryStore) {
    match memory_store.complete_session_and_autodream() {
        Ok(AutoDreamOutcome::Consolidated {
            sessions,
            transcript_matches,
            ..
        }) => {
            println!(
                "{}",
                style(format!(
                    "autoDream consolidated memory from {sessions} completed session(s), using {transcript_matches} transcript signal(s)."
                ))
                .dim()
            );
        }
        Ok(AutoDreamOutcome::Skipped(_)) => {}
        Err(e) => eprintln!("{}", style(format!("autoDream warning: {e}")).dim()),
    }
}

/// Per-turn agent state: round budget (extendable with user consent) and
/// repeated-tool-call tracking for loop detection.
struct TurnState {
    /// Tool rounds allowed before asking the user whether to continue.
    max_rounds: u32,
    recovery: recovery::Recovery,
    compactor: Compactor,
    /// Counts of identical read-only tool calls since the last mutating tool ran.
    repeated_tool_calls: std::collections::HashMap<String, u32>,
    /// When false, reaching the round limit asks the model to wrap up instead of asking the user.
    interactive: bool,
    /// A file-editing tool succeeded this turn.
    edited: bool,
}

impl TurnState {
    fn new(config: &Config) -> Self {
        Self {
            max_rounds: config.max_tool_rounds,
            recovery: recovery::Recovery::default(),
            compactor: Compactor::new(config.progress_dir.clone()),
            repeated_tool_calls: std::collections::HashMap::new(),
            interactive: true,
            edited: false,
        }
    }
}

/// Detect the model spinning on the same read-only call. Mutating tools clear the
/// map (project state changed, so re-running an identical read is legitimate again).
/// Returns a corrective note to append to the tool result from the third identical
/// execution onward.
fn record_tool_call_repetition(
    seen: &mut std::collections::HashMap<String, u32>,
    name: &str,
    arguments: &str,
) -> Option<String> {
    if !is_read_only_tool(name) {
        seen.clear();
        return None;
    }
    let key = format!("{name}\u{1}{arguments}");
    let count = seen.entry(key).and_modify(|c| *c += 1).or_insert(1);
    if *count >= 3 {
        Some(format!(
            "\n\n[Vybrid] This exact `{name}` call has now run {count} times this turn with no file changes in between, so its output cannot differ. Do not repeat it. Use the result above and take the next concrete step toward finishing the task; if you are blocked, say so and summarize instead of calling tools."
        ))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteMode {
    Primary,
    Fallback,
    Compound,
    CompoundMini,
}

struct RouteState {
    enabled: bool,
    waits: u32,
    fallback_model: String,
    compound_model: String,
    compound_mini_model: String,
    compound_enabled: bool,
    tools_required: bool,
    mode: RouteMode,
    /// The role's tool set, identical on every request of the turn.
    tools: &'static [Tool],
}

impl RouteState {
    fn new(
        enabled: bool,
        fallback_model: String,
        compound_model: String,
        compound_mini_model: String,
        compound_enabled: bool,
    ) -> Self {
        Self {
            enabled,
            waits: 0,
            fallback_model,
            compound_model,
            compound_mini_model,
            compound_enabled,
            tools_required: true,
            mode: RouteMode::Primary,
            tools: get_all_tools(),
        }
    }

    fn with_tools(mut self, tools: &'static [Tool]) -> Self {
        self.tools = tools;
        self
    }

    fn client_for_request(&self, primary: &GroqClient) -> GroqClient {
        if !self.enabled {
            return primary.clone();
        }
        match self.mode {
            RouteMode::Primary => primary.clone(),
            RouteMode::Fallback => {
                let client = primary.with_model(self.fallback_model.clone());
                if self.tools_required {
                    client.with_rate_limit_wait()
                } else {
                    client
                }
            }
            RouteMode::Compound => primary.with_model(self.compound_model.clone()),
            RouteMode::CompoundMini => primary.with_model(self.compound_mini_model.clone()),
        }
    }

    /// The role's whole tool set is sent on every tool-capable request. Tool definitions
    /// are part of Groq's cached prompt prefix, so a stable set across rounds is
    /// both cheaper and faster than per-round reduced profiles (which caused a
    /// full cache miss whenever the profile changed between rounds).
    fn tools_for_request(&self) -> Option<&'static [Tool]> {
        match self.mode {
            RouteMode::Compound | RouteMode::CompoundMini => None,
            _ => Some(self.tools),
        }
    }

    fn record_rate_limit_wait(&mut self) -> bool {
        self.waits += 1;
        if !self.enabled {
            return false;
        }
        self.advance_route()
    }

    fn route_preflight_wait(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        self.advance_route()
    }

    fn advance_route(&mut self) -> bool {
        let next = match self.mode {
            RouteMode::Primary => RouteMode::Fallback,
            // A local coding turn must keep access to local tools. Wait on the
            // fallback instead of ending the task with a tool-free planner.
            RouteMode::Fallback if !self.tools_required && self.compound_enabled => {
                RouteMode::Compound
            }
            RouteMode::Compound if !self.tools_required && self.compound_enabled => {
                RouteMode::CompoundMini
            }
            _ => return false,
        };
        self.mode = next;
        true
    }

    fn route_label(&self, primary: &GroqClient) -> String {
        match self.mode {
            RouteMode::Primary => primary.model().to_string(),
            RouteMode::Fallback => self.fallback_model.clone(),
            RouteMode::Compound => self.compound_model.clone(),
            RouteMode::CompoundMini => self.compound_mini_model.clone(),
        }
    }

    fn is_compound(&self) -> bool {
        matches!(self.mode, RouteMode::Compound | RouteMode::CompoundMini)
    }
}

/// The API may reject a tool call before streaming any assistant text; these errors are worth one automatic retry.
fn is_retryable_groq_stream_error(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    let s_lower = s.to_ascii_lowercase();
    s_lower.contains("tool_use_failed")
        || s_lower.contains("did not match schema")
        || s_lower.contains("tool call validation")
        || s_lower.contains("failed to parse tool call arguments as json")
        || s_lower.contains("invalid json in api stream")
        || s_lower.contains("stream ended before the provider sent data: [done]")
        || is_failed_generation_error(e)
}

fn is_unavailable_model_error(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("model_not_found")
        || message.contains("model_decommissioned")
        || message.contains("does not support tool")
        || (message.contains("model")
            && (message.contains("decommissioned")
                || message.contains("does not exist")
                || message.contains("do not have access")
                || message.contains("403 forbidden")
                || message.contains("api error (403)")))
}

fn is_failed_generation_error(e: &anyhow::Error) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("failed_generation")
        || s.contains("failed to call a function")
        || s.contains("please adjust your prompt")
}

fn should_retry_tool_generation_error(e: &anyhow::Error, content_started: bool) -> bool {
    let unexpected_eof = e
        .to_string()
        .to_ascii_lowercase()
        .contains("stream ended before the provider sent data: [done]");
    is_retryable_groq_stream_error(e)
        && (!content_started || is_failed_generation_error(e) || unexpected_eof)
}

/// Explain an invalid terminal state from an otherwise well-formed stream.
/// A response is complete only when the provider explicitly stopped or returned
/// usable tool calls. In particular, `length` means the generation was cut off.
fn incomplete_completion_reason(
    finish_reason: Option<&str>,
    has_content: bool,
    has_tool_calls: bool,
) -> Option<String> {
    match finish_reason {
        Some("length") => {
            Some("the model exhausted its completion-token budget before finishing".to_string())
        }
        Some("tool_calls") if !has_tool_calls => {
            Some("the provider reported tool_calls but returned no usable tool call".to_string())
        }
        Some("stop") if !has_content && !has_tool_calls => {
            Some("the model stopped without an answer or tool call".to_string())
        }
        None => Some("the provider ended the response without a finish reason".to_string()),
        _ => None,
    }
}

fn is_tool_argument_json_error(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    s.contains("Failed to parse tool call arguments as JSON")
        || s.contains("Invalid JSON in API stream")
        || s.contains("tool/API error payload may be truncated")
}

fn is_context_length_error(e: &anyhow::Error) -> bool {
    let s = e.to_string().to_ascii_lowercase();
    s.contains("context_length_exceeded")
        || s.contains("maximum context length")
        || s.contains("please reduce the length of the messages or completion")
}

#[derive(Default)]
struct ContextRetry {
    budget: Option<u32>,
    rejected: Option<(usize, anyhow::Error)>,
}

impl ContextRetry {
    fn reduce(&mut self, bytes: usize, tokens: u32, retry_cap: u32, error: anyhow::Error) {
        self.budget = Some((tokens / 2).clamp(1, retry_cap.max(1)));
        self.rejected = Some((bytes, error));
    }

    fn check_size(&mut self, bytes: usize) -> Result<()> {
        if let Some((previous, error)) = self.rejected.take() {
            if bytes >= previous {
                return Err(error.context("The remaining task, tool calls, and required context cannot be reduced further. Use a larger-context model or shorten the task"));
            }
            ui::eprintln_status(format!(
                "Retrying with a smaller context ({previous} → {bytes} request bytes)."
            ));
        }
        Ok(())
    }
}

fn is_rate_limit_error(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    s.contains("429 Too Many Requests")
        || s.contains("rate_limit_exceeded")
        || s.contains("Rate limit reached")
}

fn api_error_status_code(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("API error (")?;
    let digits = rest.get(..3)?;
    let boundary = rest.as_bytes().get(3).copied();
    if !matches!(boundary, Some(b' ' | b')')) {
        return None;
    }
    digits.parse().ok()
}

fn is_transient_provider_error(e: &anyhow::Error) -> bool {
    let message = e.to_string();
    if let Some(status) = api_error_status_code(&message) {
        return matches!(status, 408 | 500 | 502 | 503 | 504 | 529);
    }
    if message.starts_with("Stream error:") {
        return true;
    }
    e.chain().any(|cause| {
        cause.downcast_ref::<reqwest::Error>().is_some_and(|err| {
            !err.is_builder()
                && (err.is_connect() || err.is_timeout() || err.is_request() || err.is_body())
        })
    })
}

fn transient_retry_delay(e: &anyhow::Error, retry_number: u32) -> std::time::Duration {
    if let Some(seconds) = parse_retry_after_seconds(&e.to_string()).filter(|s| s.is_finite()) {
        let seconds = seconds.ceil().clamp(1.0, 30.0);
        return std::time::Duration::from_secs(seconds as u64);
    }
    // Short exponential backoff (1s, 2s, 4s, capped at 8s) so transient resets
    // recover quickly without stalling interactive or headless runs.
    let seconds = 1u64 << retry_number.saturating_sub(1).min(3);
    std::time::Duration::from_secs(seconds)
}

fn is_preflight_route_error(e: &anyhow::Error) -> bool {
    e.to_string().contains("preflight_route_required")
}

fn parse_retry_after_seconds(message: &str) -> Option<f64> {
    let marker = "Please try again in ";
    let start = message.find(marker)? + marker.len();
    let suffix = &message[start..];
    let end = suffix
        .char_indices()
        .find_map(|(idx, ch)| (!ch.is_ascii_digit() && ch != '.').then_some(idx))
        .unwrap_or(suffix.len());
    suffix[..end].parse::<f64>().ok()
}

fn rate_limit_retry_delay(e: &anyhow::Error) -> std::time::Duration {
    let seconds = parse_retry_after_seconds(&e.to_string()).unwrap_or(15.0);
    let seconds = seconds.ceil().clamp(1.0, 60.0) + 1.0;
    std::time::Duration::from_secs(seconds as u64)
}

fn rate_limit_resume_prompt(attempt: u32, max_attempts: u32) -> String {
    format!(
        "[Vybrid] The previous API request hit the provider token-per-minute rate limit. This was attempt {attempt} of {max_attempts}. Continue the current task from the latest messages and tool results. Keep the next request concise, avoid re-reading context unless needed, and prefer small tool calls."
    )
}

fn corrective_tool_prompt(e: &anyhow::Error, attempt: u32, max_attempts: u32) -> String {
    if is_failed_generation_error(e) {
        format!(
            "[Vybrid] The provider failed to generate a valid tool call: {e}. This was attempt {attempt} of {max_attempts}. Retry the task now using smaller, simpler tool calls. First inspect with read_file, read_multiple_files, enhanced_grep, cargo_metadata, or rust_project_snapshot as needed. For edits, prefer edit_file with a small exact snippet. Avoid create_multiple_files for large content; split file creation into separate small create_file calls. If the patch is large or multiline-heavy, explain the patch as text instead of calling a tool."
        )
    } else if is_tool_argument_json_error(e) {
        format!(
            "[Vybrid] The API rejected your tool call because its arguments were not valid JSON: {e}. This was attempt {attempt} of {max_attempts}. Retry the task now. If you need to edit or create large/multiline content, split it into smaller tool calls. Do not place raw unescaped multiline text in tool arguments; escape JSON strings correctly, or explain the patch as text instead of calling a tool."
        )
    } else {
        format!(
            "[Vybrid] The API rejected a tool call before the reply could complete: {e}. This was attempt {attempt} of {max_attempts}. Please respond again; use tools only with arguments that match each tool's schema (see descriptions). For enhanced_grep, include `pattern` plus `path`, `file_path`, or `file_paths`."
        )
    }
}

fn has_visible_text(text: &Option<String>) -> bool {
    text.as_ref().is_some_and(|text| !text.is_empty())
}

async fn dismiss_spinner(spinner: &mut Option<ui::SpinnerGuard>) {
    if let Some(mut spinner) = spinner.take() {
        spinner.finish().await;
    }
}

#[cfg(unix)]
fn retain_mesh_draft(
    conversation: &mut Conversation,
    content: &str,
    calls: &[ToolCall],
    count: u8,
) -> Result<()> {
    // A truncated tool request is evidence for the next turn, never an executable message.
    let mut draft = format!("[Incomplete draft {count}. No tools executed.]\n{content}");
    for call in calls {
        draft.push_str(&format!(
            "\nUnsent {} draft: {}",
            call.function.name, call.function.arguments
        ));
    }
    if !content.is_empty() || !calls.is_empty() {
        conversation.add_assistant_message(Message {
            role: "assistant".into(),
            content: Some(crate::tools::output::truncate_utf8_middle(
                &draft,
                2048,
                "unsent draft",
            )),
            tool_calls: None,
            tool_call_id: None,
        });
    }
    anyhow::ensure!(count < 3, mesh::WorkerLimit::Length);
    Ok(())
}

/// Process AI response with streaming and tool calls
async fn process_ai_response(
    client: &mut GroqClient,
    conversation: &mut Conversation,
    tool_runtime: &ToolRuntime,
    depth: u32,
    config: &Config,
    route_state: &mut RouteState,
    turn: &mut TurnState,
) -> Result<()> {
    /// Extra rounds granted each time the user chooses to keep going.
    const ROUND_EXTENSION: u32 = 24;

    // Reaching the round cap is no longer a hard error that throws away the whole
    // turn. The user can extend the budget; otherwise the model is asked for one
    // final tool-free wrap-up so progress so far is summarized instead of lost.
    let mut final_answer_only = false;
    if depth >= turn.max_rounds {
        #[cfg(unix)]
        if mesh::is_subagent() {
            anyhow::bail!(mesh::WorkerLimit::Rounds(turn.max_rounds));
        }
        println!(
            "{}",
            style(format!(
                "Tool loop reached {} rounds without finishing.",
                turn.max_rounds
            ))
            .yellow()
        );
        let extend = turn.interactive
            && Confirm::new()
                .with_prompt(format!(
                    "Let the agent continue for another {ROUND_EXTENSION} tool rounds?"
                ))
                .default(true)
                .interact()
                .unwrap_or(false);
        if extend {
            turn.max_rounds += ROUND_EXTENSION;
        } else {
            final_answer_only = true;
            conversation.add_user_message(
                "[Vybrid] The tool-round limit for this turn was reached. Do not call any more tools. Using the results gathered so far, summarize what was accomplished, what remains unfinished, and the exact next steps to continue.",
            );
            println!(
                "{}",
                style("Asking the model to wrap up without tools...").dim()
            );
        }
    }
    route_state.tools_required = !final_answer_only;

    /// If the API rejects a tool call, retry with a corrective user note. Some providers stream
    /// reasoning before reporting malformed tool JSON, so retry after thinking but before content.
    const MAX_STREAM_ATTEMPTS: u32 = 5;
    const MAX_TRANSIENT_RETRIES: u32 = 3;

    let mut content_started: bool;
    let mut final_content = String::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut rate_limit_note_added = false;
    let mut transient_retries: u32 = 0;
    // Only shrink the request after a genuine context-length rejection. Shrinking on
    // every retry used to rewrite the message prefix, invalidating Groq's prompt
    // cache exactly when rate limits made cached (free) tokens most valuable.
    let mut context_retry = ContextRetry::default();
    let mut tool_window = ToolResultWindow::default();
    let mut compaction_budget_handled = None;
    let mut last_usage: Option<Usage>;
    let mut finish_reason: Option<String>;

    let mut attempt: u32 = 0;
    'stream: loop {
        attempt += 1;

        let mut display = ui::ResponseDisplay::default();
        let mut reasoning = ui::Reasoning::for_attempt();
        content_started = false;
        final_content.clear();
        tool_calls.clear();
        last_usage = None;
        finish_reason = None;

        let route_budget = if route_state.mode == RouteMode::Primary {
            config.context_token_budget
        } else {
            config.retry_context_token_budget
        };
        let request_budget = context_retry
            .budget
            .unwrap_or(route_budget)
            .min(route_budget);

        let request_client = route_state.client_for_request(client);
        let request_tools = if final_answer_only {
            None
        } else {
            route_state.tools_for_request()
        };
        if compaction_budget_handled != Some(request_budget)
            && conversation.estimate_active_tokens() > request_budget
        {
            compaction_budget_handled = Some(request_budget);
            // Bounded summaries, at a compaction boundary only. If a provider is
            // unavailable, the synchronous window still preserves task anchors
            // and complete tool groups.
            let mut compact_spinner = ui::SpinnerGuard::status("compact");
            let before = conversation.estimate_active_tokens();
            let mut outcome = Compaction::Unchanged;
            for _ in 0..3 {
                match turn
                    .compactor
                    .compact(
                        (!pinned_turn(tool_runtime)).then_some(&request_client),
                        conversation,
                        compaction::DEFAULT_FOCUS,
                    )
                    .await
                {
                    Ok(Compaction::Unchanged) => break,
                    Ok(result) => outcome = result,
                    Err(error) => {
                        compact_spinner.finish().await;
                        ui::eprintln_status(format!("Using the recent message window. Could not archive older history: {error:#}"));
                        break;
                    }
                }
                if conversation.estimate_active_tokens() <= request_budget.saturating_mul(3) / 4
                    || matches!(outcome, Compaction::Archived(_))
                {
                    break;
                }
            }
            compact_spinner.finish().await;
            if !matches!(outcome, Compaction::Unchanged) {
                ui::eprintln_status(outcome.status(before, conversation.estimate_active_tokens()));
            }
        }
        let (prepared, tokens) = {
            let mut request_messages =
                request_messages_for_route(conversation, request_budget, route_state);
            let tokens = tool_window.fit(
                &mut request_messages,
                request_budget,
                &tool_runtime.output_store,
            )?;
            (
                request_client.prepare_chat_stream(&request_messages, request_tools)?,
                tokens,
            )
        };
        let request_bytes = prepared.body.len();
        context_retry.check_size(request_bytes)?;
        let mut spinner = Some(ui::SpinnerGuard::thinking());
        #[cfg(unix)]
        let stream = mesh::stream(&request_client, prepared).await;
        #[cfg(not(unix))]
        let stream = request_client.stream_prepared(prepared).await;
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                dismiss_spinner(&mut spinner).await;
                if attempt < MAX_STREAM_ATTEMPTS
                    && is_unavailable_model_error(&e)
                    && route_state.route_preflight_wait()
                {
                    println!(
                        "{}",
                        style(format!(
                            "Groq model unavailable; using {} with local tools.",
                            route_state.route_label(client)
                        ))
                        .yellow()
                    );
                    continue 'stream;
                }
                if is_preflight_route_error(&e) {
                    if route_state.route_preflight_wait() {
                        println!(
                            "{}",
                            style(format!(
                                "Groq preflight would wait; routing next request to {} with compacted context...",
                                route_state.route_label(client)
                            ))
                            .yellow()
                        );
                        continue 'stream;
                    }
                    return Err(e);
                }
                if attempt < MAX_STREAM_ATTEMPTS && is_rate_limit_error(&e) {
                    let delay = rate_limit_retry_delay(&e);
                    let switched_route = route_state.record_rate_limit_wait();
                    if !rate_limit_note_added {
                        conversation.add_user_message(&rate_limit_resume_prompt(
                            attempt,
                            MAX_STREAM_ATTEMPTS,
                        ));
                        rate_limit_note_added = true;
                    }
                    println!(
                        "{}",
                        style(format!(
                            "Rate limit reached — waiting {}s, then retrying...",
                            delay.as_secs()
                        ))
                        .yellow()
                    );
                    if switched_route {
                        println!(
                            "{}",
                            style(format!(
                                "Primary Groq route is rate limited; using {} for this response.",
                                route_state.route_label(client)
                            ))
                            .yellow()
                        );
                        continue 'stream;
                    }
                    let mut wait_spinner = ui::SpinnerGuard::status("rate limit");
                    tokio::time::sleep(delay).await;
                    wait_spinner.finish().await;
                    continue 'stream;
                }
                if attempt < MAX_STREAM_ATTEMPTS && is_context_length_error(&e) {
                    context_retry.reduce(
                        request_bytes,
                        tokens.min(request_budget),
                        config.retry_context_token_budget,
                        e,
                    );
                    continue 'stream;
                }
                if attempt < MAX_STREAM_ATTEMPTS
                    && transient_retries < MAX_TRANSIENT_RETRIES
                    && is_transient_provider_error(&e)
                {
                    transient_retries += 1;
                    let delay = transient_retry_delay(&e, transient_retries);
                    println!(
                        "{}",
                        style(format!(
                            "Transient provider error — retrying in {}s ({transient_retries}/{MAX_TRANSIENT_RETRIES})...",
                            delay.as_secs()
                        ))
                        .yellow()
                    );
                    let mut wait_spinner = ui::SpinnerGuard::status("retrying");
                    tokio::time::sleep(delay).await;
                    wait_spinner.finish().await;
                    continue 'stream;
                }
                return Err(e);
            }
        };

        futures::pin_mut!(stream);

        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    if let Some(usage) = chunk.effective_usage() {
                        last_usage = Some(*usage);
                    }
                    if let Some(choice) = chunk.choices.first() {
                        if let Some(reason) = &choice.finish_reason {
                            finish_reason = Some(reason.clone());
                        }
                        if has_visible_text(&choice.delta.content)
                            || (reasoning.is_none()
                                && has_visible_text(&choice.delta.reasoning_content))
                        {
                            dismiss_spinner(&mut spinner).await;
                        }
                        if let Some(panel) = &mut reasoning {
                            panel.push(&choice.delta);
                        } else if let Some(reasoning) = choice
                            .delta
                            .reasoning_content
                            .as_deref()
                            .filter(|text| !text.is_empty())
                        {
                            print!("{}", display.thinking(reasoning));
                            crate::stdio::flush_stdout();
                        }

                        // Handle content
                        if let Some(content) = choice
                            .delta
                            .content
                            .as_deref()
                            .filter(|text| !text.is_empty())
                        {
                            content_started = true;
                            print!("{}", display.answer(content));
                            crate::stdio::flush_stdout();
                            final_content.push_str(content);
                        }

                        // Handle tool calls
                        if let Some(tc_deltas) = &choice.delta.tool_calls {
                            if !tc_deltas.is_empty() {
                                print!("{}", display.finish());
                                crate::stdio::flush_stdout();
                            }
                            for tc_delta in tc_deltas {
                                while tool_calls.len() <= tc_delta.index {
                                    tool_calls.push(ToolCall {
                                        id: String::new(),
                                        call_type: "function".to_string(),
                                        function: crate::client::groq::FunctionCall {
                                            name: String::new(),
                                            arguments: String::new(),
                                        },
                                    });
                                }

                                if let Some(id) = &tc_delta.id {
                                    tool_calls[tc_delta.index].id.push_str(id);
                                }
                                if let Some(func) = &tc_delta.function {
                                    if let Some(name) = &func.name {
                                        tool_calls[tc_delta.index].function.name.push_str(name);
                                    }
                                    if let Some(args) = &func.arguments {
                                        tool_calls[tc_delta.index]
                                            .function
                                            .arguments
                                            .push_str(args);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    dismiss_spinner(&mut spinner).await;
                    print!("{}", display.finish());
                    println!();
                    if attempt < MAX_STREAM_ATTEMPTS
                        && !content_started
                        && is_context_length_error(&e)
                    {
                        context_retry.reduce(
                            request_bytes,
                            tokens.min(request_budget),
                            config.retry_context_token_budget,
                            e,
                        );
                        continue 'stream;
                    }
                    if attempt < MAX_STREAM_ATTEMPTS
                        && !content_started
                        && is_unavailable_model_error(&e)
                        && route_state.route_preflight_wait()
                    {
                        println!(
                            "{}",
                            style(format!(
                                "Groq model unavailable; using {} with local tools.",
                                route_state.route_label(client)
                            ))
                            .yellow()
                        );
                        continue 'stream;
                    }
                    if attempt < MAX_STREAM_ATTEMPTS && is_rate_limit_error(&e) && !content_started
                    {
                        let delay = rate_limit_retry_delay(&e);
                        let switched_route = route_state.record_rate_limit_wait();
                        if !rate_limit_note_added {
                            conversation.add_user_message(&rate_limit_resume_prompt(
                                attempt,
                                MAX_STREAM_ATTEMPTS,
                            ));
                            rate_limit_note_added = true;
                        }
                        println!(
                            "{}",
                            style(format!(
                                "Rate limit reached mid-stream — waiting {}s, then retrying...",
                                delay.as_secs()
                            ))
                            .yellow()
                        );
                        if switched_route {
                            println!(
                                "{}",
                                style(format!(
                                    "Primary Groq route is still rate limited; using {} for this response.",
                                    route_state.route_label(client)
                                ))
                                .yellow()
                            );
                            continue 'stream;
                        }
                        let mut wait_spinner = ui::SpinnerGuard::status("rate limit");
                        tokio::time::sleep(delay).await;
                        wait_spinner.finish().await;
                        continue 'stream;
                    }
                    if attempt < MAX_STREAM_ATTEMPTS
                        && transient_retries < MAX_TRANSIENT_RETRIES
                        && is_transient_provider_error(&e)
                    {
                        transient_retries += 1;
                        let delay = transient_retry_delay(&e, transient_retries);
                        println!(
                            "{}",
                            style(format!(
                                "Transient provider error mid-stream — retrying in {}s ({transient_retries}/{MAX_TRANSIENT_RETRIES})...",
                                delay.as_secs()
                            ))
                            .yellow()
                        );
                        let mut wait_spinner = ui::SpinnerGuard::status("retrying");
                        tokio::time::sleep(delay).await;
                        wait_spinner.finish().await;
                        continue 'stream;
                    }
                    if attempt < MAX_STREAM_ATTEMPTS
                        && should_retry_tool_generation_error(&e, content_started)
                    {
                        conversation.add_user_message(&corrective_tool_prompt(
                            &e,
                            attempt,
                            MAX_STREAM_ATTEMPTS,
                        ));
                        let retry_message = if content_started && is_failed_generation_error(&e) {
                            "Tool generation failed after partial output — retrying with smaller tool calls..."
                        } else {
                            "Tool call validation failed — retrying with a corrective prompt..."
                        };
                        println!("{}", style(retry_message).yellow());
                        continue 'stream;
                    }
                    return Err(e);
                }
            }
        }

        dismiss_spinner(&mut spinner).await;
        print!("{}", display.finish());
        crate::stdio::flush_stdout();

        if let Some(problem) = incomplete_completion_reason(
            finish_reason.as_deref(),
            !final_content.trim().is_empty(),
            tool_calls
                .iter()
                .any(|tc| !tc.function.name.trim().is_empty()),
        ) {
            if finish_reason.as_deref() == Some("length") {
                #[cfg(unix)]
                if let Some(count) = mesh::record_truncation() {
                    retain_mesh_draft(conversation, &final_content, &tool_calls, count)?;
                    anyhow::ensure!(attempt < MAX_STREAM_ATTEMPTS, "{problem}");
                    conversation.add_user_message("[Vybrid] No tools ran. Continue from the last successful step. Send one complete small tool call (under 40 lines) or a concise handoff.");
                    continue 'stream;
                }
                anyhow::ensure!(
                    attempt < MAX_STREAM_ATTEMPTS,
                    "{problem}. Try a different model or increase VYBRID_MAX_COMPLETION_TOKENS."
                );
                if let Some(model) = turn
                    .recovery
                    .after_limit(
                        config,
                        conversation,
                        request_client.model(),
                        turn.interactive,
                        pinned_turn(tool_runtime),
                    )
                    .await?
                {
                    // Stay on the replacement through follow-up tools. The previous
                    // Groq fallback could point right back at the exhausted model.
                    *client = client.with_model(model).with_rate_limit_wait();
                    route_state.mode = RouteMode::Primary;
                    route_state.enabled = false;
                }
                let note = if final_answer_only {
                    "[Vybrid] Output limit reached. Give a brief final summary of progress and what remains. No tools."
                } else {
                    "[Vybrid] Output limit reached. No tools ran from that response. Continue from the last successful step. Send one small complete tool call, splitting large edits, or give a concise final answer."
                };
                conversation.add_user_message(note);
                continue 'stream;
            }
            if attempt < MAX_STREAM_ATTEMPTS {
                conversation.add_user_message(&format!(
                    "[Vybrid] The prior generation was incomplete because {problem}. Continue the original task now. Do not repeat earlier analysis: make the next necessary tool call immediately, or give a concise final answer if the task is actually complete."
                ));
                println!(
                    "{}",
                    style(format!(
                        "Incomplete model response ({problem}) — retrying..."
                    ))
                    .yellow()
                );
                continue 'stream;
            }
            return Err(anyhow::anyhow!(
                "Model failed to produce a complete response after {MAX_STREAM_ATTEMPTS} attempts: {problem}. Try increasing VYBRID_MAX_COMPLETION_TOKENS or lowering reasoning effort."
            ));
        }

        if let Some(panel) = reasoning {
            panel.commit();
        }
        break 'stream;
    }

    if let Some(usage) = &last_usage {
        ui::print_usage_line(usage, &route_state.route_label(client));
    }

    // Store assistant message
    let assistant_msg = Message {
        role: "assistant".to_string(),
        content: if final_content.is_empty() {
            None
        } else {
            Some(final_content)
        },
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls.clone())
        },
        tool_call_id: None,
    };
    conversation.add_assistant_message(assistant_msg);
    if let Some(memory) = tool_runtime.memory.as_ref() {
        record_latest_memory_message(memory, conversation);
    }

    // Execute tool calls if any. After a final-answer-only round no tools were
    // offered, so any stray tool_calls are ignored rather than recursed on.
    if !tool_calls.is_empty() && !final_answer_only {
        if route_state.is_compound() {
            conversation.add_user_message(
                "[Vybrid] Compound returned tool calls, but local tool execution is disabled for Compound routes. Continue by summarizing the intended next local action for OSS/Qwen.",
            );
            route_state.mode = RouteMode::Fallback;
            Box::pin(process_ai_response(
                client,
                conversation,
                tool_runtime,
                depth + 1,
                config,
                route_state,
                turn,
            ))
            .await?;
            return Ok(());
        }
        ui::print_tool_execution(tool_calls.len());

        let executable: Vec<&ToolCall> = tool_calls
            .iter()
            .filter(|tc| !tc.function.name.is_empty())
            .collect();

        // Rounds made of purely read-only tools (multi-file reads, greps, metadata
        // lookups) run concurrently; anything that mutates state stays sequential.
        let run_concurrently = executable.len() > 1
            && executable
                .iter()
                .all(|tc| is_read_only_tool(&tc.function.name));

        let results: Vec<Result<ToolOutcome>> = if run_concurrently {
            for tool_call in &executable {
                ui::print_tool_call(&tool_call.function.name);
            }
            let mut spinner = ui::SpinnerGuard::running(format!("{} tools", executable.len()));
            let results = futures::future::join_all(executable.iter().map(|tc| {
                execute_tool_outcome(&tc.function.name, &tc.function.arguments, tool_runtime)
            }))
            .await;
            spinner.finish().await;
            results
        } else {
            let mut results = Vec::with_capacity(executable.len());
            for tool_call in &executable {
                ui::print_tool_call(&tool_call.function.name);
                let mut spinner = ui::SpinnerGuard::running(tool_call.function.name.clone());
                let result = execute_tool_outcome(
                    &tool_call.function.name,
                    &tool_call.function.arguments,
                    tool_runtime,
                )
                .await;
                spinner.finish().await;
                results.push(result);
            }
            results
        };

        for (index, (tool_call, result)) in executable.iter().zip(results).enumerate() {
            let wrote = result.as_ref().is_ok_and(ToolOutcome::success)
                && tool_edits_files(&tool_call.function.name, &tool_call.function.arguments);
            turn.edited |= wrote;
            match &result {
                Ok(outcome) => {
                    ui::print_tool_result(&tool_call.function.name, outcome.success());
                    // Show brief output for some tools
                    if tool_call.function.name == "execute_bash_command"
                        || tool_call.function.name == "run_cargo"
                    {
                        let preview: String = outcome
                            .output
                            .lines()
                            .take(5)
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !preview.is_empty() {
                            println!("    {}", style(preview).dim());
                        }
                    }
                }
                Err(e) => {
                    ui::print_tool_result(&tool_call.function.name, false);
                    println!("    {}", style(e.to_string()).red().dim());
                }
            }

            // Add compacted tool result to conversation. The terminal still shows previews, but
            // the model should not carry large repeated tool payloads across every follow-up turn.
            let result_str = result
                .map(|outcome| outcome.output)
                .unwrap_or_else(|e| format!("Error: {}", e));
            // The tool result already has a bounded presentation and exact
            // retrieval location. Do not shorten fresh evidence a second time.
            let mut history_result = result_str;
            // Put the reminder at the transition to verification. It only
            // suggests grouping calls, never runs commands from user text.
            if wrote
                && tool_runtime.interactive_chat
                && index + 1 == executable.len()
                && conversation
                    .latest_task_text()
                    .is_some_and(|task| mentions_multiple_checks(&task))
            {
                history_result.push_str("\n[Vybrid] If multiple independent checks remain, issue their run_cargo calls together in one response. Respect user limits and dependencies.");
            }
            if let Some(nudge) = record_tool_call_repetition(
                &mut turn.repeated_tool_calls,
                &tool_call.function.name,
                &tool_call.function.arguments,
            ) {
                history_result.push_str(&nudge);
            }
            conversation.add_tool_result(&tool_call.id, &history_result);
            if let Some(memory) = tool_runtime.memory.as_ref() {
                record_latest_memory_message(memory, conversation);
            }
        }

        // Intervene once while a writer still has budget for a working change.
        #[cfg(unix)]
        if !turn.edited && depth == 2 && mesh::is_writer() {
            conversation.add_user_message("[Vybrid] Three tool rounds without a write. Use the evidence above to make the smallest safe edit now, or identify the specific blocker.");
        }

        // Get follow-up response (next round shows its own spinner)
        println!();
        Box::pin(process_ai_response(
            client,
            conversation,
            tool_runtime,
            depth + 1,
            config,
            route_state,
            turn,
        ))
        .await?;
    }

    Ok(())
}

fn mentions_multiple_checks(input: &str) -> bool {
    let task = input.to_ascii_lowercase();
    ["cargo check", "cargo test", "cargo clippy"]
        .iter()
        .filter(|command| task.contains(**command))
        .nth(1)
        .is_some()
}

fn request_messages_for_route<'a>(
    conversation: &'a mut Conversation,
    request_budget: u32,
    route_state: &RouteState,
) -> Cow<'a, [Message]> {
    if route_state.is_compound() {
        return Cow::Owned(compound_messages_for_request(conversation, request_budget));
    }
    conversation.messages_for_request_with_budget(request_budget)
}

fn compound_messages_for_request(
    conversation: &mut Conversation,
    request_budget: u32,
) -> Vec<Message> {
    let source = conversation.messages_for_request_with_budget(request_budget);
    let system = source
        .first()
        .filter(|m| m.role == "system")
        .cloned()
        .unwrap_or_else(|| Message {
            role: "system".to_string(),
            content: Some("You are a concise planning assistant.".to_string()),
            tool_calls: None,
            tool_call_id: None,
        });

    let mut transcript = String::new();
    for message in source
        .iter()
        .skip(1)
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let role = message.role.as_str();
        let content = message.content.as_deref().unwrap_or("");
        if content.trim().is_empty() && message.tool_calls.is_none() {
            continue;
        }
        transcript.push_str(&format!("\n\n[{role}]\n"));
        if !content.trim().is_empty() {
            transcript.push_str(content);
        }
        if let Some(tool_calls) = &message.tool_calls {
            let names = tool_calls
                .iter()
                .map(|tc| tc.function.name.as_str())
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>();
            if !names.is_empty() {
                transcript.push_str(&format!("\nTool calls requested: {}", names.join(", ")));
            }
        }
    }

    let max_chars = (request_budget as usize).saturating_mul(4).min(24_000);
    if transcript.chars().count() > max_chars {
        transcript = transcript
            .chars()
            .rev()
            .take(max_chars)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        transcript.insert_str(0, "[Older transcript omitted for Compound route]\n");
    }

    vec![
        system,
        Message {
            role: "user".to_string(),
            content: Some(format!(
                "Vybrid routed this turn to Compound because local tool-calling models were near TPM limits. You do not have access to Vybrid's local filesystem tools in this route.\n\nUse the transcript below to provide a concise planning/summarization response or the next local-tool action Vybrid should take. Do not claim files were edited or commands were run.\n{transcript}"
            )),
            tool_calls: None,
            tool_call_id: None,
        },
    ]
}

fn record_latest_memory_message(memory_store: &MemoryStore, conversation: &Conversation) {
    if let Some(message) = conversation.messages.last() {
        if let Err(e) = memory_store.append_transcript_message(message) {
            eprintln!("{}", style(format!("Memory transcript warning: {e}")).dim());
        }
    }
}

/// Both interactive and headless turns may batch independent reads, searches,
/// and disjoint edits. Cargo jobs stay ordered: one `run_cargo` call keeps the
/// whole round serial, and two cargo jobs must not share `target/`.
fn interactive_batch_hint() -> &'static str {
    "Batch independent reads and searches in one reply (use read_multiple_files for several files, or parallel read_file/enhanced_grep calls). Batch independent edits to separate files together when ready. Wait for results before dependent actions."
}

/// Inject project documentation and the compact memory index into a user message.
fn inject_project_context(
    user_message: &str,
    project_docs: &ProjectDocs,
    memory_store: &MemoryStore,
) -> String {
    let location = project_context::session_location_block();
    let with_location = format!("{location}\n\n---\n\n{user_message}");
    let with_docs = inject_project_docs(&with_location, project_docs);
    match memory_store.context_block() {
        Ok(Some(memory)) => format!("{with_docs}\n\n---\n\n{memory}"),
        Ok(None) | Err(_) => with_docs,
    }
}

/// Inject project documentation context into user message
fn inject_project_docs(user_message: &str, project_docs: &ProjectDocs) -> String {
    const MAX_PROJECT_DOC_CHARS: usize = 8_000;
    let index_hint = if project_index::index_path().exists() {
        "\n\n---\n\nPROJECT INDEX: `index.md` exists at the project root. Read it with `read_project_index` when project navigation is needed."
    } else {
        ""
    };
    match project_docs.read() {
        Ok(Some(docs)) => {
            let docs = if docs.chars().count() > MAX_PROJECT_DOC_CHARS {
                let excerpt: String = docs.chars().take(MAX_PROJECT_DOC_CHARS).collect();
                format!(
                    "{excerpt}\n\n[Project docs truncated: showing first {MAX_PROJECT_DOC_CHARS} chars. Add narrower docs or relevant files when needed.]"
                )
            } else {
                docs
            };
            format!(
                "{}{index_hint}\n\n---\n\nPROJECT CONTEXT:\n{}",
                user_message, docs
            )
        }
        Ok(None) | Err(_) => format!("{user_message}{index_hint}"),
    }
}

/// Keep the prefix stable. Tool schemas carry the argument contracts and
/// explain_rust_diagnostic serves the longer Rust references on demand.
fn build_system_prompt(skills: &SkillRegistry) -> String {
    let mut prompt = crate::rust_agent_reference::RUST_AGENT_PROMPT.to_owned();
    let available = skills.prompt_block();
    if !available.is_empty() {
        prompt.push_str("\n\nBefore acting on a matching skill, read its instructions with read_file at the listed location. Resolve its scripts and assets relative to its directory.\n");
        prompt.push_str(&available);
    }
    prompt
}

/// Show available tools
fn show_available_tools() {
    println!();
    println!("{}", style("Available Tools:").cyan().bold());
    println!("{}", style("─".repeat(40)).dim());

    let tools = get_all_tools();
    for tool in tools {
        // Truncate description for display
        let desc: String = tool
            .function
            .description
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        println!(
            "  {} - {}",
            style(&tool.function.name).yellow(),
            style(&desc).dim()
        );
    }

    println!();
}

/// Show help
fn show_help() {
    println!();
    println!("{}", style("Vybrid Commands:").cyan().bold());
    println!("{}", style("─".repeat(40)).dim());
    println!("  Enter sends. Shift+Enter, Alt+Enter or Ctrl+J adds a line in chat.");
    println!("  {}  - Exit Vybrid", style("exit, quit").yellow());
    println!(
        "  {} - Initialize a Git repository in the current directory",
        style("/gitinit").yellow()
    );
    println!(
        "  {} - Start five Vybrid workers under Primary with UT and Rust Analyzer",
        style("/mesh [task]").yellow()
    );
    println!(
        "  {} - Attach to this checkout’s active mesh from a second terminal",
        style("/control").yellow()
    );
    println!(
        "  {} - Monitor and control the active mesh",
        style("/dash").yellow()
    );
    println!(
        "  {} - Ask Primary a question during a mesh",
        style("/chat <message>").yellow()
    );
    println!(
        "  {} - Cancel the task or close the mesh",
        style("/mesh cancel|stop").yellow()
    );
    println!(
        "  {}       - Enter persistent shell mode",
        style("!").yellow()
    );
    println!(
        "  {}    - Execute single shell command",
        style("!<cmd>").yellow()
    );
    println!(
        "  {} - Change Vybrid's working directory (syncs tools + AI context)",
        style("!cd <path>").yellow()
    );
    println!(
        "  {} - Add file to conversation",
        style("/add <path>").yellow()
    );
    println!(
        "  {}       - Show current directory",
        style("/pwd").yellow()
    );
    println!(
        "  {}     - List available AI tools",
        style("/tools").yellow()
    );
    println!(
        "  {}       - Start new conversation",
        style("/new").yellow()
    );
    println!("  {}     - Clear screen", style("clear").yellow());
    println!("  {}      - Show this help", style("/help").yellow());
    println!(
        "  {}     - Menu (Groq / OpenRouter / LM Studio / SerpAPI / Rust LSP)",
        style("/menu").yellow()
    );
    println!(
        "  {}      - Show or refresh compact project index",
        style("/index").yellow()
    );
    println!(
        "  {}  - Toggle the last turn's reasoning panel (Ctrl+O)",
        style("/reasoning").yellow()
    );
    println!(
        "  {}  - Show or set thinking level: /thinking low|medium|high|default",
        style("/thinking").yellow()
    );
    println!();
    println!("{}", style("Project Docs Commands:").cyan().bold());
    println!("{}", style("─".repeat(40)).dim());
    println!(
        "  {}           - Show current project docs",
        style("/docs").yellow()
    );
    println!(
        "  {}  - Add docs from a file",
        style("/docs add <file>").yellow()
    );
    println!(
        "  {}          - Read docs interactively",
        style("/docs read").yellow()
    );
    println!(
        "  {}         - Clear project docs",
        style("/docs clear").yellow()
    );
    println!();
    println!("{}", style("Skills Commands:").cyan().bold());
    println!("{}", style("─".repeat(40)).dim());
    println!(
        "  {}           - List loaded skills",
        style("/skills").yellow()
    );
    println!(
        "  {}     - Rescan skill directories",
        style("/skills reload").yellow()
    );
    println!(
        "  {}       - Show skill search paths",
        style("/skills path").yellow()
    );
    println!(
        "  {}  - Load a skill into the conversation",
        style("/skill:<name> [args]").yellow()
    );
    println!(
        "  {}  - Load a skill (alias)",
        style("/skills load <name> [args]").yellow()
    );
    println!();
    println!("{}", style("Context Commands:").cyan().bold());
    println!("{}", style("─".repeat(40)).dim());
    println!(
        "  {}  - Summarize older messages to free context",
        style("/compact [focus]").yellow()
    );
    println!();
    println!("{}", style("Lifecycle Commands:").cyan().bold());
    println!("{}", style("─".repeat(40)).dim());
    println!(
        "  {}  - Implement, run the gates, verify independently, then accept or reject",
        style("/ut <task>").yellow()
    );
    println!(
        "  {}  - Run the gates and launch a fresh verifier subagent on uncommitted changes",
        style("/review [requirements]").yellow()
    );
    println!();
}

fn handle_thinking_command(input: &str, config: &mut Config, client: &mut Option<GroqClient>) {
    let parts: Vec<&str> = input.split_whitespace().collect();
    let model = config.active_model_id();

    match parts.get(1).map(|s| s.to_ascii_lowercase()) {
        None => {
            let configured = config
                .reasoning_effort
                .as_deref()
                .unwrap_or("default (provider)");
            let active = crate::config::effective_reasoning_effort(
                &model,
                config.reasoning_effort.as_deref(),
            )
            .unwrap_or("not sent");
            let supported = if crate::config::model_supports_thinking_levels(&model) {
                "yes"
            } else {
                "no"
            };
            println!();
            println!("{}", style("Thinking level").cyan().bold());
            println!("{}", style("─".repeat(40)).dim());
            println!("  Model:      {}", model);
            println!("  Configured: {}", configured);
            println!("  Active:     {}", active);
            println!("  Supported:  {}", supported);
            println!(
                "  {}",
                style("Use /thinking low|medium|high or /thinking default").dim()
            );
            println!();
        }
        Some(level) => match level.as_str() {
            "low" | "medium" | "high" | "default" => {
                let effort = if level == "default" {
                    None
                } else {
                    Some(level.as_str())
                };
                match config.set_reasoning_effort(effort) {
                    Ok(()) => {
                        *client = config.build_chat_client();
                        let indicator = crate::config::format_thinking_indicator(
                            &model,
                            config.reasoning_effort.as_deref(),
                        );
                        println!(
                            "{}",
                            style(format!(
                                "Thinking level updated — {indicator} (model: {model})"
                            ))
                            .green()
                        );
                        if config.reasoning_effort.is_some()
                            && crate::config::effective_reasoning_effort(
                                &model,
                                config.reasoning_effort.as_deref(),
                            )
                            .is_none()
                        {
                            ui::print_error(
                                "This model may not support low/medium/high thinking; requests will use the provider default.",
                            );
                        }
                    }
                    Err(e) => ui::print_error(&format!("{}", e)),
                }
            }
            _ => ui::print_error(
                "Usage: /thinking [low|medium|high|default] — run /thinking alone to show status",
            ),
        },
    }
}

fn handle_index_command(input: &str) {
    let parts: Vec<&str> = input.split_whitespace().collect();
    match parts.get(1).copied() {
        None | Some("show") => match project_index::read_project_index() {
            Ok(content) => {
                println!();
                println!("{}", style("Project Index").cyan().bold());
                println!("{}", style("─".repeat(40)).dim());
                println!("{}", content);
                println!();
            }
            Err(e) => ui::print_error(&format!("Failed to read project index: {e}")),
        },
        Some("refresh") | Some("generate") => match project_index::generate_project_index(true) {
            Ok(msg) => println!("{}", style(msg).green()),
            Err(e) => ui::print_error(&format!("Failed to generate project index: {e}")),
        },
        Some("path") => println!("{}", project_index::index_path().display()),
        Some(other) => {
            ui::print_error(&format!("Unknown /index subcommand: '{other}'"));
            println!("Available subcommands: show, refresh, path");
        }
    }
}

/// Handle /docs commands
fn handle_docs_command(input: &str, project_docs: &ProjectDocs) {
    let parts: Vec<&str> = input.splitn(3, ' ').collect();

    match parts.get(1).map(|s| s.to_lowercase()).as_deref() {
        None | Some("show") | Some("") => {
            // Show current docs
            match project_docs.read() {
                Ok(Some(content)) => {
                    println!();
                    println!("{}", style("Current Project Documentation:").cyan().bold());
                    println!("{}", style("─".repeat(40)).dim());
                    println!("{}", content);
                    println!();
                }
                Ok(None) => {
                    println!("{}", style("No project documentation found.").dim());
                    println!("Create one with: {}", style("/docs read").yellow());
                    println!("Or add from file: {}", style("/docs add <file>").yellow());
                }
                Err(e) => {
                    ui::print_error(&format!("Failed to read project docs: {}", e));
                }
            }
        }
        Some("add") => {
            // Add docs from a file
            if let Some(path) = parts.get(2) {
                match tools::file_ops::read_file(path) {
                    Ok(content) => match project_docs.add(&content) {
                        Ok(_) => {
                            println!(
                                "{}",
                                style(format!(
                                    "Added documentation from '{}' to project docs",
                                    path
                                ))
                                .green()
                            );
                        }
                        Err(e) => {
                            ui::print_error(&format!("Failed to add docs: {}", e));
                        }
                    },
                    Err(e) => {
                        ui::print_error(&format!("Failed to read '{}': {}", path, e));
                    }
                }
            } else {
                println!("{}", style("Usage: /docs add <file>").dim());
            }
        }
        Some("read") => {
            // Read docs interactively
            println!();
            println!(
                "{}",
                style("Enter project documentation (empty line to finish):")
                    .cyan()
                    .bold()
            );
            println!("{}", style("─".repeat(40)).dim());

            let mut lines = Vec::new();
            loop {
                print!("> ");
                crate::stdio::flush_stdout();

                let mut line = String::new();
                match io::stdin().read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if line.trim().is_empty() {
                            break;
                        }
                        lines.push(line.trim_end().to_string());
                    }
                    Err(e) => {
                        ui::print_error(&format!("Input error: {}", e));
                        break;
                    }
                }
            }

            if lines.is_empty() {
                println!("{}", style("No documentation entered.").dim());
                return;
            }

            let content = lines.join("\n");
            match project_docs.add(&content) {
                Ok(_) => {
                    println!("{}", style("Project documentation saved.").green());
                }
                Err(e) => {
                    ui::print_error(&format!("Failed to save docs: {}", e));
                }
            }
        }
        Some("clear") => {
            // Clear docs
            match project_docs.clear() {
                Ok(_) => {
                    println!("{}", style("Project documentation cleared.").green());
                }
                Err(e) => {
                    ui::print_error(&format!("Failed to clear docs: {}", e));
                }
            }
        }
        Some(unknown) => {
            println!(
                "{}",
                style(format!("Unknown /docs subcommand: '{}'", unknown)).red()
            );
            println!("Available subcommands: show, add, read, clear");
        }
    }
}

fn handle_skills_command(
    input: &str,
    skill_registry: &mut SkillRegistry,
    conversation: &mut Conversation,
) {
    let parts: Vec<&str> = input.split_whitespace().collect();
    match parts.get(1).map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("list") | Some("") => {
            println!();
            println!("{}", style("Available Skills:").cyan().bold());
            println!("{}", style("─".repeat(40)).dim());
            if skill_registry.skills().is_empty() {
                println!("{}", style("No skills found.").dim());
                println!(
                    "Add skills to {} or .vybrid/skills/ (see /skills path).",
                    dirs::home_dir()
                        .map(|h| h.join(".vybrid/skills").display().to_string())
                        .unwrap_or_else(|| "~/.vybrid/skills".to_string())
                );
            } else {
                for skill in skill_registry.skills() {
                    let hidden = if skill.disable_model_invocation {
                        " (user-only)"
                    } else {
                        ""
                    };
                    let active =
                        conversation.has_context_snapshot(&format!("skill:{}", skill.name));
                    let name = if active {
                        style(&skill.name).yellow().bold()
                    } else {
                        style(&skill.name)
                    };
                    let status = if active { " (active)" } else { "" };
                    println!(
                        "  {}{} — {}{}",
                        name,
                        style(status).yellow(),
                        skill.description,
                        style(hidden).dim()
                    );
                    println!("    {}", style(skill.path.display().to_string()).dim());
                }
            }
            println!();
        }
        Some("reload") => {
            skill_registry.rescan();
            conversation.set_system_prompt(&build_system_prompt(skill_registry));
            println!(
                "{}",
                style(format!(
                    "Reloaded {} skill(s).",
                    skill_registry.skills().len()
                ))
                .green()
            );
        }
        Some("path") => {
            println!();
            println!("{}", style("Skill search paths:").cyan().bold());
            println!("{}", style("─".repeat(40)).dim());
            for path in SkillRegistry::discovery_paths() {
                let status = if path.exists() { "exists" } else { "missing" };
                println!("  {} ({})", path.display(), style(status).dim());
            }
            println!(
                "{}",
                style("Copy example skills from vybrid-rust/skills/ into ~/.vybrid/skills/ or .vybrid/skills/.").dim()
            );
            println!();
        }
        Some("load") => {
            let name = parts.get(2).unwrap_or(&"").to_string();
            if name.is_empty() {
                println!("{}", style("Usage: /skills load <name> [args]").dim());
                return;
            }
            let args = parts.get(3..).map(|p| p.join(" "));
            handle_skill_load_by_name(&name, args.as_deref(), skill_registry, conversation);
        }
        Some(unknown) => {
            println!(
                "{}",
                style(format!("Unknown /skills subcommand: '{unknown}'")).red()
            );
            println!("Available subcommands: list, reload, path, load");
        }
    }
}

fn handle_skill_load_command(
    skill_input: &str,
    skill_registry: &SkillRegistry,
    conversation: &mut Conversation,
) {
    let mut parts = skill_input.splitn(2, ' ');
    let name = parts.next().unwrap_or("").trim();
    let args = parts.next().map(str::trim);
    if name.is_empty() {
        println!("{}", style("Usage: /skill:<name> [args]").dim());
        return;
    }
    handle_skill_load_by_name(name, args, skill_registry, conversation);
}

fn handle_skill_load_by_name(
    name: &str,
    user_args: Option<&str>,
    skill_registry: &SkillRegistry,
    conversation: &mut Conversation,
) {
    match skill_registry.load_body(name, user_args) {
        Ok(body) => {
            let location = skill_registry
                .get(name)
                .map(|skill| skill.path.display().to_string())
                .unwrap_or_default();
            conversation.set_context_snapshot(
                &format!("skill:{name}"),
                &format!("[Skill: {name}]\nLocation: {location}\nResolve relative paths from the skill directory.\n\n{body}"),
            );
            println!(
                "{}",
                style(format!("Skill '{name}' is active in this conversation.")).yellow()
            );
        }
        Err(e) => ui::print_error(&format!("{e}")),
    }
}

async fn handle_compact_command(
    input: &str,
    client: Option<&GroqClient>,
    conversation: &mut Conversation,
    compactor: &mut Compactor,
) -> Result<()> {
    let focus = input
        .strip_prefix("/compact")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(compaction::DEFAULT_FOCUS);
    let before = conversation.estimate_active_tokens();
    let mut spinner = ui::SpinnerGuard::status("compact");
    let result = compactor.compact(client, conversation, focus).await;
    spinner.finish().await;
    println!(
        "{}",
        result?.status(before, conversation.estimate_active_tokens())
    );
    Ok(())
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn interactive_chat_does_not_ask_to_batch_cargo_check_and_test() {
        let hint = interactive_batch_hint();
        assert!(hint.contains("Batch independent reads and searches"));
        assert!(hint.contains("Wait for results before dependent actions"));
        assert!(!hint.contains("cargo check"));
        assert!(!hint.contains("cargo test"));
    }

    #[test]
    fn context_retry_requires_a_strictly_smaller_wire_request() {
        let mut retry = ContextRetry::default();
        retry.reduce(
            10_000,
            900,
            18_000,
            anyhow::anyhow!("context_length_exceeded"),
        );
        assert_eq!(retry.budget, Some(450));
        retry.check_size(5_000).unwrap();
        retry.reduce(
            5_000,
            450,
            18_000,
            anyhow::anyhow!("context_length_exceeded"),
        );
        assert_eq!(retry.budget, Some(225));
        let error = retry.check_size(5_000).unwrap_err();
        assert!(format!("{error:#}").contains("context_length_exceeded"));
    }

    #[tokio::test]
    async fn context_rejections_shrink_real_requests_until_generation_succeeds() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let error =
                r#"{"error":{"message":"Input too long","code":"context_length_exceeded"}}"#;
            let mut sizes = vec![];
            for (status, body) in [
                ("400 Bad Request", error.to_owned()),
                ("200 OK", format!("data: {error}\n\n")),
                ("200 OK", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into()),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut length: Option<usize> = None;
                loop {
                    let mut line = String::new();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" { break; }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") { length = Some(value.trim().parse().unwrap()); }
                    }
                }
                let mut request = vec![0; length.unwrap()];
                socket.read_exact(&mut request).await.unwrap();
                sizes.push(request.len());
                let json: serde_json::Value = serde_json::from_slice(&request).unwrap();
                assert_eq!(json["messages"].as_array().unwrap().last().unwrap()["tool_call_id"], "call_1");
                let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
            sizes
        });
        let root =
            std::env::temp_dir().join(format!("vybrid-context-retry-{}", uuid::Uuid::new_v4()));
        let rt = ToolRuntime {
            output_store: tools::output::ToolOutputStore::new(&root),
            ..Default::default()
        };
        let mut config = Config::load_in(root.clone(), false).unwrap();
        config.max_tool_rounds = 4;
        config.context_token_budget = 36_000;
        config.retry_context_token_budget = 18_000;
        let mut turn = TurnState::new(&config);
        let mut route = RouteState::new(false, String::new(), String::new(), String::new(), false);
        let mut c = Conversation::new("system");
        c.add_task_message("Read the file.");
        c.add_assistant_message(Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                call_type: "function".into(),
                function: client::groq::FunctionCall {
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"data.txt"}"#.into(),
                },
            }]),
            tool_call_id: None,
        });
        c.add_tool_result("call_1", &"evidence ".repeat(30_000));
        let mut client = GroqClient::new(
            "test".into(),
            format!("http://{addr}/v1"),
            "test".into(),
            Default::default(),
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            process_ai_response(&mut client, &mut c, &rt, 0, &config, &mut route, &mut turn),
        )
        .await
        .unwrap()
        .unwrap();
        let sizes = server.await.unwrap();
        assert!(sizes.windows(2).all(|pair| pair[0] > pair[1]), "{sizes:?}");
        assert_eq!(
            c.messages.last().unwrap().content.as_deref(),
            Some("Recovered")
        );
        assert_eq!(
            std::fs::read_dir(root.join("tool-results"))
                .unwrap()
                .count(),
            1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changing_project_rebinds_user_and_tool_memory_to_one_session() {
        let root = std::env::temp_dir().join(format!("vybrid-rebind-{}", uuid::Uuid::new_v4()));
        let mut store =
            MemoryStore::with_project_root(root.join("old-project"), root.join("messages"), "old");
        let mut runtime = ToolRuntime {
            memory: Some(store.clone()),
            ..Default::default()
        };
        let mut c = Conversation::new("system");
        c.add_task_message("before-switch");
        record_latest_memory_message(&store, &c);
        let old_path = store.transcript_path();
        sync_session_after_directory_change(&mut store, &mut runtime);
        let tools = runtime.memory.as_ref().unwrap();
        assert_ne!(store.transcript_path(), old_path);
        assert_eq!(store.transcript_path(), tools.transcript_path());
        c.add_task_message("after-switch user");
        record_latest_memory_message(&store, &c);
        c.add_assistant_message(Message {
            role: "assistant".into(),
            content: Some("after-switch assistant".into()),
            tool_calls: None,
            tool_call_id: None,
        });
        record_latest_memory_message(tools, &c);
        c.add_tool_result("call", "after-switch tool result");
        record_latest_memory_message(tools, &c);
        let found = tools.search_transcripts("after-switch", true, 10).unwrap();
        for role in ["user", "assistant", "tool result"] {
            assert!(found.contains(&format!("after-switch {role}")));
        }
        assert!(!found.contains("before-switch"));
        assert!(!std::fs::read_to_string(old_path)
            .unwrap()
            .contains("after-switch"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_model_availability_errors_trigger_model_fallback() {
        for message in [
            "API error: model_not_found",
            "model_decommissioned",
            "API error (403): model permission denied",
            "This model does not support tools",
            "The model has been decommissioned and is no longer supported",
            "The model does not exist or you do not have access to it",
        ] {
            assert!(is_unavailable_model_error(&anyhow::anyhow!(message)));
        }
        for message in [
            "API error (401): invalid API key",
            "429 rate limit",
            "invalid tool arguments",
            "Rate limit on model: used 403 tokens",
        ] {
            assert!(!is_unavailable_model_error(&anyhow::anyhow!(message)));
        }
    }

    #[test]
    fn local_tool_turns_never_fall_back_to_a_tool_free_route() {
        let mut route = RouteState::new(
            true,
            "fallback".into(),
            "compound".into(),
            "mini".into(),
            true,
        );
        assert!(route.advance_route());
        assert_eq!(route.mode, RouteMode::Fallback);
        assert!(!route.advance_route());
        assert!(route.tools_for_request().is_some());
        route.tools_required = false;
        assert!(route.advance_route());
        assert_eq!(route.mode, RouteMode::Compound);
        assert!(route.tools_for_request().is_none());
    }

    #[test]
    fn parses_groq_retry_after_seconds() {
        let message = r#"API error (429 Too Many Requests): {"error":{"message":"Rate limit reached for model `openai/gpt-oss-120b` on tokens per minute (TPM): Limit 250000, Used 224739, Requested 88828. Please try again in 15.256079999s. ","type":"tokens","code":"rate_limit_exceeded"}}"#;

        assert_eq!(parse_retry_after_seconds(message), Some(15.256079999));
    }

    #[test]
    fn recognizes_rate_limit_errors() {
        let err = anyhow::anyhow!("API error (429 Too Many Requests): rate_limit_exceeded");

        assert!(is_rate_limit_error(&err));
    }

    #[test]
    fn recognizes_failed_generation_errors() {
        let err = anyhow::anyhow!(
            "Failed to call a function. Please adjust your prompt. See 'failed_generation' for more details."
        );

        assert!(is_failed_generation_error(&err));
        assert!(is_retryable_groq_stream_error(&err));
    }

    #[test]
    fn failed_generation_prompt_prefers_smaller_tool_calls() {
        let err = anyhow::anyhow!(
            "Failed to call a function. Please adjust your prompt. See 'failed_generation' for more details."
        );
        let prompt = corrective_tool_prompt(&err, 2, 5);

        assert!(prompt.contains("failed to generate a valid tool call"));
        assert!(prompt.contains("read_file"));
        assert!(prompt.contains("edit_file"));
        assert!(prompt.contains("create_multiple_files"));
    }

    #[test]
    fn retries_failed_generation_after_content_started() {
        let err = anyhow::anyhow!(
            "Failed to call a function. Please adjust your prompt. See 'failed_generation' for more details."
        );

        assert!(should_retry_tool_generation_error(&err, true));
    }

    #[test]
    fn does_not_retry_schema_error_after_content_started() {
        let err = anyhow::anyhow!(
            "Tool call validation failed: parameters for tool read_file did not match schema"
        );

        assert!(!should_retry_tool_generation_error(&err, true));
        assert!(should_retry_tool_generation_error(&err, false));
    }

    #[test]
    fn retries_unexpected_stream_eof_even_after_partial_content() {
        let err = anyhow::anyhow!("Stream ended before the provider sent data: [DONE]");

        assert!(should_retry_tool_generation_error(&err, true));
        assert!(!is_transient_provider_error(&err));
    }

    #[test]
    fn transient_provider_errors_match_retryable_statuses_and_reject_client_errors() {
        for retryable in [
            "API error (408 Request Timeout): timed out",
            "API error (500 Internal Server Error): boom",
            "API error (502 Bad Gateway): Connection reset by peer",
            "API error (503 Service Unavailable): overloaded",
            "API error (504 Gateway Timeout): upstream timed out",
            "API error (529 <unknown status code>): overloaded",
            "API error (503): overloaded",
            "Stream error: connection reset by peer",
        ] {
            assert!(
                is_transient_provider_error(&anyhow::anyhow!("{retryable}")),
                "expected retryable: {retryable}"
            );
        }

        for non_retryable in [
            "API error (400 Bad Request): upstream 502 mentioned in text",
            "API error (401 Unauthorized): invalid API key",
            "API error (403 Forbidden): denied",
            "API error (404 Not Found): missing",
            "API error (422 Unprocessable Entity): invalid schema",
            "API error (429 Too Many Requests): rate limit",
            "API error (5000): malformed code",
            "Failed to serialize chat request",
        ] {
            assert!(
                !is_transient_provider_error(&anyhow::anyhow!("{non_retryable}")),
                "expected non-retryable: {non_retryable}"
            );
        }

        let plain = anyhow::anyhow!("API error (502 Bad Gateway): reset");
        assert_eq!(
            transient_retry_delay(&plain, 1),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            transient_retry_delay(&plain, 2),
            std::time::Duration::from_secs(2)
        );
        assert_eq!(
            transient_retry_delay(&plain, 3),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            transient_retry_delay(&plain, 4),
            std::time::Duration::from_secs(8)
        );
        let hinted =
            anyhow::anyhow!("API error (503 Service Unavailable): busy Please try again in 2.2s.");
        assert_eq!(
            transient_retry_delay(&hinted, 1),
            std::time::Duration::from_secs(3)
        );
        let huge_hint =
            anyhow::anyhow!("API error (503 Service Unavailable): busy Please try again in 120s.");
        assert_eq!(
            transient_retry_delay(&huge_hint, 1),
            std::time::Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn transient_5xx_and_stream_errors_retry_without_mutating_conversation() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut payloads = Vec::new();
            for (status, body) in [
                (
                    "502 Bad Gateway",
                    r#"{"error":{"message":"proxy error: Connection reset by peer"}}"#.to_owned(),
                ),
                (
                    "200 OK",
                    "data: {\"error\":{\"code\":503,\"message\":\"Provider temporarily overloaded\"}}\n\n"
                        .to_owned(),
                ),
                (
                    "200 OK",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                        .to_owned(),
                ),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut length: Option<usize> = None;
                loop {
                    let mut line = String::new();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = Some(value.trim().parse().unwrap());
                        }
                    }
                }
                let mut request = vec![0; length.unwrap()];
                socket.read_exact(&mut request).await.unwrap();
                let json: serde_json::Value = serde_json::from_slice(&request).unwrap();
                payloads.push(json["messages"].clone());
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
            payloads
        });

        let root = std::env::temp_dir().join(format!("vybrid-5xx-retry-{}", uuid::Uuid::new_v4()));
        let rt = ToolRuntime {
            output_store: tools::output::ToolOutputStore::new(&root),
            ..Default::default()
        };
        let mut config = Config::load_in(root.clone(), false).unwrap();
        config.max_tool_rounds = 4;
        let mut turn = TurnState::new(&config);
        let mut route = RouteState::new(false, String::new(), String::new(), String::new(), false);
        let mut c = Conversation::new("system");
        c.add_task_message("Check status.");
        let mut client = GroqClient::new(
            "test".into(),
            format!("http://{addr}/v1"),
            "test".into(),
            Default::default(),
        );

        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            process_ai_response(&mut client, &mut c, &rt, 0, &config, &mut route, &mut turn),
        )
        .await
        .unwrap()
        .unwrap();

        let payloads = server.await.unwrap();
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[0], payloads[1]);
        assert_eq!(payloads[1], payloads[2]);
        assert_eq!(
            c.messages.last().and_then(|m| m.content.as_deref()),
            Some("Recovered")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn client_4xx_errors_fail_without_retry_and_persistent_502_stops_at_limit() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        async fn run_against(
            status: &'static str,
            extra_headers: &'static str,
        ) -> (Result<()>, usize) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let count = Arc::new(AtomicUsize::new(0));
            let server_count = Arc::clone(&count);
            let server = tokio::spawn(async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    server_count.fetch_add(1, Ordering::SeqCst);
                    let mut socket = BufReader::new(socket);
                    let mut length: Option<usize> = None;
                    loop {
                        let mut line = String::new();
                        if socket.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((key, value)) = line.split_once(':') {
                            if key.eq_ignore_ascii_case("content-length") {
                                length = value.trim().parse().ok();
                            }
                        }
                    }
                    if let Some(len) = length {
                        let mut request = vec![0; len];
                        let _ = socket.read_exact(&mut request).await;
                    }
                    let body = r#"{"error":{"message":"failed"}}"#;
                    let reply = format!(
                        "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.get_mut().write_all(reply.as_bytes()).await;
                }
            });

            let root =
                std::env::temp_dir().join(format!("vybrid-err-limit-{}", uuid::Uuid::new_v4()));
            let rt = ToolRuntime {
                output_store: tools::output::ToolOutputStore::new(&root),
                ..Default::default()
            };
            let config = Config::load_in(root.clone(), false).unwrap();
            let mut turn = TurnState::new(&config);
            let mut route =
                RouteState::new(false, String::new(), String::new(), String::new(), false);
            let mut c = Conversation::new("system");
            c.add_task_message("Check status.");
            let mut client = GroqClient::new(
                "test".into(),
                format!("http://{addr}/v1"),
                "test".into(),
                Default::default(),
            );
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                process_ai_response(&mut client, &mut c, &rt, 0, &config, &mut route, &mut turn),
            )
            .await
            .unwrap();
            server.abort();
            let _ = std::fs::remove_dir_all(&root);
            (outcome, count.load(Ordering::SeqCst))
        }

        let (auth_err, auth_hits) = run_against("401 Unauthorized", "").await;
        assert!(auth_err.unwrap_err().to_string().contains("401"));
        assert_eq!(auth_hits, 1);

        let (gateway_err, gateway_hits) =
            run_against("502 Bad Gateway", "Retry-After: 0\r\n").await;
        assert!(gateway_err.unwrap_err().to_string().contains("502"));
        assert_eq!(gateway_hits, 4);
    }

    #[test]
    fn token_limit_is_never_a_successful_terminal_state() {
        let blank = incomplete_completion_reason(Some("length"), false, false);
        let partial = incomplete_completion_reason(Some("length"), true, false);

        assert!(blank.unwrap().contains("token budget"));
        assert!(partial.unwrap().contains("token budget"));
    }

    #[test]
    fn blank_stop_and_empty_tool_terminal_states_are_incomplete() {
        assert!(incomplete_completion_reason(Some("stop"), false, false).is_some());
        assert!(incomplete_completion_reason(Some("tool_calls"), false, false).is_some());
    }

    #[test]
    fn normal_answer_and_tool_call_terminal_states_are_complete() {
        assert!(incomplete_completion_reason(Some("stop"), true, false).is_none());
        assert!(incomplete_completion_reason(Some("tool_calls"), false, true).is_none());
    }

    #[test]
    fn missing_finish_reason_is_incomplete_even_with_content() {
        assert!(incomplete_completion_reason(None, true, false).is_some());
    }

    #[test]
    fn repeated_read_only_calls_get_a_nudge_on_third_run() {
        let mut seen = std::collections::HashMap::new();
        let args = r#"{"file_path":"src/main.rs"}"#;

        assert!(record_tool_call_repetition(&mut seen, "read_file", args).is_none());
        assert!(record_tool_call_repetition(&mut seen, "read_file", args).is_none());
        let nudge = record_tool_call_repetition(&mut seen, "read_file", args);

        assert!(nudge.is_some());
        assert!(nudge.unwrap().contains("Do not repeat"));
    }

    #[test]
    fn different_arguments_are_not_repetitions() {
        let mut seen = std::collections::HashMap::new();

        for i in 0..5 {
            let args = format!(r#"{{"file_path":"src/file{i}.rs"}}"#);
            assert!(record_tool_call_repetition(&mut seen, "read_file", &args).is_none());
        }
    }

    #[test]
    fn mutating_calls_reset_repetition_tracking() {
        let mut seen = std::collections::HashMap::new();
        let args = r#"{"subcommand":"check"}"#;

        assert!(record_tool_call_repetition(&mut seen, "run_cargo", args).is_none());
        assert!(record_tool_call_repetition(&mut seen, "run_cargo", args).is_none());
        // run_cargo is mutating, so the map is cleared every time and a third
        // identical invocation (a legitimate compile/fix loop) is never flagged.
        assert!(record_tool_call_repetition(&mut seen, "run_cargo", args).is_none());
        assert!(seen.is_empty());

        let read_args = r#"{"file_path":"src/main.rs"}"#;
        assert!(record_tool_call_repetition(&mut seen, "read_file", read_args).is_none());
        assert!(record_tool_call_repetition(&mut seen, "read_file", read_args).is_none());
        // A mutation between reads makes a re-read legitimate again.
        assert!(record_tool_call_repetition(&mut seen, "edit_file", "{}").is_none());
        assert!(record_tool_call_repetition(&mut seen, "read_file", read_args).is_none());
    }

    #[test]
    fn compound_messages_end_with_user_and_drop_tool_roles() {
        let mut conversation = Conversation::new("system");
        conversation.add_user_message("please inspect");
        conversation.add_tool_result("call-1", "tool output");

        let messages = compound_messages_for_request(&mut conversation, 8_000);

        assert_eq!(messages.last().unwrap().role, "user");
        assert!(!messages.iter().any(|m| m.role == "tool"));
    }

    #[test]
    fn project_context_injects_memory_index_without_topic_or_transcript_contents() {
        let root = std::env::temp_dir().join(format!(
            "vybrid-main-memory-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let memory_dir = root.join(".vybrid").join("memory");
        std::fs::create_dir_all(memory_dir.join("topics")).unwrap();
        std::fs::write(
            memory_dir.join("MEMORY.md"),
            "- routing => topics/routing.md\n",
        )
        .unwrap();
        std::fs::write(memory_dir.join("topics").join("routing.md"), "topic secret").unwrap();

        let memory_store =
            MemoryStore::with_project_root(&root, root.join("messages"), "test-session");
        memory_store
            .append_transcript_message(&Message {
                role: "assistant".to_string(),
                content: Some("transcript secret".to_string()),
                tool_calls: None,
                tool_call_id: None,
            })
            .unwrap();

        let context = inject_project_context("inspect routing", &ProjectDocs::new(), &memory_store);

        assert!(context.contains("MEMORY INDEX"));
        assert!(context.contains("topics/routing.md"));
        assert!(!context.contains("topic secret"));
        assert!(!context.contains("transcript secret"));

        let _ = std::fs::remove_dir_all(root);
    }
}
