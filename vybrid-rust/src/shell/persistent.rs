#![allow(dead_code)]

use anyhow::Result;
use console::style;
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{Context, Editor, Helper};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tempfile::SpooledTempFile;
use tokio::io::{AsyncRead, AsyncReadExt};

const INTERACTIVE_COMMAND_TIMEOUT_SECS: u64 = 300;
const IN_MEMORY_BYTES_PER_STREAM: usize = 64 * 1024;

struct ShellLineHelper {
    completer: FilenameCompleter,
}

impl ShellLineHelper {
    fn new() -> Self {
        Self {
            completer: FilenameCompleter::new(),
        }
    }
}

impl Helper for ShellLineHelper {}
impl Validator for ShellLineHelper {}
impl Highlighter for ShellLineHelper {}

impl Hinter for ShellLineHelper {
    type Hint = String;
}

impl Completer for ShellLineHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        self.completer.complete(line, pos, ctx)
    }
}

/// Persistent shell session that maintains state
pub struct PersistentShell {
    process: Child,
    shell_cwd: String,
}

impl PersistentShell {
    /// Start a new persistent shell
    pub fn new() -> Result<Self> {
        let initial_cwd = std::env::current_dir()?.to_string_lossy().to_string();

        let process = Command::new("bash")
            .arg("--norc")
            .arg("--noprofile")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(&initial_cwd)
            .spawn()?;

        Ok(Self {
            process,
            shell_cwd: initial_cwd,
        })
    }

    /// Execute a command and return the output
    pub fn execute(&mut self, command: &str) -> Result<String> {
        let stdin = self
            .process
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Failed to get stdin"))?;

        // Create a unique marker for command completion
        let marker = format!("__VYBRID_END_{}__", std::process::id());

        // Send command with marker and pwd for directory tracking
        let full_command = if command.trim().starts_with("cd ") {
            format!("{}; echo '{}'; pwd\n", command, marker)
        } else {
            format!("{}; echo '{}'\n", command, marker)
        };

        stdin.write_all(full_command.as_bytes())?;
        stdin.flush()?;

        // Read output until we see the marker
        let stdout = self
            .process
            .stdout
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Failed to get stdout"))?;

        let mut reader = BufReader::new(stdout);
        let mut output = String::new();
        let mut line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break, // EOF
                Ok(_) => {
                    if line.contains(&marker) {
                        // If this was a cd command, the next line is the new directory
                        if command.trim().starts_with("cd ") {
                            line.clear();
                            if reader.read_line(&mut line).is_ok() && !line.is_empty() {
                                self.shell_cwd = line.trim().to_string();
                            }
                        }
                        break;
                    }
                    output.push_str(&line);
                }
                Err(e) => return Err(anyhow::anyhow!("Read error: {}", e)),
            }
        }

        Ok(output)
    }

    /// Get current working directory
    pub fn cwd(&self) -> &str {
        &self.shell_cwd
    }

    /// Sync Vybrid's directory to match shell's
    pub fn sync_directory(&self) -> Result<()> {
        std::env::set_current_dir(&self.shell_cwd)?;
        Ok(())
    }
}

impl Drop for PersistentShell {
    fn drop(&mut self) {
        // Try to gracefully terminate
        if let Some(stdin) = self.process.stdin.as_mut() {
            let _ = stdin.write_all(b"exit\n");
        }

        // Wait briefly, then kill if needed
        thread::sleep(Duration::from_millis(100));
        let _ = self.process.kill();
    }
}

// Preserve stdout-before-stderr playback without keeping entire logs in memory.
async fn read_output(mut pipe: impl AsyncRead + Unpin) -> io::Result<SpooledTempFile> {
    let mut spool = tempfile::spooled_tempfile(IN_MEMORY_BYTES_PER_STREAM);
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            spool.rewind()?;
            return Ok(spool);
        }
        spool.write_all(&buf[..n])?;
    }
}

fn display_output(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut buf = [0; 8192];
    let mut pending = 0;
    loop {
        let n = input.read(&mut buf[pending..])?;
        let len = pending + n;
        // At most three bytes can belong to an unfinished UTF-8 character.
        // Keep them until the next read, or let from_utf8_lossy handle EOF.
        let mut end = len;
        let tail = &buf[len.saturating_sub(3)..len];
        if let Some(chunk) = tail.utf8_chunks().last() {
            let last = chunk.invalid();
            if n != 0 && std::str::from_utf8(last).is_err_and(|e| e.error_len().is_none()) {
                end -= last.len();
            }
        }
        // Like the CLI's print macros, tolerate a closed terminal or pipe.
        if output
            .write_all(String::from_utf8_lossy(&buf[..end]).as_bytes())
            .is_err()
            || n == 0
        {
            break;
        }
        pending = len - end;
        buf.copy_within(end..len, 0);
    }
    // A final partial line must be visible before stderr and the next prompt.
    let _ = output.flush();
    Ok(())
}

fn spawn_command(input: &str) -> io::Result<tokio::process::Child> {
    tokio::process::Command::new("bash")
        .arg("-c")
        .arg(input)
        .current_dir(std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/")))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

async fn collect_output(
    mut child: tokio::process::Child,
    limit: Duration,
) -> Result<(SpooledTempFile, SpooledTempFile)> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("stderr was not piped"))?;
    // A full pipe blocks the child, so drain both while waiting for it to exit.
    let result = tokio::time::timeout(limit, async {
        tokio::try_join!(child.wait(), read_output(stdout), read_output(stderr))
    })
    .await;

    let error = match result {
        Ok(Ok((_, out, err))) => return Ok((out, err)),
        Ok(Err(error)) => error.into(),
        Err(_) => anyhow::anyhow!("command timed out after {}s", limit.as_secs()),
    };
    // Only an unreaped child still owns its PID. A pipe may outlive its owner.
    if let Some(pid) = child.id() {
        crate::process_tree::kill(pid).await;
        let _ = child.kill().await;
    }
    Err(error)
}

async fn run_command(input: &str) -> Result<()> {
    let limit = Duration::from_secs(INTERACTIVE_COMMAND_TIMEOUT_SECS);
    let (stdout, stderr) = collect_output(spawn_command(input)?, limit).await?;
    display_output(stdout, io::stdout().lock())?;
    display_output(stderr, io::stderr().lock())?;
    Ok(())
}

/// Enter interactive persistent shell mode
pub fn enter_shell_mode() -> Result<()> {
    // The synchronous entry point can be called from an existing Tokio runtime.
    // Keep blocking readline and file I/O on one thread for the whole session.
    thread::Builder::new()
        .name("vybrid-shell".into())
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(shell_loop())
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("interactive shell thread failed"))?
}

async fn shell_loop() -> Result<()> {
    println!("{}", style("Entering Persistent Shell Mode").cyan().bold());
    println!("{}", style("Directory changes and state persist!").dim());
    println!(
        "{}",
        style("Type 'exit' or press Enter on empty line to return to Vybrid").dim()
    );
    println!();

    // Display current directory
    let cwd = std::env::current_dir()?;
    println!("Current directory: {}", style(cwd.display()).yellow());
    println!();

    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();

    // Handle Ctrl+C gracefully
    ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    })
    .ok();

    let mut editor = Editor::<ShellLineHelper, DefaultHistory>::new()?;
    editor.set_helper(Some(ShellLineHelper::new()));

    while running.load(Ordering::SeqCst) {
        // Get current directory for prompt
        let cwd = std::env::current_dir()
            .map(|p| {
                if let Some(home) = dirs::home_dir() {
                    p.strip_prefix(&home)
                        .map(|rel| format!("~/{}", rel.display()))
                        .unwrap_or_else(|_| p.display().to_string())
                } else {
                    p.display().to_string()
                }
            })
            .unwrap_or_else(|_| "?".to_string());

        // Get base directory name
        let dir_name = std::path::Path::new(&cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or(cwd.clone());

        // Read input
        let prompt = format!("{} {} ", style("shell").green(), style(dir_name).cyan());
        let input = match editor.readline(&prompt) {
            Ok(input) => input,
            Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => break,
            Err(e) => {
                println!("{}: {}", style("Error").red(), e);
                break;
            }
        };

        let input = input.trim();

        // Handle exit
        if input.is_empty() || input == "exit" || input == "quit" {
            break;
        }

        // Handle cd specially to update Vybrid's cwd
        if input == "cd" || input.starts_with("cd ") {
            let path = input.strip_prefix("cd").unwrap_or("").trim();
            match crate::project_context::change_working_directory(path) {
                Ok(new_cwd) => {
                    println!(
                        "{}",
                        style(format!(
                            "Changed to: {}",
                            crate::project_context::format_path_for_display(&new_cwd)
                        ))
                        .dim()
                    );
                }
                Err(e) => {
                    println!("{}: {}", style("Error").red(), e);
                }
            }
            continue;
        }

        // Handle pwd
        if input == "pwd" {
            match std::env::current_dir() {
                Ok(cwd) => println!("{}", cwd.display()),
                Err(e) => println!("{}: {}", style("Error").red(), e),
            }
            continue;
        }

        // Handle clear
        if input == "clear" {
            print!("\x1B[2J\x1B[1;1H");
            crate::stdio::flush_stdout();
            continue;
        }

        if let Err(error) = run_command(input).await {
            println!("{}: {}", style("Error").red(), error);
        }
    }

    println!();
    println!("{}", style("Exited shell mode").dim());

    // Display synced directory
    if let Ok(cwd) = std::env::current_dir() {
        println!("Vybrid directory: {}", style(cwd.display()).cyan());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn small_output_stays_in_memory_and_flushes_without_a_newline() {
        let file = read_output(&b"hello"[..]).await.unwrap();
        assert!(!file.is_rolled());
        let mut terminal = io::LineWriter::new(Vec::new());
        display_output(file, &mut terminal).unwrap();
        assert_eq!(terminal.get_ref(), b"hello");
    }

    #[tokio::test]
    async fn replay_preserves_split_characters_and_replaces_invalid_bytes() {
        let mut bytes = vec![b'Z'; 8191];
        bytes.extend_from_slice("🦀 café\n".repeat(10000).as_bytes());
        bytes.extend_from_slice(&[0x80, 0xff, 0xe2, 0x90]);
        let file = read_output(bytes.as_slice()).await.unwrap();
        assert!(file.is_rolled());
        let mut received = Vec::new();
        display_output(file, &mut received).unwrap();
        assert_eq!(received, String::from_utf8_lossy(&bytes).as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drains_both_full_pipes_even_when_the_command_fails() {
        // Write stderr first so reading stdout to EOF before stderr would hang.
        let child = spawn_command("printf '%262144s' E >&2; printf '%262144s' O; exit 7").unwrap();
        let (stdout, stderr) = collect_output(child, Duration::from_secs(5)).await.unwrap();
        for (file, marker) in [(stdout, b'O'), (stderr, b'E')] {
            assert!(file.is_rolled());
            let mut bytes = Vec::new();
            display_output(file, &mut bytes).unwrap();
            assert_eq!(bytes.len(), 262144);
            assert_eq!(bytes.pop(), Some(marker));
            assert!(bytes.iter().all(|&byte| byte == b' '));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_and_reaps_the_command() {
        let child = spawn_command("exec sleep 30").unwrap();
        #[cfg(target_os = "linux")]
        let pid = child.id().unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            collect_output(child, Duration::from_millis(100)),
        )
        .await
        .expect("the command should stop at its deadline");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("command timed out"));
        #[cfg(target_os = "linux")]
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }
}
