//! Built-in task lifecycle: identify the candidate, run mechanical gates, have a
//! separate process review the change, and decide acceptance in code.
//!
//! The reviewer is a model in a fresh process that checks a diff against the
//! requirements. Its PASS is evidence, not proof of correctness, and with no
//! second model configured it shares the implementer's model.

use crate::process_tree;
use crate::tools::cargo::{self, DiagnosticFormat};
use crate::tools::output::{truncate_utf8_middle, ToolOutputStore};
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

/// Default QC milestone threshold.
pub const ACCEPT_THRESHOLD: u32 = 90;
const GATE_DETAIL_BYTES: usize = 3_000;
const REVIEW_DIFF_BYTES: usize = 24_000;
const REVIEW_FILES_LIST_LIMIT: usize = 80;
const REVIEW_CHANGED_FILES_BYTES: usize = 16_000;
/// Longest one git command may run. A snapshot hashes only the files that
/// changed, so git still running after this is waiting on something, such as
/// a content filter or a file system that stopped answering.
const GIT_TIME_LIMIT: Duration = Duration::from_secs(300);
/// Git's built-in ID of the tree with no entries.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

pub const VERIFIER_SYSTEM_PROMPT: &str = "\
You are Vybrid's independent verifier. Another agent changed this Rust project, and you decide whether the change meets the requirements. Treat the implementer's code and claims as untrusted; the harness gate results listed in the prompt were already run directly on this candidate tree.

Rules:
1. You cannot edit files. Changed files and the project file list are included in the prompt when they fit; only read additional files when you need context not already shown, batching independent reads with read_multiple_files or parallel read_file calls. Do not re-run cargo commands that already passed under GATES RUN BY THE HARNESS; use run_cargo (check, test, clippy, and fmt with --check; only common options are accepted) only for a check not already run or to inspect a gate that did not pass.
2. Before deciding, audit every requirement and constraint in REQUIREMENTS one by one in your analysis: for each item, check whether the candidate satisfies it and try to construct a concrete counterexample (a caller, type, boundary input, or error path allowed by the requirements) that the change breaks or needlessly restricts. Distinguish operations that inherently require a new capability from unrelated APIs that must remain unchanged. Any violated requirement or broken caller contract is at least a high correctness defect and requires VERDICT: FAIL.
3. Check Rust safety (ownership, unsafe invariants, concurrency, panics on reachable paths), that tests were added or kept and none were weakened or deleted, and that error handling and resource use are sound.
4. Report only concrete defects you can point to in the code. Do not report style preferences or hypothetical issues when the requirements are met.
5. Passing gates do not prove correctness. If you cannot gather enough evidence to decide, answer BLOCKED and say what is missing.

End your reply with this block and nothing after it:
VERDICT: <PASS, FAIL or BLOCKED>
FINDING: <critical, high, medium or low> | <correctness, rust_safety, testing, maintainability, security or reliability> | <path:line> | <the defect and how to reproduce it>
SUMMARY: <one or two sentences>

Example finding line (always keep all three `|` separators, with no numbering):
FINDING: high | correctness | src/lib.rs:42 | function panics on empty input

Write one FINDING line per defect. When you found no defect, write the single line `FINDING: none`. PASS means the requirements are met and you found no critical or high defect.";

const IMPLEMENT_CARD: &str = "\
[Vybrid lifecycle: implement]
- Make the smallest cohesive change that meets the requirements, following the project's conventions.
- Borrow unless ownership must move. No clones, shared ownership or new dependencies without a concrete need.
- Use Result for recoverable failure and Option for absence; keep error context; no unwrap or expect on inputs.
- Prefer safe Rust. Any unsafe block needs a SAFETY comment stating the invariant it relies on.
- Add or update tests for the behavior you change. Never weaken or delete a test to make it pass.
- Comment only what the code cannot say (why, safety, public contracts) and remove comments your change made stale.
- When the change is done, stop. The harness runs fmt, check, clippy and tests itself, and an independent reviewer checks the diff.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Gate {
    Fmt,
    Check,
    Clippy,
    Test,
}

impl Gate {
    pub const ALL: [Gate; 4] = [Gate::Fmt, Gate::Check, Gate::Clippy, Gate::Test];

    pub fn name(self) -> &'static str {
        match self {
            Gate::Fmt => "fmt",
            Gate::Check => "check",
            Gate::Clippy => "clippy",
            Gate::Test => "test",
        }
    }

    fn cargo(self) -> (&'static str, &'static [&'static str], DiagnosticFormat) {
        match self {
            Gate::Fmt => ("fmt", &["--all", "--check"], DiagnosticFormat::Human),
            Gate::Check => (
                "check",
                &["--workspace", "--all-targets"],
                DiagnosticFormat::Json,
            ),
            Gate::Clippy => (
                "clippy",
                &["--workspace", "--all-targets", "--", "-D", "warnings"],
                DiagnosticFormat::Json,
            ),
            Gate::Test => ("test", &["--workspace"], DiagnosticFormat::Human),
        }
    }

    pub fn command(self) -> String {
        let (subcommand, args, _) = self.cargo();
        format!("cargo {subcommand} {}", args.join(" "))
    }
}

/// Policy for launching a fresh verifier subagent after a non-`/ut` turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoReviewMode {
    /// Launch a fresh verifier when the reply reports independent review is pending.
    Pending,
    /// Launch a fresh verifier after every turn that edited files and passed gates.
    Always,
    /// Never launch a verifier automatically after ordinary turns.
    Off,
}

impl AutoReviewMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "always" => Some(Self::Always),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Lifecycle settings read from the environment after `.env` files are loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `VYBRID_GATES`: the gates run after a normal turn's edits, as
    /// comma-separated names or `off`. The lifecycle always runs all four.
    pub post_edit_gates: Vec<Gate>,
    /// `VYBRID_VERIFIER_MODEL`: a second model for the verifier.
    pub verifier_model: Option<String>,
    /// `VYBRID_UT_MAX_REPAIRS`: repair turns allowed after a rejection.
    pub max_repairs: u32,
    /// `VYBRID_VERIFIER_TIMEOUT_SECS`: how long one verifier process may run.
    pub verifier_timeout: Duration,
    /// `VYBRID_AUTO_REVIEW`: `pending`, `always`, or `off`. When unset,
    /// interactive chat uses `Pending` and plain headless runs use `Off`.
    pub auto_review: Option<AutoReviewMode>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            post_edit_gates: Gate::ALL.to_vec(),
            verifier_model: None,
            max_repairs: 2,
            verifier_timeout: Duration::from_secs(900),
            auto_review: None,
        }
    }
}

impl Settings {
    pub fn effective_auto_review(&self, interactive: bool) -> AutoReviewMode {
        self.auto_review.unwrap_or(if interactive {
            AutoReviewMode::Pending
        } else {
            AutoReviewMode::Off
        })
    }

    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok();
        Self::parse(
            var("VYBRID_GATES").as_deref(),
            var("VYBRID_VERIFIER_MODEL").as_deref(),
            var("VYBRID_UT_MAX_REPAIRS").as_deref(),
            var("VYBRID_VERIFIER_TIMEOUT_SECS").as_deref(),
            var("VYBRID_AUTO_REVIEW").as_deref(),
        )
    }

    pub fn parse(
        gates: Option<&str>,
        verifier_model: Option<&str>,
        max_repairs: Option<&str>,
        verifier_timeout: Option<&str>,
        auto_review: Option<&str>,
    ) -> Result<Self, String> {
        let mut settings = Self::default();
        if let Some(value) = gates.map(str::trim).filter(|value| !value.is_empty()) {
            let lower = value.to_ascii_lowercase();
            let names: Vec<&str> = if matches!(lower.as_str(), "off" | "none") {
                Vec::new()
            } else {
                lower.split(',').map(str::trim).collect()
            };
            if let Some(unknown) = names
                .iter()
                .find(|name| !Gate::ALL.iter().any(|gate| gate.name() == **name))
            {
                return Err(format!(
                    "VYBRID_GATES: unknown gate `{unknown}`; use fmt, check, clippy, test or off"
                ));
            }
            settings.post_edit_gates = Gate::ALL
                .into_iter()
                .filter(|gate| names.contains(&gate.name()))
                .collect();
        }
        settings.verifier_model = verifier_model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        if let Some(value) = max_repairs.map(str::trim).filter(|value| !value.is_empty()) {
            settings.max_repairs = value.parse().map_err(|_| {
                format!("VYBRID_UT_MAX_REPAIRS: expected a whole number, got `{value}`")
            })?;
        }
        if let Some(value) = verifier_timeout
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let seconds = value.parse::<u64>().ok().filter(|seconds| *seconds > 0);
            settings.verifier_timeout = Duration::from_secs(seconds.ok_or_else(|| {
                format!(
                    "VYBRID_VERIFIER_TIMEOUT_SECS: expected a positive whole number, got `{value}`"
                )
            })?);
        }
        if let Some(value) = auto_review.map(str::trim).filter(|value| !value.is_empty()) {
            settings.auto_review = Some(AutoReviewMode::parse(value).ok_or_else(|| {
                format!("VYBRID_AUTO_REVIEW: expected pending, always or off, got `{value}`")
            })?);
        }
        Ok(settings)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GateStatus {
    Pass,
    Fail,
    /// The gate could not produce a result (missing tool, timeout, no Cargo project).
    Blocked,
    /// Not run because the project did not compile.
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct GateResult {
    pub gate: Gate,
    pub command: String,
    pub status: GateStatus,
    pub elapsed_ms: u64,
    /// Bounded diagnostics for a gate that did not pass; empty on a pass.
    pub detail: String,
}

pub fn is_cargo_project(root: &Path) -> bool {
    root.join("Cargo.toml").is_file()
}

/// Run the gates in order. The exit status decides each result; no model is involved.
pub async fn run_gates(root: &Path, gates: &[Gate], store: &ToolOutputStore) -> Vec<GateResult> {
    run_gates_observed(root, gates, store, |_, _| std::future::ready(Some(()))).await
}

/// Report each gate boundary. Stopping early leaves gates missing, which
/// assessment treats as incomplete evidence.
pub async fn run_gates_observed<P, F: std::future::Future<Output = Option<P>>>(
    root: &Path,
    gates: &[Gate],
    store: &ToolOutputStore,
    mut start: impl FnMut(Gate, String) -> F,
) -> Vec<GateResult> {
    let cargo_project = is_cargo_project(root);
    let mut results = Vec::with_capacity(gates.len());
    let mut compiles = true;
    for &gate in gates {
        let Some(_permit) = start(gate, gate_line(&results)).await else {
            break;
        };
        let started = Instant::now();
        let (status, detail) = if !cargo_project {
            (
                GateStatus::Blocked,
                format!("no Cargo.toml in {}", root.display()),
            )
        } else if !compiles && matches!(gate, Gate::Clippy | Gate::Test) {
            (
                GateStatus::Skipped,
                "not run because `cargo check` did not pass".to_owned(),
            )
        } else {
            let (subcommand, args, format) = gate.cargo();
            let extra: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let outcome = cargo::run_cargo_report(
                subcommand,
                false,
                None,
                None,
                &extra,
                Some(&root.to_string_lossy()),
                format,
                store,
            )
            .await;
            match outcome {
                Ok((output, exit)) => classify_gate(gate, exit.success(), &output),
                Err(error) => (GateStatus::Blocked, format!("{error:#}")),
            }
        };
        if gate == Gate::Check && status != GateStatus::Pass {
            compiles = false;
        }
        results.push(GateResult {
            gate,
            command: gate.command(),
            status,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            detail,
        });
    }
    results
}

fn classify_gate(gate: Gate, succeeded: bool, output: &str) -> (GateStatus, String) {
    if succeeded {
        return (GateStatus::Pass, String::new());
    }
    // rustfmt and Clippy are optional toolchain components. Cargo and rustup
    // report a missing one in an `error:` line of their own, which is a missing
    // prerequisite and not a defect in the candidate. Compiler and test output
    // is never read this way: a failing test may print the same words.
    let component_missing = matches!(gate, Gate::Fmt | Gate::Clippy)
        && output.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("error: no such command")
                || (line.starts_with("error: 'cargo-") && line.contains("is not installed"))
        });
    let status = if component_missing {
        GateStatus::Blocked
    } else {
        GateStatus::Fail
    };
    (
        status,
        truncate_utf8_middle(output, GATE_DETAIL_BYTES, "Gate output"),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Pass,
    Fail,
    Blocked,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Blocked => "BLOCKED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

impl Severity {
    const ALL: [Severity; 4] = [
        Severity::Critical,
        Severity::High,
        Severity::Medium,
        Severity::Low,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|severity| severity.as_str() == value)
    }

    fn deduction(self) -> u32 {
        match self {
            Self::Critical => 25,
            Self::High => 10,
            Self::Medium => 4,
            Self::Low => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Correctness,
    RustSafety,
    Testing,
    Maintainability,
    Security,
    Reliability,
}

impl Category {
    const ALL: [Category; 6] = [
        Category::Correctness,
        Category::RustSafety,
        Category::Testing,
        Category::Maintainability,
        Category::Security,
        Category::Reliability,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Correctness => "correctness",
            Self::RustSafety => "rust_safety",
            Self::Testing => "testing",
            Self::Maintainability => "maintainability",
            Self::Security => "security",
            Self::Reliability => "reliability",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.as_str() == value)
    }

    fn maximum(self) -> u32 {
        match self {
            Self::Correctness | Self::RustSafety => 25,
            Self::Testing | Self::Maintainability => 15,
            Self::Security | Self::Reliability => 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub category: Category,
    pub location: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    pub verdict: Verdict,
    pub findings: Vec<Finding>,
    pub summary: String,
}

impl Review {
    pub fn blocked(reason: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Blocked,
            findings: Vec::new(),
            summary: reason.into(),
        }
    }
}

fn label_value<'a>(line: &'a str, label: &str) -> Option<&'a str> {
    let line = line.trim().trim_start_matches(['*', '`', '-', ' ']);
    let rest = line
        .get(..label.len())
        .filter(|head| head.eq_ignore_ascii_case(label))?;
    Some(line[rest.len()..].trim().trim_matches(['*', '`']).trim())
}

/// Read the verifier's closing block. Anything that does not follow the format
/// yields a blocked review: a verdict or finding is never guessed.
///
/// `FINDING: none` states that there are no findings. So does a `FINDING:`
/// line with no value, but only when the next line with text is another
/// labelled line and a SUMMARY line follows. Text on the following line may be
/// the finding itself, and a reply that stops at the label may have been cut
/// off before one.
pub fn parse_review(text: &str) -> Review {
    let mut verdict = None;
    let mut findings = Vec::new();
    let mut summary = String::new();
    let mut open_finding = false;
    for line in text.lines() {
        if let Some(value) = label_value(line, "VERDICT:") {
            verdict = Some(match value.to_ascii_uppercase().trim_end_matches('.') {
                "PASS" => Verdict::Pass,
                "FAIL" => Verdict::Fail,
                "BLOCKED" => Verdict::Blocked,
                _ => {
                    return Review::blocked(format!(
                        "the verifier's verdict line was not PASS, FAIL or BLOCKED: `{value}`"
                    ))
                }
            });
        } else if let Some(value) = label_value(line, "FINDING:") {
            if value.is_empty() {
                open_finding = true;
                continue;
            }
            if value.trim_end_matches('.').eq_ignore_ascii_case("none") {
                continue;
            }
            let fields: Vec<&str> = value.splitn(4, '|').map(str::trim).collect();
            let parsed = match fields.as_slice() {
                [severity, category, location, summary] if !summary.is_empty() => {
                    Severity::parse(&severity.to_ascii_lowercase())
                        .zip(Category::parse(&category.to_ascii_lowercase()))
                        .map(|(severity, category)| Finding {
                            severity,
                            category,
                            location: (*location).to_owned(),
                            summary: (*summary).to_owned(),
                        })
                }
                _ => None,
            };
            match parsed {
                Some(finding) => findings.push(finding),
                None => {
                    return Review::blocked(format!(
                        "a verifier finding did not follow the required format: `{value}`"
                    ))
                }
            }
        } else if let Some(value) = label_value(line, "SUMMARY:") {
            summary = value.to_owned();
            open_finding = false;
        } else if open_finding && !line.trim().is_empty() {
            return Review::blocked(
                "the verifier wrote a FINDING line with no value and continued on the next line",
            );
        }
    }
    if open_finding {
        return Review::blocked("the verifier's reply ended at a FINDING line with no value");
    }
    match verdict {
        Some(verdict) => Review {
            verdict,
            findings,
            summary,
        },
        None => Review::blocked("the verifier's reply contained no VERDICT line"),
    }
}

/// QC score: each category starts at its maximum and loses its findings' deductions.
pub fn score(findings: &[Finding]) -> u32 {
    Category::ALL
        .into_iter()
        .map(|category| {
            let deducted: u32 = findings
                .iter()
                .filter(|finding| finding.category == category)
                .map(|finding| finding.severity.deduction())
                .sum();
            category.maximum().saturating_sub(deducted)
        })
        .sum()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Decision {
    Accept,
    Reject,
    Blocked,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Accept => "ACCEPT",
            Decision::Reject => "REJECT",
            Decision::Blocked => "BLOCKED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub decision: Decision,
    /// Present only when a verifier reached a verdict, so every category was assessed.
    pub score: Option<u32>,
    pub reasons: Vec<String>,
}

/// Decide acceptance. A failure rejects; otherwise missing evidence blocks;
/// otherwise the score must reach the threshold.
pub fn assess(gates: &[GateResult], review: Option<&Review>, blockers: &[String]) -> Assessment {
    let scored = review.filter(|review| review.verdict != Verdict::Blocked);
    let score = scored.map(|review| score(&review.findings));

    let mut failures: Vec<String> = gates
        .iter()
        .filter(|gate| gate.status == GateStatus::Fail)
        .map(|gate| format!("gate `{}` failed", gate.gate.name()))
        .collect();
    if let Some(review) = scored {
        if review.verdict == Verdict::Fail {
            failures.push("the verifier failed the candidate".to_owned());
        }
        // The verifier's PASS is defined as no critical or high defect, so a
        // high finding rejects whatever verdict came with it. Scoring alone
        // would not: a category's deductions stop at its maximum.
        failures.extend(
            review
                .findings
                .iter()
                .filter(|finding| matches!(finding.severity, Severity::Critical | Severity::High))
                .map(|finding| {
                    format!(
                        "{} finding at {}: {}",
                        finding.severity.as_str(),
                        finding.location,
                        finding.summary
                    )
                }),
        );
    }
    if !failures.is_empty() {
        return Assessment {
            decision: Decision::Reject,
            score,
            reasons: failures,
        };
    }

    let mut missing: Vec<String> = blockers.to_vec();
    // Acceptance needs every gate. A gate that is absent proves nothing.
    missing.extend(
        Gate::ALL
            .into_iter()
            .filter(|gate| !gates.iter().any(|result| result.gate == *gate))
            .map(|gate| format!("gate `{}` was not run", gate.name())),
    );
    missing.extend(
        gates
            .iter()
            .filter(|gate| gate.status != GateStatus::Pass)
            .map(|gate| {
                let detail = gate.detail.lines().next().unwrap_or_default();
                format!("gate `{}` did not run: {detail}", gate.gate.name())
            }),
    );
    match review {
        None if missing.is_empty() => {
            missing.push("no independent review was performed".to_owned());
        }
        Some(review) if review.verdict == Verdict::Blocked => {
            missing.push(format!(
                "the verifier reached no verdict: {}",
                review.summary
            ));
        }
        _ => {}
    }
    if !missing.is_empty() {
        return Assessment {
            decision: Decision::Blocked,
            score: None,
            reasons: missing,
        };
    }

    match score {
        Some(score) if score >= ACCEPT_THRESHOLD => Assessment {
            decision: Decision::Accept,
            score: Some(score),
            reasons: Vec::new(),
        },
        score => Assessment {
            decision: Decision::Reject,
            score,
            reasons: vec![format!(
                "score {} is below the acceptance threshold {ACCEPT_THRESHOLD}",
                score.unwrap_or(0)
            )],
        },
    }
}

/// Wait for `child` and collect what it wrote to its pipes. A child still
/// running after `limit` is killed with every process it started, and that is
/// an error.
pub(crate) async fn finish_within(mut child: Child, limit: Duration) -> Result<Output> {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let finished = tokio::select! {
        result=tokio::time::timeout(limit, async {
            tokio::try_join!(child.wait(), read_pipe(&mut stdout), read_pipe(&mut stderr))
        })=>result.map_err(|_|anyhow!("timed out after {limit:?}")),
        _=process_tree::cancelled()=>Err(anyhow!("cancelled")),
    };
    match finished {
        Ok(finished) => {
            let (status, stdout, stderr) = finished.context("could not wait for the process")?;
            Ok(Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(reason) => {
            // `id` is `None` once the child has been waited for. Its ID may
            // then belong to another process, which must not be signalled.
            if let Some(process) = child.id() {
                process_tree::kill(process).await;
            }
            let _ = child.kill().await;
            Err(reason)
        }
    }
}

async fn read_pipe(pipe: &mut Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

pub(crate) async fn git(root: &Path, args: &[&str], index: Option<&Path>) -> Result<String> {
    git_within(root, args, index, GIT_TIME_LIMIT).await
}

async fn git_within(
    root: &Path,
    args: &[&str],
    index: Option<&Path>,
    limit: Duration,
) -> Result<String> {
    let mut command = Command::new("git");
    process_tree::strip_credentials(&mut command);
    command
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let child = command
        .spawn()
        .with_context(|| format!("could not run git {}", args.join(" ")))?;
    let output = finish_within(child, limit)
        .await
        .with_context(|| format!("git {} did not finish", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Copy the index with its modification time. Git rehashes a file only when its
/// size or timestamps differ from the index entry, or when the index file is no
/// newer than the file. A copy stamped with the current time would lose that
/// second rule and miss a same-size edit made in the second the index was written.
fn copy_index(index: &Path, scratch: &Path) -> std::io::Result<()> {
    let modified = std::fs::metadata(index)?.modified()?;
    std::fs::copy(index, scratch)?;
    std::fs::File::options()
        .write(true)
        .open(scratch)?
        .set_modified(modified)
}

/// Identity of a working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// One ID for everything below: the tree itself, or a hash over the tree
    /// and the nested snapshots when there are nested repositories.
    pub id: String,
    /// Top directory of the repository the tree was built in.
    top: PathBuf,
    /// Git tree of that repository's files. A nested repository appears in it
    /// only as its checked-out commit, so its files are snapshotted separately.
    tree: String,
    /// Submodules and embedded repositories, by path relative to `top`.
    nested: Vec<(String, Snapshot)>,
}

impl Snapshot {
    /// Return a materializable tree only if it represents the entire snapshot.
    #[cfg(unix)]
    pub fn checkout_tree(&self) -> Result<&str> {
        if !self.nested.is_empty() {
            bail!("isolated test previews are unavailable for nested Git repositories");
        }
        Ok(&self.tree)
    }

    /// Paths changed in the outer checkout. A nested repository changing
    /// independently cannot be attributed to a mesh write.
    pub async fn changed_paths(&self, later: &Self) -> Result<Vec<PathBuf>> {
        if self.top != later.top || self.nested != later.nested {
            bail!("the checkout or a nested repository changed");
        }
        let paths = git(
            &self.top,
            &[
                "diff-tree",
                "--no-renames",
                "--name-only",
                "-z",
                "-r",
                &self.tree,
                &later.tree,
            ],
            None,
        )
        .await?;
        Ok(paths
            .split_terminator('\0')
            .map(|path| self.top.join(path))
            .collect())
    }
    /// Whether this snapshot represents an empty tree with no nested repos.
    pub fn is_empty(&self) -> bool {
        self.tree == EMPTY_TREE && self.nested.is_empty()
    }
}

async fn snapshot_id(root: &Path, tree: &str, nested: &[(String, Snapshot)]) -> Result<String> {
    if nested.is_empty() {
        return Ok(tree.to_owned());
    }
    // A blob ID over the listing gives one ID without a hashing dependency.
    let listing: String = std::iter::once(format!("{tree}\n"))
        .chain(
            nested
                .iter()
                .map(|(path, inner)| format!("{}\t{path}\n", inner.id)),
        )
        .collect();
    let scratch = std::env::temp_dir().join(format!("vybrid-tree-id-{}", uuid::Uuid::new_v4()));
    tokio::fs::write(&scratch, listing).await?;
    let scratch_path = scratch.to_string_lossy();
    let id = git(
        root,
        &["hash-object", "--no-filters", "--", &scratch_path],
        None,
    )
    .await;
    let _ = tokio::fs::remove_file(&scratch).await;
    Ok(id?.trim().to_owned())
}

/// Outcome of inspecting `HEAD` in a Git work tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadSnapshot {
    /// `HEAD` points to a commit whose tree was snapshotted.
    Tree(Snapshot),
    /// The repository is a valid Git work tree with no commits yet.
    Unborn,
}

async fn snapshot_at_rev(root: &Path, rev: &str) -> Result<Snapshot> {
    let top = PathBuf::from(
        git(root, &["rev-parse", "--show-toplevel"], None)
            .await
            .context("not a git work tree")?
            .trim(),
    );
    let tree_spec = format!("{rev}^{{tree}}");
    let tree = git(&top, &["rev-parse", "--verify", &tree_spec], None)
        .await
        .with_context(|| format!("{rev} has no commit tree"))?
        .trim()
        .to_owned();
    let entries = git(&top, &["ls-tree", "-r", "-z", &tree], None).await?;
    let mut nested = Vec::new();
    for entry in entries.split('\0') {
        if !entry.starts_with("160000 ") {
            continue;
        }
        // Format: `160000 commit <sha>\t<path>`.
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let Some(commit_sha) = meta.split_whitespace().nth(2) else {
            continue;
        };
        let directory = top.join(path);
        if directory.join(".git").exists() {
            if let Ok(inner) = Box::pin(snapshot_at_rev(&directory, commit_sha)).await {
                nested.push((path.to_owned(), inner));
            }
        }
    }
    let id = snapshot_id(&top, &tree, &nested).await?;
    Ok(Snapshot {
        id,
        top,
        tree,
        nested,
    })
}

/// Snapshot of `HEAD` (and any nested repositories at their recorded gitlink SHAs).
/// Used as the diff baseline when reviewing uncommitted working-tree edits.
pub async fn head_snapshot(root: &Path) -> Result<Snapshot> {
    snapshot_at_rev(root, "HEAD").await
}

/// Snapshot `HEAD`, distinguishing an unborn branch from genuine Git errors.
pub async fn head_snapshot_or_unborn(root: &Path) -> Result<HeadSnapshot> {
    let top = PathBuf::from(
        git(root, &["rev-parse", "--show-toplevel"], None)
            .await
            .context("not a git work tree")?
            .trim(),
    );
    if git(&top, &["rev-parse", "--verify", "--quiet", "HEAD"], None)
        .await
        .is_ok()
    {
        return Ok(HeadSnapshot::Tree(snapshot_at_rev(&top, "HEAD").await?));
    }
    // An unborn branch has a valid symbolic HEAD ref pointing to a branch with no commits.
    git(&top, &["symbolic-ref", "--quiet", "HEAD"], None)
        .await
        .context("HEAD could not be resolved")?;
    Ok(HeadSnapshot::Unborn)
}

/// Empty-tree snapshot for a Git repository with no commits yet.
pub async fn empty_snapshot(root: &Path) -> Result<Snapshot> {
    let top = PathBuf::from(
        git(root, &["rev-parse", "--show-toplevel"], None)
            .await
            .context("not a git work tree")?
            .trim(),
    );
    Ok(Snapshot {
        id: EMPTY_TREE.to_owned(),
        top,
        tree: EMPTY_TREE.to_owned(),
        nested: Vec::new(),
    })
}

/// Snapshot the working tree: every tracked and untracked file in the
/// repository, and in the repositories nested in it, except ignored files, a
/// `target` directory at a repository top or in `root`, and Vybrid's own
/// `.vybrid` state. A `target` directory anywhere else is kept because it may
/// hold source code. No index or working tree is modified.
pub async fn snapshot(root: &Path) -> Result<Snapshot> {
    let located = git(
        root,
        &["rev-parse", "--git-path", "index", "--show-toplevel"],
        None,
    )
    .await
    .context("not a git work tree")?;
    let mut located = located.lines();
    let (Some(index), Some(top)) = (located.next(), located.next()) else {
        bail!("git did not report the index and the top directory");
    };
    let (index, top) = (root.join(index), PathBuf::from(top));
    let scratch = std::env::temp_dir().join(format!("vybrid-index-{}", uuid::Uuid::new_v4()));
    let trees = snapshot_trees(root, &top, &index, &scratch).await;
    let _ = tokio::fs::remove_file(&scratch).await;
    let (tree, nested) = trees?;
    let id = snapshot_id(root, &tree, &nested).await?;
    Ok(Snapshot {
        id,
        top,
        tree,
        nested,
    })
}

/// Build the tree in `scratch` and snapshot each nested repository.
async fn snapshot_trees(
    root: &Path,
    top: &Path,
    index: &Path,
    scratch: &Path,
) -> Result<(String, Vec<(String, Snapshot)>)> {
    let tree = async {
        // Starting from the real index keeps its stat cache, so unchanged files are not rehashed.
        if index.is_file() {
            let (from, to) = (index.to_owned(), scratch.to_owned());
            tokio::task::spawn_blocking(move || copy_index(&from, &to))
                .await
                .context("the index copy did not finish")?
                .context("could not copy the git index")?;
        }
        git(
            root,
            &[
                "add",
                "-A",
                "--",
                ":/",
                // `[t]arget` rather than `target`: `git add` fails when a pathspec's
                // literal prefix names a path that .gitignore already ignores.
                ":(top,exclude,glob)[t]arget/**",
                ":(exclude,glob)[t]arget/**",
                ":(top,exclude,glob)**/.vybrid/**",
            ],
            Some(scratch),
        )
        .await?;
        let tree = git(root, &["write-tree"], Some(scratch)).await?;
        let entries = git(
            root,
            &["ls-files", "--stage", "-z", "--full-name", "--", ":/"],
            Some(scratch),
        )
        .await?;
        anyhow::Ok((tree.trim().to_owned(), entries))
    }
    .await;
    let (tree, entries) = tree?;

    let mut nested = Vec::new();
    // Mode 160000 marks a nested repository; each entry is `<mode> <id> <stage>\t<path>`.
    let gitlinks = entries
        .split('\0')
        .filter(|entry| entry.starts_with("160000 "))
        .filter_map(|entry| entry.split_once('\t'));
    for (_, path) in gitlinks {
        let directory = top.join(path);
        if directory.join(".git").exists() {
            let inner = Box::pin(snapshot(&directory))
                .await
                .with_context(|| format!("could not snapshot the nested repository `{path}`"))?;
            nested.push((path.to_owned(), inner));
            continue;
        }
        // A submodule that was never checked out is an empty directory. Files
        // in one without a git directory are tracked by neither repository,
        // so a change to them could not be seen.
        let has_files = match tokio::fs::read_dir(&directory).await {
            Ok(mut entries) => entries.next_entry().await?.is_some(),
            Err(_) => false,
        };
        if has_files {
            bail!("`{path}` is recorded as a nested repository but has files and no git directory, so its contents cannot be identified");
        }
    }
    Ok((tree, nested))
}

/// Patch from `baseline` to `candidate`, including changes inside nested
/// repositories, with every path relative to the outermost repository.
async fn full_patch(
    baseline: Option<&Snapshot>,
    candidate: &Snapshot,
    prefix: &str,
) -> Result<String> {
    let from = baseline.map_or(EMPTY_TREE, |snapshot| snapshot.tree.as_str());
    let mut text = git(
        &candidate.top,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            &format!("--src-prefix=a/{prefix}"),
            &format!("--dst-prefix=b/{prefix}"),
            from,
            &candidate.tree,
        ],
        None,
    )
    .await?;
    for (path, inner) in &candidate.nested {
        let before = baseline.and_then(|snapshot| {
            snapshot
                .nested
                .iter()
                .find(|(known, _)| known == path)
                .map(|(_, inner)| inner)
        });
        if before != Some(inner) {
            let inner_prefix = format!("{prefix}{path}/");
            text.push_str(&Box::pin(full_patch(before, inner, &inner_prefix)).await?);
        }
    }
    Ok(text)
}

/// Diff between two snapshots, bounded for a review prompt.
pub async fn diff(baseline: &Snapshot, candidate: &Snapshot) -> Result<String> {
    let patch = full_patch(Some(baseline), candidate, "").await?;
    if patch.len() <= REVIEW_DIFF_BYTES {
        return Ok(patch);
    }
    let files: Vec<&str> = patch
        .lines()
        .filter_map(|line| line.strip_prefix("diff --git "))
        .collect();
    Ok(format!(
        "The diff is {} bytes, so its middle is omitted. Read the changed files for the rest.\nChanged files:\n{}\n\n{}",
        patch.len(),
        files.join("\n"),
        truncate_utf8_middle(&patch, REVIEW_DIFF_BYTES, "Diff")
    ))
}

struct ChangedBlob {
    display_path: String,
    top: PathBuf,
    tree: String,
    rel_path: String,
}

async fn collect_review_trees(
    baseline: Option<&Snapshot>,
    candidate: &Snapshot,
    prefix: &str,
    all_files: &mut Vec<String>,
    changed_files: &mut Vec<ChangedBlob>,
) -> Result<()> {
    let listed = git(
        &candidate.top,
        &["ls-tree", "-r", "--name-only", "-z", &candidate.tree],
        None,
    )
    .await?;
    for path in listed.split_terminator('\0').filter(|p| !p.is_empty()) {
        all_files.push(format!("{prefix}{path}"));
    }

    let from = baseline.map_or(EMPTY_TREE, |snapshot| snapshot.tree.as_str());
    let changed = git(
        &candidate.top,
        &[
            "diff-tree",
            "--no-renames",
            "--name-only",
            "--diff-filter=AM",
            "-z",
            "-r",
            from,
            &candidate.tree,
        ],
        None,
    )
    .await?;
    for path in changed.split_terminator('\0').filter(|p| !p.is_empty()) {
        changed_files.push(ChangedBlob {
            display_path: format!("{prefix}{path}"),
            top: candidate.top.clone(),
            tree: candidate.tree.clone(),
            rel_path: path.to_owned(),
        });
    }

    for (path, inner) in &candidate.nested {
        let before = baseline.and_then(|snapshot| {
            snapshot
                .nested
                .iter()
                .find(|(known, _)| known == path)
                .map(|(_, inner)| inner)
        });
        let inner_prefix = format!("{prefix}{path}/");
        Box::pin(collect_review_trees(
            before,
            inner,
            &inner_prefix,
            all_files,
            changed_files,
        ))
        .await?;
    }
    Ok(())
}

/// Bounded project file listing and numbered contents of added/modified text
/// files, read directly from the immutable candidate snapshot tree.
pub async fn review_context(baseline: &Snapshot, candidate: &Snapshot) -> Result<String> {
    let mut all_files = Vec::new();
    let mut changed_files = Vec::new();
    collect_review_trees(
        Some(baseline),
        candidate,
        "",
        &mut all_files,
        &mut changed_files,
    )
    .await?;
    all_files.sort();
    changed_files.sort_by(|a, b| a.display_path.cmp(&b.display_path));

    let mut sections = Vec::new();
    if !all_files.is_empty() {
        let mut block = String::from("PROJECT FILES:\n");
        for path in all_files.iter().take(REVIEW_FILES_LIST_LIMIT) {
            block.push_str(path);
            block.push('\n');
        }
        if all_files.len() > REVIEW_FILES_LIST_LIMIT {
            block.push_str(&format!(
                "... ({} more files; use read_project_index or enhanced_grep)\n",
                all_files.len() - REVIEW_FILES_LIST_LIMIT
            ));
        }
        sections.push(block.trim_end().to_owned());
    }

    if !changed_files.is_empty() {
        let mut block = String::from("CHANGED FILES (numbered candidate contents):");
        let mut used_bytes = 0usize;
        for blob in changed_files {
            let spec = format!("{}:{}", blob.tree, blob.rel_path);
            let Ok(content) = git(&blob.top, &["show", &spec], None).await else {
                continue;
            };
            if content.contains('\0') {
                block.push_str(&format!(
                    "\n--- {} (binary file omitted) ---",
                    blob.display_path
                ));
                continue;
            }
            let mut numbered = String::with_capacity(content.len() + 64);
            numbered.push_str(&format!("\n--- {} ---", blob.display_path));
            for (idx, line) in content.lines().enumerate() {
                numbered.push_str(&format!("\n{:4}: {line}", idx + 1));
            }
            if used_bytes + numbered.len() > REVIEW_CHANGED_FILES_BYTES {
                block.push_str(&format!(
                    "\n--- {} (omitted to stay within review budget; use read_file if needed) ---",
                    blob.display_path
                ));
                continue;
            }
            used_bytes += numbered.len();
            block.push_str(&numbered);
        }
        sections.push(block);
    }

    Ok(sections.join("\n\n"))
}

/// One-line gate status, such as `fmt pass, check FAIL, clippy skipped`.
pub fn gate_line(gates: &[GateResult]) -> String {
    if gates.is_empty() {
        return "none run".to_owned();
    }
    gates
        .iter()
        .map(|gate| {
            let status = match gate.status {
                GateStatus::Pass => "pass",
                GateStatus::Fail => "FAIL",
                GateStatus::Blocked => "blocked",
                GateStatus::Skipped => "skipped",
            };
            format!("{} {status}", gate.gate.name())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Short note pinned in the implementer's context so the requirements survive compaction.
pub fn frame_note(requirements: &str, baseline: Option<&str>) -> String {
    format!(
        "[Vybrid lifecycle]\nRequirements: {}\nBaseline: {}\nAcceptance: the fmt, check, clippy and test gates pass and an independent verifier finds the requirements met.",
        truncate_utf8_middle(requirements.trim(), 2_000, "Requirements"),
        baseline.unwrap_or("unidentified (not a git work tree)"),
    )
}

pub fn implement_prompt(requirements: &str) -> String {
    format!("{}\n\n{IMPLEMENT_CARD}", requirements.trim())
}

pub fn verifier_prompt(
    root: &Path,
    requirements: &str,
    baseline: &str,
    candidate: &str,
    gates: &[GateResult],
    context: Option<&str>,
    diff: &str,
) -> String {
    let passed: Vec<&str> = gates
        .iter()
        .filter(|gate| gate.status == GateStatus::Pass)
        .map(|gate| gate.command.as_str())
        .collect();
    let passed_block = if passed.is_empty() {
        String::new()
    } else {
        format!(
            "\nPASSED GATE COMMANDS (already verified on this candidate tree; do not re-run):\n- {}",
            passed.join("\n- ")
        )
    };
    let context_block = match context.map(str::trim).filter(|c| !c.is_empty()) {
        Some(ctx) => format!("\n\n{ctx}"),
        None => String::new(),
    };
    format!(
        "Review this candidate.\n\nPROJECT ROOT: {}\nCANDIDATE: tree {candidate} (baseline tree {baseline})\nGATES RUN BY THE HARNESS: {}{passed_block}\n\nREQUIREMENTS:\n{}{context_block}\n\nDIFF (baseline to candidate):\n{diff}",
        root.display(),
        gate_line(gates),
        requirements.trim()
    )
}

/// What the implementer must fix after a rejection.
pub fn repair_prompt(gates: &[GateResult], review: Option<&Review>, reasons: &[String]) -> String {
    let mut prompt = String::from(
        "[Vybrid lifecycle: repair]\nThe candidate was rejected. Fix the root cause of each item below without weakening or deleting tests, then stop.\n",
    );
    for reason in reasons {
        prompt.push_str(&format!("- {reason}\n"));
    }
    for gate in gates.iter().filter(|gate| gate.status == GateStatus::Fail) {
        prompt.push_str(&format!("\n`{}` output:\n{}\n", gate.command, gate.detail));
    }
    if let Some(review) = review {
        for finding in &review.findings {
            prompt.push_str(&format!(
                "\nFinding ({}, {}) at {}: {}",
                finding.severity.as_str(),
                finding.category.as_str(),
                finding.location,
                finding.summary
            ));
        }
        if !review.summary.is_empty() {
            prompt.push_str(&format!("\nVerifier summary: {}\n", review.summary));
        }
    }
    prompt
}

/// Context note after a normal turn's edits fail a gate.
pub fn gate_failure_note(gates: &[GateResult]) -> Option<String> {
    let failed: Vec<&GateResult> = gates
        .iter()
        .filter(|gate| gate.status == GateStatus::Fail)
        .collect();
    if failed.is_empty() {
        return None;
    }
    let mut note = String::from(
        "[Vybrid gates] After the last edits, these checks run by the harness failed:\n",
    );
    for gate in failed {
        note.push_str(&format!("\n`{}`:\n{}\n", gate.command, gate.detail));
    }
    Some(note)
}

/// Strip markdown fenced code blocks so code samples cannot trigger prose checks.
fn prose_outside_code_fences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut active_fence: Option<(u8, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let fence = trimmed
            .as_bytes()
            .first()
            .copied()
            .filter(|&b| b == b'`' || b == b'~')
            .and_then(|ch| {
                let count = trimmed.bytes().take_while(|&b| b == ch).count();
                (count >= 3).then_some((ch, count))
            });
        if let Some((ch, count)) = fence {
            match active_fence {
                None => {
                    active_fence = Some((ch, count));
                    continue;
                }
                Some((open_ch, open_count))
                    if ch == open_ch
                        && count >= open_count
                        && trimmed[count..].trim().is_empty() =>
                {
                    active_fence = None;
                    continue;
                }
                Some(_) => {}
            }
        }
        if active_fence.is_none() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Split prose into sentence/line clauses without splitting dotted tokens such as `v0.2`.
fn split_prose_clauses(prose: &str) -> Vec<&str> {
    let mut clauses = Vec::new();
    let bytes = prose.as_bytes();
    let mut start = 0;
    for (idx, ch) in prose.char_indices() {
        let boundary = match ch {
            '\n' | ';' | '!' | '?' => true,
            '.' => {
                let prev_alnum = idx > 0 && bytes[idx - 1].is_ascii_alphanumeric();
                let next_alnum = bytes
                    .get(idx + 1)
                    .is_some_and(|b| b.is_ascii_alphanumeric());
                !(prev_alnum && next_alnum)
            }
            _ => false,
        };
        if boundary {
            if start < idx {
                clauses.push(&prose[start..idx]);
            }
            start = idx + ch.len_utf8();
        }
    }
    if start < prose.len() {
        clauses.push(&prose[start..]);
    }
    clauses
}

fn normalize_clause(clause: &str) -> String {
    let mut out = String::with_capacity(clause.len());
    let mut prev_space = true;
    for ch in clause.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn has_phrase(normalized: &str, phrase: &str) -> bool {
    let bytes = normalized.as_bytes();
    let needle = phrase.as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = normalized[start..].find(phrase) {
        let abs = start + pos;
        let left_ok = abs == 0 || bytes[abs - 1] == b' ';
        let end = abs + needle.len();
        let right_ok = end == bytes.len() || bytes[end] == b' ';
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Whether an assistant reply states that an independent or VERS review is
/// still pending or could not be started.
pub fn indicates_pending_review(text: &str) -> bool {
    const NEGATIONS: &[&str] = &[
        "no longer pending",
        "not pending",
        "nothing is pending",
        "nothing pending",
        "no pending",
        "zero pending",
        "none pending",
        "no review is pending",
        "no review pending",
        "no verification is pending",
        "no verification pending",
    ];
    const PENDING_MARKERS: &[&str] = &[
        "pending",
        "awaiting",
        "waiting for",
        "waiting on",
        "outstanding",
        "unverified",
        "remains blocked",
        "stays blocked",
        "left blocked",
        "is blocked",
        "still blocked",
        "not run",
        "not been run",
        "not yet been run",
        "yet to be run",
        "not performed",
        "not been performed",
        "not yet been performed",
        "yet to be performed",
        "not completed",
        "not been completed",
        "not yet",
        "not started",
        "not been started",
        "was not started",
        "cannot be started",
        "could not be started",
        "unable to start",
        "unavailable",
        "still needed",
        "still required",
    ];

    let prose = prose_outside_code_fences(text);
    for clause in split_prose_clauses(&prose) {
        let norm = normalize_clause(clause);
        if norm.is_empty() {
            continue;
        }
        if NEGATIONS.iter().any(|neg| has_phrase(&norm, neg)) {
            continue;
        }
        let has_subject = has_phrase(&norm, "independent review")
            || has_phrase(&norm, "independent verification")
            || has_phrase(&norm, "independent verifier")
            || has_phrase(&norm, "vers review")
            || has_phrase(&norm, "vers verification")
            || has_phrase(&norm, "vers verifier")
            || has_phrase(&norm, "vers independent")
            || (has_phrase(&norm, "vers")
                && (has_phrase(&norm, "review")
                    || has_phrase(&norm, "verification")
                    || has_phrase(&norm, "verifier")));
        if has_subject
            && PENDING_MARKERS
                .iter()
                .any(|marker| has_phrase(&norm, marker))
        {
            return true;
        }
    }
    false
}

/// Conversation note injected after an automatic or `/review` subagent finishes,
/// keeping follow-up turns grounded in the actual verdict and evidence.
pub fn review_followup_note(report: &LifecycleReport) -> String {
    let score = report
        .score
        .map_or("not scored".to_owned(), |value| format!("score {value}"));
    let mut note = format!(
        "[Vybrid independent review] Decision: {} ({score}). Gates: {}.\n",
        report.decision.as_str(),
        gate_line(&report.gates)
    );
    if let Some(record) = &report.review {
        note.push_str(&format!(
            "Verifier: {} ({}, {}, {} tokens).\n",
            record.review.verdict.as_str(),
            record.model,
            record.independence,
            record.tokens
        ));
        for finding in &record.review.findings {
            note.push_str(&format!(
                "- {} ({}) at {}: {}\n",
                finding.severity.as_str(),
                finding.category.as_str(),
                finding.location,
                finding.summary
            ));
        }
        if !record.review.summary.is_empty() {
            note.push_str(&format!("Summary: {}\n", record.review.summary));
        }
    }
    for reason in &report.reasons {
        note.push_str(&format!("- {reason}\n"));
    }
    for gate in report
        .gates
        .iter()
        .filter(|gate| gate.status == GateStatus::Fail)
    {
        note.push_str(&format!("\n`{}`:\n{}\n", gate.command, gate.detail));
    }
    note.push_str(&format!("Evidence: {}", report.evidence.display()));
    note
}

pub struct VerifierJob<'a> {
    /// The Vybrid executable to start as the verifier.
    pub program: &'a Path,
    pub root: &'a Path,
    pub prompt: &'a str,
    /// Model the verifier is started with. It is always passed, so the
    /// verifier never falls back to a default the implementer did not use.
    pub model: &'a str,
    /// Model the implementer's last turn ran on.
    pub implementer_model: &'a str,
    pub max_rounds: u32,
    /// Directory outside the project for the verifier's report and log.
    pub evidence_dir: &'a Path,
    /// Distinguishes the files of successive reviews in one lifecycle run.
    pub label: &'a str,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewRecord {
    #[serde(flatten)]
    pub review: Review,
    /// The model the verifier reported, or the one it was started with.
    pub model: String,
    /// `different-model` or `same-model-fresh-context`, from the two model IDs.
    pub independence: &'static str,
    pub tokens: u64,
    /// `None` when no verifier process was started.
    pub log: Option<PathBuf>,
}

fn independence(implementer_model: &str, verifier_model: &str) -> &'static str {
    if implementer_model == verifier_model {
        "same-model-fresh-context"
    } else {
        "different-model"
    }
}

impl ReviewRecord {
    /// A review for which no verifier process was started.
    pub fn not_started(reason: impl Into<String>, implementer_model: &str, model: &str) -> Self {
        Self {
            review: Review::blocked(reason),
            model: model.to_owned(),
            independence: independence(implementer_model, model),
            tokens: 0,
            log: None,
        }
    }
}

/// Write JSON through a temporary file so a reader never sees a partial report.
pub fn write_json_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let temporary = PathBuf::from(temporary);
    let written =
        std::fs::write(&temporary, bytes).and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.with_context(|| format!("could not write {}", path.display()))
}

/// What a finished verifier process reported.
struct VerifierOutput {
    /// Counted whether or not the verifier reached a reply.
    tokens: u64,
    model: Option<String>,
    reply: Result<String>,
}

/// Run the verifier as a separate headless process and read its verdict. Every
/// failure to obtain a verdict becomes a blocked review.
pub async fn run_verifier(job: VerifierJob<'_>) -> ReviewRecord {
    run_verifier_with(job, |_| {}).await
}

/// Start the same verifier with a caller-supplied child environment.
pub async fn run_verifier_with(
    job: VerifierJob<'_>,
    configure: impl FnOnce(&mut Command),
) -> ReviewRecord {
    let log = job.evidence_dir.join(format!("{}.log", job.label));
    let failed =
        |error: anyhow::Error| Review::blocked(format!("the verifier process failed: {error:#}"));
    let (review, model, tokens) = match verifier_output(&job, &log, configure).await {
        Ok(output) => (
            // The whole reply is parsed: a shortened one could lose a finding.
            output.reply.map_or_else(failed, |text| parse_review(&text)),
            output.model,
            output.tokens,
        ),
        Err(error) => (failed(error), None, 0),
    };
    let model = model.unwrap_or_else(|| job.model.to_owned());
    ReviewRecord {
        review,
        independence: independence(job.implementer_model, &model),
        model,
        tokens,
        log: Some(log),
    }
}

/// Start the verifier and read its run report. `Err` means there is no report.
async fn verifier_output(
    job: &VerifierJob<'_>,
    log: &Path,
    configure: impl FnOnce(&mut Command),
) -> Result<VerifierOutput> {
    tokio::fs::create_dir_all(job.evidence_dir)
        .await
        .context("could not create the evidence directory")?;
    let report = job.evidence_dir.join(format!("{}.report.json", job.label));
    let output = std::fs::File::create(log).context("could not create the verifier log")?;
    let mut command = Command::new(job.program);
    command
        .args(["run", "--role", "verifier", "--max-rounds"])
        .arg(job.max_rounds.to_string())
        .arg("--report")
        .arg(&report)
        .args(["--model", job.model]);
    configure(&mut command);
    let mut child = command
        .current_dir(job.root)
        .stdin(Stdio::piped())
        .stdout(
            output
                .try_clone()
                .context("could not share the verifier log")?,
        )
        .stderr(output)
        .kill_on_drop(true)
        .spawn()
        .context("could not start the verifier process")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("the verifier's stdin was not available"))?;
    stdin
        .write_all(job.prompt.as_bytes())
        .await
        .context("could not send the review request")?;
    drop(stdin);
    // At the time limit the verifier is usually inside a tool call, with
    // `cargo` and what cargo started still running under it.
    let exit = finish_within(child, job.timeout).await?.status;

    let bytes = tokio::fs::read(&report)
        .await
        .with_context(|| format!("it exited with {exit} and wrote no report"))?;
    let report: serde_json::Value =
        serde_json::from_slice(&bytes).context("its report was not valid JSON")?;
    let reply = if report["status"] == "completed" {
        report["final_message"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("it returned no final message"))
    } else {
        let error = report["error"].as_str().unwrap_or("it reported an error");
        Err(anyhow!("{error}"))
    };
    Ok(VerifierOutput {
        tokens: report["ledger"]["total_tokens"].as_u64().unwrap_or(0),
        model: report["model"].as_str().map(str::to_owned),
        reply,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    /// The implementer failed before its work could be evaluated.
    Implementing,
    /// Accepted by gates, verifier and score. A person still has to test and sign off.
    ReadyForHumanTesting,
    /// Rejected with the repair turns used up.
    Repair,
    /// Verification could not be completed.
    Verifying,
}

#[derive(Debug, Clone, Serialize)]
pub struct LifecycleReport {
    pub decision: Decision,
    pub state: State,
    pub score: Option<u32>,
    pub repairs: u32,
    pub reasons: Vec<String>,
    pub baseline: Option<String>,
    pub candidate: Option<String>,
    pub gates: Vec<GateResult>,
    pub review: Option<ReviewRecord>,
    /// Tokens used by every verifier process in this run.
    pub verifier_tokens: u64,
    pub evidence: PathBuf,
}

impl LifecycleReport {
    /// Terminal summary, one item per line.
    pub fn summary(&self) -> Vec<String> {
        let score = self
            .score
            .map_or("not scored".to_owned(), |score| format!("score {score}"));
        let mut lines = vec![
            format!(
                "Lifecycle: {} ({score}, {} repair turn(s))",
                self.decision.as_str(),
                self.repairs
            ),
            format!("  gates: {}", gate_line(&self.gates)),
        ];
        if let Some(record) = &self.review {
            lines.push(format!(
                "  verifier: {} ({}, {}, {} tokens)",
                record.review.verdict.as_str(),
                record.model,
                record.independence,
                record.tokens
            ));
            for finding in &record.review.findings {
                lines.push(format!(
                    "    {} {} at {}: {}",
                    finding.severity.as_str(),
                    finding.category.as_str(),
                    finding.location,
                    finding.summary
                ));
            }
        }
        lines.extend(self.reasons.iter().map(|reason| format!("  - {reason}")));
        if let Some(candidate) = &self.candidate {
            lines.push(format!("  candidate: tree {candidate}"));
        }
        lines.push(format!("  evidence: {}", self.evidence.display()));
        lines.push(match self.decision {
            Decision::Accept => {
                "  Next: test the change yourself. Nothing was committed or pushed.".to_owned()
            }
            Decision::Reject => {
                "  Next: review the reasons above; the change is not accepted.".to_owned()
            }
            Decision::Blocked => {
                "  Next: resolve the items above, then run the task again.".to_owned()
            }
        });
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(gate: Gate, status: GateStatus) -> GateResult {
        GateResult {
            gate,
            command: gate.command(),
            status,
            elapsed_ms: 1,
            detail: "first line\nsecond line".into(),
        }
    }

    fn passing_gates() -> Vec<GateResult> {
        Gate::ALL
            .into_iter()
            .map(|g| gate(g, GateStatus::Pass))
            .collect()
    }

    fn finding(severity: Severity, category: Category) -> Finding {
        Finding {
            severity,
            category,
            location: "src/lib.rs:3".into(),
            summary: "defect".into(),
        }
    }

    fn review(verdict: Verdict, findings: Vec<Finding>) -> Review {
        Review {
            verdict,
            findings,
            summary: "summary".into(),
        }
    }

    fn git_stdout(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[tokio::test]
    async fn snapshot_tracks_source_files_and_leaves_the_index_alone() {
        let root = std::env::temp_dir().join(format!("vybrid-snapshot-{}", uuid::Uuid::new_v4()));
        let write = |path: &str, content: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write("src/lib.rs", "pub fn one() {}\n");
        write("crates/inner/src/lib.rs", "pub fn inner() {}\n");
        assert!(snapshot(&root).await.is_err(), "not a git work tree yet");
        git_stdout(&root, &["init", "-q"]);
        let baseline = snapshot(&root).await.unwrap();
        assert_eq!(snapshot(&root.join("src")).await.unwrap(), baseline);

        // Build output and Vybrid's own state are not part of the candidate.
        write("target/debug/artifact", "1");
        write(".vybrid/memory/note.md", "1");
        write("crates/inner/.vybrid/memory/note.md", "1");
        assert_eq!(snapshot(&root).await.unwrap(), baseline);

        // A `target` directory elsewhere may be source code, so it is kept
        // unless the project root is its parent.
        write("crates/inner/target/mod.rs", "pub fn two() {}\n");
        assert_eq!(
            snapshot(&root.join("crates/inner")).await.unwrap(),
            baseline
        );
        let candidate = snapshot(&root).await.unwrap();
        assert_ne!(candidate, baseline);
        assert_ne!(candidate.id, baseline.id);
        let patch = diff(&baseline, &candidate).await.unwrap();
        assert!(patch.contains("+pub fn two() {}"), "{patch}");
        assert!(!patch.contains("artifact") && !patch.contains("note.md"));

        assert_eq!(git_stdout(&root, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(git_stdout(&root, &["ls-files"]), "");

        // The usual case: .gitignore already covers the build directory.
        write(".gitignore", "target/\n");
        let ignored = snapshot(&root).await.unwrap();
        assert_eq!(snapshot(&root.join("crates/inner")).await.unwrap(), ignored);
        let patch = diff(&candidate, &ignored).await.unwrap();
        assert!(patch.contains("-pub fn two() {}"), "{patch}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Git records a nested repository as its checked-out commit only, so the
    /// snapshot has to look inside it for uncommitted work.
    #[tokio::test]
    async fn snapshot_and_diff_include_changes_inside_nested_repositories() {
        let root = std::env::temp_dir().join(format!("vybrid-nested-{}", uuid::Uuid::new_v4()));
        let write = |path: &str, content: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        let commit = |directory: &str| {
            let directory = root.join(directory);
            git_stdout(&directory, &["init", "-q"]);
            git_stdout(&directory, &["add", "-A"]);
            let identity = ["-c", "user.name=test", "-c", "user.email=test@example.com"];
            git_stdout(
                &directory,
                &[&identity[..], &["commit", "-q", "-m", "initial"]].concat(),
            );
        };
        write("src/lib.rs", "pub fn outer() {}\n");
        write("vendor/dep/src/lib.rs", "pub fn pick() -> i32 { 1 }\n");
        write("vendor/dep/tools/gen/main.rs", "fn main() {}\n");
        // An embedded repository inside an embedded repository, then the outer one.
        commit("vendor/dep/tools/gen");
        commit("vendor/dep");
        commit("");
        let baseline = snapshot(&root).await.unwrap();
        assert_eq!(snapshot(&root).await.unwrap(), baseline);
        assert_eq!(diff(&baseline, &baseline).await.unwrap(), "");

        write("vendor/dep/src/lib.rs", "pub fn pick() -> i32 { 2 }\n");
        let edited = snapshot(&root).await.unwrap();
        assert_ne!(edited.id, baseline.id);
        // The outer tree alone cannot tell the two apart.
        assert_eq!(edited.tree, baseline.tree);
        let patch = diff(&baseline, &edited).await.unwrap();
        assert!(
            patch.contains("diff --git a/vendor/dep/src/lib.rs b/vendor/dep/src/lib.rs"),
            "{patch}"
        );
        assert!(patch.contains("+pub fn pick() -> i32 { 2 }"), "{patch}");

        write("vendor/dep/tools/gen/new.rs", "pub fn added() {}\n");
        let deeper = snapshot(&root).await.unwrap();
        assert_ne!(deeper.id, edited.id);
        let patch = diff(&edited, &deeper).await.unwrap();
        assert!(patch.contains("b/vendor/dep/tools/gen/new.rs"), "{patch}");
        assert!(!patch.contains("src/lib.rs"), "{patch}");

        // A repository created after the baseline is shown in full.
        write("vendor/late/lib.rs", "pub fn late() {}\n");
        commit("vendor/late");
        let later = snapshot(&root).await.unwrap();
        let patch = diff(&deeper, &later).await.unwrap();
        assert!(patch.contains("b/vendor/late/lib.rs"), "{patch}");
        assert!(patch.contains("+pub fn late() {}"), "{patch}");

        // No repository's index or commits were touched.
        for directory in ["", "vendor/dep", "vendor/dep/tools/gen"] {
            let status = git_stdout(&root.join(directory), &["diff", "--cached", "--name-only"]);
            assert_eq!(status, "", "{directory}");
        }

        // Without its git directory, neither repository tracks these files.
        std::fs::remove_dir_all(root.join("vendor/dep/.git")).unwrap();
        let error = snapshot(&root).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("no git directory"),
            "{error:#}"
        );
        // A submodule that was never checked out is only an empty directory.
        std::fs::remove_dir_all(root.join("vendor/dep")).unwrap();
        std::fs::create_dir(root.join("vendor/dep")).unwrap();
        assert!(snapshot(&root).await.unwrap().nested.len() < later.nested.len());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn set_modified(path: &Path, time: std::time::SystemTime) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    /// Git trusts a file's size and timestamps unless the index was written in
    /// the same second as the file. The scratch index must keep that protection.
    #[tokio::test]
    async fn snapshot_sees_a_same_size_edit_made_in_the_second_the_index_was_written() {
        let root = std::env::temp_dir().join(format!("vybrid-racy-{}", uuid::Uuid::new_v4()));
        let file = root.join("lib.rs");
        std::fs::create_dir_all(&root).unwrap();
        git_stdout(&root, &["init", "-q"]);
        // Without ctime the comparison no longer depends on how fast this test runs.
        git_stdout(&root, &["config", "core.trustctime", "false"]);
        let written = std::time::SystemTime::now() - Duration::from_secs(10);
        std::fs::write(&file, "pub fn pick(a: i32, b: i32) -> i32 { a.max(b) }\n").unwrap();
        set_modified(&file, written);
        git_stdout(&root, &["add", "-A"]);
        set_modified(&root.join(".git/index"), written);
        let before = snapshot(&root).await.unwrap();

        std::fs::write(&file, "pub fn pick(a: i32, b: i32) -> i32 { a.min(b) }\n").unwrap();
        set_modified(&file, written);
        assert_ne!(snapshot(&root).await.unwrap(), before);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn settings_parse_gates_models_and_repairs() {
        assert_eq!(
            Settings::parse(None, None, None, None, None),
            Ok(Settings::default())
        );
        assert_eq!(
            Settings::parse(Some(" "), Some(" "), Some(" "), Some(" "), Some(" ")),
            Ok(Settings::default())
        );
        assert_eq!(
            Settings::default().effective_auto_review(true),
            AutoReviewMode::Pending
        );
        assert_eq!(
            Settings::default().effective_auto_review(false),
            AutoReviewMode::Off
        );
        let custom = Settings::parse(
            Some("Test, fmt"),
            Some(" other/model "),
            Some("0"),
            Some("30"),
            Some("always"),
        )
        .unwrap();
        assert_eq!(custom.post_edit_gates, [Gate::Fmt, Gate::Test]);
        assert_eq!(custom.verifier_model.as_deref(), Some("other/model"));
        assert_eq!(custom.max_repairs, 0);
        assert_eq!(custom.verifier_timeout, Duration::from_secs(30));
        assert_eq!(custom.auto_review, Some(AutoReviewMode::Always));
        assert_eq!(custom.effective_auto_review(false), AutoReviewMode::Always);
        assert_eq!(
            Settings::parse(None, None, None, None, Some("off"))
                .unwrap()
                .effective_auto_review(true),
            AutoReviewMode::Off
        );
        assert!(Settings::parse(None, None, None, None, Some("maybe"))
            .unwrap_err()
            .contains("VYBRID_AUTO_REVIEW"));
        assert!(Settings::parse(Some("off"), None, None, None, None)
            .unwrap()
            .post_edit_gates
            .is_empty());
        assert!(Settings::parse(Some("fmt,lint"), None, None, None, None)
            .unwrap_err()
            .contains("lint"));
        assert!(Settings::parse(None, None, Some("-1"), None, None).is_err());
        for timeout in ["0", "-5", "soon"] {
            assert!(Settings::parse(None, None, None, Some(timeout), None).is_err());
        }
    }

    #[test]
    fn pending_review_classifier_matches_pending_notices_without_false_positives() {
        for pending in [
            "Changes complete. VERS independent review is pending.",
            "Independent review remains pending.",
            "Independent verification remains pending; do not claim a VERS verdict.",
            "- **VERS review**: pending",
            "Pending independent review (no separate subagent available).",
            "Awaiting independent VERS verification.",
            "Independent review could not be started on this host.",
            "Self-review only; VERS independent review remains blocked.",
            "VERS verification: not performed.",
            "VERS v0.2 review is pending.",
            "Independent review has not been run yet.",
            "Independent verification has not been performed.",
        ] {
            assert!(indicates_pending_review(pending), "should match: {pending}");
        }

        for not_pending in [
            "Fixed the bug in src/lib.rs and cargo test passed.",
            "Independent review completed: VERDICT: PASS (score 100).",
            "VERS independent review is no longer pending.",
            "Nothing is pending review; VERS review passed.",
            "Added a pending_review boolean field to Order.",
            "The verifier is spending tokens on reading files.",
            "```rust\n// VERS independent review is pending\nlet x = 1;\n```\nAll tests passed.",
            "```markdown\n~~~\nVERS independent review is pending.\n```\nAll tests passed.",
        ] {
            assert!(
                !indicates_pending_review(not_pending),
                "should not match: {not_pending}"
            );
        }
    }

    #[tokio::test]
    async fn head_snapshot_tracks_committed_tree_separate_from_dirty_edits() {
        let root = std::env::temp_dir().join(format!("vybrid-head-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"], None).await.unwrap();
        git(&root, &["config", "user.email", "t@example.com"], None)
            .await
            .unwrap();
        git(&root, &["config", "user.name", "Test"], None)
            .await
            .unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        assert!(head_snapshot(&root).await.is_err());
        assert_eq!(
            head_snapshot_or_unborn(&root).await.unwrap(),
            HeadSnapshot::Unborn
        );
        let empty = empty_snapshot(&root).await.unwrap();
        assert!(empty.is_empty());

        git(&root, &["add", "lib.rs"], None).await.unwrap();
        git(&root, &["commit", "-q", "-m", "init"], None)
            .await
            .unwrap();
        let head = head_snapshot(&root).await.unwrap();
        assert_eq!(
            head_snapshot_or_unborn(&root).await.unwrap(),
            HeadSnapshot::Tree(head.clone())
        );
        let clean = snapshot(&root).await.unwrap();
        assert_eq!(head, clean);

        std::fs::write(root.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        let dirty = snapshot(&root).await.unwrap();
        assert_ne!(head, dirty);
        let patch = diff(&head, &dirty).await.unwrap();
        assert!(patch.contains("-pub fn v() -> u32 { 1 }"));
        assert!(patch.contains("+pub fn v() -> u32 { 2 }"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_output_separates_failures_from_missing_tools() {
        assert_eq!(
            classify_gate(Gate::Test, true, "anything"),
            (GateStatus::Pass, String::new())
        );
        assert_eq!(
            classify_gate(Gate::Check, false, "error[E0382]: use of moved value").0,
            GateStatus::Fail
        );
        let no_clippy = "Command failed (exit code 101)\nStderr:\nerror: no such command: `clippy`";
        let no_rustfmt = "Stderr:\nerror: 'cargo-fmt' is not installed for the toolchain 'stable'";
        assert_eq!(
            classify_gate(Gate::Clippy, false, no_clippy).0,
            GateStatus::Blocked
        );
        assert_eq!(
            classify_gate(Gate::Fmt, false, no_rustfmt).0,
            GateStatus::Blocked
        );
        // A failing test or a compiler message may use the same words.
        for (gate, output) in [
            (Gate::Test, no_clippy),
            (Gate::Check, no_rustfmt),
            (
                Gate::Test,
                "panicked at src/lib.rs:9: the plugin is not installed",
            ),
            (
                Gate::Clippy,
                "error: this lint is not installed in the allow list",
            ),
            (Gate::Clippy, "note: no such command is known"),
        ] {
            assert_eq!(
                classify_gate(gate, false, output).0,
                GateStatus::Fail,
                "{output}"
            );
        }
        let long = classify_gate(Gate::Test, false, &"x".repeat(GATE_DETAIL_BYTES * 3)).1;
        assert!(long.len() < GATE_DETAIL_BYTES * 2);
    }

    #[test]
    fn review_block_is_parsed_strictly() {
        let parsed = parse_review(
            "Analysis first.\n**VERDICT:** fail.\nFINDING: High | rust_safety | src/a.rs:9 | index can panic | on empty input\nFINDING: low | testing | - | no test for empty input\nSUMMARY: One panic path.",
        );
        assert_eq!(parsed.verdict, Verdict::Fail);
        assert_eq!(parsed.summary, "One panic path.");
        assert_eq!(
            parsed.findings[0],
            Finding {
                severity: Severity::High,
                category: Category::RustSafety,
                location: "src/a.rs:9".into(),
                summary: "index can panic | on empty input".into(),
            }
        );
        assert_eq!(parsed.findings[1].severity, Severity::Low);
        assert_eq!(
            parse_review("VERDICT: PASS\nSUMMARY: ok").verdict,
            Verdict::Pass
        );

        for malformed in [
            "No closing block at all.",
            "VERDICT: PASS, FAIL or BLOCKED",
            "VERDICT: PASS\nFINDING: severe | correctness | a.rs:1 | bad severity",
            "VERDICT: PASS\nFINDING: high | style | a.rs:1 | bad category",
            "VERDICT: PASS\nFINDING: high | correctness | a.rs:1",
        ] {
            let parsed = parse_review(malformed);
            assert_eq!(parsed.verdict, Verdict::Blocked, "{malformed}");
            assert!(parsed.findings.is_empty());
        }
    }

    #[test]
    fn a_stated_absence_of_findings_is_not_a_malformed_finding() {
        for reply in [
            "VERDICT: PASS\nFINDING: none\nSUMMARY: ok",
            "VERDICT: PASS\nFINDING: None.\nSUMMARY: ok",
            "VERDICT: PASS\n`FINDING: none`\nSUMMARY: ok",
            "VERDICT: PASS\nFINDING: \nSUMMARY: ok",
            "VERDICT: PASS\nFINDING:\n\nSUMMARY: ok",
        ] {
            let parsed = parse_review(reply);
            assert_eq!(parsed.verdict, Verdict::Pass, "{reply}");
            assert!(parsed.findings.is_empty(), "{reply}");
            assert_eq!(parsed.summary, "ok", "{reply}");
        }

        let failed = parse_review("VERDICT: FAIL\nFINDING: none\nSUMMARY: broken");
        assert_eq!(failed.verdict, Verdict::Fail);
        let mixed = parse_review(
            "VERDICT: PASS\nFINDING: none\nFINDING: high | correctness | a.rs:1 | wrong sum\nSUMMARY: ok",
        );
        assert_eq!(mixed.findings.len(), 1);
        assert_eq!(mixed.findings[0].severity, Severity::High);

        for malformed in [
            "VERDICT: PASS\nFINDING:",
            "VERDICT: PASS\nSUMMARY: ok\nFINDING:",
            "VERDICT: PASS\nFINDING:\nhigh | correctness | a.rs:1 | wrong sum\nSUMMARY: ok",
            "VERDICT: PASS\nFINDING:\n- the sum in a.rs:1 is wrong\nSUMMARY: ok",
            "VERDICT: PASS\nFINDING: none found\nSUMMARY: ok",
            "VERDICT: PASS\nFINDING: n/a\nSUMMARY: ok",
        ] {
            let parsed = parse_review(malformed);
            assert_eq!(parsed.verdict, Verdict::Blocked, "{malformed}");
            assert!(parsed.findings.is_empty());
        }
    }

    #[test]
    fn score_deducts_per_category_and_never_goes_negative() {
        assert_eq!(score(&[]), 100);
        assert_eq!(
            score(&[
                finding(Severity::High, Category::Correctness),
                finding(Severity::Medium, Category::Testing),
                finding(Severity::Low, Category::Testing),
            ]),
            85
        );
        // Two critical security findings exceed the category maximum of 10.
        assert_eq!(
            score(&[
                finding(Severity::Critical, Category::Security),
                finding(Severity::Critical, Category::Security),
            ]),
            90
        );
    }

    #[test]
    fn failures_reject_before_missing_evidence_blocks() {
        let pass = review(Verdict::Pass, vec![]);
        let accepted = assess(&passing_gates(), Some(&pass), &[]);
        assert_eq!(
            (accepted.decision, accepted.score),
            (Decision::Accept, Some(100))
        );
        assert!(accepted.reasons.is_empty());

        let mut gates = passing_gates();
        gates[2] = gate(Gate::Clippy, GateStatus::Fail);
        gates[3] = gate(Gate::Test, GateStatus::Blocked);
        let rejected = assess(&gates, None, &["blocker".into()]);
        assert_eq!(rejected.decision, Decision::Reject);
        assert_eq!(rejected.reasons, ["gate `clippy` failed"]);

        let failed = assess(&passing_gates(), Some(&review(Verdict::Fail, vec![])), &[]);
        assert_eq!(failed.decision, Decision::Reject);

        let critical = review(
            Verdict::Pass,
            vec![finding(Severity::Critical, Category::Security)],
        );
        let rejected = assess(&passing_gates(), Some(&critical), &[]);
        assert_eq!(
            (rejected.decision, rejected.score),
            (Decision::Reject, Some(90))
        );
        assert!(rejected.reasons[0].contains("critical finding"));
    }

    #[test]
    fn missing_evidence_blocks_and_is_never_scored() {
        let assert_blocked =
            |gates: &[GateResult], review: Option<&Review>, blockers: &[String], expected: &str| {
                let assessment = assess(gates, review, blockers);
                assert_eq!(assessment.decision, Decision::Blocked, "{expected}");
                assert_eq!(assessment.score, None);
                assert!(
                    assessment
                        .reasons
                        .iter()
                        .any(|reason| reason.contains(expected)),
                    "{:?}",
                    assessment.reasons
                );
            };
        let pass = review(Verdict::Pass, vec![]);
        let gates = passing_gates();
        assert_blocked(&gates, None, &[], "no independent review");
        assert_blocked(
            &gates,
            Some(&Review::blocked("no evidence")),
            &[],
            "no evidence",
        );
        assert_blocked(
            &gates,
            Some(&pass),
            &["tree changed".into()],
            "tree changed",
        );
        assert_blocked(&[], Some(&pass), &[], "gate `fmt` was not run");
        assert_blocked(
            &[gate(Gate::Fmt, GateStatus::Blocked)],
            Some(&pass),
            &[],
            "gate `fmt` did not run: first line",
        );
        // Three passing gates are not four: nothing shows the code compiles.
        for absent in Gate::ALL {
            let mut partial = passing_gates();
            partial.retain(|result| result.gate != absent);
            assert_blocked(
                &partial,
                Some(&pass),
                &[],
                &format!("gate `{}` was not run", absent.name()),
            );
        }
    }

    #[test]
    fn a_passing_verdict_still_needs_the_threshold() {
        let decide = |findings: Vec<Finding>| {
            assess(
                &passing_gates(),
                Some(&review(Verdict::Pass, findings)),
                &[],
            )
        };
        let two_medium = decide(vec![finding(Severity::Medium, Category::Correctness); 2]);
        assert_eq!(
            (two_medium.decision, two_medium.score),
            (Decision::Accept, Some(92))
        );
        let three_medium = decide(vec![finding(Severity::Medium, Category::Correctness); 3]);
        assert_eq!(
            (three_medium.decision, three_medium.score),
            (Decision::Reject, Some(88))
        );
        assert!(three_medium.reasons[0].contains("below the acceptance threshold"));
    }

    /// Deductions stop at a category's maximum, so the score alone would
    /// accept any number of high findings in a ten-point category.
    #[test]
    fn a_high_finding_rejects_whatever_the_score() {
        for category in Category::ALL {
            let high = review(Verdict::Pass, vec![finding(Severity::High, category); 3]);
            let rejected = assess(&passing_gates(), Some(&high), &[]);
            assert_eq!(rejected.decision, Decision::Reject, "{category:?}");
            assert_eq!(rejected.reasons.len(), 3);
            assert!(rejected.reasons[0].starts_with("high finding at src/lib.rs:3"));
        }
        let security = review(
            Verdict::Pass,
            vec![finding(Severity::High, Category::Security); 3],
        );
        assert_eq!(score(&security.findings), 90);
    }

    #[test]
    fn prompts_carry_only_what_each_stage_needs() {
        let mut gates = passing_gates();
        gates[1] = gate(Gate::Check, GateStatus::Fail);
        gates[3] = gate(Gate::Test, GateStatus::Skipped);
        let rejected = review(
            Verdict::Fail,
            vec![finding(Severity::High, Category::Correctness)],
        );
        let repair = repair_prompt(&gates, Some(&rejected), &["gate `check` failed".into()]);
        assert!(repair.contains("- gate `check` failed"));
        assert!(repair.contains("`cargo check --workspace --all-targets` output:\nfirst line"));
        assert!(!repair.contains("cargo test"));
        assert!(repair.contains("at src/lib.rs:3: defect"));

        assert!(gate_failure_note(&passing_gates()).is_none());
        assert!(gate_failure_note(&gates).unwrap().contains("cargo check"));

        let request = verifier_prompt(
            Path::new("/p"),
            " do it ",
            "base",
            "cand",
            &gates,
            None,
            "DIFF",
        );
        assert!(request.contains("tree cand (baseline tree base)"));
        assert!(request.contains("check FAIL") && request.contains("test skipped"));
        assert!(request.ends_with("DIFF"));
        assert!(implement_prompt(" task ").starts_with("task\n\n[Vybrid lifecycle: implement]"));
        assert!(frame_note("task", None).contains("unidentified"));
    }

    #[test]
    fn verifier_prompt_lists_only_passed_gate_commands() {
        let all_passed = verifier_prompt(
            Path::new("/p"),
            "check constraints",
            "base",
            "cand",
            &passing_gates(),
            None,
            "DIFF",
        );
        assert!(all_passed.contains("PASSED GATE COMMANDS"));
        for gate in Gate::ALL {
            assert!(
                all_passed.contains(&format!("- {}", gate.command())),
                "missing passed gate command for {}",
                gate.name()
            );
        }

        let mixed_gates = vec![
            gate(Gate::Fmt, GateStatus::Pass),
            gate(Gate::Check, GateStatus::Fail),
            gate(Gate::Clippy, GateStatus::Skipped),
            gate(Gate::Test, GateStatus::Blocked),
        ];
        let mixed = verifier_prompt(
            Path::new("/p"),
            "check constraints",
            "base",
            "cand",
            &mixed_gates,
            None,
            "DIFF",
        );
        assert!(mixed.contains(&format!("- {}", Gate::Fmt.command())));
        assert!(!mixed.contains(&format!("- {}", Gate::Check.command())));
        assert!(!mixed.contains(&format!("- {}", Gate::Clippy.command())));
        assert!(!mixed.contains(&format!("- {}", Gate::Test.command())));

        let none_passed = verifier_prompt(
            Path::new("/p"),
            "check constraints",
            "base",
            "cand",
            &[gate(Gate::Fmt, GateStatus::Fail)],
            None,
            "DIFF",
        );
        assert!(!none_passed.contains("PASSED GATE COMMANDS"));

        let with_ctx = verifier_prompt(
            Path::new("/p"),
            "check constraints",
            "base",
            "cand",
            &passing_gates(),
            Some("PROJECT FILES:\nsrc/lib.rs"),
            "DIFF",
        );
        let ctx_pos = with_ctx.find("PROJECT FILES:\nsrc/lib.rs").unwrap();
        let diff_pos = with_ctx.find("DIFF (baseline to candidate):").unwrap();
        assert!(ctx_pos < diff_pos);
        assert!(with_ctx.ends_with("DIFF"));
    }

    #[tokio::test]
    async fn review_context_lists_files_and_inlines_bounded_changed_text() {
        let root = std::env::temp_dir().join(format!("vybrid-review-ctx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"], None).await.unwrap();
        std::fs::write(root.join("a.rs"), "pub fn one() -> u32 { 1 }\n").unwrap();
        std::fs::write(root.join("unchanged.rs"), "pub fn keep() {}\n").unwrap();
        std::fs::write(root.join("deleted.rs"), "pub fn gone() {}\n").unwrap();
        let baseline = snapshot(&root).await.unwrap();

        std::fs::write(root.join("a.rs"), "pub fn one() -> u32 {\n    2\n}\n").unwrap();
        std::fs::remove_file(root.join("deleted.rs")).unwrap();
        std::fs::write(root.join("blob.bin"), b"\x00\x01\x02bin").unwrap();
        std::fs::write(
            root.join("huge.rs"),
            "pub const X: usize = 1;\n".repeat(900),
        )
        .unwrap();
        let candidate = snapshot(&root).await.unwrap();

        let ctx = review_context(&baseline, &candidate).await.unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert!(ctx.contains("PROJECT FILES:\na.rs\nblob.bin\nhuge.rs\nunchanged.rs"));
        assert!(!ctx.contains("deleted.rs"));
        assert!(ctx.contains("--- a.rs ---\n   1: pub fn one() -> u32 {\n   2:     2\n   3: }"));
        assert!(!ctx.contains("--- unchanged.rs ---"));
        assert!(ctx.contains("--- blob.bin (binary file omitted) ---"));
        assert!(ctx.contains("--- huge.rs (omitted to stay within review budget"));
    }

    #[test]
    fn independence_is_read_from_the_two_model_ids() {
        assert_eq!(independence("m/1", "m/1"), "same-model-fresh-context");
        assert_eq!(independence("m/1", "m/2"), "different-model");
        let record = ReviewRecord::not_started("no diff", "m/1", "m/2");
        assert_eq!(record.review.verdict, Verdict::Blocked);
        assert_eq!(record.independence, "different-model");
        assert_eq!(
            serde_json::to_value(&record).unwrap()["log"],
            serde_json::Value::Null
        );
    }

    /// A git alias that runs a shell command stands in for whatever git may
    /// wait on. The shell records its process ID and then becomes `sleep`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_git_command_past_its_time_limit_is_killed_with_what_it_started() {
        let root = std::env::temp_dir().join(format!("vybrid-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let waits = [
            "-c",
            "alias.waits=!echo $$ > started; exec sleep 30",
            "waits",
        ];

        let error = git_within(&root, &waits, None, Duration::from_secs(2))
            .await
            .unwrap_err();

        assert!(
            format!("{error:#}").ends_with("did not finish: timed out after 2s"),
            "{error:#}"
        );
        let started = std::fs::read_to_string(root.join("started")).unwrap();
        let sleeper: u32 = started.trim().parse().unwrap();
        assert!(
            process_tree::all_ended(&[sleeper]).await,
            "process {sleeper} outlived git"
        );
        let version = git_within(&root, &["--version"], None, Duration::from_secs(60)).await;
        assert!(version.unwrap().starts_with("git version"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
