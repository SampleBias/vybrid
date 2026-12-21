//! Attach a second terminal to one live task. Only Primary touches worker links,
//! provider credentials and the checkout. Closing the client never cancels a task.
use super::chat::{Chat, Notices};
use super::session::{self, split};
use super::{clean, dashboard, input, launch, Task};
use crate::{lifecycle, ui};
use anyhow::{ensure, Context, Result};
use futures::{SinkExt, StreamExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{timeout, Duration};
use tokio_util::codec::{Framed, LinesCodec};

const HELP: &str = "Control • /status • /logs [primary|1–5] • ask a question • /detach\n\
    /mesh guide <id|all> <message> • /mesh retry [id] • /mesh reassign <from> <to>\n\
    /mesh allow <path> • /mesh pause|resume|lsp • cancel or stop from Primary";

#[derive(serde::Serialize, serde::Deserialize)]
struct Command {
    line: String,
    confirmed: bool,
}

fn needs_confirmation(line: &str) -> bool {
    let (cmd, args) = split(line);
    cmd == "/mesh" && matches!(split(args).0, "allow" | "reassign")
}

struct Endpoint(PathBuf);

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn listen(task: &Task, uid: u32) -> Result<(Endpoint, UnixListener)> {
    let path = launch::lock_path(&task.pool.roots.git, uid)?.with_extension("sock");
    // Only the worktree lock holder can reach here, including after a crash.
    if let Ok(info) = path.symlink_metadata() {
        ensure!(
            info.uid() == uid && info.file_type().is_socket(),
            "unsafe control socket"
        );
        std::fs::remove_file(&path)?;
    }
    let socket = UnixListener::bind(&path)?;
    let endpoint = Endpoint(path);
    std::fs::set_permissions(&endpoint.0, std::fs::Permissions::from_mode(0o600))?;
    Ok((endpoint, socket))
}

pub(super) async fn serve(task: Arc<Task>) {
    if let Err(error) = run(&task).await {
        task.note(0, &format!("Control unavailable • {error}"));
    }
}

async fn run(task: &Arc<Task>) -> Result<()> {
    let uid = task.pool.roots.runtime.path().metadata()?.uid();
    let (_endpoint, listener) = listen(task, uid)?;
    // A disconnected worker may leave the scheduler waiting indefinitely.
    // Persist connection changes even when no tool or model request completes.
    let mut changes = task.ctrl.board.events();
    let mut previous = changes.borrow_and_update().clone();
    task.save_progress();
    let mut clients = futures::stream::FuturesUnordered::new();
    while previous.busy {
        tokio::select! {
            connection = listener.accept(), if clients.is_empty() => {
                let (socket, _) = connection?;
                if socket.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
                    clients.push(connected(task, socket));
                }
            }
            Some(_) = clients.next(), if !clients.is_empty() => {}
            changed = changes.changed() => {
                changed?;
                let view = changes.borrow_and_update().clone();
                let connections_changed = previous.workers.iter().zip(&view.workers).any(|(a, b)| {
                    a.online() != b.online() || a.generation != b.generation
                        || a.status != b.status && !b.online()
                });
                if view.lsp != previous.lsp || connections_changed || view.paused != previous.paused || (view.paused && view.active_operations == 0 && previous.active_operations != 0) {
                    task.save_progress();
                }
                previous = view;
            }
        }
    }
    // Let the attached client see the result before the socket goes away.
    let _ = clients.next().await;
    Ok(())
}

fn status(task: &Task) -> String {
    let view = task.ctrl.board.view();
    format!("Goal • {}\n{}", view.goal, dashboard::summary(&view))
}

async fn respond(task: &Arc<Task>, chat: &mut Chat, request: Command) -> Result<String> {
    let line = request.line.trim();
    ensure!(
        line.len() <= 4096 && !line.chars().any(char::is_control),
        "invalid command"
    );
    ensure!(
        !needs_confirmation(line) || request.confirmed,
        "explicit confirmation required"
    );
    let (cmd, args) = split(line);
    ensure!(task.ctrl.board.view().busy, "mesh task has ended");
    match cmd {
        "/help" => Ok(HELP.into()),
        "/status" | "/dash" | "/mesh" if args.is_empty() => Ok(status(task)),
        "/logs" => {
            let slot = match args {
                "" => None,
                "primary" => Some(0),
                id => Some(session::slot(id)?),
            };
            Ok(task.recent(slot, 32))
        }
        "/mesh" => {
            ensure!(
                matches!(
                    split(args).0,
                    "pause" | "resume" | "guide" | "retry" | "reassign" | "allow" | "lsp"
                ),
                "use /help for control commands"
            );
            session::control(&task.pool, Some(task), args, request.confirmed).await
        }
        _ => {
            ensure!(
                cmd == "/chat" || !cmd.starts_with(['/', '!']),
                "use /help for control commands"
            );
            chat.ask(
                task.ctrl.board.clone(),
                Some(task.clone()),
                &task.config,
                Some(&task.client),
                if cmd == "/chat" { args } else { line },
            )?;
            Ok("Primary is preparing a reply. Controls remain available.".into())
        }
    }
}

async fn connected(task: &Arc<Task>, socket: UnixStream) -> Result<()> {
    let mut wire = Framed::new(socket, LinesCodec::new_with_max_length(16384));
    let mut changes = task.ctrl.board.events();
    let mut previous = changes.borrow_and_update().clone();
    let mut chat = Chat::new();
    let mut message = format!("{HELP}\n{}", status(task));
    loop {
        let safe = task.redact(&message);
        let safe = crate::tools::output::truncate_utf8_middle(&safe, 24000, "control response");
        timeout(
            Duration::from_secs(3),
            wire.send(serde_json::to_string(&safe)?),
        )
        .await??;
        if !previous.busy {
            return Ok(());
        }
        message = loop {
            tokio::select! {
                line = wire.next() => {
                    let Some(line) = line.transpose()? else { return Ok(()); };
                    break respond(task, &mut chat, serde_json::from_str(&line)?).await.unwrap_or_else(|e| format!("Control error • {e:#}"));
                }
                changed = changes.changed() => {
                    changed?;
                    let view = changes.borrow_and_update().clone();
                    let notice = session::announcement(&previous, &view);
                    previous = view;
                    let reply = chat.notices.take();
                    if notice.is_some() || reply.is_some() {
                        break notice.into_iter().chain(reply).collect::<Vec<_>>().join("\n");
                    }
                }
            }
        };
    }
}

fn display(line: &str) -> Result<String> {
    let text: String = serde_json::from_str(line)?;
    Ok(text
        .lines()
        .map(|row| clean(row, 4096))
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(crate) async fn attach() -> Result<()> {
    ensure!(cfg!(target_os = "linux"), "mesh requires Linux");
    let cwd = std::env::current_dir()?;
    let root = lifecycle::git(&cwd, &["rev-parse", "--show-toplevel"], None).await?;
    let uid = std::fs::metadata("/proc/self")?.uid();
    let path =
        launch::lock_path(Path::new(root.trim_end_matches('\n')), uid)?.with_extension("sock");
    let socket = UnixStream::connect(path)
        .await
        .context("no active mesh for this checkout. Start /mesh <goal> in another terminal")?;
    ensure!(
        socket.peer_cred()?.uid() == uid,
        "different control socket owner"
    );
    let mut wire = Framed::new(socket, LinesCodec::new_with_max_length(65536));
    let greeting = timeout(Duration::from_secs(3), wire.next())
        .await
        .context("control terminal already in use or Primary unavailable")?
        .context("mesh task ended")??;
    println!("{}", display(&greeting)?);
    let (mut writer, mut reader) = wire.split();
    let notices = Notices::default();
    let replies = notices.clone();
    let interactive = ui::interactive_terminal();
    let mut receive = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(Ok(line)) = reader.next().await {
            let Ok(text) = display(&line) else { break };
            if interactive {
                replies.push(text);
            } else {
                println!("{text}");
            }
        }
        replies.push("Control link closed. Use /detach to return to Vybrid.".into());
    }));
    let mut prompt = ui::ChatPrompt::new()?;
    loop {
        let line = tokio::task::block_in_place(|| {
            if interactive {
                input::read_prompt(notices.clone(), || None)
            } else {
                prompt.read_line()
            }
        })?;
        let Some(line) = line else { break };
        let line = line.trim();
        if matches!(line, "/detach" | "exit" | "quit") {
            break;
        }
        if receive.is_finished() {
            println!("Control link closed. Use /detach to return to Vybrid.");
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if line.len() > 4096 || line.chars().any(char::is_control) {
            ui::print_error("Use one line of at most 4096 bytes.");
            continue;
        }
        let confirmed = needs_confirmation(line);
        if confirmed && !session::confirm(&format!("Confirm {line} for this task?")) {
            println!("No change made.");
            continue;
        }
        let request = Command {
            line: line.to_owned(),
            confirmed,
        };
        if writer.send(serde_json::to_string(&request)?).await.is_err() {
            println!("Control link closed. Use /detach to return to Vybrid.");
        }
    }
    let _ = writer.close().await;
    let _ = timeout(Duration::from_secs(1), &mut receive).await;
    println!("Detached from mesh.");
    Ok(())
}
