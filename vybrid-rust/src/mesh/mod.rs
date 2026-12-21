//! Local mesh. Primary owns the checkout, LSP and model client. Each terminal
//! owns its conversation and runs the same non-interactive turn as the CLI.
mod chat;
mod control;
mod dashboard;
mod files;
mod input;
mod launch;
mod operator;
mod plan;
mod pool;
mod session;
mod verifier;
mod wire;
mod worker;
mod workspace;

use crate::client::groq::{GroqClient, PreparedChatStream, StreamChunk, Tool};
use crate::config::{Config, LlmProvider};
use crate::tools::executor::{self, ToolOutcome, ToolRuntime};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{pin::Pin, sync::Arc};

use control::Board;
pub(crate) use launch::supervise_cargo;
pub(crate) use operator::attach;
use plan::Assignment;
pub(crate) use plan::{IntegrationGap, Task};
pub(crate) use session::run;
pub(crate) use verifier::entry as verify;
pub(crate) use worker::entry;

const COUNT: usize = 5;

#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkerLimit {
    #[error("Three completion limits in this assignment. Split the work into smaller edits before retrying.")]
    Length,
    #[error("Reached {0} tool rounds. Continue from the current files with smaller steps.")]
    Rounds(u32),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Selection {
    provider: String,
    endpoint: String,
    model: String,
    reasoning: Option<String>,
    completion: u32,
    temperature: f32,
    context: u32,
    retry_context: u32,
    max_rounds: u32,
    service_tier: String,
    capacity: usize,
}

impl Selection {
    fn from_config(config: &Config) -> Result<Self> {
        let (_, endpoint, model) = config
            .effective_chat_client_params()
            .context("select a provider and model in /menu before starting a mesh")?;
        let url = reqwest::Url::parse(&endpoint).context("invalid provider endpoint")?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "mesh requires an HTTP(S) endpoint without embedded credentials or query parameters"
        );
        ensure!(!model.trim().is_empty(), "select a model in /menu");
        let capacity = match std::env::var("VYBRID_MESH_CONCURRENCY") {
            Ok(s) => s
                .parse::<usize>()
                .context("VYBRID_MESH_CONCURRENCY must be 1 through 5")?,
            Err(_) => {
                if config.llm_provider == crate::LlmProvider::LmStudio {
                    1
                } else {
                    COUNT
                }
            }
        };
        ensure!(
            (1..=COUNT).contains(&capacity),
            "VYBRID_MESH_CONCURRENCY must be 1 through 5"
        );
        Ok(Self {
            capacity,
            provider: config.llm_provider.as_env_value().to_owned(),
            endpoint,
            model,
            reasoning: config.reasoning_effort.clone(),
            completion: config.max_completion_tokens,
            temperature: config.temperature,
            context: config.context_token_budget,
            retry_context: config.retry_context_token_budget,
            max_rounds: config.max_tool_rounds,
            service_tier: config.groq_service_tier.clone(),
        })
    }

    fn apply(&self, config: &mut Config) -> Result<()> {
        config.llm_provider =
            LlmProvider::parse(&self.provider).context("unknown mesh provider")?;
        config.override_active_model(self.model.clone());
        config.groq_jev_routing = false;
        config.jev_routing = false;
        config.compound_enabled = false;
        config.rust_lsp_enabled = true;
        config.reasoning_effort.clone_from(&self.reasoning);
        config.max_completion_tokens = self.completion;
        config.temperature = self.temperature;
        config.context_token_budget = self.context;
        config.retry_context_token_budget = self.retry_context;
        config.max_tool_rounds = self.max_rounds;
        config.groq_service_tier.clone_from(&self.service_tier);
        if config.llm_provider == LlmProvider::LmStudio {
            config.lm_studio_base_url.clone_from(&self.endpoint);
        }
        Ok(())
    }
}

#[derive(Clone)]
enum Actor {
    Primary(Arc<Task>),
    Chat,
    Worker(worker::Remote),
}

tokio::task_local! {
    static ACTOR: Actor;
}

pub(crate) fn active() -> bool {
    ACTOR.try_with(|_| ()).is_ok()
}

pub(crate) fn is_subagent() -> bool {
    ACTOR
        .try_with(|actor| matches!(actor, Actor::Worker(remote) if !remote.verifier))
        .unwrap_or(false)
}

pub(crate) fn is_writer() -> bool {
    ACTOR
        .try_with(|actor| matches!(actor, Actor::Worker(remote) if remote.writer && !remote.handoff_only && !remote.verifier))
        .unwrap_or(false)
}

pub(crate) fn record_truncation() -> Option<u8> {
    ACTOR
        .try_with(|actor| match actor {
            Actor::Worker(worker) if !worker.verifier => Some(
                worker
                    .truncations
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1,
            ),
            _ => None,
        })
        .ok()
        .flatten()
}

pub(crate) fn tools(default: &'static [Tool]) -> &'static [Tool] {
    ACTOR
        .try_with(|actor| match actor {
            Actor::Primary(_) => workspace::primary_tools(),
            Actor::Chat => &[],
            Actor::Worker(remote) if remote.handoff_only => &[],
            Actor::Worker(remote) if remote.verifier => verifier::tools(),
            Actor::Worker(remote) => workspace::tools(remote.writer),
        })
        .unwrap_or(default)
}

pub(crate) async fn execute_tool_outcome(
    name: &str,
    args: &str,
    runtime: &ToolRuntime,
) -> Result<ToolOutcome> {
    match ACTOR.try_with(Clone::clone) {
        Ok(Actor::Worker(remote)) => remote.tool(name, args, runtime).await,
        Ok(Actor::Chat) => {
            anyhow::bail!("Primary chat is advisory. Use mesh commands to control workers.")
        }
        Ok(Actor::Primary(task)) => {
            let started = std::time::Instant::now();
            let result = task.tool(None, name, args, runtime).await;
            let label = if workspace::primary_tools()
                .iter()
                .any(|t| t.function.name == name)
            {
                name
            } else {
                "denied tool"
            };
            crate::metrics::tool(
                runtime.task_id.as_deref(),
                label,
                started,
                result.as_ref().is_ok_and(ToolOutcome::success),
                result.as_ref().map_or(0, |o| o.output.len()),
            );
            result
        }
        Err(_) => executor::execute_tool_outcome(name, args, runtime).await,
    }
}

/// Interrupt only the response future. Its request metrics must be dropped
/// before run_turn finishes the ledger, even when Primary is cancelled.
pub(crate) async fn supervise_response(
    response: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    if matches!(ACTOR.try_with(Clone::clone), Ok(Actor::Chat)) {
        return tokio::time::timeout(std::time::Duration::from_secs(120), response)
            .await
            .context("Primary chat timed out")?;
    }
    let Ok(Actor::Primary(task)) = ACTOR.try_with(Clone::clone) else {
        return response.await;
    };
    tokio::select! {
        _ = task.ctrl.cancel.cancelled() => anyhow::bail!("task cancelled"),
        result = tokio::time::timeout(std::time::Duration::from_secs(600), response) =>
            result.context("Primary turn timed out")?,
    }
}

type ChatStream = Pin<Box<dyn futures::Stream<Item = Result<StreamChunk>> + Send>>;

pub(crate) async fn stream(
    client: &GroqClient,
    prepared: PreparedChatStream,
) -> Result<ChatStream> {
    match ACTOR.try_with(Clone::clone) {
        Ok(Actor::Worker(remote)) => remote.stream(prepared).await,
        Ok(Actor::Primary(task)) => {
            use futures::StreamExt;
            let (budget, permit) = task.request_slot().await?;
            let mut stream = client.stream_prepared(prepared).await?;
            Ok(Box::pin(async_stream::stream! {
                let _permit = permit;
                let _budget = budget;
                while let Some(chunk) = stream.next().await { yield chunk; }
            }))
        }
        Ok(Actor::Chat) => client.stream_prepared(prepared).await,
        Err(_) => client.stream_prepared(prepared).await,
    }
}

fn redact(config: &Config, text: &str) -> String {
    let mut result = text.to_owned();
    for key in [
        &config.groq_api_key,
        &config.openrouter_api_key,
        &config.lm_studio_api_key,
        &config.serpapi_key,
    ]
    .into_iter()
    .flatten()
    {
        if !key.is_empty() && key != "lm-studio" {
            result = result.replace(key, "[redacted]");
        }
    }
    result
}

fn clean(text: &str, max: usize) -> String {
    text.chars()
        .take(max)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn reply(conversation: &crate::Conversation) -> Result<&str> {
    conversation
        .messages
        .last()
        .filter(|m| m.role == "assistant")
        .and_then(|m| m.content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("missing final response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::role::AgentRole;
    use control::Controls;
    use std::time::Duration;

    fn config(root: &std::path::Path, provider: LlmProvider) -> Config {
        let mut config = Config::load_in(root.into(), false).unwrap();
        config.llm_provider = provider;
        config.groq_api_key = Some("test-credential".into());
        config.openrouter_api_key = Some("test-credential".into());
        config.lm_studio_api_key = Some("test-credential".into());
        config.lm_studio_base_url = "http://localhost:11111/custom/v1".into();
        config.groq_jev_routing = true;
        config.jev_routing = true;
        config.compound_enabled = true;
        config.override_active_model("openai/gpt-oss-120b".into());
        config.max_completion_tokens = 973;
        config.reasoning_effort = Some("low".into());
        config
    }

    #[test]
    fn pin_round_trip_preserves_each_request_shape_without_keys_or_routing() {
        for provider in [
            LlmProvider::Groq,
            LlmProvider::OpenRouter,
            LlmProvider::LmStudio,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let primary = config(dir.path(), provider);
            let pin = Selection::from_config(&primary).unwrap();
            let payload = serde_json::to_string(&pin).unwrap();
            assert!(!payload.contains("test-credential"));
            let pin: Selection = serde_json::from_str(&payload).unwrap();
            let mut worker = Config::load_in(dir.path().join("worker"), false).unwrap();
            pin.apply(&mut worker).unwrap();
            assert!(
                worker.groq_api_key.is_none()
                    && worker.openrouter_api_key.is_none()
                    && worker.lm_studio_api_key.is_none()
            );
            assert!(!worker.jev_enabled() && !worker.compound_enabled);
            assert!(worker.rust_lsp_enabled);
            assert_eq!(worker.llm_provider, provider);
            assert_eq!(worker.active_model_id(), primary.active_model_id());
            assert_eq!(
                pin.endpoint,
                primary.effective_chat_client_params().unwrap().1
            );
            let local = GroqClient::new(
                String::new(),
                pin.endpoint.clone(),
                pin.model.clone(),
                worker.request_tuning(),
            );
            let remote = primary.build_chat_client().unwrap();
            assert!(remote.matches_selection(&pin.model, &pin.endpoint, &worker.request_tuning()));
            assert!(!remote.matches_selection(
                &pin.model,
                "https://example.invalid",
                &worker.request_tuning()
            ));
            for tools in [
                workspace::tools(true),
                workspace::tools(false),
                verifier::tools(),
            ] {
                let left = local.prepare_chat_stream(&[], Some(tools)).unwrap().body;
                let right = remote.prepare_chat_stream(&[], Some(tools)).unwrap().body;
                assert_eq!(left, right);
                let value: serde_json::Value = serde_json::from_str(&left).unwrap();
                assert_eq!(value["model"], "openai/gpt-oss-120b");
                let key = if provider == LlmProvider::Groq {
                    "max_completion_tokens"
                } else {
                    "max_tokens"
                };
                assert_eq!(value[key], 973);
                assert_eq!(value["reasoning_effort"], "low");
            }
        }
        let mut names: Vec<_> = verifier::tools()
            .iter()
            .map(|t| t.function.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["read_file", "read_multiple_files", "run_cargo"]);
        assert!(verifier::tools().iter().all(|t| AgentRole::Verifier
            .tools()
            .iter()
            .any(|v| t.function.name == v.function.name)));
    }

    #[test]
    fn a_fast_blocker_is_announced_even_when_all_workers_just_came_online() {
        let dir = tempfile::tempdir().unwrap();
        let pin = Selection::from_config(&config(dir.path(), LlmProvider::Groq)).unwrap();
        let board = Board::new(pin, dir.path().into());
        let before = board.view();
        board.update(|view| {
            view.busy = true;
            for worker in &mut view.workers {
                worker.set(control::Status::Idle, "Connected");
            }
            view.workers[0].set(control::Status::Blocked, "Need a decision");
        });
        let notice = session::announcement(&before, &board.view()).unwrap();
        assert!(notice.contains("Need a decision"), "{notice}");
        assert!(notice.contains("5/5 online"), "{notice}");
    }

    #[test]
    fn credential_bearing_endpoints_are_not_exposed_to_workers() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path(), LlmProvider::LmStudio);
        for url in [
            "http://user:pass@localhost:1234/v1",
            "http://localhost/v1?api_key=test",
            "file:///tmp/api",
        ] {
            config.lm_studio_base_url = url.into();
            assert!(Selection::from_config(&config).is_err());
        }
    }

    #[test]
    fn chat_keeps_blockers_and_dependencies_with_long_assignments() {
        let dir = tempfile::tempdir().unwrap();
        let pin = Selection::from_config(&config(dir.path(), LlmProvider::Groq)).unwrap();
        let mut view = Board::new(pin, dir.path().into()).view();
        for worker in &mut view.workers {
            worker.assignment = Some(Assignment {
                id: worker.slot,
                title: "Inspect".into(),
                instructions: "x".repeat(4096),
                files: vec![],
                depends_on: if worker.slot == 4 { vec![3] } else { vec![] },
                evidence: "y".repeat(4096),
                done_when: "z".repeat(4096),
            });
        }
        view.workers[2].set(control::Status::Blocked, "Need a smaller change");
        let state = chat::live_context(&view, "", "Latest handoff");
        let bounded = crate::tools::output::truncate_utf8_middle(&state, 16_384, "mesh state");
        for text in [
            "Need a smaller change",
            "assignment 4 depends on [3]",
            "Latest handoff",
        ] {
            assert!(bounded.contains(text));
        }
    }

    #[test]
    fn a_late_stop_cannot_overwrite_a_terminal_mesh_phase() {
        let dir = tempfile::tempdir().unwrap();
        let pin = Selection::from_config(&config(dir.path(), LlmProvider::Groq)).unwrap();
        let board = Board::new(pin, dir.path().into());
        let (ctrl, _) = Controls::new(board.clone());
        board.update(|v| v.busy = true);
        ctrl.stop();
        assert!(board.view().phase.starts_with("Cancelling"));
        board.update(|v| {
            v.busy = false;
            v.phase = "Cancelled".into();
        });
        ctrl.stop();
        assert_eq!(board.view().phase, "Cancelled");
    }

    #[tokio::test]
    async fn guide_resumes_a_drained_pause_and_watchdog_only_expires_parked_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let pin = Selection::from_config(&config(dir.path(), LlmProvider::Groq)).unwrap();
        let board = Board::new(pin.clone(), dir.path().into());
        board.reset("test", pin, 2);
        let (ctrl, _) = Controls::new(board.clone());
        let at = |seconds| board.view().progress + Duration::from_secs(seconds);
        board.phase("Implementing");
        assert!(!ctrl.watchdog(at(119)));
        assert!(ctrl.watchdog(at(120)));
        assert!(!board.view().alert.is_empty());
        let permit = ctrl.permit().await.unwrap();
        board.update(|v| v.paused = true);
        assert!(!ctrl.watchdog(at(601)));
        drop(permit);
        assert!(ctrl.watchdog(board.view().paused_since.unwrap() + Duration::from_secs(60)));
        assert!(ctrl.guide(1, "smaller edits"));
        assert!(board.view().alert.is_empty());
        drop(ctrl.try_permit().unwrap().unwrap());
        board.phase("Waiting for guidance, retry or reassignment");
        assert!(ctrl.watchdog(at(600)));
        assert!(ctrl.cancel.is_cancelled() && board.view().stalled);
    }

    #[tokio::test]
    async fn pause_drains_inflight_operations_and_cancellation_wakes_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let pin = Selection::from_config(&config(dir.path(), LlmProvider::Groq)).unwrap();
        let board = Board::new(pin, dir.path().into());
        let (ctrl, _) = Controls::new(board.clone());
        let permit = ctrl.permit().await.unwrap();
        ctrl.guide(0, "team");
        ctrl.guide(1, "private");
        assert!(ctrl.guidance(1).contains("private") && !ctrl.guidance(2).contains("private"));
        assert!(ctrl.guidance(2).contains("team"));
        board.update(|v| v.paused = true);
        assert!(board.view().state().starts_with("Pausing"));
        drop(permit);
        assert_eq!(board.view().state(), "Paused");
        assert!(
            tokio::time::timeout(Duration::from_millis(10), ctrl.permit())
                .await
                .is_err()
        );
        let task = ctrl.clone();
        let waiting = tokio::spawn(async move { task.permit().await });
        ctrl.stop();
        assert!(waiting.await.unwrap().is_err());
    }
}
