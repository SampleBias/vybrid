//! `vybrid run`: one task without prompts, with a JSON run report.
//! The interface is documented in `evals/headless-run-contract.md`.

use crate::cli::RunArgs;
use crate::config::Config;
use crate::conversation::Conversation;
use crate::lifecycle::{self, Decision, LifecycleReport};
use crate::lsp::RustLspManager;
use crate::memory::MemoryStore;
use crate::project_docs::ProjectDocs;
use crate::role::AgentRole;
use crate::skills::SkillRegistry;
use crate::tools::executor::ToolRuntime;
use crate::tools::output::ToolOutputStore;
use crate::{
    build_system_prompt, menu, metrics, run_turn, ui, ut, ProjectMemory, TurnContext, TurnOptions,
};
use console::style;
use serde::Serialize;
use std::io::{IsTerminal, Read};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

pub(crate) const EXIT_USAGE: u8 = 2;
const EXIT_BLOCKED: u8 = 3;

#[derive(Serialize)]
struct RunReport<'a> {
    schema: u32,
    task_id: &'a str,
    role: &'a str,
    provider: &'a str,
    model: &'a str,
    status: &'a str,
    error: Option<&'a str>,
    final_message: Option<&'a str>,
    elapsed_ms: u64,
    /// This process plus every verifier process it started.
    tokens_all_agents: u64,
    ledger: &'a metrics::Ledger,
    lifecycle: Option<&'a LifecycleReport>,
}

pub(crate) async fn run(config: Config, args: RunArgs) -> ExitCode {
    match run_task(config, args).await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("vybrid run: {message}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn read_task(task: Option<String>) -> Result<String, String> {
    let task = match task {
        Some(task) => task,
        None if std::io::stdin().is_terminal() => String::new(),
        None => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("could not read the task from stdin: {error}"))?;
            text
        }
    };
    let task = task.trim();
    if task.is_empty() {
        return Err("no task given; pass it as an argument or on stdin".into());
    }
    Ok(task.to_owned())
}

/// Find out before any model request whether the report can be written, by
/// creating and removing a file next to it.
fn check_report_path(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Err(std::io::Error::other("it is a directory"));
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut probe = path.as_os_str().to_owned();
    probe.push(format!(".{}.probe", uuid::Uuid::new_v4()));
    std::fs::write(&probe, b"")?;
    std::fs::remove_file(&probe)
}

/// Run the task. `Err` is a usage or configuration problem found before or
/// after the agent ran; agent failures are reported through the exit code.
async fn run_task(mut config: Config, args: RunArgs) -> Result<ExitCode, String> {
    let task = read_task(args.task)?;
    // Nobody answers a headless run, so no tool command may wait on this
    // process's standard input.
    crate::tools::detach_child_stdin();
    if let Some(path) = &args.report {
        check_report_path(path).map_err(|error| {
            format!(
                "the run report cannot be written to {}: {error}",
                path.display()
            )
        })?;
    }
    let settings = lifecycle::Settings::from_env()?;
    let role = args.role;
    if args.model.is_some() || role == AgentRole::Verifier {
        // A model named for this run, and the verifier's model, must not be rerouted.
        config.groq_jev_routing = false;
        config.jev_routing = false;
    }
    if let Some(model) = args.model {
        config.override_active_model(model);
    }
    let provider = config.llm_provider.as_env_value();
    let client = config.build_chat_client().ok_or_else(|| {
        format!("the {provider} provider is not configured; start `vybrid` and use /menu")
    })?;

    let started = Instant::now();
    let task_id = uuid::Uuid::new_v4().to_string();
    let rust_lsp = RustLspManager::new(
        config.rust_lsp_command.clone(),
        config.rust_lsp_root.clone(),
    );
    let project_docs = ProjectDocs::new();
    // The verifier gets a fresh context: no project memory, documentation or skills.
    let (memory_store, system_prompt) = match role {
        AgentRole::Implementer => (
            Some(MemoryStore::new(config.messages_dir.clone())),
            build_system_prompt(&SkillRegistry::discover()),
        ),
        AgentRole::Verifier => (None, lifecycle::VERIFIER_SYSTEM_PROMPT.to_owned()),
    };
    if role == AgentRole::Implementer && config.rust_lsp_enabled {
        rust_lsp
            .start_at_launch(
                config.rust_lsp_command.clone(),
                menu::resolve_rust_lsp_root(&config),
            )
            .await;
    }
    let review_ctx = (role == AgentRole::Implementer && !args.ut).then(|| {
        std::sync::Arc::new(crate::tools::review::ReviewContext::new(
            config.vybrid_dir.join("evidence"),
            config.active_model_id(),
            &settings,
        ))
    });
    let mut conversation = Conversation::new(&system_prompt);
    let mut tool_runtime = ToolRuntime {
        rust_lsp: Some(rust_lsp.clone()),
        memory: memory_store.clone(),
        file_read_cache: Default::default(),
        output_store: ToolOutputStore::new(config.progress_dir.clone()),
        task_id: None,
        role,
        interactive_chat: false,
        review: review_ctx.clone(),
        ut_managed: args.ut,
    };
    println!(
        "{}",
        style(format!(
            "vybrid run: {} on {}",
            role.as_str(),
            config.active_model_id()
        ))
        .dim()
    );

    let options = TurnOptions {
        interactive: false,
        max_rounds: args.max_rounds,
    };
    let mut ctx = TurnContext {
        config: &config,
        conversation: &mut conversation,
        tool_runtime: &mut tool_runtime,
        project: memory_store.as_ref().map(|store| ProjectMemory {
            docs: &project_docs,
            store,
        }),
    };
    let (ledger, model, error, lifecycle_report) = if args.ut {
        let run = ut::run(&mut ctx, &client, &task, options, &settings).await;
        ut::print_report(&run.report);
        (run.ledger, run.model, run.agent_error, Some(run.report))
    } else {
        if let Some(review_ctx) = review_ctx.as_ref() {
            let root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            review_ctx.begin_turn(&root, &task).await;
        }
        let turn = run_turn(&mut ctx, &client, &task, options).await;
        let error = turn.result.err().map(|error| format!("{error:#}"));
        if let Some(message) = &error {
            ui::print_error(&format!("AI error: {message}"));
        } else if role == AgentRole::Implementer {
            let last_reply = ctx
                .conversation
                .messages
                .last()
                .filter(|message| message.role == "assistant")
                .and_then(|message| message.content.clone());
            ut::post_turn_checks(
                &mut ctx,
                &settings,
                turn.edited,
                false,
                last_reply.as_deref(),
            )
            .await;
        }
        (turn.ledger, turn.model, error, None)
    };
    println!();
    if let Err(error) = rust_lsp.disconnect().await {
        ui::print_error(&format!("Rust LSP did not shut down cleanly: {error:#}"));
    }

    let final_message = conversation
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .and_then(|message| message.content.as_deref());
    let verifier_tokens = lifecycle_report
        .as_ref()
        .map_or(0, |report| report.verifier_tokens)
        + review_ctx.as_ref().map_or(0, |ctx| ctx.verifier_tokens());
    let report = RunReport {
        schema: 1,
        task_id: &task_id,
        role: role.as_str(),
        provider,
        model: &model,
        status: if error.is_some() {
            "error"
        } else {
            "completed"
        },
        error: error.as_deref(),
        final_message,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        tokens_all_agents: ledger.total_tokens + verifier_tokens,
        ledger: &ledger,
        lifecycle: lifecycle_report.as_ref(),
    };
    if let Some(path) = &args.report {
        lifecycle::write_json_atomic(path, &report).map_err(|error| {
            format!(
                "the run report could not be written to {}: {error:#}",
                path.display()
            )
        })?;
    }

    Ok(
        match (
            lifecycle_report.as_ref().map(|report| report.decision),
            &error,
        ) {
            (Some(Decision::Accept), _) | (None, None) => ExitCode::SUCCESS,
            (Some(Decision::Reject), _) | (None, Some(_)) => ExitCode::FAILURE,
            (Some(Decision::Blocked), _) => ExitCode::from(EXIT_BLOCKED),
        },
    )
}
