//! The fresh headless verifier has no provider key and receives no worker
//! transcript or user guidance. Only its model requests use the shared broker.
use super::wire::{Event, Identity, Link, TICKET};
use super::{pool, worker, workspace, Actor, Task, ACTOR};
use crate::cli::RunArgs;
use crate::lifecycle::{self, ReviewRecord, VerifierJob};
use crate::{metrics, AgentRole, Config, Tool, ToolOutcome, ToolRuntime};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;
use tokio::net::{UnixListener, UnixStream};

fn identity() -> Identity {
    Identity {
        session: "verifier".into(),
        slot: 0,
        generation: 0,
    }
}

pub(super) fn tools() -> &'static [Tool] {
    static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
        // The verifier has its own read-only Cargo contract, independent of worker tools.
        AgentRole::Verifier.tools().iter()
            .filter(|t| matches!(t.function.name.as_str(), "read_file" | "read_multiple_files" | "run_cargo"))
            .cloned()
            .map(|mut tool| {
                if tool.function.name == "run_cargo" {
                    tool.function.description = r#"Only targeted tests in this checkout. Use {"subcommand":"test","extra_args":["module::case"]} or {"subcommand":"test","extra_args":["--test","cli"]}."#.into();
                    tool.function.parameters = serde_json::json!({
                        "type":"object","additionalProperties":false,
                        "properties":{
                            "subcommand":{"type":"string","enum":["test"]},
                            "package":{"type":"string"},
                            "extra_args":{"type":"array","minItems":1,"items":{"type":"string"}}
                        },
                        "required":["subcommand","extra_args"]
                    });
                }
                tool
            }).collect()
    });
    &TOOLS
}

pub(super) async fn tool(name: &str, raw: &str, runtime: &ToolRuntime) -> Result<ToolOutcome> {
    ensure!(
        tools().iter().any(|t| t.function.name == name),
        "tool unavailable to the mesh verifier"
    );
    AgentRole::Verifier
        .check_call(name, raw)
        .map_err(anyhow::Error::msg)?;
    let mut args: Value = serde_json::from_str(raw)?;
    let root = std::env::current_dir()?;
    let output = match name {
        "read_file" => {
            workspace::read_one(
                &root,
                args["file_path"].as_str().context("missing path")?,
                &args,
                None,
            )
            .await?
        }
        "read_multiple_files" => {
            let paths = args["file_paths"].as_array().context("missing paths")?;
            ensure!((1..=8).contains(&paths.len()), "expected 1 to 8 paths");
            let mut contents = Vec::new();
            for path in paths {
                contents.push(
                    workspace::read_one(&root, path.as_str().context("missing path")?, &args, None)
                        .await?,
                );
            }
            contents.join("\n\n")
        }
        "run_cargo" => {
            workspace::target_test(&mut args, &root)?;
            return crate::tools::executor::execute_tool_outcome(name, &args.to_string(), runtime)
                .await;
        }
        _ => bail!("tool unavailable to the mesh verifier"),
    };
    Ok(ToolOutcome {
        output,
        exit_status: None,
    })
}

pub(crate) async fn entry(path: PathBuf, args: RunArgs) -> Result<ExitCode> {
    ensure!(
        args.role == AgentRole::Verifier && !args.ut,
        "invalid mesh verifier"
    );
    let ticket = std::env::var(TICKET)?;
    let mut link = Link::new(UnixStream::connect(&path).await?, identity());
    link.send(
        0,
        Event::Hello {
            ticket,
            cwd: std::env::current_dir()?.canonicalize()?,
        },
    )
    .await?;
    let Event::Select(pin) = link.receive(0).await? else {
        bail!("missing verifier model")
    };
    ensure!(
        args.model.as_ref() == Some(&pin.model),
        "unexpected verifier model"
    );
    let mut config = Config::load_in(
        path.parent()
            .context("invalid verifier socket")?
            .join("review"),
        false,
    )?;
    pin.apply(&mut config)?;
    // Headless config validation expects a nonempty key. All model traffic goes
    // through the authenticated link and this placeholder never leaves the process.
    config.groq_api_key = Some("mesh".into());
    config.openrouter_api_key = Some("mesh".into());
    link.send(0, Event::Selected(pin)).await?;
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let remote = worker::Remote {
        tx,
        writer: false,
        verifier: true,
        handoff_only: false,
        truncations: Default::default(),
    };
    let run = ACTOR.scope(Actor::Worker(remote), crate::headless::run(config, args));
    let supervised = crate::process_tree::CANCELLATION.scope(link.lost.clone(), run);
    tokio::select! {
        code=crate::stdio::QUIET.scope((), supervised)=>Ok(code),
        result=worker::drive(&mut link,1,rx)=>{result?;bail!("verifier stopped")}
    }
}

impl Task {
    pub(crate) async fn review(&self, job: VerifierJob<'_>) -> ReviewRecord {
        let path = self
            .pool
            .roots
            .runtime
            .path()
            .join(format!("review-{}.sock", uuid::Uuid::new_v4()));
        let listener = match UnixListener::bind(&path) {
            Ok(socket) => socket,
            Err(error) => {
                return ReviewRecord::not_started(
                    error.to_string(),
                    job.implementer_model,
                    job.model,
                )
            }
        };
        let _permit = match self.ctrl.permit().await {
            Ok(permit) => permit,
            Err(e) => {
                return ReviewRecord::not_started(e.to_string(), job.implementer_model, job.model)
            }
        };
        let ticket = uuid::Uuid::new_v4().to_string();
        let metrics = metrics::TaskMetrics::new();
        self.ctrl.board.phase("Fresh verifier");
        let review = lifecycle::run_verifier_with(job, |command| {
            command.env_clear();
            for key in [
                "HOME",
                "USER",
                "PATH",
                "LANG",
                "CARGO_HOME",
                "RUSTUP_HOME",
                "RUSTUP_TOOLCHAIN",
                "CARGO_NET_OFFLINE",
                "CARGO_TARGET_DIR",
                "TMPDIR",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
                .env("VYBRID_MESH_VERIFIER", &path)
                .env(TICKET, &ticket)
                .env("TOKIO_WORKER_THREADS", "2");
        });
        let mut observed_tools = metrics::Ledger::default();
        let broker = async {
            let (socket, _) = listener.accept().await?;
            ensure!(
                socket.peer_cred()?.uid() == self.pool.roots.runtime.path().metadata()?.uid(),
                "invalid verifier peer"
            );
            let mut link = Link::new(socket, identity());
            let Event::Hello { ticket: key, cwd } = link.receive(0).await? else {
                bail!("missing verifier registration")
            };
            ensure!(
                ticket == key && cwd == self.pool.roots.cargo,
                "verifier registration mismatch"
            );
            pool::handshake(&mut link, self.pin.clone()).await?;
            while let Ok(event) = link.receive(1).await {
                match event {
                    Event::Model { messages, tools } => {
                        self.model(&link, 1, None, messages, tools, &metrics.id)
                            .await?;
                    }
                    Event::ToolReport {
                        name,
                        success,
                        bytes,
                        elapsed_ms,
                    } => {
                        let label = if tools().iter().any(|t| t.function.name == name) {
                            name.as_str()
                        } else {
                            "denied tool"
                        };
                        observed_tools.record_tool(label, success, bytes, u128::from(elapsed_ms));
                        link.send(1, Event::Output(String::new())).await?;
                    }
                    _ => bail!("unexpected verifier event"),
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::pin!(review);
        let mut record = tokio::select! {
            record=&mut review=>record,
            result=broker=>{
                let mut record=review.await;
                if let Err(e)=result { record.review=lifecycle::Review::blocked(self.safe(&e.to_string(),300)); }
                record
            }
        };
        let mut ledger = metrics.finish(record.review.verdict != lifecycle::Verdict::Blocked);
        ledger.merge(&observed_tools);
        record.tokens = ledger.total_tokens;
        self.ctrl.board.update(|v| {
            v.verifier_tokens += record.tokens;
            v.ledger.merge(&ledger);
            v.review = format!(
                "{} • {}",
                record.review.verdict.as_str(),
                record.independence
            );
        });
        record
    }
}
