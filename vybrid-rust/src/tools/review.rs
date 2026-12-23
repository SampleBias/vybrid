//! Fresh-context independent verifier subagent for tool calls, post-turn
//! pending-review recovery, and interactive `/review`.

use crate::lifecycle::{
    self, Assessment, Decision, Gate, GateResult, GateStatus, HeadSnapshot, LifecycleReport,
    ReviewRecord, Settings, Snapshot, State, Verdict, VerifierJob,
};
use crate::tools::output::ToolOutputStore;
use crate::ui;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const VERIFIER_MAX_ROUNDS: u32 = 16;
const GATE_PASSES: u32 = 2;
const DEFAULT_REVIEW_REQUIREMENTS: &str = "Review the uncommitted changes for correctness, Rust safety, tests, maintainability, security, and reliability.";

/// Why an independent review subagent was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewTrigger<'a> {
    /// Model invoked the `run_independent_review` tool during a turn.
    Tool { focus: Option<&'a str> },
    /// Post-turn check detected a pending-review notice in the assistant reply.
    AutoPending,
    /// Post-turn check ran under `VYBRID_AUTO_REVIEW=always`.
    AutoAlways,
    /// User ran `/review` explicitly in interactive chat.
    Manual,
}

/// Outcome of requesting a fresh verifier subagent.
#[derive(Debug)]
pub enum SubagentReviewOutcome {
    /// Gates and/or verifier ran and produced a lifecycle report.
    Reviewed(Box<LifecycleReport>),
    /// Working tree matches baseline and HEAD; nothing to review.
    NoChanges,
    /// This exact candidate tree already received a verdict (or was attempted in this turn).
    AlreadyReviewed(String),
}

#[derive(Clone)]
struct ActiveCycle {
    /// Snapshot captured before the first unaccepted edit in this review cycle.
    baseline: Snapshot,
    /// First user prompt that opened the unaccepted edits.
    initial_task: String,
    /// Outer `HEAD` tree ID when the cycle started, to detect external commits.
    head_id: Option<String>,
}

#[derive(Default)]
struct TurnReviewState {
    implementer_model: String,
    latest_task: String,
    active_cycle: Option<ActiveCycle>,
    passed_gates: Option<(String, Vec<GateResult>)>,
    /// Tree ID whose verifier completed with a non-blocked verdict (`PASS` or `FAIL`).
    last_completed_tree: Option<String>,
    /// Tree ID already attempted in the current turn (prevents same-turn duplicate runs).
    turn_attempted_tree: Option<String>,
    tool_calls: u32,
    verifier_tokens: u64,
}

struct VerifierRequest<'a> {
    root: &'a Path,
    implementer_model: &'a str,
    baseline: &'a Snapshot,
    candidate: &'a Snapshot,
    gates: &'a [GateResult],
    requirements: &'a str,
    evidence_dir: &'a Path,
    show_spinner: bool,
}

/// Shared review configuration and per-turn state attached to `ToolRuntime`.
pub struct ReviewContext {
    evidence_root: PathBuf,
    verifier_model: Option<String>,
    verifier_timeout: Duration,
    max_reviews_per_turn: u32,
    state: Mutex<TurnReviewState>,
}

impl ReviewContext {
    pub fn new(evidence_root: PathBuf, implementer_model: String, settings: &Settings) -> Self {
        Self {
            evidence_root,
            verifier_model: settings.verifier_model.clone(),
            verifier_timeout: settings.verifier_timeout,
            max_reviews_per_turn: settings.max_repairs.saturating_add(1).max(2),
            state: Mutex::new(TurnReviewState {
                implementer_model,
                ..TurnReviewState::default()
            }),
        }
    }

    /// Snapshot the working tree before a turn starts while preserving an
    /// active unaccepted baseline and initial prompt across repair turns.
    pub async fn begin_turn(&self, root: &Path, user_task: &str) {
        let current = lifecycle::snapshot(root).await.ok();
        let head_id = lifecycle::head_snapshot(root).await.ok().map(|s| s.id);
        let task = user_task.trim().to_owned();
        let mut state = self.lock_state();
        state.latest_task = task.clone();
        state.tool_calls = 0;
        state.turn_attempted_tree = None;

        if let Some(ref snap) = current {
            if state
                .passed_gates
                .as_ref()
                .is_some_and(|(id, _)| id != &snap.id)
            {
                state.passed_gates = None;
            }
            if state
                .last_completed_tree
                .as_deref()
                .is_some_and(|id| id != snap.id)
            {
                state.last_completed_tree = None;
            }
        }

        let keep_cycle = match (&state.active_cycle, &current) {
            (Some(cycle), Some(curr)) => curr != &cycle.baseline && cycle.head_id == head_id,
            _ => false,
        };
        if !keep_cycle {
            state.active_cycle = current.map(|baseline| ActiveCycle {
                baseline,
                initial_task: task,
                head_id,
            });
        }
    }

    pub fn set_implementer_model(&self, model: &str) {
        let mut state = self.lock_state();
        state.implementer_model = model.to_owned();
    }

    pub fn clear_directory_state(&self) {
        let mut state = self.lock_state();
        state.latest_task.clear();
        state.active_cycle = None;
        state.passed_gates = None;
        state.last_completed_tree = None;
        state.turn_attempted_tree = None;
        state.tool_calls = 0;
    }

    pub fn verifier_tokens(&self) -> u64 {
        self.lock_state().verifier_tokens
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, TurnReviewState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Whether `Gate::ALL` already passed on the current working-tree snapshot.
    pub async fn has_passed_gates_for(&self, root: &Path) -> bool {
        let Ok(current) = lifecycle::snapshot(root).await else {
            return false;
        };
        let state = self.lock_state();
        state
            .passed_gates
            .as_ref()
            .is_some_and(|(id, _)| id == &current.id)
    }

    /// Whether automatic post-turn review would skip the current tree because
    /// it already has a completed verdict or was attempted in this turn.
    pub async fn should_skip_auto_review(&self, root: &Path) -> bool {
        let Ok(current) = lifecycle::snapshot(root).await else {
            return false;
        };
        let state = self.lock_state();
        state.last_completed_tree.as_deref() == Some(current.id.as_str())
            || state.turn_attempted_tree.as_deref() == Some(current.id.as_str())
    }

    /// Tool entry point for `run_independent_review`.
    pub async fn run_tool(
        &self,
        root: &Path,
        requirements: &str,
        focus: Option<&str>,
        store: &ToolOutputStore,
    ) -> Result<String> {
        let requirements = requirements.trim();
        if requirements.is_empty() {
            bail!("run_independent_review: provide concrete requirements for the verifier");
        }
        {
            let mut state = self.lock_state();
            if state.tool_calls >= self.max_reviews_per_turn {
                bail!(
                    "run_independent_review: reached the limit of {} independent reviews in one turn",
                    self.max_reviews_per_turn
                );
            }
            state.tool_calls += 1;
        }
        let outcome = self
            .run_subagent_review(root, requirements, store, ReviewTrigger::Tool { focus })
            .await;
        Ok(format_tool_outcome(&outcome))
    }

    /// Run `Gate::ALL` and spawn a fresh read-only `vybrid run --role verifier`
    /// subprocess against the current working-tree snapshot.
    pub async fn run_subagent_review(
        &self,
        root: &Path,
        requirements: &str,
        store: &ToolOutputStore,
        trigger: ReviewTrigger<'_>,
    ) -> SubagentReviewOutcome {
        let evidence_dir = self
            .evidence_root
            .join(format!("review-{}", uuid::Uuid::new_v4()));

        let (
            active_cycle,
            latest_task,
            implementer_model,
            cached_gates,
            last_completed,
            turn_attempted,
        ) = {
            let state = self.lock_state();
            (
                state.active_cycle.clone(),
                state.latest_task.clone(),
                state.implementer_model.clone(),
                state.passed_gates.clone(),
                state.last_completed_tree.clone(),
                state.turn_attempted_tree.clone(),
            )
        };

        let initial = match lifecycle::snapshot(root).await {
            Ok(snap) => snap,
            Err(error) => {
                let reason =
                    format!("the candidate cannot be identified or diffed for review: {error:#}");
                return SubagentReviewOutcome::Reviewed(Box::new(blocked_report(
                    &evidence_dir,
                    None,
                    None,
                    Vec::new(),
                    None,
                    vec![reason],
                )));
            }
        };

        if matches!(
            trigger,
            ReviewTrigger::AutoPending | ReviewTrigger::AutoAlways
        ) && (last_completed.as_deref() == Some(initial.id.as_str())
            || turn_attempted.as_deref() == Some(initial.id.as_str()))
        {
            return SubagentReviewOutcome::AlreadyReviewed(initial.id);
        }

        let effective_baseline = if trigger == ReviewTrigger::Manual {
            None
        } else {
            active_cycle.as_ref().map(|cycle| &cycle.baseline)
        };
        let baseline = match resolve_baseline(root, effective_baseline, &initial).await {
            Ok(BaselineResolution::Baseline(base)) => base,
            Ok(BaselineResolution::NoChanges) => return SubagentReviewOutcome::NoChanges,
            Err(error) => {
                let reason = format!("the baseline for review could not be identified: {error:#}");
                return SubagentReviewOutcome::Reviewed(Box::new(blocked_report(
                    &evidence_dir,
                    None,
                    Some(initial.id),
                    Vec::new(),
                    None,
                    vec![reason],
                )));
            }
        };

        let show_spinner = !matches!(trigger, ReviewTrigger::Tool { .. });
        let (candidate, gates, mut blockers) =
            evaluate_gates(root, store, &initial, cached_gates.as_ref(), show_spinner).await;

        let gates_pass =
            !gates.is_empty() && gates.iter().all(|gate| gate.status == GateStatus::Pass);
        if blockers.is_empty() && gates_pass {
            if let Some(ref tree) = candidate {
                let mut state = self.lock_state();
                state.passed_gates = Some((tree.id.clone(), gates.clone()));
            }
        }

        let mut review = None;
        if let (true, true, Some(tree)) = (blockers.is_empty(), gates_pass, &candidate) {
            let initial_task = active_cycle
                .as_ref()
                .map(|cycle| cycle.initial_task.as_str())
                .unwrap_or("");
            let combined = build_requirements(initial_task, &latest_task, requirements, trigger);
            let record = self
                .spawn_verifier(VerifierRequest {
                    root,
                    implementer_model: &implementer_model,
                    baseline: &baseline,
                    candidate: tree,
                    gates: &gates,
                    requirements: &combined,
                    evidence_dir: &evidence_dir,
                    show_spinner,
                })
                .await;
            match lifecycle::snapshot(root).await {
                Ok(after) if after == *tree => {}
                Ok(_) => blockers.push(
                    "the working tree changed while the verifier ran, so its verdict does not cover the current files"
                        .to_owned(),
                ),
                Err(error) => blockers.push(format!(
                    "the candidate could not be identified again after verification: {error:#}"
                )),
            }
            let mut state = self.lock_state();
            state.verifier_tokens += record.tokens;
            state.turn_attempted_tree = Some(tree.id.clone());
            if blockers.is_empty() && record.review.verdict != Verdict::Blocked {
                state.last_completed_tree = Some(tree.id.clone());
            }
            review = Some(record);
        }

        let assessment = lifecycle::assess(
            &gates,
            review.as_ref().map(|record| &record.review),
            &blockers,
        );
        if assessment.decision == Decision::Accept {
            let mut state = self.lock_state();
            state.active_cycle = None;
        }
        let state = match assessment.decision {
            Decision::Accept => State::ReadyForHumanTesting,
            Decision::Reject => State::Repair,
            Decision::Blocked => State::Verifying,
        };
        let verifier_tokens = review.as_ref().map_or(0, |record| record.tokens);
        let evidence = evidence_dir.join("lifecycle.json");
        let report = LifecycleReport {
            decision: assessment.decision,
            state,
            score: assessment.score,
            repairs: 0,
            reasons: assessment.reasons,
            baseline: Some(baseline.id),
            candidate: candidate.map(|snap| snap.id),
            gates,
            review,
            verifier_tokens,
            evidence: evidence.clone(),
        };
        if let Err(error) = lifecycle::write_json_atomic(&evidence, &report) {
            ui::print_error(&format!("Review evidence was not saved: {error:#}"));
        }
        SubagentReviewOutcome::Reviewed(Box::new(report))
    }

    async fn spawn_verifier(&self, request: VerifierRequest<'_>) -> ReviewRecord {
        let model = self
            .verifier_model
            .as_deref()
            .unwrap_or(request.implementer_model);
        let not_started =
            |reason: String| ReviewRecord::not_started(reason, request.implementer_model, model);
        let diff = match lifecycle::diff(request.baseline, request.candidate).await {
            Ok(diff) => diff,
            Err(error) => {
                return not_started(format!(
                    "the diff for review could not be produced: {error:#}"
                ))
            }
        };
        let program = match std::env::current_exe() {
            Ok(program) => program,
            Err(error) => {
                return not_started(format!(
                    "the Vybrid executable could not be located: {error}"
                ))
            }
        };
        let context = lifecycle::review_context(request.baseline, request.candidate)
            .await
            .ok();
        let prompt = lifecycle::verifier_prompt(
            request.root,
            request.requirements,
            &request.baseline.id,
            &request.candidate.id,
            request.gates,
            context.as_deref(),
            &diff,
        );
        let mut spinner = request
            .show_spinner
            .then(|| ui::SpinnerGuard::status("verifier"));
        let job = VerifierJob {
            program: &program,
            root: request.root,
            prompt: &prompt,
            model,
            implementer_model: request.implementer_model,
            max_rounds: VERIFIER_MAX_ROUNDS,
            evidence_dir: request.evidence_dir,
            label: "verifier-0",
            timeout: self.verifier_timeout,
        };
        let record = lifecycle::run_verifier(job).await;
        if let Some(ref mut guard) = spinner {
            guard.finish().await;
        }
        record
    }
}

enum BaselineResolution {
    Baseline(Snapshot),
    NoChanges,
}

async fn resolve_baseline(
    root: &Path,
    cycle_baseline: Option<&Snapshot>,
    current: &Snapshot,
) -> Result<BaselineResolution> {
    if let Some(base) = cycle_baseline {
        if base != current {
            return Ok(BaselineResolution::Baseline(base.clone()));
        }
    }
    match lifecycle::head_snapshot_or_unborn(root).await? {
        HeadSnapshot::Tree(head) if head != *current => Ok(BaselineResolution::Baseline(head)),
        HeadSnapshot::Tree(_) => Ok(BaselineResolution::NoChanges),
        HeadSnapshot::Unborn if !current.is_empty() => Ok(BaselineResolution::Baseline(
            lifecycle::empty_snapshot(root).await?,
        )),
        HeadSnapshot::Unborn => Ok(BaselineResolution::NoChanges),
    }
}

async fn evaluate_gates(
    root: &Path,
    store: &ToolOutputStore,
    initial: &Snapshot,
    cached_gates: Option<&(String, Vec<GateResult>)>,
    show_spinner: bool,
) -> (Option<Snapshot>, Vec<GateResult>, Vec<String>) {
    if let Some((tree_id, gates)) = cached_gates {
        if tree_id == &initial.id {
            return (Some(initial.clone()), gates.clone(), Vec::new());
        }
    }

    let mut blockers = Vec::new();
    let mut candidate = None;
    let mut gates = Vec::new();
    for pass in 1..=GATE_PASSES {
        let before = if pass == 1 {
            Ok(initial.clone())
        } else {
            lifecycle::snapshot(root).await
        };
        let mut spinner = show_spinner.then(|| ui::SpinnerGuard::status("gates"));
        gates = lifecycle::run_gates(root, &Gate::ALL, store).await;
        if let Some(ref mut guard) = spinner {
            guard.finish().await;
        }
        let failed = gates.iter().any(|gate| gate.status == GateStatus::Fail);
        match (before, lifecycle::snapshot(root).await) {
            (Ok(before), Ok(after)) if before == after || failed => {
                candidate = Some(after);
                break;
            }
            (Ok(_), Ok(_)) if pass < GATE_PASSES => {}
            (Ok(_), Ok(_)) => {
                blockers.push(
                    "the gates keep changing the working tree, so the candidate cannot be identified"
                        .to_owned(),
                );
                break;
            }
            (Err(error), _) | (_, Err(error)) => {
                blockers.push(format!("the candidate snapshot failed: {error:#}"));
                break;
            }
        }
    }
    (candidate, gates, blockers)
}

fn push_unique_section(parts: &mut Vec<String>, label: &str, text: &str, seen: &mut Vec<String>) {
    let text = text.trim();
    if text.is_empty()
        || seen
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(text))
    {
        return;
    }
    seen.push(text.to_owned());
    if label.is_empty() {
        parts.push(text.to_owned());
    } else {
        parts.push(format!("{label}:\n{text}"));
    }
}

fn build_requirements(
    initial_task: &str,
    latest_task: &str,
    explicit: &str,
    trigger: ReviewTrigger<'_>,
) -> String {
    let initial_task = initial_task.trim();
    let latest_task = latest_task.trim();
    let explicit = explicit.trim();
    let mut parts = Vec::new();
    let mut seen = Vec::new();
    match trigger {
        ReviewTrigger::Tool { focus } => {
            if !initial_task.is_empty() && !initial_task.eq_ignore_ascii_case(explicit) {
                push_unique_section(&mut parts, "Original user request", initial_task, &mut seen);
            }
            if !latest_task.is_empty()
                && !latest_task.eq_ignore_ascii_case(initial_task)
                && !latest_task.eq_ignore_ascii_case(explicit)
            {
                push_unique_section(&mut parts, "Follow-up user request", latest_task, &mut seen);
            }
            let req_label = if parts.is_empty() {
                ""
            } else {
                "Review requirements"
            };
            push_unique_section(&mut parts, req_label, explicit, &mut seen);
            if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
                parts.push(format!("Focus areas:\n{focus}"));
            }
        }
        ReviewTrigger::Manual => {
            if !explicit.is_empty() {
                parts.push(explicit.to_owned());
            } else {
                push_unique_section(&mut parts, "Original user request", initial_task, &mut seen);
                push_unique_section(&mut parts, "Follow-up user request", latest_task, &mut seen);
                if parts.is_empty() {
                    parts.push(DEFAULT_REVIEW_REQUIREMENTS.to_owned());
                } else if parts.len() == 1 {
                    parts[0] = seen[0].clone();
                }
            }
        }
        ReviewTrigger::AutoPending | ReviewTrigger::AutoAlways => {
            push_unique_section(&mut parts, "Original user request", initial_task, &mut seen);
            push_unique_section(&mut parts, "Follow-up user request", latest_task, &mut seen);
            push_unique_section(&mut parts, "Review requirements", explicit, &mut seen);
            if parts.is_empty() {
                parts.push(DEFAULT_REVIEW_REQUIREMENTS.to_owned());
            } else if parts.len() == 1 {
                parts[0] = seen[0].clone();
            }
        }
    }
    parts.join("\n\n")
}

fn blocked_report(
    evidence_dir: &Path,
    baseline: Option<String>,
    candidate: Option<String>,
    gates: Vec<GateResult>,
    review: Option<ReviewRecord>,
    reasons: Vec<String>,
) -> LifecycleReport {
    let Assessment {
        decision,
        score,
        reasons,
    } = lifecycle::assess(&gates, review.as_ref().map(|r| &r.review), &reasons);
    let evidence = evidence_dir.join("lifecycle.json");
    let report = LifecycleReport {
        decision,
        state: State::Verifying,
        score,
        repairs: 0,
        reasons,
        baseline,
        candidate,
        gates,
        review,
        verifier_tokens: 0,
        evidence: evidence.clone(),
    };
    let _ = lifecycle::write_json_atomic(&evidence, &report);
    report
}

fn format_tool_outcome(outcome: &SubagentReviewOutcome) -> String {
    match outcome {
        SubagentReviewOutcome::NoChanges => {
            "Independent review skipped: no uncommitted changes were found relative to the baseline or HEAD."
                .to_owned()
        }
        SubagentReviewOutcome::AlreadyReviewed(tree) => {
            format!("Independent review already completed for candidate tree {tree}.")
        }
        SubagentReviewOutcome::Reviewed(report) => {
            let score = report
                .score
                .map_or("not scored".to_owned(), |value| format!("score {value}"));
            let mut out = format!(
                "Independent review result: {} ({score})\nGates: {}\n",
                report.decision.as_str(),
                lifecycle::gate_line(&report.gates)
            );
            if let Some(ref baseline) = report.baseline {
                out.push_str(&format!("Baseline: tree {baseline}\n"));
            }
            if let Some(ref candidate) = report.candidate {
                out.push_str(&format!("Candidate: tree {candidate}\n"));
            }
            if let Some(ref record) = report.review {
                out.push_str(&format!(
                    "Verifier: {} ({}, {}, {} tokens)\n",
                    record.review.verdict.as_str(),
                    record.model,
                    record.independence,
                    record.tokens
                ));
                for finding in &record.review.findings {
                    out.push_str(&format!(
                        "- [{}] ({}) {}: {}\n",
                        finding.severity.as_str(),
                        finding.category.as_str(),
                        finding.location,
                        finding.summary
                    ));
                }
                if !record.review.summary.is_empty() {
                    out.push_str(&format!("Summary: {}\n", record.review.summary));
                }
            }
            for reason in &report.reasons {
                out.push_str(&format!("Reason: {reason}\n"));
            }
            for gate in report
                .gates
                .iter()
                .filter(|gate| gate.status == GateStatus::Fail)
            {
                out.push_str(&format!("\n`{}` output:\n{}\n", gate.command, gate.detail));
            }
            out.push_str(&format!("Evidence: {}\n", report.evidence.display()));
            match report.decision {
                Decision::Accept => out.push_str(
                    "Next: independent review is complete on this candidate tree; report the verdict, model, independence mode, and evidence path.",
                ),
                Decision::Reject => out.push_str(
                    "Next: fix the root cause of each item above without weakening tests, then call run_independent_review again.",
                ),
                Decision::Blocked => out.push_str(
                    "Next: report the exact blocker above without claiming a passing independent review.",
                ),
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_requirements_preserves_initial_followup_and_focus() {
        let combined = build_requirements(
            "Keep Column<T> usable without Display",
            "Fix the review finding",
            "Verify trait bounds only apply to render",
            ReviewTrigger::Tool {
                focus: Some("src/column.rs"),
            },
        );
        assert!(combined.contains("Original user request:\nKeep Column<T> usable without Display"));
        assert!(combined.contains("Follow-up user request:\nFix the review finding"));
        assert!(combined.contains("Review requirements:\nVerify trait bounds only apply to render"));
        assert!(combined.contains("Focus areas:\nsrc/column.rs"));

        let same = build_requirements(
            "Fix parser",
            "Fix parser",
            "fix parser",
            ReviewTrigger::Tool { focus: None },
        );
        assert_eq!(same, "fix parser");

        let manual_default = build_requirements("", "", "", ReviewTrigger::Manual);
        assert_eq!(manual_default, DEFAULT_REVIEW_REQUIREMENTS);
    }

    #[tokio::test]
    async fn run_tool_rejects_empty_requirements_and_enforces_per_turn_cap() {
        let root = std::env::temp_dir().join(format!("vybrid-review-cap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let evidence = root.join("evidence");
        let settings = Settings {
            max_repairs: 1,
            ..Settings::default()
        };
        let ctx = ReviewContext::new(evidence, "model/a".into(), &settings);
        let store = ToolOutputStore::new(root.join("progress"));

        assert!(ctx.run_tool(&root, "   ", None, &store).await.is_err());

        // Non-git directory returns a BLOCKED report cleanly up to the turn cap (2).
        for _ in 0..2 {
            let output = ctx
                .run_tool(&root, "Check changes", None, &store)
                .await
                .unwrap();
            assert!(
                output.contains("Independent review result: BLOCKED"),
                "{output}"
            );
            assert!(output.contains("not a git work tree"), "{output}");
        }
        let capped = ctx
            .run_tool(&root, "Check changes", None, &store)
            .await
            .unwrap_err();
        assert!(capped.to_string().contains("reached the limit"), "{capped}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn begin_turn_preserves_unaccepted_baseline_and_clear_resets_task() {
        let root =
            std::env::temp_dir().join(format!("vybrid-review-cycle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        lifecycle::git(&root, &["init", "-q"], None).await.unwrap();
        lifecycle::git(&root, &["config", "user.email", "t@example.com"], None)
            .await
            .unwrap();
        lifecycle::git(&root, &["config", "user.name", "Test"], None)
            .await
            .unwrap();
        std::fs::write(root.join("a.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn b() -> u32 { 1 }\n").unwrap();
        lifecycle::git(&root, &["add", "-A"], None).await.unwrap();
        lifecycle::git(&root, &["commit", "-q", "-m", "init"], None)
            .await
            .unwrap();

        let s0 = lifecycle::snapshot(&root).await.unwrap();
        let ctx = ReviewContext::new(root.join("evidence"), "m/1".into(), &Settings::default());
        ctx.begin_turn(&root, "Implement feature across a.rs and b.rs")
            .await;

        // Turn 1 edits both files.
        std::fs::write(root.join("a.rs"), "pub fn a() -> u32 { 2 }\n").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn b() -> u32 { 2 }\n").unwrap();

        // Turn 2 starts on dirty tree after rejection: baseline S0 and Turn 1 prompt must persist.
        ctx.begin_turn(&root, "Fix only b.rs").await;
        std::fs::write(root.join("b.rs"), "pub fn b() -> u32 { 3 }\n").unwrap();
        let s2 = lifecycle::snapshot(&root).await.unwrap();
        {
            let state = ctx.lock_state();
            let cycle = state.active_cycle.as_ref().expect("active cycle preserved");
            assert_eq!(cycle.baseline, s0);
            assert_eq!(cycle.initial_task, "Implement feature across a.rs and b.rs");
            assert_eq!(state.latest_task, "Fix only b.rs");
        }
        let saved_base = ctx
            .lock_state()
            .active_cycle
            .as_ref()
            .map(|c| c.baseline.clone());
        let BaselineResolution::Baseline(base) = resolve_baseline(&root, saved_base.as_ref(), &s2)
            .await
            .unwrap()
        else {
            panic!("expected S0 baseline");
        };
        assert_eq!(base, s0);
        let patch = lifecycle::diff(&base, &s2).await.unwrap();
        assert!(patch.contains("a.rs"), "{patch}");
        assert!(patch.contains("b.rs"), "{patch}");

        // Clearing directory/conversation state removes stale task and cycle completely.
        ctx.clear_directory_state();
        {
            let state = ctx.lock_state();
            assert!(state.active_cycle.is_none());
            assert!(state.latest_task.is_empty());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resolve_baseline_uses_head_when_turn_made_no_new_edits() {
        let root =
            std::env::temp_dir().join(format!("vybrid-review-base-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        lifecycle::git(&root, &["init", "-q"], None).await.unwrap();
        lifecycle::git(&root, &["config", "user.email", "t@example.com"], None)
            .await
            .unwrap();
        lifecycle::git(&root, &["config", "user.name", "Test"], None)
            .await
            .unwrap();
        std::fs::write(root.join("a.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        lifecycle::git(&root, &["add", "a.rs"], None).await.unwrap();
        lifecycle::git(&root, &["commit", "-q", "-m", "init"], None)
            .await
            .unwrap();

        let clean = lifecycle::snapshot(&root).await.unwrap();
        assert!(matches!(
            resolve_baseline(&root, Some(&clean), &clean).await.unwrap(),
            BaselineResolution::NoChanges
        ));

        std::fs::write(root.join("a.rs"), "pub fn f() -> u32 { 2 }\n").unwrap();
        let dirty = lifecycle::snapshot(&root).await.unwrap();
        let BaselineResolution::Baseline(base) =
            resolve_baseline(&root, Some(&dirty), &dirty).await.unwrap()
        else {
            panic!("expected HEAD baseline for already-dirty working tree");
        };
        assert_eq!(base, clean);
        let _ = std::fs::remove_dir_all(&root);
    }
}
