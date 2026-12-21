use super::wire::{Event, Identity, Link, TICKET};
use crate::{lifecycle, process_tree};
use anyhow::{bail, ensure, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::process::{Child, Command};
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;

pub(super) struct Roots {
    pub cwd: PathBuf,
    pub cargo: PathBuf,
    pub git: PathBuf,
    pub runtime: TempDir,
    pub session: String,
    _ownership: File,
}

// Share the worktree identity across shells with different HOME or CWD values.
pub(super) fn lock_path(git: &Path, uid: u32) -> Result<PathBuf> {
    let metadata = git.metadata()?;
    Ok(PathBuf::from(format!(
        "/tmp/vybrid-mesh-{uid}-{}-{}.lock",
        metadata.dev(),
        metadata.ino()
    )))
}

impl Roots {
    pub async fn prepare() -> Result<Self> {
        ensure!(cfg!(target_os = "linux"), "mesh requires Linux");
        if let Some(adapter) = std::env::var_os("VYBRID_MESH_TERMINAL") {
            let path = Path::new(&adapter);
            ensure!(
                path.is_absolute()
                    && path.is_file()
                    && path.metadata()?.permissions().mode() & 0o111 != 0,
                "VYBRID_MESH_TERMINAL needs an absolute path to an executable"
            );
        } else {
            ensure!(
                std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some(),
                "no graphical display for five terminals. Start from the desktop or configure VYBRID_MESH_TERMINAL"
            );
        }
        let cwd = std::env::current_dir()?.canonicalize()?;
        let git = lifecycle::git(&cwd, &["rev-parse", "--show-toplevel"], None)
            .await
            .context("mesh needs a Git working tree for UT snapshots")?;
        let git = Path::new(git.trim_end_matches('\n')).canonicalize()?;
        let mut cargo = Command::new("cargo");
        process_tree::strip_credentials(&mut cargo);
        let process = cargo
            .args([
                "locate-project",
                "--workspace",
                "--message-format",
                "plain",
                "--offline",
            ])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("mesh needs Cargo")?;
        let output = lifecycle::finish_within(process, Duration::from_secs(15)).await?;
        ensure!(
            output.status.success(),
            "mesh needs a Cargo workspace here or in a parent directory"
        );
        let manifest = String::from_utf8(output.stdout)?;
        let cargo = Path::new(manifest.trim_end_matches('\n'))
            .parent()
            .context("missing Cargo workspace root")?
            .canonicalize()?;
        ensure!(
            cargo.starts_with(&git) && cwd.starts_with(&cargo),
            "Cargo workspace must be inside this Git working tree"
        );
        let runtime = tempfile::Builder::new()
            .prefix("vybrid-")
            .tempdir_in("/tmp")?;
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))?;
        ensure!(
            !runtime.path().starts_with(&git),
            "mesh runtime must be outside the checkout"
        );
        let uid = runtime.path().metadata()?.uid();
        let lock = lock_path(&git, uid)?;
        let ownership = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(lock)?;
        let info = ownership.metadata()?;
        ensure!(
            info.uid() == uid && info.is_file() && info.nlink() == 1,
            "unsafe mesh lock"
        );
        ownership
            .try_lock()
            .context("a Primary already owns this checkout")?;
        Ok(Self {
            cwd,
            cargo,
            git,
            runtime,
            session: uuid::Uuid::new_v4().to_string(),
            _ownership: ownership,
        })
    }
}

fn terminal(who: &Identity, cwd: &Path, socket: &Path, ticket: &str) -> Result<Command> {
    let program = std::env::current_exe()?;
    let title = format!("VYBRID • Mesh {:02}", who.slot);
    let mut command = if let Some(adapter) = std::env::var_os("VYBRID_MESH_TERMINAL") {
        Command::new(adapter)
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() && Path::new("/usr/bin/foot").is_file()
    {
        let mut foot = Command::new("/usr/bin/foot");
        foot.arg(format!("--title={title}"))
            .arg("--working-directory")
            .arg(cwd);
        foot
    } else {
        let mut xdg = Command::new("xdg-terminal-exec");
        xdg.arg(format!("--title={title}")).arg("--");
        xdg
    };
    command.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "SHELL",
        "TERM",
        "COLORTERM",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_HOME",
        "XDG_DATA_DIRS",
        "XDG_CURRENT_DESKTOP",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XAUTHORITY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XCURSOR_THEME",
        "XCURSOR_SIZE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .arg(program)
        .arg("--mesh-worker")
        .arg(socket)
        .arg(&who.session)
        .arg(who.slot.to_string())
        .arg(who.generation.to_string())
        .env(TICKET, ticket)
        .env("TOKIO_WORKER_THREADS", "2")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

pub(super) struct Window {
    pub link: Link,
    child: Child,
}

impl Window {
    pub async fn launch(
        roots: &Roots,
        who: Identity,
        shutdown: &CancellationToken,
    ) -> Result<Self> {
        let socket = roots
            .runtime
            .path()
            .join(format!("{}-{}.sock", who.slot, who.generation));
        let listener = UnixListener::bind(&socket)?;
        let ticket = uuid::Uuid::new_v4().to_string();
        let uid = roots.runtime.path().metadata()?.uid();
        let mut child = terminal(&who, &roots.cwd, &socket, &ticket)?
            .spawn()
            .context("could not launch a terminal. Check Foot or VYBRID_MESH_TERMINAL")?;
        let register = async {
            let (socket, _) = listener.accept().await?;
            ensure!(socket.peer_cred()?.uid() == uid, "wrong local peer");
            let mut link = Link::new(socket, who);
            let Event::Hello { ticket: key, cwd } = link.receive(0).await? else {
                bail!("expected mesh registration");
            };
            ensure!(
                key == ticket && cwd == roots.cwd,
                "worker ticket or working directory mismatch"
            );
            Ok(link)
        };
        let result = tokio::select! {
            _ = shutdown.cancelled() => Err(anyhow::anyhow!("mesh stopping")),
            // A successful launcher may detach. Only an unsuccessful exit
            // proves that waiting for its window would be futile.
            Err(error) = async {
                let status = child.wait().await?;
                ensure!(status.success(), "terminal launcher failed ({status})");
                Ok::<_, anyhow::Error>(())
            } => Err(error),
            result = timeout(Duration::from_secs(12), register) =>
                result.context("worker did not register. Check terminal support and working directory").and_then(|r| r),
        };
        drop(listener);
        let _ = tokio::fs::remove_file(socket).await;
        match result {
            Ok(link) => Ok(Self { link, child }),
            Err(error) => {
                reap(&mut child).await;
                Err(error)
            }
        }
    }

    pub async fn close(mut self) {
        drop(self.link);
        reap(&mut self.child).await;
    }
}

async fn reap(child: &mut Child) {
    if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
        if let Some(pid) = child.id() {
            process_tree::kill(pid).await;
        }
        let _ = child.kill().await;
    }
}

/// Cargo and its tests must not outlive a killed Primary. Only this process
/// owns the unreaped child. EOF on the private pipe means its caller exited.
pub(crate) async fn supervise_cargo() -> Result<std::process::ExitCode> {
    use std::io::{IsTerminal, Read};
    ensure!(
        !std::io::stdin().is_terminal(),
        "expected a mesh supervision pipe"
    );
    let (closed, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("mesh-parent".into())
        .spawn(move || {
            let _ = std::io::stdin().read_exact(&mut [0]);
            let _ = closed.send(());
        })?;
    let mut child = Command::new("cargo")
        .args(std::env::args_os().skip(2))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    tokio::select! {
        status = child.wait() => {
            let code = status?.code().and_then(|n| u8::try_from(n).ok()).unwrap_or(1);
            Ok(std::process::ExitCode::from(code))
        }
        _ = rx => {
            if let Some(pid) = child.id() {
                process_tree::kill(pid).await;
            }
            let _ = child.kill().await;
            Ok(std::process::ExitCode::FAILURE)
        }
    }
}
