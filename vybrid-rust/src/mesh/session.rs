use super::chat::Chat;
use super::control::{Recovery, Status, View};
use super::dashboard::{self, Dashboard};
use super::launch::Roots;
use super::pool::Pool;
use super::{clean, Board, Selection, Task, COUNT};
use crate::lsp::RustLspState;
use crate::{lifecycle, menu, ui, Config, Conversation, GroqClient, Message, RustLspManager};
use anyhow::{bail, ensure, Context, Result};
use dialoguer::Confirm;
use std::io::IsTerminal;
use std::sync::Arc;
use tokio::task::JoinHandle;

struct Session {
    pool: Arc<Pool>,
    job: Option<(Arc<Task>, JoinHandle<()>)>,
    own_lsp: bool,
    initial: Option<View>,
    chat: Chat,
}

pub(super) fn slot(input: &str) -> Result<usize> {
    input
        .parse::<usize>()
        .ok()
        .filter(|i| (1..=COUNT).contains(i))
        .context("choose a worker from 1 through 5")
}

pub(super) fn split(input: &str) -> (&str, &str) {
    input
        .split_once(char::is_whitespace)
        .map_or((input, ""), |(cmd, args)| (cmd, args.trim()))
}

pub(super) fn confirm(label: &str) -> bool {
    std::io::stdin().is_terminal()
        && Confirm::new()
            .with_prompt(label)
            .default(false)
            .interact()
            .unwrap_or(false)
}

pub(super) fn announcement(before: &View, now: &View) -> Option<String> {
    if before.busy && !now.busy
        || now.paused
            && now.active_operations == 0
            && (!before.paused || before.active_operations != 0)
    {
        return Some(dashboard::summary(now));
    }
    if !now.alert.is_empty() && now.alert != before.alert {
        return Some(now.alert.clone());
    }
    // A watch receiver can see registration and a blocked handoff in the same update.
    let failures: Vec<_> = before
        .workers
        .iter()
        .zip(&now.workers)
        .filter(|(old, row)| {
            row.status != old.status && matches!(row.status, Status::Disconnected | Status::Blocked)
        })
        .map(|(_, row)| format!("Agent {:02} {:?} • {}", row.slot, row.status, row.activity))
        .collect();
    if !failures.is_empty() {
        return Some(format!(
            "{}\n{}/5 online • /dash or /mesh retry [id]",
            failures.join("\n"),
            now.online()
        ));
    }
    if now.busy
        && before.phase != now.phase
        && now.phase == "Waiting for guidance, retry or reassignment"
    {
        return Some(format!(
            "{}\nAsk Primary for help, or use /mesh retry [id] after resolving the blockers.",
            dashboard::summary(now)
        ));
    }
    if now.online() == COUNT && before.online() != COUNT {
        return Some(format!(
            "Primary • 5/5 online • UT on • Rust Analyzer {}",
            now.lsp
        ));
    }
    if now.lsp != before.lsp && now.lsp.starts_with("Error") {
        return Some(format!("Rust Analyzer {} • /mesh lsp", now.lsp));
    }
    None
}

pub(super) async fn control(
    pool: &Arc<Pool>,
    task: Option<&Arc<Task>>,
    input: &str,
    confirmed: bool,
) -> Result<String> {
    let active = || {
        task.filter(|_| pool.board.view().busy)
            .context("no active task")
    };
    let (cmd, args) = split(input);
    let view = pool.board.view();
    let response = match cmd {
        "lsp" => {
            let lsp = &pool.lsp;
            let status = lsp.status().await;
            if matches!(
                status.state,
                RustLspState::Connected | RustLspState::Connecting
            ) {
                return Ok(view.lsp);
            }
            lsp.start_at_launch(
                status.command,
                Ok(status.root.context("missing mesh analyzer root")?),
            )
            .await;
            Ok("Connecting Rust Analyzer".into())
        }
        "pause" | "resume" => {
            let task = active()?;
            let mut applied = false;
            pool.board.update(|v| {
                if v.busy && !task.ctrl.cancel.is_cancelled() {
                    if v.paused == (cmd == "pause") {
                        return;
                    }
                    v.paused = cmd == "pause";
                    applied = true;
                }
            });
            ensure!(
                applied,
                "task already in requested state, ended or cancelling"
            );
            Ok(if cmd == "pause" {
                "Pause requested"
            } else {
                "Resumed"
            }
            .into())
        }
        "guide" => {
            let (id, text) = split(args);
            let id = if id == "all" { 0 } else { slot(id)? };
            ensure!(!text.is_empty(), "use /mesh guide <worker|all> <message>");
            let task = active()?;
            task.ctrl.check()?;
            ensure!(
                id == 0 || !matches!(view.workers[id - 1].status, Status::Ready | Status::Stopped),
                "worker already finished. Use /mesh guide all <message> for Primary integration"
            );
            let resumed = task.ctrl.guide(id, text);
            let action = if resumed { "Task resumed. " } else { "" };
            Ok(if id == 0 {
                format!(
                    "{action}Guidance queued for all workers. Retry blocked assignments if needed."
                )
            } else {
                format!("{action}Guidance queued for {id:02}. Retry if blocked.")
            })
        }
        "allow" => {
            let task = active()?;
            ensure!(
                confirmed
                    || confirm(&format!(
                        "Allow mesh edits to previously modified {}?",
                        clean(args, 150)
                    )),
                "permission unchanged"
            );
            task.work.allow(args).await?;
            Ok("Edit authorized for this task. Retry the blocked worker.".into())
        }
        "cancel" => {
            active()?.ctrl.stop();
            Ok("Cancelling after active tools finish. Applied edits are preserved.".into())
        }
        "retry" => {
            let ids = if args.is_empty() {
                view.workers
                    .iter()
                    .filter(|w| matches!(w.status, Status::Disconnected | Status::Blocked))
                    .map(|w| w.slot)
                    .collect()
            } else {
                vec![slot(args)?]
            };
            if view.paused
                && (ids.is_empty()
                    || !args.is_empty()
                        && !matches!(
                            view.workers[ids[0] - 1].status,
                            Status::Disconnected | Status::Blocked
                        ))
            {
                ensure!(active()?.ctrl.resume(), "task already resumed or ended");
                active()?.note(0, &format!("Control applied • retry {args} (resumed)"));
                return Ok(
                    "Task resumed. Active work continues without a duplicate dispatch.".into(),
                );
            }
            ensure!(!ids.is_empty(), "no disconnected or blocked workers");
            for id in ids {
                let row = &view.workers[id - 1];
                if row.status == Status::Disconnected {
                    pool.launch(id).await?;
                } else {
                    ensure!(
                        row.status == Status::Blocked && view.busy,
                        "worker {id} is already online"
                    )
                }
                if view.busy && row.assignment.is_some() {
                    active()?
                        .ctrl
                        .recover
                        .try_send(Recovery::Retry(id))
                        .context("retry queue unavailable")?;
                }
            }
            let resumed = task.is_some_and(|t| t.ctrl.resume());
            Ok(if resumed {
                "Retry requested. Task resumed."
            } else {
                "Retry requested"
            }
            .into())
        }
        "reassign" => {
            let (from, to) = split(args);
            let (from, to) = (slot(from)?, slot(to)?);
            ensure!(!view.paused || matches!(view.workers[from-1].status,Status::Blocked | Status::Disconnected), "worker still owns a live assignment. Use /mesh resume or /mesh guide {from} <message>");
            ensure!(
                matches!(
                    view.workers[from - 1].status,
                    Status::Blocked | Status::Disconnected
                ) && matches!(view.workers[to - 1].status, Status::Ready | Status::Idle),
                "choose a blocked worker and an idle or ready replacement"
            );
            ensure!(
                confirmed || confirm("Reassign this task and its write scope?"),
                "assignment unchanged"
            );
            active()?
                .ctrl
                .recover
                .try_send(Recovery::Reassign { from, to })
                .context("handoff queue unavailable")?;
            let suffix = if active()?.ctrl.resume() {
                " Task resumed."
            } else {
                ""
            };
            Ok(format!(
                "Requested handoff from {from:02} to {to:02}.{suffix}"
            ))
        }
        _ => bail!("unknown mesh control. Use /help"),
    };
    if response.is_ok() {
        if let Some(task) = task {
            let target = match cmd {
                "guide" | "retry" | "reassign" => split(args).0,
                _ => "",
            };
            task.note(0, &format!("Control applied • {cmd} {target}"));
        }
    }
    response
}

impl Session {
    async fn new(config: &Config, primary: &RustLspManager) -> Result<Self> {
        let selection = Selection::from_config(config)?;
        let roots = Roots::prepare().await?;
        let board = Board::new(selection, roots.cwd.clone());
        let status = primary.status().await;
        let existing_root = status.root.and_then(|root| root.canonicalize().ok());
        let lsp_root = if let Some(configured) = &config.rust_lsp_root {
            match menu::resolve_rust_lsp_root(config)
                .ok()
                .and_then(|root| root.canonicalize().ok())
            {
                Some(root) if root.starts_with(&roots.git) && roots.cwd.starts_with(&root) => root,
                _ => {
                    ui::print_info(&format!(
                        "Saved Rust Analyzer root {} is unavailable for this checkout. Using Cargo workspace {}.",
                        clean(&configured.display().to_string(), 280),
                        clean(&roots.cargo.display().to_string(), 280),
                    ));
                    roots.cargo.clone()
                }
            }
        } else if let Some(root) = existing_root.as_ref().filter(|root| {
            matches!(
                status.state,
                RustLspState::Connecting | RustLspState::Connected
            ) && root.starts_with(&roots.cargo)
                && roots.cwd.starts_with(root)
        }) {
            // An ordinary session started inside the same Cargo workspace
            // initializes Rust Analyzer with its working directory.
            root.clone()
        } else {
            roots.cargo.clone()
        };
        ensure!(
            lsp_root.starts_with(&roots.git) && roots.cwd.starts_with(&lsp_root),
            "configured Rust Analyzer root does not cover this checkout"
        );
        let connected = matches!(
            status.state,
            RustLspState::Connecting | RustLspState::Connected
        ) && existing_root.as_ref() == Some(&lsp_root);
        let lsp_command = config.rust_lsp_command.clone();
        let lsp = if connected {
            primary.clone()
        } else {
            let lsp = RustLspManager::new(lsp_command.clone(), Some(lsp_root.clone()));
            lsp.start_at_launch(lsp_command.clone(), Ok(lsp_root.clone()))
                .await;
            lsp
        };
        let initial = Some(board.view());
        let pool = Pool::new(roots, lsp, board);
        for slot in 1..=COUNT {
            pool.launch(slot).await?;
        }
        Ok(Self {
            pool,
            job: None,
            own_lsp: !connected,
            initial,
            chat: Chat::new(),
        })
    }

    async fn observe_lsp(pool: Arc<Pool>) {
        let mut previous = String::new();
        loop {
            let status = pool.lsp.status().await;
            let detail = status
                .message
                .as_deref()
                .map(|s| format!(" • {}", clean(s, 150)))
                .unwrap_or_default();
            let text = format!("{:?}{detail}", status.state);
            if previous != text {
                pool.board.update(|v| v.lsp = text.clone());
                previous = text;
            }
            tokio::select! {
                _ = pool.shutdown.cancelled() => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
        }
    }

    fn start(
        &mut self,
        config: &Config,
        client: &Option<GroqClient>,
        goal: &str,
        settings: &lifecycle::Settings,
    ) -> Result<()> {
        ensure!(self.job.is_none(), "a mesh task is already active");
        self.chat.cancel();
        let task = Task::new(
            self.pool.clone(),
            config,
            client.as_ref().context("configure the model in /menu")?,
            goal,
            settings.max_repairs,
        )?;
        let join = tokio::spawn(crate::stdio::QUIET.scope((), task.clone().run(settings.clone())));
        self.job = Some((task, join));
        println!(
            "Primary • task started • /dash for progress and controls, or ask Primary a question • /control in a second terminal"
        );
        Ok(())
    }

    async fn collect(&mut self, conversation: &mut Conversation, closing: bool) -> Result<()> {
        if let Some((task, join)) = &self.job {
            if !closing && !join.is_finished() && self.pool.board.view().busy {
                return Ok(());
            }
            if closing && self.pool.board.view().busy {
                task.ctrl.stop();
            }
        }
        if let Some((_, join)) = self.job.take() {
            join.await.context("mesh coordinator failed")?;
            let view = self.pool.board.view();
            conversation.add_user_message(&view.goal);
            conversation.add_assistant_message(Message {
                role: "assistant".into(),
                content: Some(dashboard::summary(&view)),
                tool_calls: None,
                tool_call_id: None,
            });
        }
        Ok(())
    }

    fn active(&self) -> Result<&Arc<Task>> {
        self.job
            .as_ref()
            .map(|(task, _)| task)
            .filter(|_| self.pool.board.view().busy)
            .context("no active task")
    }

    async fn control(&self, input: &str, confirmed: bool) -> Result<String> {
        control(&self.pool, self.active().ok(), input, confirmed).await
    }

    async fn dashboard(&self) -> Result<bool> {
        let Some(mut screen) = Dashboard::open()? else {
            return Ok(false);
        };
        while let Some(command) = tokio::task::block_in_place(|| screen.command(&self.pool.board))?
        {
            if command == "stop" {
                return Ok(true);
            }
            screen.notify(
                &self
                    .control(&command, true)
                    .await
                    .unwrap_or_else(|e| e.to_string()),
            );
        }
        Ok(false)
    }

    async fn prompt(&mut self) -> Result<Option<String>> {
        let mut changes = self.pool.board.events();
        let notices = self.chat.notices.clone();
        // A launcher can fail before the first blocking readline starts.
        let mut previous = self
            .initial
            .take()
            .unwrap_or_else(|| changes.borrow().clone());
        if ui::interactive_terminal() {
            return Ok(tokio::task::block_in_place(|| {
                super::input::read_line(changes, previous, notices)
            })?);
        }
        let mut prompt = ui::ChatPrompt::new()?;
        let notify = tokio::spawn(async move {
            loop {
                let view = changes.borrow_and_update().clone();
                if let Some(message) = announcement(&previous, &view) {
                    println!("\n{message}");
                }
                if let Some(message) = notices.take() {
                    println!("\n{message}");
                }
                previous = view;
                if changes.changed().await.is_err() {
                    break;
                }
            }
        });
        let line = tokio::task::block_in_place(|| prompt.read_line());
        notify.abort();
        let _ = notify.await;
        Ok(line?)
    }

    fn ask(&mut self, config: &Config, client: Option<&GroqClient>, question: &str) {
        let task = self.active().ok().cloned();
        if task.is_some() {
            println!("{}", dashboard::summary(&self.pool.board.view()));
        }
        match self
            .chat
            .ask(self.pool.board.clone(), task, config, client, question)
        {
            Ok(()) => println!("Primary is preparing a reply. You can keep using mesh controls."),
            Err(error) => ui::print_error(&error.to_string()),
        }
    }

    async fn interact(
        &mut self,
        config: &mut Config,
        client: &mut Option<GroqClient>,
        primary: &RustLspManager,
        conversation: &mut Conversation,
        settings: &lifecycle::Settings,
        goal: &str,
    ) -> Result<bool> {
        println!(
            "VYBRID • Primary • launching five workers in {}",
            clean(&self.pool.roots.cwd.display().to_string(), 280)
        );
        println!("UT on • Rust Analyzer automatic • /dash for controls • /mesh stop to return");
        if !goal.is_empty() {
            self.start(config, client, goal, settings)?;
        }
        loop {
            let Some(line) = self.prompt().await? else {
                return Ok(true);
            };
            self.collect(conversation, false).await?;
            let input = line.trim();
            let (command, args) = split(input);
            let view = self.pool.board.view();
            match command {
                "" => continue,
                "exit" | "quit" => return Ok(true),
                "/pwd" | "pwd" => ui::display_cwd(),
                "/help" => println!(
                    "Primary • /mesh [goal] • /dash • /chat <message> • /menu • /mesh pause|resume|cancel|stop|lsp\n\
                     /mesh guide <id|all> <message> • /mesh retry [id] • /mesh reassign <from> <to> • /mesh allow <path>\n\
                     Plain text starts a task while idle and chats with Primary during a task. Use /mesh guide to steer workers."
                ),
                "/menu" => {
                    if let Err(e) = menu::handle_menu(config, client, primary).await {
                        ui::print_error(&e.to_string());
                    }
                    println!("Provider changes apply at the next task.");
                }
                "/dash" | "/dashboard" => match self.dashboard().await {
                    Ok(true) => return Ok(false),
                    Ok(false) => println!("{}", dashboard::summary(&self.pool.board.view())),
                    Err(e) => ui::print_error(&e.to_string()),
                },
                "/chat" => self.ask(config, client.as_ref(), args),
                "/mesh" if args.is_empty() => println!("{}", dashboard::summary(&view)),
                "/mesh" if args == "stop" => {
                    if !view.busy || confirm("Stop the active task and close all five workers?") {
                        return Ok(false);
                    }
                    println!("Still active. Use /mesh cancel to preserve edits and end the task.");
                }
                "/mesh" if matches!(split(args).0,
                    "cancel" | "pause" | "resume" | "retry" | "reassign" | "guide" | "lsp" | "allow"
                ) => {
                    match self.control(args, false).await {
                        Ok(msg) => println!("{msg}"),
                        Err(e) => ui::print_error(&e.to_string()),
                    }
                }
                other if other.starts_with('!') || other.starts_with('/') && other != "/mesh" => {
                    println!("Use /mesh stop before changing projects or running ordinary Vybrid commands.");
                }
                _ if view.busy => {
                    if command == "/mesh" {
                        println!("Task already active. Ask Primary a question, use /mesh guide all <message> to steer, or /mesh cancel.");
                    } else {
                        self.ask(config, client.as_ref(), input);
                    }
                }
                _ => {
                    let goal = if command == "/mesh" { args } else { input };
                    if let Err(error) = self.start(config, client, goal, settings) {
                        ui::print_error(&error.to_string());
                    }
                }
            }
        }
    }
}

pub(crate) async fn run(
    config: &mut Config,
    client: &mut Option<GroqClient>,
    primary: &RustLspManager,
    conversation: &mut Conversation,
    settings: &lifecycle::Settings,
    goal: &str,
) -> Result<bool> {
    if matches!(
        split(goal).0,
        "stop" | "cancel" | "pause" | "resume" | "retry" | "reassign" | "guide" | "allow" | "lsp"
    ) {
        println!("No mesh running. Start one with /mesh.");
        return Ok(false);
    }
    let mut session = Session::new(config, primary).await?;
    session
        .pool
        .board
        .update(|v| v.repair_limit = settings.max_repairs);
    let monitor = tokio::spawn(Session::observe_lsp(session.pool.clone()));
    let result = session
        .interact(config, client, primary, conversation, settings, goal)
        .await;
    session.chat.cancel();
    let collected = session.collect(conversation, true).await;
    session.pool.close().await;
    let _ = monitor.await;
    if session.own_lsp {
        session.pool.lsp.disconnect().await?;
    }
    collected?;
    println!("Mesh stopped • applied changes preserved");
    result
}
