//! Fresh-context independent verifier subagent for tool calls, post-turn
//! pending-review recovery, and interactive `/review`.

use crate::lifecycle::{
    self, Assessment, Decision, Gate, GateResult, GateStatus, LifecycleReport, ReviewRecord,
    Settings, Snapshot, State, VerifierJob,
};
use crate::tools::output::ToolOutputStore;
use crate::ui;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const VERIFIER_MAX_ROUNDS: u32 = 16;
const GATE_PASSES: u32 = 2;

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
    /// This exact candidate tree was already reviewed in the current turn.
    AlreadyReviewed(String),
}

#[derive(Default)]
struct TurnReviewState {
    implementer_model: String,
    user_task: String,
    baseline: Option<Snapshot>,
    passed_gates: Option<(String, Vec<GateResult>)>,
    last_reviewed_tree: Option<String>,
    tool_calls: u32,
    verifier_tokens: u64,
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

    /// Snapshot the working tree before a turn starts so diffs isolate this turn's edits.
    pub async fn begin_turn(&self, root: &Path, user_task: &str) {
        let baseline = lifecycle::snapshot(root).await.ok();
        let mut state = self.lock_state();
        state.user_task = user_task.trim().to_owned();
        state.tool_calls = 0;
        if let Some(ref snap) = baseline {
            if state
                .passed_gates
                .as_ref()
                .is_some_and(|(id, _)| id != &snap.id)
            {
                state.passed_gates = None;
            }
            if state
                .last_reviewed_tree
                .as_deref()
                .is_some_and(|id| id != snap.id)
            {
                state.last_reviewed_tree = None;
            }
        }
        state.baseline = baseline;
    }

    pub fn set_implementer_model(&self, model: &str) {
        let mut state = self.lock_state();
        state.implementer_model = model.to_owned();
    }

    pub fn clear_directory_state(&self) {
        let mut state = self.lock_state();
        state.baseline = None;
        state.passed_gates = None;
        state.last_reviewed_tree = None;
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

        let (turn_baseline, user_task, implementer_model, cached_gates, last_reviewed) = {
            let state = self.lock_state();
            (
                state.baseline.clone(),
                state.user_task.clone(),
                state.implementer_model.clone(),
                state.passed_gates.clone(),
                state.last_reviewed_tree.clone(),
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
        ) && last_reviewed.as_deref() == Some(initial.id.as_str())
        {
            return SubagentReviewOutcome::AlreadyReviewed(initial.id);
        }

        let effective_baseline = if trigger == ReviewTrigger::Manual {
            None
        } else {
            turn_baseline.as_ref()
        };
        let baseline = match resolve_baseline(root, effective_baseline, &initial).await {
            BaselineResolution::Baseline(base) => base,
            BaselineResolution::NoChanges => return SubagentReviewOutcome::NoChanges,
        };

        let (candidate, gates, mut blockers) =
            evaluate_gates(root, store, &initial, cached_gates.as_ref()).await;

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
            let combined = build_requirements(&user_task, requirements, trigger);
            let record = self
                .spawn_verifier(
                    root,
                    &implementer_model,
                    &baseline,
                    tree,
                    &gates,
                    &combined,
                    &evidence_dir,
                )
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
            if blockers.is_empty() {
                state.last_reviewed_tree = Some(tree.id.clone());
            }
            review = Some(record);
        }

        let assessment = lifecycle::assess(
            &gates,
            review.as_ref().map(|record| &record.review),
            &blockers,
        );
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

    #[allow(clippy::too_many_arguments)]
    async fn spawn_verifier(
        &self,
        root: &Path,
        implementer_model: &str,
        baseline: &Snapshot,
        candidate: &Snapshot,
        gates: &[GateResult],
        requirements: &str,
        evidence_dir: &Path,
    ) -> ReviewRecord {
        let model = self.verifier_model.as_deref().unwrap_or(implementer_model);
        let not_started =
            |reason: String| ReviewRecord::not_started(reason, implementer_model, model);
        let diff = match lifecycle::diff(baseline, candidate).await {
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
        let context = lifecycle::review_context(baseline, candidate).await.ok();
        let prompt = lifecycle::verifier_prompt(
            root,
            requirements,
            &baseline.id,
            &candidate.id,
            gates,
            context.as_deref(),
            &diff,
        );
        let mut spinner = ui::SpinnerGuard::status("verifier");
        let job = VerifierJob {
            program: &program,
            root,
            prompt: &prompt,
            model,
            implementer_model,
            max_rounds: VERIFIER_MAX_ROUNDS,
            evidence_dir,
            label: "verifier-0",
            timeout: self.verifier_timeout,
        };
        let record = lifecycle::run_verifier(job).await;
        spinner.finish().await;
        record
    }
}

enum BaselineResolution {
    Baseline(Snapshot),
    NoChanges,
}

async fn resolve_baseline(
    root: &Path,
    turn_baseline: Option<&Snapshot>,
    current: &Snapshot,
) -> BaselineResolution {
    if let Some(base) = turn_baseline {
        if base != current {
            return BaselineResolution::Baseline(base.clone());
        }
    }
    match lifecycle::head_snapshot(root).await {
        Ok(head) if head != *current => BaselineResolution::Baseline(head),
        Ok(_) => BaselineResolution::NoChanges,
        Err(_) if !current.is_empty() => match lifecycle::empty_snapshot(root).await {
            Ok(empty) => BaselineResolution::Baseline(empty),
            Err(_) => BaselineResolution::NoChanges,
        },
        Err(_) => BaselineResolution::NoChanges,
    }
}

async fn evaluate_gates(
    root: &Path,
    store: &ToolOutputStore,
    initial: &Snapshot,
    cached_gates: Option<&(String, Vec<GateResult>)>,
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
        let mut spinner = ui::SpinnerGuard::status("gates");
        gates = lifecycle::run_gates(root, &Gate::ALL, store).await;
        spinner.finish().await;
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

fn build_requirements(user_task: &str, explicit: &str, trigger: ReviewTrigger<'_>) -> String {
    let user_task = user_task.trim();
    let explicit = explicit.trim();
    let mut parts = Vec::new();
    match trigger {
        ReviewTrigger::Tool { focus } => {
            if !user_task.is_empty() && !user_task.eq_ignore_ascii_case(explicit) {
                parts.push(format!("Original user request:\n{user_task}"));
                parts.push(format!("Review requirements:\n{explicit}"));
            } else {
                parts.push(explicit.to_owned());
            }
            if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
                parts.push(format!("Focus areas:\n{focus}"));
            }
        }
        ReviewTrigger::Manual => {
            if !explicit.is_empty() {
                parts.push(explicit.to_owned());
            } else if !user_task.is_empty() {
                parts.push(user_task.to_owned());
            } else {
                parts.push(
                    "Review the uncommitted changes for correctness, Rust safety, tests, maintainability, security, and reliability."
                        .to_owned(),
                );
            }
        }
        ReviewTrigger::AutoPending | ReviewTrigger::AutoAlways => {
            if !user_task.is_empty() {
                parts.push(user_task.to_owned());
            } else if !explicit.is_empty() {
                parts.push(explicit.to_owned());
            } else {
                parts.push(
                    "Review the uncommitted changes for correctness, Rust safety, tests, maintainability, security, and reliability."
                        .to_owned(),
                );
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
            "Independent review skipped: no uncommitted changes were found relative to the turn baseline or HEAD."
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
    fn build_requirements_preserves_user_request_and_focus() {
        let combined = build_requirements(
            "Keep Column<T> usable without Display",
            "Verify trait bounds only apply to render",
            ReviewTrigger::Tool {
                focus: Some("src/column.rs"),
            },
        );
        assert!(combined.contains("Original user request:\nKeep Column<T> usable without Display"));
        assert!(combined.contains("Review requirements:\nVerify trait bounds only apply to render"));
        assert!(combined.contains("Focus areas:\nsrc/column.rs"));

        let same = build_requirements(
            "Fix parser",
            "fix parser",
            ReviewTrigger::Tool { focus: None },
        );
        assert_eq!(same, "fix parser");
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
            resolve_baseline(&root, Some(&clean), &clean).await,
            BaselineResolution::NoChanges
        ));

        std::fs::write(root.join("a.rs"), "pub fn f() -> u32 { 2 }\n").unwrap();
        let dirty = lifecycle::snapshot(&root).await.unwrap();
        let BaselineResolution::Baseline(base) =
            resolve_baseline(&root, Some(&dirty), &dirty).await
        else {
            panic!("expected HEAD baseline for already-dirty working tree");
        };
        assert_eq!(base, clean);
        let _ = std::fs::remove_dir_all(&root);
    }
}
