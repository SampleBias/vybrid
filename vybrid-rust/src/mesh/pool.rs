use super::control::Status;
use super::launch::{Roots, Window};
use super::wire::{Event, Identity, Link};
use super::workspace::{self, Access};
use super::{Assignment, Board, Selection, Task, COUNT};
use crate::{metrics, Message, RustLspManager, ToolRuntime};
use anyhow::{bail, ensure, Context, Result};
use futures::StreamExt;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;

pub(super) struct Handoff {
    pub summary: String,
    pub blocked: bool,
    pub retryable: bool,
    pub exhausted: bool,
}

enum Order {
    Select(Selection, oneshot::Sender<()>),
    Run {
        task: Arc<Task>,
        assignment: Assignment,
        instructions: String,
        reply: oneshot::Sender<Handoff>,
    },
}

struct Slot {
    tx: mpsc::Sender<Order>,
    join: JoinHandle<()>,
}

pub(super) struct Pool {
    pub roots: Roots,
    pub lsp: RustLspManager,
    pub board: Board,
    pub shutdown: CancellationToken,
    slots: Mutex<[Option<Slot>; COUNT]>,
    next_job: AtomicU64,
}

impl Pool {
    pub fn new(roots: Roots, lsp: RustLspManager, board: Board) -> Arc<Self> {
        Arc::new(Self {
            roots,
            lsp,
            board,
            shutdown: CancellationToken::new(),
            slots: Mutex::new(std::array::from_fn(|_| None)),
            next_job: AtomicU64::new(1),
        })
    }

    pub async fn launch(self: &Arc<Self>, slot: usize) -> Result<()> {
        let mut slots = self.slots.lock().await;
        let worker = &self.board.view().workers[slot - 1];
        if slots[slot - 1].is_some() && worker.status != Status::Disconnected {
            return Ok(());
        }
        if let Some(previous) = slots[slot - 1].take() {
            let _ = previous.join.await;
        }
        let generation = worker.generation + 1;
        self.board.worker(slot, |w| {
            w.generation = generation;
            w.set(Status::Starting, "Opening terminal");
        });
        let (tx, rx) = mpsc::channel(2);
        let pool = self.clone();
        let join = tokio::spawn(crate::stdio::QUIET.scope((), async move {
            let who = Identity {
                session: pool.roots.session.clone(),
                slot,
                generation,
            };
            let result = pool.serve(who, rx).await;
            pool.board.update(|v| {
                let worker = &mut v.workers[slot - 1];
                if pool.shutdown.is_cancelled() {
                    worker.set(Status::Stopped, "Closed");
                } else {
                    let reason = result
                        .err()
                        .map(|e| format!("{e:#}"))
                        .unwrap_or_else(|| "connection closed".into());
                    worker.set(Status::Disconnected, &reason);
                    if !v.busy {
                        v.phase = "Launch incomplete • /mesh retry".into();
                    }
                }
            });
        }));
        slots[slot - 1] = Some(Slot { tx, join });
        Ok(())
    }

    pub async fn close(&self) {
        self.shutdown.cancel();
        let mut slots = self.slots.lock().await;
        let joins = slots.iter_mut().filter_map(|s| s.take().map(|s| s.join));
        futures::future::join_all(joins).await;
    }

    async fn serve(&self, who: Identity, mut orders: mpsc::Receiver<Order>) -> Result<()> {
        let slot = who.slot;
        let mut window = Window::launch(&self.roots, who, &self.shutdown).await?;
        let link = &mut window.link;
        let result = async {
            handshake(link, self.board.view().selection).await?;
            self.board.update(|v| {
                let worker = &mut v.workers[slot - 1];
                worker.set(Status::Idle, "Connected • UT on");
                if !v.busy && v.online() == COUNT {
                    v.phase = "Idle".into();
                }
            });
            loop {
                let order = tokio::select! {
                    _ = self.shutdown.cancelled() => break,
                    event = link.next() => { event?; bail!("unsolicited worker event") }
                    order = orders.recv() => match order {Some(order)=>order,None=>break},
                };
                match order {
                    Order::Select(pin, reply) => {
                        handshake(link, pin).await?;
                        let _ = reply.send(());
                    }
                    Order::Run {
                        task,
                        assignment,
                        instructions,
                        reply,
                    } => {
                        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
                        let mut access = Access::new(slot, assignment, link.lost.clone());
                        let handoff = task.serve_job(link, id, &mut access, instructions).await?;
                        let _ = reply.send(handoff);
                    }
                }
            }
            Ok(())
        }
        .await;
        window.close().await;
        result
    }

    async fn sender(&self, slot: usize) -> Result<mpsc::Sender<Order>> {
        self.slots.lock().await[slot - 1]
            .as_ref()
            .map(|s| s.tx.clone())
            .context("worker missing")
    }

    pub async fn select(
        self: &Arc<Self>,
        pin: &Selection,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut changes = self.board.events();
        let mut restarted = [false; COUNT];
        loop {
            if changes.borrow_and_update().online() == COUNT {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => bail!("task cancelled before launch"),
                _ = changes.changed() => {}
                _ = tokio::time::sleep(Duration::from_secs(3)) => {
                    let view = self.board.view();
                    for w in &view.workers {
                        if !view.paused && w.status == Status::Disconnected && !restarted[w.slot-1] {
                            restarted[w.slot-1] = true;
                            self.launch(w.slot).await?;
                        }
                    }
                }
            }
        }
        futures::future::try_join_all((1..=COUNT).map(|slot| async move {
            let (tx, rx) = oneshot::channel();
            self.sender(slot)
                .await?
                .send(Order::Select(pin.clone(), tx))
                .await
                .map_err(|_| anyhow::anyhow!("worker {slot} disconnected"))?;
            rx.await
                .with_context(|| format!("worker {slot} did not acknowledge provider selection"))
        }))
        .await?;
        Ok(())
    }

    pub async fn dispatch(
        &self,
        slot: usize,
        task: Arc<Task>,
        assignment: Assignment,
        instructions: String,
    ) -> Result<Handoff> {
        let (reply, rx) = oneshot::channel();
        self.sender(slot)
            .await?
            .send(Order::Run {
                task,
                assignment,
                instructions,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("worker disconnected before assignment"))?;
        match rx.await {
            Ok(handoff) => Ok(handoff),
            Err(_) => {
                // The reply channel closes before serve() publishes the disconnected state.
                // Drain that transition before allowing the scheduler to relaunch this slot.
                let mut updates = self.board.events();
                let _ = timeout(
                    Duration::from_secs(5),
                    updates.wait_for(|v| !v.workers[slot - 1].online()),
                )
                .await;
                bail!("worker disconnected during assignment")
            }
        }
    }
}

pub(super) async fn handshake(link: &mut Link, pin: Selection) -> Result<()> {
    link.send(0, Event::Select(pin.clone())).await?;
    let answer = timeout(Duration::from_secs(8), link.receive(0))
        .await
        .context("model acknowledgement timed out")??;
    ensure!(
        matches!(answer,Event::Selected(actual) if actual==pin),
        "worker acknowledged a different provider selection"
    );
    Ok(())
}

impl Task {
    fn account(&self, slot: usize, metrics: metrics::TaskMetrics, ok: bool) {
        let ledger = metrics.finish(ok);
        self.ctrl.board.update(|v| {
            v.workers[slot - 1].ledger.merge(&ledger);
            v.ledger.merge(&ledger);
        });
        self.save_progress();
    }

    async fn serve_job(
        &self,
        link: &mut Link,
        id: u64,
        access: &mut Access,
        instructions: String,
    ) -> Result<Handoff> {
        let slot = access.slot;
        if self.ctrl.cancel.is_cancelled() {
            return Ok(cancelled());
        }
        let advisory = instructions.starts_with("MESH SUPPORT");
        let runtime = ToolRuntime {
            rust_lsp: Some(self.pool.lsp.clone()),
            output_store: crate::tools::output::ToolOutputStore::new(
                self.output.join(format!("worker-{slot}")),
            ),
            ..Default::default()
        };
        link.send(
            id,
            Event::Assign {
                assignment: access.assignment.clone(),
                instructions,
            },
        )
        .await?;
        loop {
            let event = tokio::select! {
                _ = self.ctrl.cancel.cancelled() => return cancel_job(link,id).await,
                event = timeout(Duration::from_secs(150), link.receive(id)) => event.context("worker did not request work or return a handoff within 150s")??,
            };
            match event {
                Event::Done {
                    summary,
                    blocked,
                    retryable,
                    exhausted,
                } => {
                    ensure!(!summary.trim().is_empty(), "empty worker handoff");
                    if !access.protected_edits.is_empty() {
                        let commands = access
                            .protected_edits
                            .iter()
                            .map(|path| format!("/mesh allow {path}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Ok(Handoff {
                            summary: self.safe(&format!("Existing edits need approval: {commands}, then /mesh retry {slot}. {summary}"), 2048),
                            blocked: true, retryable: false, exhausted:false,
                        });
                    }
                    if access.lsp_blocked && !blocked {
                        return Ok(Handoff {
                            summary: "Rust Analyzer query failed. Inspect the error, reconnect with /mesh lsp if needed and retry.".into(),
                            blocked: true, retryable: false, exhausted:false,
                        });
                    }
                    return Ok(Handoff {
                        summary: self.safe(&summary, 2048),
                        blocked,
                        retryable: retryable && !access.lsp_blocked,
                        exhausted: exhausted && !access.lsp_blocked,
                    });
                }
                Event::Model { messages, tools } => {
                    let metrics = metrics::TaskMetrics::new();
                    let result = tokio::select! {
                        _ = self.ctrl.board.test_deadline(slot), if advisory => {
                            self.account(slot, metrics, false);
                            let mut handoff = cancel_job(link, id).await?;
                            handoff.summary = "Advisory review time limit reached. Returning slot to scheduler.".into();
                            return Ok(handoff);
                        }
                        result = self.model(link,id,Some(access),messages,tools,&metrics.id) => Some(result),
                        _ = access.lost.cancelled() => Some(Err(anyhow::anyhow!("worker heartbeat lost"))),
                        _ = self.ctrl.cancel.cancelled() => None,
                    };
                    self.account(slot, metrics, matches!(result, Some(Ok(true))));
                    match result {
                        None => return cancel_job(link, id).await,
                        Some(result) => {
                            result?;
                        }
                    }
                }
                Event::Tool { name, args } => {
                    let metrics = metrics::TaskMetrics::new();
                    let started = std::time::Instant::now();
                    let label = if workspace::tools(!access.assignment.files.is_empty())
                        .iter()
                        .any(|t| t.function.name == name)
                    {
                        name.as_str()
                    } else {
                        "denied tool"
                    };
                    self.ctrl
                        .board
                        .worker(slot, |w| w.set(Status::Working, label));
                    self.save_progress();
                    // A started tool (including its post-write check) is drained before
                    // acknowledging cancellation or handing the path to another worker.
                    let result = self.tool(Some(access), &name, &args, &runtime).await;
                    let (ok, text) = match result {
                        Ok(outcome) => (outcome.success(), outcome.output),
                        Err(error) => (false, format!("{error:#}")),
                    };
                    let text = if ok {
                        text
                    } else {
                        let example = match label {
                            "edit_file" => {
                                r#"edit_file {"path":"src/lib.rs","original_snippet":"old","new_snippet":"new"} after a fresh read_file"#
                            }
                            "create_file" => {
                                r#"create_file {"path":"src/new.rs","content":"// new module"} for a new assigned file"#
                            }
                            "run_targeted_test" => {
                                r#"run_targeted_test {"filter":"module::case"} or {"test_target":"cli"}"#
                            }
                            "read_file" => r#"read_file {"file_path":"src/lib.rs"}"#,
                            "read_multiple_files" => {
                                r#"read_multiple_files {"file_paths":["src/lib.rs"]}"#
                            }
                            _ => "list_project_files {} to check the available files",
                        };
                        format!("{text}\nExample: {example}")
                    };
                    metrics::tool(Some(&metrics.id), label, started, ok, text.len());

                    let outcome = if ok {
                        "ok".into()
                    } else {
                        self.safe(&text, 180)
                    };
                    self.ctrl.board.worker(slot, |w| {
                        w.set(Status::Working, &format!("{label} • {outcome}"))
                    });
                    self.account(slot, metrics, ok);
                    let text = self.redact(&crate::tools::output::truncate_utf8_middle(
                        &text,
                        256 * 1024,
                        "mesh tool",
                    ));
                    link.send(
                        id,
                        if ok {
                            Event::Output(text)
                        } else {
                            Event::Error(text)
                        },
                    )
                    .await?;
                }
                _ => bail!("unexpected worker event"),
            }
        }
    }

    pub(super) async fn model(
        &self,
        link: &Link,
        id: u64,
        access: Option<&Access>,
        mut messages: Vec<Message>,
        tools: bool,
        task_id: &str,
    ) -> Result<bool> {
        let activity = |status, detail: &str| match access {
            Some(access) => self
                .ctrl
                .board
                .worker(access.slot, |w| w.set(status, detail)),
            None => self.ctrl.board.update(|v| v.review = detail.to_owned()),
        };
        if let Some(worker) = access {
            if !tools
                && messages
                    .last()
                    .and_then(|m| m.content.as_deref())
                    .is_some_and(|last| last.starts_with("MESH HANDOFF CORRECTION"))
            {
                self.note(worker.slot, "Correcting a malformed handoff without tools");
            }
        }
        activity(Status::Waiting, "Queued for shared model");
        self.save_progress();
        let (_budget, _permit) = if access.is_some() {
            let (budget, permit) = self.request_slot().await?;
            (budget, Some(permit))
        } else {
            (self.budget.clone().acquire_owned().await?, None)
        };
        let until = *self.cooldown.lock().await;
        if until > tokio::time::Instant::now() {
            activity(Status::Waiting, "Provider backoff");
            self.save_progress();
            tokio::time::sleep_until(until).await;
        }
        let guidance = access
            .map(|a| self.ctrl.guidance(a.slot))
            .unwrap_or_default();
        if !guidance.is_empty() {
            messages.push(Message {
                role: "user".into(),
                content: Some(format!("Guidance from Primary: {guidance}")),
                tool_calls: None,
                tool_call_id: None,
            });
        }
        let tools = tools.then(|| match access {
            Some(a) => workspace::tools(!a.assignment.files.is_empty()),
            None => super::verifier::tools(),
        });
        let client = self.client.with_task_id(task_id);
        activity(Status::Working, "Requesting pinned model");
        self.save_progress();
        let limit = Duration::from_secs(180);
        let request = timeout(limit, client.chat_stream(&messages, tools))
            .await
            .context("model response timed out")
            .and_then(|r| r);
        let mut stream = match request {
            Ok(stream) => stream,
            Err(error) => {
                if crate::is_rate_limit_error(&error) {
                    let delay = crate::rate_limit_retry_delay(&error);
                    let mut until = self.cooldown.lock().await;
                    *until = (*until).max(tokio::time::Instant::now() + delay);
                    activity(
                        Status::Waiting,
                        &format!("Rate limited • retry in {}s", delay.as_secs()),
                    );
                }
                link.send(id, Event::Error(self.safe(&format!("{error:#}"), 400)))
                    .await?;
                return Ok(false);
            }
        };
        link.send(id, Event::Streaming).await?;
        activity(
            if access.is_some_and(|a| a.assignment.files.is_empty()) {
                Status::Reviewing
            } else {
                Status::Working
            },
            "Receiving response",
        );
        self.save_progress();
        let started = std::time::Instant::now();
        let mut last_update = started;
        let mut limited = false;
        loop {
            match timeout(limit, stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    if !limited
                        && chunk
                            .choices
                            .iter()
                            .any(|choice| choice.finish_reason.as_deref() == Some("length"))
                    {
                        limited = true;
                        self.note(access.map_or(0, |a| a.slot), "Model reached the completion limit. Split large changes into smaller edits.");
                    }
                    if last_update.elapsed() >= Duration::from_secs(5) {
                        if let Some(access) = access {
                            let seconds = started.elapsed().as_secs();
                            self.ctrl.board.worker(access.slot, |w| {
                                w.activity = format!("Receiving response • {seconds}s");
                                w.updated = std::time::Instant::now();
                            });
                            self.save_progress();
                        }
                        last_update = std::time::Instant::now();
                    }
                    link.send(id, Event::Chunk(chunk)).await?;
                }
                Ok(None) => {
                    link.send(id, Event::End).await?;
                    return Ok(true);
                }
                result => {
                    let message = if let Ok(Some(Err(e))) = result {
                        self.safe(&e.to_string(), 400)
                    } else {
                        "model stream stalled".into()
                    };
                    link.send(id, Event::Error(message)).await?;
                    return Ok(false);
                }
            }
        }
    }
}

fn cancelled() -> Handoff {
    Handoff {
        blocked: true,
        retryable: false,
        exhausted: false,
        summary: "Cancelled".into(),
    }
}

async fn cancel_job(link: &mut Link, id: u64) -> Result<Handoff> {
    link.send(id, Event::Cancel).await?;
    timeout(Duration::from_secs(5), async {
        while !matches!(link.receive(id).await?, Event::Cancel) {}
        Ok::<_, anyhow::Error>(cancelled())
    })
    .await
    .context("worker did not acknowledge cancellation")?
}
