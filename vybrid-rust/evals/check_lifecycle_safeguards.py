#!/usr/bin/env python3
"""Mutation check for the lifecycle safeguards.

Removes one safeguard at a time and runs the tests that should notice. A mutant
that survives means no test covers that safeguard.

The mutants are applied to a copy of the sources under `target/safeguard-check/`,
so the working tree is never modified and an interrupted run leaves nothing to
restore. The first run compiles the copy from scratch.

Usage, from `vybrid-rust/`:

    python3 evals/check_lifecycle_safeguards.py [--out results.json]

A mutant whose build fails is built once more, and the results record how many
attempts each mutant took.

Exit code 0 when every mutant is killed, 1 otherwise.
"""

import argparse
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TREE = ROOT / "target" / "safeguard-check" / "tree"

# Each mutant replaces exactly one occurrence of `old` in `file`, then runs the
# tests whose names contain `tests`.
MUTANTS = [
    # Verifier role.
    {
        "name": "verifier may call any tool",
        "file": "src/role.rs",
        "old": "if self == Self::Implementer {",
        "new": "if true {",
        "tests": "verifier_role",
    },
    {
        "name": "verifier is offered the implementer's tools",
        "file": "src/role.rs",
        "old": "Self::Verifier => &VERIFIER_TOOLS,",
        "new": "Self::Verifier => get_all_tools(),",
        "tests": "verifier_role",
    },
    {
        "name": "verifier cargo accepts unlisted arguments",
        "file": "src/role.rs",
        "old": "words && !arg.starts_with('-')",
        "new": "true",
        "tests": "verifier_cargo",
    },
    {
        "name": "verifier cargo accepts an option as a flag's value",
        "file": "src/role.rs",
        "old": ".is_some_and(|value| !value.is_empty() && !value.starts_with('-'))",
        "new": ".is_some()",
        "tests": "verifier_cargo",
    },
    {
        "name": "verifier cargo does not check package and manifest_path",
        "file": "src/role.rs",
        "old": "            && named_allowed\n",
        "new": "",
        "tests": "verifier_cargo",
    },
    {
        "name": "verifier cargo accepts anything after `--`",
        "file": "src/role.rs",
        "old": '("test", Some(rest)) => args_allowed(rest, TEST_FLAGS, TEST_VALUED_FLAGS, true),',
        "new": '("test" | "fmt" | "clippy", Some(_)) => true,',
        "tests": "verifier_cargo",
    },
    # Decision rules.
    {
        "name": "a failing gate does not reject",
        "file": "src/lifecycle.rs",
        "old": ".filter(|gate| gate.status == GateStatus::Fail)\n        .map(|gate| format!(\"gate `{}` failed\", gate.gate.name()))",
        "new": ".filter(|_| false)\n        .map(|gate| format!(\"gate `{}` failed\", gate.gate.name()))",
        "tests": "failures_reject",
    },
    {
        "name": "a verifier FAIL does not reject",
        "file": "src/lifecycle.rs",
        "old": "if review.verdict == Verdict::Fail {",
        "new": "if false {",
        "tests": "failures_reject",
    },
    {
        "name": "a critical finding does not reject",
        "file": "src/lifecycle.rs",
        "old": "matches!(finding.severity, Severity::Critical | Severity::High)",
        "new": "matches!(finding.severity, Severity::High)",
        "tests": "failures_reject",
    },
    {
        "name": "a high finding does not reject",
        "file": "src/lifecycle.rs",
        "old": "matches!(finding.severity, Severity::Critical | Severity::High)",
        "new": "matches!(finding.severity, Severity::Critical)",
        "tests": "high_finding",
    },
    {
        "name": "a gate that did not run does not block",
        "file": "src/lifecycle.rs",
        "old": ".filter(|gate| gate.status != GateStatus::Pass)",
        "new": ".filter(|_| false)",
        "tests": "missing_evidence",
    },
    {
        "name": "an absent gate does not block",
        "file": "src/lifecycle.rs",
        "old": ".filter(|gate| !gates.iter().any(|result| result.gate == *gate))",
        "new": ".filter(|_| false)",
        "tests": "missing_evidence",
    },
    {
        "name": "a missing review does not block",
        "file": "src/lifecycle.rs",
        "old": "None if missing.is_empty() => {",
        "new": "None if false => {",
        "tests": "missing_evidence",
    },
    {
        "name": "a reply without a verdict counts as PASS",
        "file": "src/lifecycle.rs",
        "old": "None => Review::blocked(\"the verifier's reply contained no VERDICT line\"),",
        "new": "None => Review {\n            verdict: Verdict::Pass,\n            findings,\n            summary,\n        },",
        "tests": "review_block",
    },
    {
        "name": "the verifier's reply is shortened before it is parsed",
        "file": "src/lifecycle.rs",
        "old": "output.reply.map_or_else(failed, |text| parse_review(&text)),",
        "new": 'output.reply.map_or_else(failed, |text| {\n                parse_review(&truncate_utf8_middle(&text, 6_000, "Verifier reply"))\n            }),',
        "tests": "long_verifier_reply",
    },
    # Gates.
    {
        "name": "a missing cargo component counts as a failure",
        "file": "src/lifecycle.rs",
        "old": "let status = if component_missing {",
        "new": "let status = if false {",
        "tests": "gate_output",
    },
    {
        "name": "any gate's output can claim a missing component",
        "file": "src/lifecycle.rs",
        "old": "let component_missing = matches!(gate, Gate::Fmt | Gate::Clippy)",
        "new": "let component_missing = true",
        "tests": "gate_output",
    },
    {
        "name": "clippy and tests run although the project does not compile",
        "file": "src/lifecycle.rs",
        "old": "} else if !compiles && matches!(gate, Gate::Clippy | Gate::Test) {",
        "new": "} else if false {",
        "tests": "lifecycle_runs_every_gate",
    },
    {
        "name": "the lifecycle runs only the VYBRID_GATES gates",
        "file": "src/ut.rs",
        "old": "lifecycle::run_gates(self.root, &Gate::ALL, &ctx.tool_runtime.output_store).await;",
        "new": "lifecycle::run_gates(\n                self.root,\n                &self.settings.post_edit_gates,\n                &ctx.tool_runtime.output_store,\n            )\n            .await;",
        "tests": "lifecycle_runs_every_gate",
    },
    {
        "name": "the gates are not run again after they changed the tree",
        "file": "src/ut.rs",
        "old": "const GATE_PASSES: u32 = 2;",
        "new": "const GATE_PASSES: u32 = 1;",
        "tests": "lifecycle_rejects",
    },
    {
        "name": "a dry-run edit starts the gates",
        "file": "src/tools/executor.rs",
        "old": '"edit_file" => !serde_json::from_str::<Value>(arguments)\n            .is_ok_and(|args| args["dry_run"].as_bool() == Some(true)),',
        "new": '"edit_file" => true,',
        "tests": "interactive_session",
    },
    # Lifecycle orchestration.
    {
        "name": "the verifier runs although a gate failed",
        "file": "src/ut.rs",
        "old": "let gates_pass = gates.iter().all(|gate| gate.status == GateStatus::Pass);",
        "new": "let gates_pass = true;",
        "tests": "lifecycle_repairs",
    },
    {
        "name": "an unchanged tree is gated and sent for review",
        "file": "src/ut.rs",
        "old": "if pass == 1 && before.as_ref().ok() == self.baseline {",
        "new": "if false {",
        "tests": "lifecycle_blocks",
    },
    {
        "name": "a tree change during review is ignored",
        "file": "src/ut.rs",
        "old": "Ok(after) if after == *tree => {}",
        "new": "Ok(_) if true => {}",
        "tests": "lifecycle_blocks",
    },
    {
        "name": "a tree change during tool review is ignored",
        "file": "src/tools/review.rs",
        "old": "Ok(after) if after == *tree => {}",
        "new": "Ok(_) if true => {}",
        "tests": "blocks_on_tree_mutation",
    },
    {
        "name": "the verifier has no time limit of its own",
        "file": "src/lifecycle.rs",
        "old": "finish_within(child, job.timeout)",
        "new": "finish_within(child, Duration::from_secs(3600))",
        "tests": "time_limit",
    },
    {
        "name": "a process is not held to its time limit",
        "file": "src/lifecycle.rs",
        "old": "tokio::time::timeout(limit, async {",
        "new": "tokio::time::timeout(Duration::from_secs(3600), async {",
        "tests": "time_limit",
    },
    # The same removal twice, once for each test that has to notice it.
    {
        "name": "a verifier past its time limit is killed without what it started",
        "file": "src/lifecycle.rs",
        "old": "            if let Some(process) = child.id() {\n"
        "                process_tree::kill(process).await;\n"
        "            }\n",
        "new": "",
        "tests": "leaves_no_process_behind",
    },
    {
        "name": "a git command past its time limit is killed without what it started",
        "file": "src/lifecycle.rs",
        "old": "            if let Some(process) = child.id() {\n"
        "                process_tree::kill(process).await;\n"
        "            }\n",
        "new": "",
        "tests": "a_git_command_past_its_time_limit",
    },
    {
        "name": "a kill ends the process and none of its descendants",
        "file": "src/process_tree.rs",
        "old": "        level = children(&table, &level);\n",
        "new": "        level = Vec::new();\n",
        "tests": "children_of_children",
    },
    {
        "name": "a kill stops at the direct children",
        "file": "src/process_tree.rs",
        "old": "        level = children(&table, &level);\n",
        "new": "        level = if tree.len() > 1 { Vec::new() } else { children(&table, &level) };\n",
        "tests": "children_of_children",
    },
    {
        "name": "the verifier is started without the implementer's model",
        "file": "src/lifecycle.rs",
        "old": '        .arg(&report)\n        .args(["--model", job.model]);',
        "new": "        .arg(&report);",
        "tests": "model_option",
    },
    {
        "name": "every review is labelled same-model",
        "file": "src/lifecycle.rs",
        "old": "if implementer_model == verifier_model {",
        "new": "if true {",
        "tests": "lifecycle_rejects",
    },
    {
        "name": "verifier tokens are not counted",
        "file": "src/lifecycle.rs",
        "old": "            output.model,\n            output.tokens,",
        "new": "            output.model,\n            0,",
        "tests": "lifecycle_blocks_on_a_verifier_error",
    },
    # Candidate snapshot.
    {
        "name": "the scratch index loses the index timestamp",
        "file": "src/lifecycle.rs",
        "old": "        .set_modified(modified)\n",
        "new": "        .sync_data()\n",
        "tests": "snapshot_sees",
    },
    {
        "name": "the snapshot includes Vybrid's own state",
        "file": "src/lifecycle.rs",
        "old": "                \":(top,exclude,glob)**/.vybrid/**\",\n",
        "new": "",
        "tests": "snapshot_tracks",
    },
    {
        "name": "the snapshot drops every directory named target",
        "file": "src/lifecycle.rs",
        "old": "\":(top,exclude,glob)[t]arget/**\",",
        "new": "\":(top,exclude,glob)**/target/**\",",
        "tests": "snapshot_tracks",
    },
    {
        "name": "nested repositories are not snapshotted",
        "file": "src/lifecycle.rs",
        "old": '.filter(|entry| entry.starts_with("160000 "))',
        "new": ".filter(|_| false)",
        "tests": "snapshot_and_diff",
    },
    {
        "name": "a nested repository without a git directory is skipped",
        "file": "src/lifecycle.rs",
        "old": "        if has_files {",
        "new": "        if false {",
        "tests": "snapshot_and_diff",
    },
    {
        "name": "the review diff leaves out nested repositories",
        "file": "src/lifecycle.rs",
        "old": "if before != Some(inner) {",
        "new": "if false {",
        "tests": "snapshot_and_diff",
    },
    # Headless run.
    {
        "name": "tool commands inherit the run's standard input",
        "file": "src/headless.rs",
        "old": "    crate::tools::detach_child_stdin();\n",
        "new": "",
        "tests": "standard_input",
    },
    {
        "name": "the report path is not checked before the run",
        "file": "src/headless.rs",
        "old": "if let Some(path) = &args.report {\n        check_report_path(path)",
        "new": "if let Some(path) = args.report.as_ref().filter(|_| false) {\n        check_report_path(path)",
        "tests": "usage_and_configuration",
    },
    {
        "name": "an option is accepted as another option's value",
        "file": "src/cli.rs",
        "old": '.filter(|value| !value.starts_with("--"))',
        "new": ".filter(|_| true)",
        "tests": "run_rejects",
    },
    # Terminal output.
    {
        "name": "printing to a closed stream panics",
        "file": "src/stdio.rs",
        "old": "    let written = stream.write_fmt(text);\n",
        "new": "    let written = stream.write_fmt(text);\n"
        '    written.as_ref().expect("failed printing");\n',
        "tests": "closed_standard_streams",
    },
    {
        "name": "a failed flush of standard output panics",
        "file": "src/stdio.rs",
        "old": "    let _ = std::io::stdout().flush();\n",
        "new": '    std::io::stdout().flush().expect("failed flushing");\n',
        "tests": "closed_standard_streams",
    },
    {
        "name": "a module is declared before the output macros",
        "file": "src/main.rs",
        "old": "#[macro_use]\nmod stdio;\n\nmod cli;\n",
        "new": "mod cli;\n\n#[macro_use]\nmod stdio;\n",
        "tests": "first_module",
    },
]


def copy_sources() -> None:
    """Refresh the copy, keeping its build directory.

    Files get new modification times so that Cargo rebuilds the crate: build
    output left by an earlier run may hold that run's last mutant.
    """
    TREE.mkdir(parents=True, exist_ok=True)
    for stale in TREE.iterdir():
        if stale.name == "target":
            continue
        if stale.is_dir():
            shutil.rmtree(stale)
        else:
            stale.unlink()
    for entry in ROOT.iterdir():
        # `.env` may hold credentials and no test reads it.
        if entry.name in {"target", ".git", ".env"}:
            continue
        if entry.is_dir():
            shutil.copytree(
                entry,
                TREE / entry.name,
                copy_function=shutil.copy,
                ignore=shutil.ignore_patterns("__pycache__", "results"),
            )
        else:
            shutil.copy(entry, TREE / entry.name)


def run_tests(name_filter: str | None) -> tuple[str, list[str]]:
    """Return `killed`, `survived` or `build-error`, and the tests that failed."""
    command = ["cargo", "test", "--locked"]
    if name_filter:
        command += ["--", name_filter]
    result = subprocess.run(command, cwd=TREE, capture_output=True, text=True)
    output = result.stdout + result.stderr
    failed = re.findall(r"^test (\S+) \.\.\. FAILED", output, flags=re.MULTILINE)
    if result.returncode == 0:
        return "survived", failed
    if failed:
        return "killed", failed
    print(output[-3000:], file=sys.stderr)
    return "build-error", failed


def run_tests_retrying(name_filter: str | None) -> tuple[str, list[str], int]:
    """Like `run_tests`, with one more build after a build error. Also returns the attempts.

    On a network file system Cargo's build sometimes fails while removing an
    object file. Sources that really do not compile fail the second attempt too.
    """
    outcome, failed = run_tests(name_filter)
    if outcome != "build-error":
        return outcome, failed, 1
    return *run_tests(name_filter), 2


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", type=Path, help="write the results as JSON")
    parser.add_argument(
        "--only",
        nargs="+",
        metavar="TEXT",
        help="run only the mutants whose name contains one of these texts",
    )
    args = parser.parse_args()
    mutants = [
        mutant
        for mutant in MUTANTS
        if not args.only or any(text in mutant["name"] for text in args.only)
    ]
    if not mutants:
        print("--only matched no mutant", file=sys.stderr)
        return 1

    copy_sources()
    baseline, failed, _ = run_tests_retrying(None)
    if baseline != "survived":
        print(f"The unmutated test suite must pass first; failed: {failed}", file=sys.stderr)
        return 1
    print("unmutated sources: pass", flush=True)

    results = []
    for mutant in mutants:
        # Read from the copy, so an edit to the working tree during the run changes nothing.
        path = TREE / mutant["file"]
        source = path.read_text()
        failed = []
        attempts = 0
        if source.count(mutant["old"]) != 1:
            outcome = "site-not-found"
        else:
            path.write_text(source.replace(mutant["old"], mutant["new"]))
            try:
                outcome, failed, attempts = run_tests_retrying(mutant["tests"])
            finally:
                # Written, not copied: the new modification time makes Cargo rebuild.
                path.write_text(source)
        note = ", second build attempt" if attempts == 2 else ""
        print(f"{outcome:>14}  {mutant['name']}  ({len(failed)} failing{note})", flush=True)
        results.append(
            {
                "mutant": mutant["name"],
                "file": mutant["file"],
                "tests": mutant["tests"],
                "outcome": outcome,
                "failing_tests": len(failed),
                "attempts": attempts,
            }
        )

    killed = sum(result["outcome"] == "killed" for result in results)
    print(f"{killed} of {len(results)} mutants killed")
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(results, indent=2) + "\n")
    return 0 if killed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
