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
        // Send one spelling per argument. Keep accepting older aliases in the broker.
        let schema = &mut tool.function.parameters;
        if let Some(object) = schema.as_object_mut() {
            object.remove("description");
        }
        if let Some(properties) = schema["properties"].as_object_mut() {
            for value in properties.values_mut().filter_map(Value::as_object_mut) {
                value.remove("description");
            }
            let aliases: &[&str] = match tool.function.name.as_str() {
                "edit_file" => &["file_path", "old_string", "new_string"],
                "create_file" => &["file_path"],
                "rust_lsp_query" => &["path"],
                _ => &[],
            };
            for &alias in aliases {
                properties.remove(alias);
            }
        }
        let description = match tool.function.name.as_str() {
            "read_file" => "Read a relative path. Lines start at 1. A file larger than the page returns an outline until start_line or symbol is set. Continue with start_byte=next_byte.",
            "read_multiple_files" => "Read up to 8 relative paths. Continue partial files with read_file.",
            "rust_lsp_query" => "Rust Analyzer. Supply file_path except for status or global diagnostics. Positions are zero-based UTF-16.",
            "create_file" => {
                schema["required"] = json!(["path","content"]);
                "Create a new assigned file. Start with a small working scaffold."
            }
            "edit_file" => {
                schema["required"] = json!(["path","original_snippet","new_snippet"]);
                "Replace exact text. Read existing files once. Your last successful write is fresh. Use nearby context for duplicates or dry_run to preview."
            }
            "run_cargo" => {
                tool.function.name = "run_targeted_test".into();
                tool.function.parameters = json!({
                    "type":"object","additionalProperties":false,
                    "properties":{
                        "filter":{"type":"string","description":"Unit test name or module substring"},
                        "package":{"type":"string","description":"Optional exact Cargo package name"},
                        "test_target":{"type":"string","description":"Exact integration test target, e.g. cli for tests/cli.rs"}
                    }
                });
                "Run one filtered unit test or a named integration target. No flags or paths."
            }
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
            .filter(|tool| tool.function.name != "run_targeted_test")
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

async fn metadata(root: &Path) -> Result<Value> {
    let mut cmd = tokio::process::Command::new("cargo");
    crate::process_tree::strip_credentials(&mut cmd);
    let child = cmd
        .args(["metadata", "--offline", "--no-deps", "--format-version=1"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let result = lifecycle::finish_within(child, std::time::Duration::from_secs(15)).await?;
    ensure!(
        result.status.success(),
        "Cargo could not enumerate targets: {}",
        clean(&String::from_utf8_lossy(&result.stderr), 240)
    );
    Ok(serde_json::from_slice(&result.stdout)?)
}

async fn test_request(input: &Value, root: &Path) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Test {
        package: Option<String>,
        filter: Option<String>,
        test_target: Option<String>,
    }
    let Test {
        mut package,
        filter,
        test_target,
    } = serde_json::from_value(input.clone())?;
    ensure!(
        test_target.is_some() || filter.is_some(),
        "specify a filter or test_target"
    );
    for item in [&package, &filter, &test_target].into_iter().flatten() {
        ensure!(
            !item.trim().is_empty()
                && !item.starts_with('-')
                && !item.contains(['*', '?', '['])
                && !item.chars().any(char::is_control),
            "expected a literal name, without flags or globs"
        );
    }
    let mut extra = vec!["--offline".to_owned()];
    if package.is_some() || test_target.is_some() {
        let info = metadata(root).await?;
        let packages = info["packages"].as_array().context("no Cargo packages")?;
        let names: Vec<_> = packages.iter().filter_map(|p| p["name"].as_str()).collect();
        if let Some(name) = &package {
            ensure!(
                names.contains(&name.as_str()),
                "available packages: {}",
                names.join(", ")
            );
        }
        if let Some(target) = test_target {
            let available: Vec<_> = packages
                .iter()
                .filter(|p| package.as_ref().is_none_or(|n| p["name"] == *n))
                .flat_map(|p| p["targets"].as_array().into_iter().flatten())
                .filter(|t| t["kind"][0] == "test")
                .filter_map(|t| t["name"].as_str())
                .collect();
            ensure!(available.contains(&target.as_str()), "unknown integration test {target}. Available targets: {:?}. For unit tests use filter", available);
            if package.is_none() {
                let mut owners = packages
                    .iter()
                    .filter(|p| {
                        p["targets"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|t| t["kind"][0] == "test" && t["name"] == target)
                    })
                    .filter_map(|p| p["name"].as_str());
                package = owners.next().map(str::to_owned);
                ensure!(
                    owners.next().is_none(),
                    "multiple packages have test {target}. Include package"
                );
            }
            extra.extend(["--test".into(), target]);
        }
    }
    if package.is_none() {
        extra.push("--workspace".into());
    }
    extra.extend(filter);
    let mut args = json!({"subcommand":"test","package":package,"extra_args":extra});
    target_test(&mut args, root)?;
    Ok(args)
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
    if extra.iter().any(|v| v == "--workspace") {
        ensure!(
            !extra
                .iter()
                .filter_map(Value::as_str)
                .any(|s| s == "--test" || s.starts_with("--test=")),
            "select one package for an integration test"
        );
    }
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
            | "--workspace"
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

fn page_bytes(args: &Value) -> usize {
    args["max_bytes"].as_u64().unwrap_or(8192).clamp(1, 65536) as usize
}

fn has_range(args: &Value) -> bool {
    args["start_byte"].as_u64().is_some()
        || args["start_line"].as_u64().is_some()
        || args["line_count"].as_u64().is_some()
}

fn window(text: &str, args: &Value, start_line: Option<u64>) -> Result<String> {
    let start = if let Some(offset) = args["start_byte"].as_u64() {
        offset as usize
    } else {
        let skip = start_line
            .or_else(|| args["start_line"].as_u64())
            .unwrap_or(1)
            .saturating_sub(1) as usize;
        text.split_inclusive('\n').take(skip).map(str::len).sum()
    };
    let rest = text.get(start..).context("invalid UTF-8 byte offset")?;
    let count = args["line_count"].as_u64().unwrap_or(u64::MAX) as usize;
    let len = rest
        .split_inclusive('\n')
        .take(count)
        .map(str::len)
        .sum::<usize>()
        .min(page_bytes(args));
    let len = rest.floor_char_boundary(len);
    Ok(format!(
        "{} bytes, next_byte {}, more {}\n{}",
        text.len(),
        start + len,
        start + len < text.len(),
        &rest[..len]
    ))
}

/// Honor the advertised read: an unscoped file larger than the page is an
/// outline, and `symbol` selects one top-level Rust item. An explicit
/// `start_line`, `line_count`, or `start_byte` keeps the ranged page.
fn excerpt(path: &str, text: &str, args: &Value) -> Result<String> {
    if !has_range(args) {
        match file_ops::classify_unscoped(
            path,
            text,
            text.len() as u64,
            false,
            page_bytes(args),
            args["symbol"].as_str(),
        ) {
            file_ops::UnscopedRead::Page => {}
            file_ops::UnscopedRead::Symbol { line, note } => {
                let body = window(text, args, Some(line as u64))?;
                return Ok(format!("{note}\n{body}"));
            }
            file_ops::UnscopedRead::Text(body) => return Ok(body),
        }
    }
    window(text, args, None)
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
    let body = excerpt(path, &version.text, args)?;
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
    /// Reuse the workspace's incremental build when its lockfile is current.
    /// A new or stale lockfile may only be written in a private preview.
    pub(super) async fn preview_check(
        &self,
        store: &output::ToolOutputStore,
    ) -> Result<Option<String>> {
        use crate::tools::cargo::{run_cargo_report, DiagnosticFormat};
        let root = self.root();
        if root.join("Cargo.lock").try_exists()? {
            let (detail, status) = run_cargo_report(
                "check",
                false,
                None,
                None,
                &[
                    "--workspace".into(),
                    "--all-targets".into(),
                    "--locked".into(),
                ],
                Some(&root.to_string_lossy()),
                DiagnosticFormat::Json,
                store,
            )
            .await?;
            if status.success() {
                return Ok(None);
            }
            if !detail.contains("--locked") {
                return Ok(Some(detail));
            }
        }
        self.ctrl.check()?;
        let (_dir, cwd, _) = self.test_checkout().await?;
        let gates = lifecycle::run_gates(&cwd, &[lifecycle::Gate::Check], store).await;
        let check = &gates[0];
        ensure!(
            check.status != lifecycle::GateStatus::Blocked,
            "{}",
            check.detail
        );
        Ok((check.status == lifecycle::GateStatus::Fail).then(|| check.detail.clone()))
    }

    // Reviewers test an immutable Git snapshot in a private directory. Cargo
    // may generate a lock file or run build scripts while the writers progress.
    async fn test_checkout(&self) -> Result<(tempfile::TempDir, std::path::PathBuf, String)> {
        let roots = &self.pool.roots;
        let tree = self
            .work
            .0
            .lock()
            .await
            .unchanged(&roots.cargo)
            .await?
            .checkout_tree()?
            .to_owned();
        let dir = tempfile::tempdir_in(roots.runtime.path())?;
        let index = dir.path().join("index");
        let work = dir.path().join("source");
        lifecycle::git(&roots.git, &["read-tree", &tree], Some(&index)).await?;
        let prefix = format!("--prefix={}/", work.display());
        lifecycle::git(
            &roots.git,
            &["checkout-index", "--all", &prefix],
            Some(&index),
        )
        .await?;
        let cwd = work.join(roots.cargo.strip_prefix(&roots.git)?);
        Ok((dir, cwd, tree))
    }

    pub(super) async fn review_units(&self, slot: usize) -> Result<String> {
        let _permit = self.ctrl.permit().await?;
        let (_dir, cwd, tree) = self.test_checkout().await?;
        let meta = metadata(&cwd).await?;
        let targets = meta["packages"]
            .as_array()
            .context("no package metadata")?
            .iter()
            .flat_map(|pkg| pkg["targets"].as_array().into_iter().flatten());
        let mut extra = vec!["--offline", "--workspace"];
        let mut library = false;
        let mut bins = false;
        for target in targets {
            if target["test"] == true {
                match target["kind"][0].as_str() {
                    Some("lib" | "proc-macro") => library = true,
                    Some("bin") => bins = true,
                    _ => {}
                }
            }
        }
        if library {
            extra.push("--lib");
        }
        if bins {
            extra.push("--bins");
        }
        ensure!(library || bins, "no unit test targets in this workspace");
        let args = json!({"subcommand":"test","extra_args":extra,"working_directory":cwd});
        AgentRole::Verifier
            .check_call("run_cargo", &args.to_string())
            .map_err(anyhow::Error::msg)?;
        let runtime = ToolRuntime {
            output_store: output::ToolOutputStore::new(self.output.join(format!("worker-{slot}"))),
            ..Default::default()
        };
        let result = self.snapshot_test(slot, args, &runtime).await?;
        let label = if result.success() { "passed" } else { "failed" };
        Ok(format!(
            "Snapshot {tree} unit tests {label} • {}",
            self.redact(&output::truncate_utf8_middle(
                &result.output,
                1600,
                "unit test preview"
            ))
        ))
    }

    async fn snapshot_test(
        &self,
        slot: usize,
        args: Value,
        runtime: &ToolRuntime,
    ) -> Result<ToolOutcome> {
        self.ctrl.check()?;
        let cancel = self.ctrl.cancel.child_token();
        let raw = args.to_string();
        let run = crate::process_tree::CANCELLATION.scope(
            cancel.clone(),
            executor::execute_tool_outcome("run_cargo", &raw, runtime),
        );
        tokio::pin!(run);
        let result = tokio::select! {
            result = &mut run => result?,
            _ = self.ctrl.board.test_deadline(slot) => {
                cancel.cancel();
                let _ = run.await;
                bail!("unit test preview timed out. Primary will run final gates");
            }
        };
        Ok(result)
    }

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
            "run_targeted_test" => {
                let worker = worker.context(
                    "Primary inspects the project without running tests during planning",
                )?;
                let (_dir, cwd, _) = self.test_checkout().await?;
                args = test_request(&args, &cwd).await?;
                self.ctrl.check()?;
                ensure!(!worker.lost.is_cancelled(), "worker disconnected");
                return self.snapshot_test(worker.slot, args, runtime).await;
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
        let applied = read_version(&roots.cargo, path).await?;
        ensure!(
            applied.text == intended,
            "a concurrent edit changed the contents of {path}"
        );
        // This readback is already checked against the exact text the worker sent.
        // Only this assignment may reuse it. apply() still compares inode and bytes.
        worker.reads.insert(path.to_owned(), applied);
        self.record_applied(&after);
        state.expected = Some(after);
        self.ctrl
            .board
            .update(|v| v.progress = std::time::Instant::now());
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
            "edit_file" | "create_file" | "run_cargo" | "run_targeted_test"
        )));
        for writer in [false, true] {
            let has = |name: &str| tools(writer).iter().any(|t| t.function.name == name);
            assert!(has("run_targeted_test") && !has("run_cargo"));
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

    #[tokio::test]
    async fn targeted_tests_resolve_real_nondefault_workspace_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['a','b']\ndefault-members=['a']\n",
        )
        .unwrap();
        for name in ["a", "b"] {
            let path = root.join(name);
            std::fs::create_dir_all(path.join("tests")).unwrap();
            std::fs::write(
                path.join("Cargo.toml"),
                format!("[package]\nname='{name}'\nversion='0.1.0'\n"),
            )
            .unwrap();
            std::fs::write(path.join("tests/shared.rs"), "").unwrap();
        }
        std::fs::write(root.join("b/tests/cli.rs"), "").unwrap();
        let args = test_request(&json!({"test_target":"cli"}), root)
            .await
            .unwrap();
        assert_eq!(args["package"], "b");
        for invalid in [
            json!({"test_target":"shared"}),
            json!({"test_target":"unknown"}),
            json!({"filter":"--release"}),
            json!({"filter":"x","extra_args":["--lib"]}),
        ] {
            assert!(test_request(&invalid, root).await.is_err());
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

    #[test]
    fn unscoped_read_outlines_a_large_file_and_symbol_selects_one_item() {
        let mut text = String::from("fn run() {\n    let _ = \"RUN_BODY\";\n}\n");
        text.push_str(&"// pad\n".repeat(2000));
        text.push_str("fn run_turn() {\n    let _ = \"LATE_BODY\";\n}\n");
        text.push_str("fn run_turn() {\n    let _ = \"SECOND_BODY\";\n}\n");

        let outline = excerpt("src/lib.rs", &text, &json!({})).unwrap();
        assert!(outline.starts_with("Outline of 'src/lib.rs'"), "{outline}");
        assert!(outline.contains("fn run_turn()"), "{outline}");
        assert!(!outline.contains("RUN_BODY"), "{outline}");
        assert!(!outline.contains("LATE_BODY"), "{outline}");

        let run = excerpt("src/lib.rs", &text, &json!({"symbol": "run"})).unwrap();
        assert!(run.contains("symbol: run at line 1"), "{run}");
        assert!(run.contains("RUN_BODY"), "{run}");
        assert!(run.contains("next_byte"), "{run}");
        assert!(!run.contains("LATE_BODY"), "{run}");

        let many = excerpt("src/lib.rs", &text, &json!({"symbol": "run_turn"})).unwrap();
        assert!(many.contains("matched 2 items"), "{many}");
        assert!(!many.contains("LATE_BODY"), "{many}");
        assert!(!many.contains("SECOND_BODY"), "{many}");

        let missing = excerpt("src/lib.rs", &text, &json!({"symbol": "absent"})).unwrap();
        assert!(missing.contains("symbol not found: absent"), "{missing}");
        assert!(missing.contains("Outline of 'src/lib.rs'"), "{missing}");

        let ranged = excerpt(
            "src/lib.rs",
            &text,
            &json!({"start_line": 1, "line_count": 1}),
        )
        .unwrap();
        assert!(ranged.contains("fn run() {"), "{ranged}");
        assert!(ranged.contains("next_byte"), "{ranged}");
        assert!(!ranged.starts_with("Outline of"), "{ranged}");

        let small = excerpt("src/lib.rs", "fn run() {}\n", &json!({})).unwrap();
        assert!(small.contains("fn run() {}\n"), "{small}");
        assert!(small.contains("next_byte"), "{small}");
        assert!(!small.contains("Outline of"), "{small}");
    }
}
