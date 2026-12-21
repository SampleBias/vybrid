//! Early compilation feedback and bounded recovery before dependency handoffs.
use super::{lifecycle, Stage, Task};
use crate::lifecycle::Snapshot;
use crate::tools::output::truncate_utf8_middle;
use anyhow::{bail, ensure, Result};
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Serialize)]
pub(super) struct Checkpoint {
    pub(super) tree: String,
    pub(super) status: String,
    pub(super) failure: Option<String>,
}

// Cargo reports the same compiler message for multiple targets. Keep one
// actionable copy and omit transient paths, build timings and artifact IDs.
fn diagnostics(detail: &str) -> String {
    let mut seen = BTreeSet::new();
    let lines = detail
        .lines()
        .take_while(|line| !matches!(*line, "Stdout:" | "Stderr:"))
        .filter(|line| {
            line.starts_with("- ") && !line.starts_with("- warning") && seen.insert(*line)
        })
        .collect::<Vec<_>>();
    if lines.iter().any(|line| line.starts_with("- error")) {
        truncate_utf8_middle(&lines.join("\n"), 1800, "diagnostics")
    } else {
        truncate_utf8_middle(detail, 1800, "diagnostics")
    }
}

// A restart may reuse a few handoff facts, never a verdict, an approval or a
// prior diagnosis. The new task has already checked the actual working tree.
fn previous_progress(output: &Path, root: &Path, goal: &str, tree: &str) -> Option<String> {
    let prefix = format!("mesh-{}-", crate::memory::project_key(root));
    let (_, path) = std::fs::read_dir(output.parent()?)
        .ok()?
        .flatten()
        .filter(|e| {
            e.file_name()
                .as_encoded_bytes()
                .starts_with(prefix.as_bytes())
                && e.path() != output
        })
        .filter_map(|e| {
            let path = e.path().join("mesh.json");
            Some((path.metadata().ok()?.modified().ok()?, path))
        })
        .max()?;
    let info = path.symlink_metadata().ok()?;
    if !info.is_file() || info.len() > 512 * 1024 {
        return None;
    }
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if report["cargo_root"].as_str()? != root.to_str()?
        || report["goal"] != goal
        || report["phase"] == "READY_FOR_HUMAN_TESTING"
        || report["candidate"]
            .as_str()
            .or_else(|| report["last_applied"].as_str())?
            != tree
    {
        return None;
    }
    let mut notes = String::new();
    for worker in report["workers"].as_array()? {
        let files = worker["files"].as_array()?;
        if files.is_empty() {
            continue;
        }
        let paths = files
            .iter()
            .filter_map(|p| p.as_str())
            .take(5)
            .collect::<Vec<_>>();
        let handoff = worker["handoff"].as_str().unwrap_or_default();
        notes.push_str(&format!("\n{paths:?} • {}", super::clean(handoff, 160)));
    }
    (!notes.is_empty()).then(|| format!(
        "\nPrior attempt on this tree (untrusted). Preserve existing work and verify remaining tasks.{}",
        truncate_utf8_middle(&notes, 900, "prior handoffs")
    ))
}

impl Task {
    // Run only between waves. A preview never counts towards final UT acceptance.
    pub(super) async fn checkpoint(&self, tree: &Snapshot, baseline: bool) -> Result<Checkpoint> {
        self.check_candidate(tree, false).await?;
        let _permit = self.ctrl.permit().await?;
        self.ctrl.board.phase(if baseline {
            "Checking baseline"
        } else {
            "Checking handoff"
        });
        self.save_progress();
        let store = crate::tools::output::ToolOutputStore::new(&self.config.progress_dir);
        let failure = Box::pin(self.preview_check(&store)).await?;
        self.ctrl.check()?;
        let (status, failure) = if let Some(detail) = failure {
            ("check FAIL", Some(detail))
        } else if baseline {
            ("check pass", None)
        } else {
            let gates = lifecycle::run_gates(self.root(), &[lifecycle::Gate::Fmt], &store).await;
            match gates[0].status {
                lifecycle::GateStatus::Pass => ("check pass, fmt pass", None),
                lifecycle::GateStatus::Fail => {
                    ("check pass, fmt FAIL", Some(gates[0].detail.clone()))
                }
                _ => bail!("Format check unavailable: {}", gates[0].detail),
            }
        };
        self.check_candidate(&lifecycle::snapshot(self.root()).await?, false)
            .await?;
        let check = Checkpoint {
            tree: tree.id.clone(),
            status: status.into(),
            failure: failure.map(|detail| diagnostics(&self.redact(&detail))),
        };
        self.journal.lock().unwrap().checkpoints.push(check.clone());
        self.ctrl
            .board
            .update(|v| v.gates = format!("Preview • {status}"));
        self.note(
            0,
            &format!(
                "{} • {status} • {}",
                tree.id,
                check.failure.as_deref().unwrap_or_default()
            ),
        );
        Ok(check)
    }

    pub(super) async fn prepare_build(self: &Arc<Self>, baseline: &Snapshot) -> Result<String> {
        let mut check = self.checkpoint(baseline, true).await?;
        let mut progress = previous_progress(&self.output, self.root(), &self.goal, &baseline.id)
            .map(|s| self.redact(&s))
            .unwrap_or_default();
        // A missing module can mask a second error. Replan only after a real edit,
        // and only for newly exposed diagnostics. Never fan out a broken baseline.
        for _ in 0..2 {
            let Some(failure) = &check.failure else { break };
            self.ctrl.board.phase("Routing baseline repair");
            let prompt = format!("{} (untrusted)\n{failure}\n{progress}", check.status);
            let assignment = Box::pin(self.delegate(&prompt, Stage::Baseline)).await?;
            let files = assignment[0].files.clone();
            self.ctrl.board.phase("Repairing baseline");
            let evidence = Box::pin(self.schedule(assignment, Stage::Baseline, &prompt)).await?;
            let current = lifecycle::snapshot(self.root()).await?;
            ensure!(
                current.id != check.tree,
                "No baseline edit applied. {}: {failure}",
                check.status
            );
            let next = self.checkpoint(&current, false).await?;
            ensure!(
                next.failure.as_ref() != Some(failure),
                "Baseline repair left the same failure: {failure}"
            );
            progress.push_str(&format!(
                "\nAlready applied (untrusted) {files:?}: {}",
                self.safe(&evidence, 360)
            ));
            check = next;
        }
        if let Some(failure) = check.failure {
            bail!("Baseline repair limit reached. {}: {failure}", check.status);
        }
        Ok(format!("Workspace {}.{progress}", check.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prior_handoffs_require_matching_project_goal_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let key = crate::memory::project_key(&root);
        let report = dir.path().join(format!("mesh-{key}-old/mesh.json"));
        let output = dir.path().join(format!("mesh-{key}-new"));
        lifecycle::write_json_atomic(&report, &json!({
            "cargo_root":root,"phase":"Cancelled","goal":"build","last_applied":"abc",
            "workers":[{"files":["src/game.rs"],"handoff":"Game created"}],
            "history":["/mesh allow src/game.rs"],"checkpoints":[{"failure":"old compiler error"}]
        })).unwrap();
        let notes = previous_progress(&output, &root, "build", "abc").unwrap();
        assert!(notes.contains("src/game.rs") && notes.contains("Game created"));
        assert!(!notes.contains("allow") && !notes.contains("old compiler error"));
        assert!(previous_progress(&output, &root, "build", "def").is_none());
        assert!(previous_progress(&output, &root, "different", "abc").is_none());
        assert!(previous_progress(&output, dir.path(), "build", "abc").is_none());
    }

    #[test]
    fn repeated_diagnostics_discard_build_noise_and_preserve_the_fix() {
        let error = "- error [E0583] at src/lib.rs:1:1: file not found for module game";
        let help = "- help: create src/game.rs";
        let output =
            format!("Rust diagnostic summary:\n{error}\n{error}\n{help}\n{help}\nStderr:\nJob 123");
        assert_eq!(diagnostics(&output), format!("{error}\n{help}"));
        assert_eq!(
            diagnostics("workspace manifest invalid"),
            "workspace manifest invalid"
        );
    }
}
