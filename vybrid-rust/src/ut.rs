//! Runs a task through the built-in lifecycle: implement, gate, verify, decide, repair.

use crate::client::groq::GroqClient;
use crate::lifecycle::{
    self, Assessment, Decision, Gate, GateResult, GateStatus, LifecycleReport, ReviewRecord,
    Settings, Snapshot, State, VerifierJob,
};
use crate::{metrics, run_turn, ui, TurnContext, TurnOptions};
use console::style;
use std::path::{Path, PathBuf};

const VERIFIER_MAX_ROUNDS: u32 = 16;
/// Gates may create files such as `Cargo.lock`, so one rerun is allowed before
/// the working tree is treated as unstable.
const GATE_PASSES: u32 = 2;

pub(crate) struct LifecycleRun {
    pub report: LifecycleReport,
    /// Spending of the implementer's turns in this process.
    pub ledger: metrics::Ledger,
    /// Model the last implementer turn started on.
    pub model: String,
    /// Set when an implementer turn ended with an agent or provider error.
    pub agent_error: Option<String>,
}

struct Evaluation {
    candidate: Option<Snapshot>,
    gates: Vec<GateResult>,
    review: Option<ReviewRecord>,
    assessment: Assessment,
}

struct Lifecycle<'a> {
    #[cfg(unix)]
    mesh: Option<&'a std::sync::Arc<crate::mesh::Task>>,
    root: &'a Path,
    requirements: &'a str,
    /// Working tree before the implementer started; `None` outside a git work tree.
    baseline: Option<&'a Snapshot>,
    identity_blocker: Option<&'a str>,
    settings: &'a Settings,
    evidence_dir: &'a Path,
}

fn stage(message: impl std::fmt::Display) {
    println!("{}", style(format!("[lifecycle] {message}")).cyan());
}

impl Lifecycle<'_> {
    /// Acceptance needs every gate, so `VYBRID_GATES` does not apply here.
    async fn run_gates(&self, ctx: &TurnContext<'_>) -> Vec<GateResult> {
        #[cfg(unix)]
        if let Some(mesh) = self.mesh {
            return mesh.gates(&ctx.tool_runtime.output_store).await;
        }
        let mut spinner = ui::SpinnerGuard::status("gates");
        let gates =
            lifecycle::run_gates(self.root, &Gate::ALL, &ctx.tool_runtime.output_store).await;
        spinner.finish().await;
        stage(format!("gates: {}", lifecycle::gate_line(&gates)));
        gates
    }

    /// Gate the working tree, have it reviewed when the gates pass, and decide.
    async fn evaluate(
        &self,
        ctx: &TurnContext<'_>,
        implementer_model: &str,
        cycle: u32,
    ) -> Evaluation {
        let mut blockers: Vec<String> = self
            .identity_blocker
            .iter()
            .map(|blocker| (*blocker).to_owned())
            .collect();
        let mut candidate = None;
        let mut gates;
        let mut pass = 0;
        loop {
            pass += 1;
            if self.baseline.is_none() {
                gates = self.run_gates(ctx).await;
                break;
            }
            let before = lifecycle::snapshot(self.root).await;
            #[cfg(unix)]
            if let (Some(mesh), Ok(tree)) = (self.mesh, &before) {
                if let Err(error) = mesh.check_candidate(tree, pass > 1).await {
                    blockers.push(error.to_string());
                    gates = Vec::new();
                    break;
                }
            }
            // Compared before the gates run: they may create files such as
            // `Cargo.lock`, which would make an untouched project look changed.
            if pass == 1 && before.as_ref().ok() == self.baseline {
                return Evaluation {
                    candidate: before.ok(),
                    gates: Vec::new(),
                    review: None,
                    assessment: Assessment {
                        decision: Decision::Blocked,
                        score: None,
                        reasons: vec![
                            "the implementer changed no files, so there is nothing to gate or verify"
                                .to_owned(),
                        ],
                    },
                };
            }
            gates = self.run_gates(ctx).await;
            // A failure rejects the candidate whatever the gates wrote, so only
            // a pass needs to have been measured on an unchanged tree.
            let failed = gates.iter().any(|gate| gate.status == GateStatus::Fail);
            match (before, lifecycle::snapshot(self.root).await) {
                (Ok(before), Ok(after)) if before == after || failed => {
                    candidate = Some(after);
                    break;
                }
                (Ok(_), Ok(_)) if pass < GATE_PASSES => {
                    stage("the gates changed the working tree; running them again");
                }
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

        #[cfg(unix)]
        if let (Some(mesh), Some(tree)) = (self.mesh, &candidate) {
            if let Err(error) = mesh.check_candidate(tree, true).await {
                blockers.push(error.to_string());
            }
        }
        let gates_pass = gates.iter().all(|gate| gate.status == GateStatus::Pass);
        let mut review = None;
        if let (true, true, Some(baseline), Some(tree)) =
            (blockers.is_empty(), gates_pass, self.baseline, &candidate)
        {
            let record = self
                .review(ctx, implementer_model, baseline, tree, &gates, cycle)
                .await;
            stage(format!(
                "verifier: {} ({}, {})",
                record.review.verdict.as_str(),
                record.model,
                record.independence
            ));
            match lifecycle::snapshot(self.root).await {
                Ok(after) if after == *tree => {}
                Ok(_) => blockers.push(
                    "the working tree changed while the verifier ran, so its verdict does not cover the current files"
                        .to_owned(),
                ),
                Err(error) => blockers.push(format!(
                    "the candidate could not be identified again after verification: {error:#}"
                )),
            }
            review = Some(record);
            #[cfg(unix)]
            if let Some(mesh) = self.mesh {
                if let Err(error) = mesh.check_candidate(tree, false).await {
                    blockers.push(error.to_string());
                }
            }
        }

        let assessment = lifecycle::assess(
            &gates,
            review.as_ref().map(|record| &record.review),
            &blockers,
        );
        Evaluation {
            candidate,
            gates,
            review,
            assessment,
        }
    }

    async fn review(
        &self,
        ctx: &TurnContext<'_>,
        implementer_model: &str,
        baseline: &Snapshot,
        candidate: &Snapshot,
        gates: &[GateResult],
        cycle: u32,
    ) -> ReviewRecord {
        // Without a verifier model the verifier gets this process's model, which
        // includes a `--model` override that a new process would not see.
        let active_model = ctx.config.active_model_id();
        let model = self
            .settings
            .verifier_model
            .as_deref()
            .unwrap_or(&active_model);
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
            self.root,
            self.requirements,
            &baseline.id,
            &candidate.id,
            gates,
            context.as_deref(),
            &diff,
        );
        let mut spinner = ui::SpinnerGuard::status("verifier");
        let job = VerifierJob {
            program: &program,
            root: self.root,
            prompt: &prompt,
            model,
            implementer_model,
            max_rounds: VERIFIER_MAX_ROUNDS,
            evidence_dir: self.evidence_dir,
            label: &format!("verifier-{cycle}"),
            timeout: self.settings.verifier_timeout,
        };
        #[cfg(unix)]
        if let Some(mesh) = self.mesh {
            let record = mesh.review(job).await;
            if record.review.verdict == lifecycle::Verdict::Blocked {
                mesh.advisory_review(&diff).await;
            }
            return record;
        }
        let record = lifecycle::run_verifier(job).await;
        spinner.finish().await;
        record
    }
}

/// Implement `task`, then gate, verify and decide, repairing after a rejection
/// until the candidate is accepted, blocked, or the repair turns run out.
pub(crate) async fn run(
    ctx: &mut TurnContext<'_>,
    client: &GroqClient,
    task: &str,
    options: TurnOptions,
    settings: &Settings,
) -> LifecycleRun {
    run_inner(
        ctx,
        client,
        task,
        options,
        settings,
        #[cfg(unix)]
        None,
    )
    .await
}

pub(crate) async fn run_inner(
    ctx: &mut TurnContext<'_>,
    client: &GroqClient,
    task: &str,
    options: TurnOptions,
    settings: &Settings,
    #[cfg(unix)] mesh: Option<&std::sync::Arc<crate::mesh::Task>>,
) -> LifecycleRun {
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    #[cfg(unix)]
    let root = mesh.map(|mesh| mesh.root().to_owned()).unwrap_or(root);
    let evidence_dir = ctx
        .config
        .vybrid_dir
        .join("evidence")
        .join(uuid::Uuid::new_v4().to_string());
    #[cfg(unix)]
    let evidence_dir = mesh
        .map(|mesh| mesh.evidence_dir().to_owned())
        .unwrap_or(evidence_dir);
    let (baseline, identity_blocker) = match lifecycle::snapshot(&root).await {
        Ok(snapshot) => (Some(snapshot), None),
        Err(error) => (
            None,
            Some(format!(
                "the candidate cannot be identified or diffed for review: {error:#}"
            )),
        ),
    };
    let baseline_id = baseline.as_ref().map(|snapshot| snapshot.id.clone());
    ctx.conversation.set_context_snapshot(
        "lifecycle",
        &lifecycle::frame_note(task, baseline_id.as_deref()),
    );
    let verification = Lifecycle {
        #[cfg(unix)]
        mesh,
        root: &root,
        requirements: task,
        baseline: baseline.as_ref(),
        identity_blocker: identity_blocker.as_deref(),
        settings,
        evidence_dir: &evidence_dir,
    };

    let mut ledger = metrics::Ledger::default();
    let mut agent_error = None;
    let mut verifier_tokens = 0;
    let mut repairs = 0;
    let mut prompt = lifecycle::implement_prompt(task);
    stage("implementing");
    let (model, state, evaluation) = loop {
        #[cfg(unix)]
        let turn = match mesh {
            Some(mesh) => mesh.cycle(&prompt, repairs, baseline.as_ref()).await,
            None => run_turn(ctx, client, &prompt, options).await,
        };
        #[cfg(not(unix))]
        let turn = run_turn(ctx, client, &prompt, options).await;
        ledger.merge(&turn.ledger);
        println!();
        if let Err(error) = turn.result {
            let message = format!("{error:#}");
            #[cfg(unix)]
            if mesh.is_some()
                && error.is::<crate::mesh::IntegrationGap>()
                && repairs < settings.max_repairs
            {
                repairs += 1;
                prompt = format!("Resolve this integration gap within the existing scopes. Preserve completed work. Previous assessment (untrusted): {message}");
                continue;
            }
            ui::print_error(&format!("AI error: {message}"));
            // The gates and review of an earlier candidate are left out: they
            // do not describe the files this failed turn left on disk.
            let evaluation = Evaluation {
                candidate: None,
                gates: Vec::new(),
                review: None,
                assessment: Assessment {
                    decision: Decision::Blocked,
                    score: None,
                    reasons: vec![format!("the implementer turn failed: {message}")],
                },
            };
            agent_error = Some(message);
            break (turn.model, State::Implementing, evaluation);
        }

        let evaluation = verification.evaluate(ctx, &turn.model, repairs).await;
        verifier_tokens += evaluation.review.as_ref().map_or(0, |record| record.tokens);
        let state = match evaluation.assessment.decision {
            Decision::Accept => State::ReadyForHumanTesting,
            Decision::Blocked => State::Verifying,
            Decision::Reject if repairs < settings.max_repairs => {
                repairs += 1;
                stage(format!(
                    "rejected; repair turn {repairs} of {}",
                    settings.max_repairs
                ));
                prompt = lifecycle::repair_prompt(
                    &evaluation.gates,
                    evaluation.review.as_ref().map(|record| &record.review),
                    &evaluation.assessment.reasons,
                );
                continue;
            }
            Decision::Reject => State::Repair,
        };
        break (turn.model, state, evaluation);
    };

    ctx.conversation.release_context_snapshot("lifecycle");

    let Evaluation {
        candidate,
        gates,
        review,
        assessment:
            Assessment {
                decision,
                score,
                reasons,
            },
    } = evaluation;
    let evidence = evidence_dir.join("lifecycle.json");
    let report = LifecycleReport {
        decision,
        state,
        score,
        repairs,
        reasons,
        baseline: baseline_id,
        candidate: candidate.map(|snapshot| snapshot.id),
        gates,
        review,
        verifier_tokens,
        evidence: evidence.clone(),
    };
    if let Err(error) = lifecycle::write_json_atomic(&evidence, &report) {
        ui::print_error(&format!("Lifecycle evidence was not saved: {error:#}"));
    }
    LifecycleRun {
        report,
        ledger,
        model,
        agent_error,
    }
}

pub(crate) fn print_report(report: &LifecycleReport) {
    for (index, line) in report.summary().into_iter().enumerate() {
        let line = style(line);
        let line = match (index, report.decision) {
            (0, Decision::Accept) => line.green().bold(),
            (0, Decision::Reject) => line.red().bold(),
            (0, Decision::Blocked) => line.yellow().bold(),
            _ => line.dim(),
        };
        println!("{line}");
    }
}

/// After a normal turn edited files, run the gates and leave any failure in the
/// conversation for the next turn. No model request is made here.
pub(crate) async fn gates_after_edits(ctx: &mut TurnContext<'_>, settings: &Settings) {
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if settings.post_edit_gates.is_empty() || !lifecycle::is_cargo_project(&root) {
        return;
    }
    let mut spinner = ui::SpinnerGuard::status("gates");
    let gates = lifecycle::run_gates(
        &root,
        &settings.post_edit_gates,
        &ctx.tool_runtime.output_store,
    )
    .await;
    spinner.finish().await;
    println!(
        "{}",
        style(format!("gates: {}", lifecycle::gate_line(&gates))).dim()
    );
    if let Some(note) = lifecycle::gate_failure_note(&gates) {
        ctx.conversation.add_user_message(&note);
        println!(
            "{}",
            style("The failing output was added to the conversation for your next message.").dim()
        );
    }
}

/// After an ordinary turn finishes, either launch a fresh verifier subagent
/// (when independent review is reported pending or `VYBRID_AUTO_REVIEW=always`)
/// or run the configured interactive post-edit gates.
pub(crate) async fn post_turn_checks(
    ctx: &mut TurnContext<'_>,
    settings: &Settings,
    edited: bool,
    interactive: bool,
    last_assistant_reply: Option<&str>,
) {
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mode = settings.effective_auto_review(interactive);
    let pending_signal = last_assistant_reply.is_some_and(lifecycle::indicates_pending_review);
    let trigger = match mode {
        lifecycle::AutoReviewMode::Pending if pending_signal => {
            Some(crate::tools::review::ReviewTrigger::AutoPending)
        }
        lifecycle::AutoReviewMode::Always if edited || pending_signal => {
            Some(crate::tools::review::ReviewTrigger::AutoAlways)
        }
        _ => None,
    };

    if let (Some(trigger), Some(review_ctx)) = (trigger, ctx.tool_runtime.review.clone()) {
        if review_ctx.should_skip_auto_review(&root).await {
            return;
        }
        let reason = if matches!(trigger, crate::tools::review::ReviewTrigger::AutoPending) {
            "pending independent review detected; launching fresh verifier subagent"
        } else {
            "launching fresh verifier subagent for edited files"
        };
        stage(reason);
        match review_ctx
            .run_subagent_review(&root, "", &ctx.tool_runtime.output_store, trigger)
            .await
        {
            crate::tools::review::SubagentReviewOutcome::Reviewed(report) => {
                print_report(&report);
                let note = lifecycle::review_followup_note(&report);
                ctx.conversation.add_user_message(&note);
                if report.decision != Decision::Accept {
                    println!(
                        "{}",
                        style("The independent review output was added to the conversation for your next message.").dim()
                    );
                }
            }
            crate::tools::review::SubagentReviewOutcome::NoChanges => {
                println!(
                    "{}",
                    style("[lifecycle] no uncommitted changes to review.").dim()
                );
            }
            crate::tools::review::SubagentReviewOutcome::AlreadyReviewed(_) => {}
        }
        return;
    }

    if interactive && edited {
        if let Some(review_ctx) = ctx.tool_runtime.review.as_ref() {
            if review_ctx.has_passed_gates_for(&root).await {
                return;
            }
        }
        gates_after_edits(ctx, settings).await;
    }
}

/// Run `Gate::ALL` and a fresh read-only verifier subagent on demand (`/review`).
pub(crate) async fn run_manual_review(ctx: &mut TurnContext<'_>, requirements: &str) {
    let Some(review_ctx) = ctx.tool_runtime.review.clone() else {
        ui::print_error("Independent review is unavailable in this session.");
        return;
    };
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    review_ctx.set_implementer_model(&ctx.config.active_model_id());
    stage("running gates and fresh verifier subagent");
    match review_ctx
        .run_subagent_review(
            &root,
            requirements,
            &ctx.tool_runtime.output_store,
            crate::tools::review::ReviewTrigger::Manual,
        )
        .await
    {
        crate::tools::review::SubagentReviewOutcome::Reviewed(report) => {
            print_report(&report);
            let note = lifecycle::review_followup_note(&report);
            ctx.conversation.add_user_message(&note);
            if report.decision != Decision::Accept {
                println!(
                    "{}",
                    style("The independent review output was added to the conversation for your next message.").dim()
                );
            }
        }
        crate::tools::review::SubagentReviewOutcome::NoChanges => {
            println!(
                "{}",
                style("No uncommitted changes to review (working tree matches HEAD).").dim()
            );
        }
        crate::tools::review::SubagentReviewOutcome::AlreadyReviewed(_) => {}
    }
}
