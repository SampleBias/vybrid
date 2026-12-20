"""End-to-end tests of `run_bench.py` against the offline stand-in `fake_vybrid.py`.

    python -m unittest discover -s vybrid-rust/evals/tests -v

They need cargo and git but no network and no API key. Expected scoreboard
numbers are worked out by hand from the fixed usage in `fake_vybrid.py`:

    a run that applies the solution reports 1200 prompt + 250 completion = 1450 tokens
    any other reporting run reports          600 prompt +  50 completion =  650 tokens
    `--ut` adds 500 verifier tokens to `tokens_all_agents`
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

EVALS = Path(__file__).resolve().parents[1]
RUN_BENCH = EVALS / "run_bench.py"
FAKE_VYBRID = EVALS / "tests" / "fake_vybrid.py"
FIXTURES = EVALS / "fixtures"

sys.path.insert(0, str(EVALS))
import run_bench  # noqa: E402

SOLVE_TOKENS = 1450
IDLE_TOKENS = 650
VERIFIER_TOKENS = 500

# The rustc error codes each broken crate must produce, and no others.
BROKEN_DIAGNOSTICS = {
    "01-moved-value": {"E0382"},
    "02-overlapping-borrows": {"E0502"},
    "03-lifetime-relation": {"E0106"},
    "04-trait-bound": {"E0599"},
    "05-enum-exhaustiveness": {"E0004"},
    "06-async-send": set(),  # its diagnostic has no error code, see SEND_ERROR
    "07-error-conversion": {"E0277"},
}
SEND_ERROR = "error: future cannot be sent between threads safely"


class RunBenchCase(unittest.TestCase):
    def setUp(self) -> None:
        self.scratch = Path(tempfile.mkdtemp(prefix="vybrid-bench-test-"))
        self.addCleanup(shutil.rmtree, self.scratch, ignore_errors=True)

    def run_bench(self, *options: str, plan: dict | None = None) -> subprocess.CompletedProcess:
        env = {key: value for key, value in os.environ.items() if not key.startswith("FAKE_VYBRID_")}
        if plan is not None:
            env["FAKE_VYBRID_PLAN"] = json.dumps(plan)
        return subprocess.run(
            [sys.executable, str(RUN_BENCH), *options], env=env, capture_output=True, text=True
        )

    def bench(self, plan: dict, *options: str) -> tuple[subprocess.CompletedProcess, dict]:
        """Benchmarks the fixtures named in `plan` against the stand-in and loads the results file."""
        out = self.scratch / "results.json"
        done = self.run_bench(
            "--vybrid", str(FAKE_VYBRID), "--out", str(out), "--only", *plan, *options, plan=plan
        )
        self.assertTrue(out.is_file(), f"no results file was written:\n{done.stdout}\n{done.stderr}")
        return done, json.loads(out.read_text(encoding="utf-8"))


class BenchmarkModeTest(RunBenchCase):
    def test_plain_runs_cover_missing_reports_and_configuration_errors(self) -> None:
        plan = {
            "01-moved-value": "solve",  # passes, 1450 tokens
            "02-overlapping-borrows": "noop",  # fails, 650 tokens
            "03-lifetime-relation": "no-report",  # passes, no token data
            "04-trait-bound": "usage-error",  # exit 2: not graded, no token data
            "05-enum-exhaustiveness": "invalid-report",  # passes, no token data
            "06-async-send": "agent-error",  # exit 1 but still graded: fails, 650 tokens
        }

        done, payload = self.bench(plan)
        runs = {run["fixture"]: run for run in payload["runs"]}
        summary = payload["summary"]

        self.assertEqual(done.returncode, 1, "a configuration error must fail the benchmark run")
        self.assertTrue(payload["complete"])
        self.assertEqual(list(runs), list(plan))
        self.assertEqual({name: run["passed"] for name, run in runs.items()}, {
            "01-moved-value": True,
            "02-overlapping-borrows": False,
            "03-lifetime-relation": True,
            "04-trait-bound": False,
            "05-enum-exhaustiveness": True,
            "06-async-send": False,
        })  # fmt: skip
        self.assertEqual([run["exit_code"] for run in runs.values()], [0, 0, 0, 2, 0, 1])
        self.assertEqual(
            [run["report"] for run in runs.values()], ["ok", "ok", "missing", "missing", "invalid", "ok"]
        )
        self.assertEqual(
            [run["tokens_all_agents"] for run in runs.values()],
            [SOLVE_TOKENS, IDLE_TOKENS, None, None, None, IDLE_TOKENS],
        )

        solved = runs["01-moved-value"]
        self.assertEqual(
            {key: solved[key] for key in ("prompt_tokens", "cached_tokens", "completion_tokens", "total_tokens")},
            {"prompt_tokens": 1200, "cached_tokens": 300, "completion_tokens": 250, "total_tokens": 1450},
        )
        self.assertEqual((solved["requests"], solved["tool_calls"]), (4, 5))
        self.assertIsInstance(solved["elapsed_ms"], int)
        self.assertIsNone(solved["lifecycle_decision"])
        self.assertEqual(solved["repetition"], 1)
        self.assertFalse(solved["timed_out"])
        self.assertGreater(solved["wall_seconds"], 0)

        config_error = runs["04-trait-bound"]
        self.assertTrue(config_error["config_error"])
        self.assertFalse(config_error["graded"])
        self.assertEqual(config_error["grade"], [])
        self.assertTrue(runs["06-async-send"]["graded"])
        self.assertIsNone(runs["03-lifetime-relation"]["total_tokens"])

        # By hand: 3 of 6 pass; tokens 1450 + 650 + 650 = 2750; 2750 / 3 passes = 916.67.
        self.assertEqual(summary["runs"], 6)
        self.assertEqual(summary["passed"], 3)
        self.assertEqual(summary["pass_rate"], 0.5)
        self.assertEqual(summary["total_tokens"], 2750)
        self.assertAlmostEqual(summary["tokens_per_verified_pass"], 2750 / 3)
        self.assertEqual(summary["config_errors"], 1)
        self.assertEqual(summary["timeouts"], 0)
        self.assertEqual(summary["runs_without_token_data"], 3)
        walls = sorted(run["wall_seconds"] for run in runs.values())
        self.assertAlmostEqual(summary["median_wall_seconds"], (walls[2] + walls[3]) / 2)
        self.assertEqual(summary["by_fixture"]["01-moved-value"], {"runs": 1, "passed": 1, "tokens": 1450})
        self.assertNotIn("decision_vs_hidden_tests", summary)
        self.assertIn("pass rate                 50.0% (3/6 runs)", done.stdout)
        self.assertIn("total tokens              2750", done.stdout)
        self.assertIn("tokens per verified pass  916.7", done.stdout)

    def test_ut_runs_tabulate_decisions_against_hidden_tests(self) -> None:
        plan = {
            "01-moved-value": "solve",  # ACCEPT and passes
            "02-overlapping-borrows": "noop",  # REJECT and fails
            "05-enum-exhaustiveness": "noop-accept",  # ACCEPT but fails
            "07-error-conversion": "solve-blocked",  # BLOCKED but passes
        }

        done, payload = self.bench(plan, "--ut", "--repeat", "2", "--model", "test-model", "--max-rounds", "7")
        runs = payload["runs"]
        summary = payload["summary"]

        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual([run["fixture"] for run in runs], [*plan, *plan])
        self.assertEqual([run["repetition"] for run in runs], [1, 1, 1, 1, 2, 2, 2, 2])
        self.assertEqual([run["exit_code"] for run in runs], [0, 1, 0, 3] * 2)
        self.assertEqual(
            [run["lifecycle_decision"] for run in runs], ["ACCEPT", "REJECT", "ACCEPT", "BLOCKED"] * 2
        )
        self.assertEqual([run["passed"] for run in runs], [True, False, False, True] * 2)
        solved_tokens = SOLVE_TOKENS + VERIFIER_TOKENS  # 1950
        idle_tokens = IDLE_TOKENS + VERIFIER_TOKENS  # 1150
        self.assertEqual(
            [run["tokens_all_agents"] for run in runs],
            [solved_tokens, idle_tokens, idle_tokens, solved_tokens] * 2,
        )
        self.assertEqual([run["total_tokens"] for run in runs], [1450, 650, 650, 1450] * 2)

        # By hand: 4 of 8 pass; tokens 2 * (1950 + 1150 + 1150 + 1950) = 12400; 12400 / 4 = 3100.
        self.assertEqual(summary["runs"], 8)
        self.assertEqual(summary["passed"], 4)
        self.assertEqual(summary["pass_rate"], 0.5)
        self.assertEqual(summary["total_tokens"], 12400)
        self.assertEqual(summary["tokens_per_verified_pass"], 3100.0)
        self.assertEqual(summary["runs_without_token_data"], 0)
        self.assertEqual(summary["decision_vs_hidden_tests"], {
            "ACCEPT": {"passed": 2, "failed": 2, "not_graded": 0},
            "REJECT": {"passed": 0, "failed": 2, "not_graded": 0},
            "BLOCKED": {"passed": 2, "failed": 0, "not_graded": 0},
            "NONE": {"passed": 0, "failed": 0, "not_graded": 0},
        })  # fmt: skip
        self.assertIn("lifecycle decision", done.stdout)
        self.assertIn("tokens per verified pass  3100.0", done.stdout)

    def test_no_pass_leaves_tokens_per_verified_pass_undefined(self) -> None:
        done, payload = self.bench({"03-lifetime-relation": "noop"}, "--keep")
        run = payload["runs"][0]
        kept = Path(run["workdir"])
        self.addCleanup(shutil.rmtree, kept, ignore_errors=True)

        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(payload["summary"]["pass_rate"], 0.0)
        self.assertEqual(payload["summary"]["total_tokens"], IDLE_TOKENS)
        self.assertIsNone(payload["summary"]["tokens_per_verified_pass"])
        self.assertIn("tokens per verified pass  n/a", done.stdout)
        self.assertEqual(run["grade"][0]["argv"], ["cargo", "test", "--offline"])
        self.assertNotEqual(run["grade"][0]["exit_code"], 0)

        # --keep leaves the git work tree, the report outside it, the logs and the applied hidden tests.
        commits = subprocess.run(
            ["git", "log", "--format=%s"], cwd=kept / "work", capture_output=True, text=True
        )
        self.assertEqual(commits.stdout.splitlines(), ["fixture baseline"])
        self.assertTrue((kept / "report.json").is_file())
        self.assertTrue((kept / "agent.log").is_file())
        self.assertTrue((kept / "work" / "tests" / "hidden_grade.rs").is_file())

    def test_a_hanging_agent_is_killed_and_still_graded(self) -> None:
        done, payload = self.bench({"01-moved-value": "hang"}, "--timeout", "2")
        run = payload["runs"][0]

        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(run["timed_out"])
        self.assertIsNone(run["exit_code"])
        self.assertTrue(run["graded"])
        self.assertFalse(run["passed"])
        self.assertEqual(run["report"], "missing")
        self.assertIsNone(run["tokens_all_agents"])
        self.assertGreaterEqual(run["wall_seconds"], 2)
        self.assertLess(run["wall_seconds"], 30)
        self.assertEqual(payload["summary"]["timeouts"], 1)

    def test_usage_errors_exit_with_2(self) -> None:
        out = self.scratch / "results.json"

        unknown_fixture = self.run_bench("--vybrid", str(FAKE_VYBRID), "--out", str(out), "--only", "nope")
        missing_binary = self.run_bench("--vybrid", str(self.scratch / "vybrid"), "--out", str(out))

        self.assertEqual(unknown_fixture.returncode, 2)
        self.assertIn("unknown fixture id: nope", unknown_fixture.stderr)
        self.assertEqual(missing_binary.returncode, 2)
        self.assertIn("vybrid binary not found", missing_binary.stderr)
        self.assertFalse(out.exists())


class SelfCheckTest(RunBenchCase):
    def clone_fixture(self, source_id: str, new_id: str) -> Path:
        target = self.scratch / "fixtures" / new_id
        shutil.copytree(FIXTURES / source_id, target)
        manifest = target / "fixture.json"
        data = json.loads(manifest.read_text(encoding="utf-8"))
        data["id"] = new_id
        manifest.write_text(json.dumps(data), encoding="utf-8")
        return target

    def test_self_check_rejects_fixtures_that_are_not_broken_then_solvable(self) -> None:
        self.clone_fixture("01-moved-value", "a-good")
        unsolved = self.clone_fixture("02-overlapping-borrows", "b-solution-fixes-nothing")
        shutil.rmtree(unsolved / "solution")
        shutil.copytree(unsolved / "crate" / "src", unsolved / "solution" / "src")
        not_broken = self.clone_fixture("03-lifetime-relation", "c-not-broken")
        shutil.copytree(not_broken / "solution", not_broken / "crate", dirs_exist_ok=True)
        no_task = self.clone_fixture("04-trait-bound", "d-no-task")
        (no_task / "task.md").unlink()

        done = self.run_bench("--self-check", "--fixtures", str(self.scratch / "fixtures"))
        lines = done.stdout.splitlines()

        self.assertEqual(done.returncode, 1)
        self.assertEqual(len(lines), 5, done.stdout)
        self.assertTrue(lines[0].startswith("ok   a-good"), lines[0])
        self.assertTrue(lines[1].startswith("FAIL b-solution-fixes-nothing"), lines[1])
        self.assertIn("the reference solution does not pass every grade command", lines[1])
        self.assertTrue(lines[2].startswith("FAIL c-not-broken"), lines[2])
        self.assertIn("the broken state passes every grade command", lines[2])
        self.assertTrue(lines[3].startswith("FAIL d-no-task"), lines[3])
        self.assertIn("task.md is missing or empty", lines[3])
        self.assertEqual(lines[4], "1/4 fixtures are broken-then-solvable")


class FixtureContentTest(RunBenchCase):
    """The self-check accepts any failure of the broken state. These tests pin the reason."""

    def cargo(self, fixture_id: str, *arguments: str) -> subprocess.CompletedProcess:
        workdir = self.scratch / fixture_id
        if not workdir.exists():
            shutil.copytree(FIXTURES / fixture_id / "crate", workdir)
        env = {
            **run_bench.tool_env(),
            "CARGO_TARGET_DIR": str(self.scratch / "target"),
            # Match diagnostic prefixes even when CI forces ANSI colors.
            "CARGO_TERM_COLOR": "never",
        }
        return subprocess.run(["cargo", *arguments], cwd=workdir, env=env, capture_output=True, text=True)

    @staticmethod
    def error_lines(output: str) -> list[str]:
        return [
            line
            for line in output.splitlines()
            if line.startswith("error") and "could not compile" not in line
        ]

    def test_fixture_files_are_clean_text(self) -> None:
        for path in sorted(path for path in FIXTURES.rglob("*") if path.is_file()):
            with self.subTest(path=str(path.relative_to(FIXTURES))):
                data = path.read_bytes()
                self.assertNotIn(b"\0", data)
                self.assertTrue(data.endswith(b"\n"), "file must end with a newline")
                data.decode("utf-8")

    def test_broken_crates_fail_with_their_scenario_diagnostic(self) -> None:
        self.assertEqual(
            sorted([*BROKEN_DIAGNOSTICS, "08-clippy-refactor"]),
            [path.name for path in run_bench.select_dirs(FIXTURES, None)],
            "every fixture needs an entry in BROKEN_DIAGNOSTICS or its own test",
        )
        for fixture_id, expected_codes in BROKEN_DIAGNOSTICS.items():
            with self.subTest(fixture=fixture_id):
                done = self.cargo(fixture_id, "check", "--offline", "--all-targets")
                errors = self.error_lines(done.stderr)
                codes = set(re.findall(r"^error\[(E\d+)\]", done.stderr, flags=re.MULTILINE))
                uncoded = {line for line in errors if not line.startswith("error[")}

                self.assertNotEqual(done.returncode, 0)
                self.assertEqual(codes, expected_codes)
                self.assertEqual(uncoded, {SEND_ERROR} if fixture_id == "06-async-send" else set())

    def test_the_clippy_fixture_passes_its_tests_and_fails_only_on_lints(self) -> None:
        tests = self.cargo("08-clippy-refactor", "test", "--offline")
        clippy = self.cargo(
            "08-clippy-refactor", "clippy", "--offline", "--all-targets", "--", "-D", "warnings"
        )
        lints = set(re.findall(r"`-D (clippy::[a-z-]+)` implied by `-D warnings`", clippy.stderr))

        self.assertEqual(tests.returncode, 0, tests.stderr)
        self.assertNotEqual(clippy.returncode, 0)
        self.assertFalse(re.findall(r"^error\[E\d+\]", clippy.stderr, flags=re.MULTILINE))
        self.assertLessEqual(
            {"clippy::clone-on-copy", "clippy::map-clone", "clippy::manual-find"}, lints, clippy.stderr
        )


if __name__ == "__main__":
    unittest.main()
