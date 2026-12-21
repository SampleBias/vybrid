//! The only write path for delegated turns. Ownership is assigned by Primary,
//! never supplied by a model tool call.
use super::control::Status;
use super::files::{self, Version};
use super::launch::Roots;
use super::{clean, Assignment, Task};
use crate::client::groq::{FunctionDef, Tool};
use crate::lifecycle::{self, Snapshot};
use crate::lsp::{RustLspOperation, RustLspQuery, RustLspState};
use crate::tools::{executor, file_ops, output};
use crate::{AgentRole, ToolOutcome, ToolRuntime};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn advertised(write: bool) -> Vec<Tool> {
    let mut tools: Vec<_> = crate::get_all_tools()
        .iter()
        .filter(|tool| {
            let name = tool.function.name.as_str();
            matches!(
                name,
                "read_file" | "read_multiple_files" | "rust_lsp_query" | "run_cargo"
            ) || write && matches!(name, "edit_file" | "create_file")
        })
        .cloned()
        .collect();
    for tool in &mut tools {
        let description = match tool.function.name.as_str() {
            "create_file" => "Create a NEW file at an assigned relative path. Never overwrites.",
            "edit_file" => "Replace an exact snippet in an assigned file after read_file. Use a relative path.",
            "run_cargo" => "Ask Primary to run cargo test with a specific test filter or test target. Do not set manifest_path or working_directory.",
            _ => continue,
        };
        tool.function.description = description.into();
    }
    tools.push(Tool {
        tool_type: "function".into(),
        function: FunctionDef {
            name: "list_project_files".into(),
            description: "List project-relative source files, optionally filtered by a substring."
                .into(),
            parameters: json!({"type":"object","properties":{"contains":{"type":"string"}}}),
        },
    });
    tools
}

pub(super) fn tools(write: bool) -> &'static [Tool] {
    static READ: LazyLock<Vec<Tool>> = LazyLock::new(|| advertised(false));
    static WRITE: LazyLock<Vec<Tool>> = LazyLock::new(|| advertised(true));
    if write {
        &WRITE
    } else {
        &READ
    }
}

pub(super) fn primary_tools() -> &'static [Tool] {
    static PRIMARY: LazyLock<Vec<Tool>> = LazyLock::new(|| {
        advertised(false)
            .into_iter()
            .filter(|tool| tool.function.name != "run_cargo")
            .collect()
    });
    &PRIMARY
}

pub(super) struct Access {
    pub slot: usize,
    pub assignment: Assignment,
    pub lost: CancellationToken,
    pub lsp_blocked: bool,
    pub(super) protected_edits: BTreeSet<String>,
    reads: HashMap<String, Version>,
}

impl Access {
    pub fn new(slot: usize, assignment: Assignment, lost: CancellationToken) -> Self {
        Self {
            slot,
            assignment,
            lost,
            reads: HashMap::new(),
            lsp_blocked: false,
            protected_edits: BTreeSet::new(),
        }
    }

    fn owns(&self, path: &str) -> bool {
        self.assignment.files.iter().any(|p| p == path)
    }

    fn writable(&self, path: &str) -> Result<()> {
        ensure!(!self.lost.is_cancelled(), "worker disconnected");
        ensure!(self.owns(path), "outside your assigned files: {path}");
        Ok(())
    }
}

#[derive(Default)]
struct Tracking {
    expected: Option<Snapshot>,
    dirty: BTreeSet<String>,
    allowed: BTreeSet<String>,
    branch: (String, bool),
    index: String,
}

async fn index_state(root: &Path) -> Result<String> {
    lifecycle::git(root, &["ls-files", "--stage", "-z"], None).await
}

async fn branch(root: &Path) -> Result<(String, bool)> {
    let head = lifecycle::git(root, &["rev-parse", "--abbrev-ref", "HEAD"], None).await;
    match head {
        Ok(name) => Ok((
            format!(
                "{} {}",
                name.trim(),
                lifecycle::git(root, &["rev-parse", "HEAD"], None)
                    .await?
                    .trim()
            ),
            false,
        )),
        Err(_) => Ok((
            lifecycle::git(root, &["symbolic-ref", "--short", "HEAD"], None)
                .await?
                .trim()
                .to_owned(),
            true,
        )),
    }
}

#[derive(Default)]
pub(super) struct Workspace(Mutex<Tracking>);

impl Workspace {
    pub async fn begin(&self, roots: &Roots, baseline: &Snapshot) -> Result<()> {
        let mut state = self.0.lock().await;
        let branch = branch(&roots.git).await?;
        let status = lifecycle::git(
            &roots.git,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=all",
                "-z",
            ],
            None,
        )
        .await?;
        state.dirty = status
            .split_terminator('\0')
            // An unborn repository's untracked files are its initial project
            // contents. Snapshots still catch any external changes to them.
            .filter(|line| !(branch.1 && line.starts_with("?? ")))
            .filter_map(|line| {
                let path = roots.git.join(line.get(3..)?);
                Some(path.strip_prefix(&roots.cargo).ok()?.to_str()?.to_string())
            })
            .collect();
        state.expected = Some(baseline.clone());
        state.branch = branch;
        state.index = index_state(&roots.git).await?;
        Ok(())
    }

    pub async fn context(&self) -> String {
        let state = self.0.lock().await;
        let dirty: Vec<_> = state
            .dirty
            .iter()
            .filter(|s| files::validate(s).is_ok())
            .take(100)
            .collect();
        format!(
            "Branch {}. Existing edits requiring explicit user permission: {dirty:?}",
            clean(&state.branch.0, 150)
        )
    }

    pub async fn allow(&self, path: &str) -> Result<()> {
        files::validate(path)?;
        let mut state = self.0.lock().await;
        ensure!(
            state.dirty.contains(path),
            "no existing edits recorded there"
        );
        state.allowed.insert(path.into());
        Ok(())
    }

    pub async fn verify(
        &self,
        roots: &Roots,
        candidate: &Snapshot,
        from_gates: bool,
    ) -> Result<()> {
        let mut state = self.0.lock().await;
        state.check_identity(roots).await?;
        let expected = state.expected.as_ref().context("missing mesh baseline")?;
        if expected != candidate {
            let paths = expected.changed_paths(candidate).await?;
            ensure!(
                from_gates
                    && paths == [roots.cargo.join("Cargo.lock")]
                    && !state.dirty.contains("Cargo.lock"),
                "unexpected workspace change. Review {} before restarting /mesh",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .take(6)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            state.expected = Some(candidate.clone());
        }
        Ok(())
    }
}

impl Tracking {
    async fn check_identity(&self, roots: &Roots) -> Result<()> {
        ensure!(
            branch(&roots.git).await? == self.branch
                && index_state(&roots.git).await? == self.index,
            "branch, commit or Git index changed outside Primary"
        );
        Ok(())
    }

    async fn unchanged(&self, root: &Path) -> Result<&Snapshot> {
        let expected = self.expected.as_ref().context("missing baseline")?;
        ensure!(
            lifecycle::snapshot(root).await? == *expected,
            "checkout changed outside Primary. Review before restarting /mesh"
        );
        Ok(expected)
    }
}

pub(super) async fn listing(root: &Path, filter: &str) -> Result<String> {
    let paths = lifecycle::git(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ],
        None,
    )
    .await?;
    Ok(output::truncate_utf8_middle(
        &paths
            .split_terminator('\0')
            .filter(|p| p.contains(filter) && files::validate(p).is_ok())
            .take(1000)
            .collect::<Vec<_>>()
            .join("\n"),
        16384,
        "file list",
    ))
}

pub(super) fn target_test(args: &mut Value, root: &Path) -> Result<()> {
    ensure!(
        args["subcommand"] == "test"
            && args["manifest_path"].is_null()
            && args["working_directory"].is_null(),
        "only targeted cargo test is available in mesh. Omit manifest_path and working_directory"
    );
    let extra = args["extra_args"]
        .as_array()
        .context("supply a test filter or --test target")?;
    let mut iter = extra.iter().filter_map(Value::as_str);
    let mut targeted = false;
    while let Some(flag) = iter.next() {
        match flag {
            "--" => break,
            "--test" => {
                let target = iter.next().context("expected a test target")?;
                ensure!(
                    !target.contains(['*', '?', '[']) && !target.trim().is_empty(),
                    "supply a specific test target"
                );
                targeted = true;
            }
            _ if flag.starts_with("--test=") => {
                let target = &flag[7..];
                ensure!(
                    !target.contains(['*', '?', '[']) && !target.trim().is_empty(),
                    "supply a specific test target"
                );
                targeted = true;
            }
            "-p" | "--package" | "--features" | "-F" | "-j" | "--jobs" => {
                iter.next();
            }
            "-q"
            | "--quiet"
            | "-v"
            | "--verbose"
            | "--offline"
            | "--locked"
            | "--frozen"
            | "--release"
            | "--lib"
            | "--all-features"
            | "--no-default-features" => {}
            _ if flag.starts_with('-') => bail!("option not available to a targeted mesh test"),
            _ => {
                ensure!(!flag.trim().is_empty(), "expected a specific test filter");
                targeted = true;
            }
        }
    }
    ensure!(
        targeted,
        "supply a test filter or --test target. Primary runs all gates"
    );
    AgentRole::Verifier
        .check_call("run_cargo", &args.to_string())
        .map_err(anyhow::Error::msg)?;
    args["working_directory"] = json!(root);
    Ok(())
}

fn argument<'a>(args: &'a Value, keys: &[&str]) -> Result<&'a str> {
    keys.iter()
        .find_map(|k| args[*k].as_str())
        .with_context(|| format!("missing {}", keys[0]))
}

fn excerpt(text: &str, args: &Value) -> Result<String> {
    let start = if let Some(offset) = args["start_byte"].as_u64() {
        offset as usize
    } else {
        let skip = args["start_line"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
        text.split_inclusive('\n').take(skip).map(str::len).sum()
    };
    let rest = text.get(start..).context("invalid UTF-8 byte offset")?;
    let count = args["line_count"].as_u64().unwrap_or(u64::MAX) as usize;
    let bytes = args["max_bytes"].as_u64().unwrap_or(32768).clamp(1, 65536) as usize;
    let len = rest
        .split_inclusive('\n')
        .take(count)
        .map(str::len)
        .sum::<usize>()
        .min(bytes);
    let len = rest.floor_char_boundary(len);
    Ok(format!(
        "{} bytes, next_byte {}, more {}\n{}",
        text.len(),
        start + len,
        start + len < text.len(),
        &rest[..len]
    ))
}

async fn ensure_visible(root: &Path, path: &str) -> Result<()> {
    files::validate(path)?;
    let mut git = tokio::process::Command::new("git");
    crate::process_tree::strip_credentials(&mut git);
    let child = git
        .current_dir(root)
        .args(["check-ignore", "--quiet", "--"])
        .arg(format!("./{path}"))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let output = lifecycle::finish_within(child, std::time::Duration::from_secs(10)).await?;
    match output.status.code() {
        Some(1) => Ok(()),
        Some(0) => bail!("ignored path is outside the candidate: {path}"),
        _ => bail!("could not establish Git visibility for {path}"),
    }
}

async fn read_version(root: &Path, path: &str) -> Result<Version> {
    let root = root.to_owned();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || files::read(&root, &path)).await?
}

pub(super) async fn read_one(
    root: &Path,
    path: &str,
    args: &Value,
    access: Option<&mut Access>,
) -> Result<String> {
    ensure_visible(root, path).await?;
    let version = read_version(root, path).await?;
    let body = excerpt(&version.text, args)?;
    if let Some(worker) = access.filter(|a| a.owns(path)) {
        worker.reads.insert(path.to_owned(), version);
    }
    Ok(format!("{path} • {body}"))
}

fn prepare(args: &Value, path: &str, version: &Version) -> Result<(String, String)> {
    let old = argument(args, &["original_snippet", "old_string"])?;
    ensure!(!old.is_empty(), "expected nonempty original snippet");
    file_ops::prepare_edit(
        version.text.clone(),
        path,
        old,
        argument(args, &["new_snippet", "new_string"])?,
        args["context_before"].as_str(),
        args["context_after"].as_str(),
    )
}

impl Task {
    pub(super) async fn tool(
        &self,
        mut worker: Option<&mut Access>,
        name: &str,
        raw: &str,
        runtime: &ToolRuntime,
    ) -> Result<ToolOutcome> {
        let writer = worker
            .as_deref()
            .is_some_and(|a| !a.assignment.files.is_empty());
        let allowed = if worker.is_some() {
            tools(writer)
        } else {
            primary_tools()
        };
        ensure!(
            allowed.iter().any(|t| t.function.name == name),
            "tool unavailable in this mesh assignment"
        );
        let mut args: Value = serde_json::from_str(raw)?;
        ensure!(args.is_object(), "supply a JSON object");
        let roots = &self.pool.roots;
        let root = &roots.cargo;
        let _permit = if let Some(access) = worker.as_deref() {
            tokio::select! {
                biased;
                _ = access.lost.cancelled() => bail!("worker disconnected"),
                permit = self.ctrl.permit() => permit?,
            }
        } else {
            self.ctrl.permit().await?
        };
        let output = match name {
            "list_project_files" => listing(root, args["contains"].as_str().unwrap_or("")).await?,
            "read_file" => read_one(root, argument(&args, &["file_path"])?, &args, worker).await?,
            "read_multiple_files" => {
                let paths = args["file_paths"]
                    .as_array()
                    .context("missing file_paths")?;
                ensure!(
                    (1..=8).contains(&paths.len()),
                    "request between 1 and 8 paths"
                );
                let mut texts = Vec::new();
                for value in paths {
                    let path = value.as_str().context("expected a filename")?;
                    texts.push(read_one(root, path, &args, worker.as_deref_mut()).await?);
                }
                texts.join("\n\n")
            }
            "rust_lsp_query" => {
                let operation = RustLspOperation::parse(argument(&args, &["operation"])?)
                    .context("unknown Rust Analyzer operation")?;
                let needs_server = !matches!(operation, RustLspOperation::Status);
                if needs_server {
                    // A model may return READY even after a failed query. Only a
                    // successful retry can clear this prerequisite for the handoff.
                    if let Some(access) = worker.as_deref_mut() {
                        access.lsp_blocked = true;
                    }
                    self.wait_for_analyzer().await?;
                }
                let _ordered = self.work.0.lock().await;
                let (file_path, text) = if let Some(path) =
                    args["file_path"].as_str().or_else(|| args["path"].as_str())
                {
                    ensure_visible(root, path).await?;
                    let source = read_version(root, path).await?;
                    (
                        Some(root.join(path).to_string_lossy().into_owned()),
                        Some(source.text),
                    )
                } else {
                    (None, None)
                };
                let query = RustLspQuery {
                    operation,
                    file_path,
                    line: args["line"].as_u64().map(|n| n as u32),
                    character: args["character"].as_u64().map(|n| n as u32),
                };
                let result = self.pool.lsp.query_with_text(query, text).await?;
                if needs_server {
                    ensure!(
                        self.pool.lsp.is_connected().await,
                        "Rust Analyzer disconnected"
                    );
                    if let Some(access) = worker {
                        access.lsp_blocked = false;
                    }
                }
                result
            }
            "run_cargo" => {
                ensure!(
                    worker.is_some(),
                    "Primary inspects the project without running tests during planning"
                );
                target_test(&mut args, root)?;
                let state = self.work.0.lock().await;
                state.unchanged(root).await?;
                self.ctrl.check()?;
                ensure!(
                    worker.as_deref().is_some_and(|a| !a.lost.is_cancelled()),
                    "worker disconnected"
                );
                let result = crate::process_tree::CANCELLATION
                    .scope(
                        self.ctrl.cancel.clone(),
                        executor::execute_tool_outcome(name, &args.to_string(), runtime),
                    )
                    .await;
                state.unchanged(root).await?;
                return result;
            }
            "edit_file" | "create_file" => {
                self.edit(
                    worker.context("Primary requires an assigned writer")?,
                    name,
                    &args,
                )
                .await?
            }
            _ => bail!("unavailable mesh tool"),
        };
        Ok(ToolOutcome {
            output,
            exit_status: None,
        })
    }

    async fn wait_for_analyzer(&self) -> Result<()> {
        use tokio::time::{sleep, timeout, Duration};
        let ready = async {
            while matches!(self.pool.lsp.status().await.state, RustLspState::Connecting) {
                self.ctrl.check()?;
                sleep(Duration::from_millis(100)).await;
            }
            ensure!(
                self.pool.lsp.is_connected().await,
                "Rust Analyzer unavailable. Retry with /mesh lsp"
            );
            Ok(())
        };
        timeout(Duration::from_secs(15), ready)
            .await
            .context("Rust Analyzer is still starting. Retry when connected")?
    }

    async fn edit(&self, worker: &mut Access, name: &str, args: &Value) -> Result<String> {
        let roots = &self.pool.roots;
        let path = argument(args, &["path", "file_path"])?;
        worker.writable(path)?;
        files::check_path(&roots.cargo, path)?;
        let (content, summary) = match name {
            "edit_file" => {
                let previous = worker
                    .reads
                    .get(path)
                    .context("read this file before editing it")?;
                let (content, preview) = prepare(args, path, previous)?;
                if args["dry_run"] == true {
                    return Ok(format!("Dry run\n{preview}"));
                }
                ensure!(content != previous.text, "edit would not change {path}");
                (content, format!("Edited {path}"))
            }
            _ => (
                argument(args, &["content"])?.to_owned(),
                format!("Created {path}"),
            ),
        };
        let mut state = self.work.0.lock().await;
        if state.dirty.contains(path) && !state.allowed.contains(path) {
            worker.protected_edits.insert(path.into());
            bail!("existing user edits in {path}. Ask Primary for /mesh allow {path}, then retry");
        }
        ensure_visible(&roots.cargo, path).await?;
        let flags = lifecycle::git(
            &roots.cargo,
            &["--literal-pathspecs", "ls-files", "-v", "-z", "--", path],
            None,
        )
        .await?;
        ensure!(
            flags.is_empty() || flags.starts_with("H "),
            "Git index flags prevent reliable tracking of {path}"
        );
        state.check_identity(roots).await?;
        let before = state.unchanged(&roots.cargo).await?.clone();
        let absolute = roots.cargo.join(path);
        if name == "create_file" {
            ensure!(
                !absolute.try_exists()?,
                "create_file only creates new files. Read and edit the existing file"
            );
        }
        worker.writable(path)?;
        self.ctrl.check()?;
        let expected = if name == "edit_file" {
            worker.reads.remove(path)
        } else {
            None
        };
        let target = path.to_owned();
        let root = roots.cargo.clone();
        let lost = worker.lost.clone();
        let cancelled = self.ctrl.cancel.clone();
        let intended = tokio::task::spawn_blocking(move || {
            files::apply(&root, &target, expected.as_ref(), &content, || {
                !lost.is_cancelled() && !cancelled.is_cancelled()
            })?;
            Ok::<_, anyhow::Error>(content)
        })
        .await??;
        state.expected = None;
        self.ctrl.board.worker(worker.slot, |w| {
            if !w.files.iter().any(|p| p == path) {
                w.files.push(path.into());
            }
            w.set(Status::Working, &summary);
        });
        self.save_progress();
        let after = lifecycle::snapshot(&roots.cargo).await?;
        ensure!(
            before.changed_paths(&after).await? == [absolute.clone()],
            "could not attribute change to {path} alone. Check for external edits or ignored files"
        );
        ensure!(
            read_version(&roots.cargo, path).await?.text == intended,
            "a concurrent edit changed the contents of {path}"
        );
        state.expected = Some(after);
        worker.protected_edits.remove(path);
        if path.ends_with(".rs") && self.pool.lsp.is_connected().await {
            if let Err(error) = self.pool.lsp.sync_document(&absolute, &intended).await {
                self.ctrl
                    .board
                    .update(|v| v.lsp = format!("Error refreshing document: {error}"));
            }
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worker_tools_deny_unassigned_writes_and_shell_access() {
        assert!(primary_tools().iter().all(|t| !matches!(
            t.function.name.as_str(),
            "edit_file" | "create_file" | "run_cargo"
        )));
        for writer in [false, true] {
            let has = |name: &str| tools(writer).iter().any(|t| t.function.name == name);
            assert_eq!(has("edit_file"), writer);
            assert_eq!(has("create_file"), writer);
            for denied in [
                "execute_bash_command",
                "create_multiple_files",
                "cargo_metadata",
                "run_shell",
                "mesh",
            ] {
                assert!(!has(denied));
            }
        }
    }

    #[test]
    fn targeted_tests_require_a_real_filter_or_test_target() {
        for extra in [
            json!(["--workspace", "-j", "1"]),
            json!(["--", "--test-threads", "1"]),
            json!(["--lib"]),
            json!(["--test", "cli", "--workspace"]),
            json!(["--test=*"]),
            json!(["--test", "cli*"]),
            json!(["-p", "package"]),
            json!(["--config", "a"]),
            json!(["ok", "--", "--logfile", "file"]),
        ] {
            let mut args = json!({"subcommand":"test","extra_args":extra});
            assert!(
                target_test(&mut args, Path::new("/workspace")).is_err(),
                "{args}"
            );
        }
        for extra in [
            json!(["--lib", "module::test"]),
            json!(["--test", "cli"]),
            json!(["-p", "one", "filter", "--", "--exact"]),
        ] {
            let mut args = json!({"subcommand":"test","extra_args":extra});
            target_test(&mut args, Path::new("/workspace")).unwrap();
            assert_eq!(args["working_directory"], "/workspace");
        }
    }

    #[tokio::test]
    async fn git_visibility_includes_new_files_and_rejects_ignored_files() {
        let root = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success());
        std::fs::write(root.path().join(".gitignore"), "ignored*\n").unwrap();
        std::fs::write(root.path().join("ignored.txt"), "untouched").unwrap();
        for path in ["ignored.txt", "ignored-new.rs", ".env", "../file"] {
            assert!(ensure_visible(root.path(), path).await.is_err(), "{path}");
        }
        ensure_visible(root.path(), "new file.rs").await.unwrap();
    }
}
