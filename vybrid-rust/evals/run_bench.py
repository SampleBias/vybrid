"""Fixture self-check and benchmark harness for the Vybrid Rust agent.

    python run_bench.py --self-check    offline: each fixture fails as shipped and passes with its solution
    python run_bench.py [options]       run `vybrid run` on each fixture and grade it with the hidden tests

The interface (`vybrid run`, the run report, the fixture layout and the
scoreboard) is defined in `headless-run-contract.md`. Usage notes are in
`fixtures/README.md`. Standard library only, Python 3.10+.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

EVALS_DIR = Path(__file__).resolve().parent
REPO_ROOT = EVALS_DIR.parents[1]
DEFAULT_VYBRID = (
    REPO_ROOT / "vybrid-rust" / "target" / "release" / ("vybrid.exe" if os.name == "nt" else "vybrid")
)
DEFAULT_FIXTURES = EVALS_DIR / "fixtures"
DEFAULT_OUT = Path("vybrid-bench-results.json")

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_USAGE = 2
EXIT_INTERRUPTED = 130
AGENT_CONFIG_ERROR = 2  # `vybrid run` exit code for usage or configuration errors

DECISIONS = ("ACCEPT", "REJECT", "BLOCKED")
NO_DECISION = "NONE"
LEDGER_FIELDS = (
    "prompt_tokens",
    "cached_tokens",
    "completion_tokens",
    "total_tokens",
    "requests",
    "tool_calls",
    "usage_missing_requests",
)
GIT_IDENTITY = (
    "-c", "user.name=vybrid-bench",
    "-c", "user.email=vybrid-bench@localhost",
    "-c", "commit.gpgsign=false",
)  # fmt: skip
LOG_TAIL_LINES = 25


class HarnessError(Exception):
    """A problem with the harness inputs or environment, not with an agent run."""


@dataclass(frozen=True)
class Fixture:
    id: str
    title: str
    scenario: object
    grade_commands: tuple[tuple[str, ...], ...]
    root: Path


@dataclass(frozen=True)
class ProcessResult:
    exit_code: int | None  # None when the process was killed at the timeout
    timed_out: bool
    seconds: float


# --- fixtures ---------------------------------------------------------------


def select_dirs(fixtures_dir: Path, only: list[str] | None) -> list[Path]:
    """Fixture directories in id order, optionally restricted to `only`."""
    if not fixtures_dir.is_dir():
        raise HarnessError(f"fixtures directory not found: {fixtures_dir}")
    dirs = sorted(
        path for path in fixtures_dir.iterdir() if path.is_dir() and not path.name.startswith((".", "_"))
    )
    if only:
        unknown = sorted(set(only) - {path.name for path in dirs})
        if unknown:
            raise HarnessError(f"unknown fixture id: {', '.join(unknown)}")
        dirs = [path for path in dirs if path.name in only]
    if not dirs:
        raise HarnessError(f"no fixtures found in {fixtures_dir}")
    return dirs


def load_fixture(root: Path) -> Fixture:
    """Reads one fixture directory and checks it against the contract layout."""
    manifest = root / "fixture.json"
    try:
        data = json.loads(manifest.read_bytes())
    except (OSError, ValueError) as error:
        raise HarnessError(f"cannot read {manifest}: {error}") from error
    if not isinstance(data, dict):
        raise HarnessError(f"{manifest}: expected a JSON object")
    missing = [key for key in ("id", "title", "scenario", "grade_commands") if key not in data]
    if missing:
        raise HarnessError(f"{manifest}: missing {', '.join(missing)}")
    if data["id"] != root.name:
        raise HarnessError(f"{manifest}: id {data['id']!r} does not match the directory name")
    commands = data["grade_commands"]
    is_argv_list = isinstance(commands, list) and all(
        isinstance(argv, list) and argv and all(isinstance(word, str) for word in argv) for argv in commands
    )
    if not commands or not is_argv_list:
        raise HarnessError(f"{manifest}: grade_commands must be a non-empty list of argv lists")
    task = root / "task.md"
    if not task.is_file() or not task.read_text(encoding="utf-8").strip():
        raise HarnessError(f"{root.name}: task.md is missing or empty")
    if not (root / "crate" / "Cargo.toml").is_file():
        raise HarnessError(f"{root.name}: crate/Cargo.toml is missing")
    for overlay in ("grade", "solution"):
        if not any(path.is_file() for path in (root / overlay).rglob("*")):
            raise HarnessError(f"{root.name}: {overlay}/ is missing or empty")
    return Fixture(
        id=data["id"],
        title=str(data["title"]),
        scenario=data["scenario"],
        grade_commands=tuple(tuple(argv) for argv in commands),
        root=root,
    )


def copy_crate(fixture: Fixture, workdir: Path) -> None:
    """Copies the broken crate, leaving out a `target/` left behind by an in-place build."""
    crate = fixture.root / "crate"

    def build_output(directory: str, names: list[str]) -> set[str]:
        return {"target"} & set(names) if Path(directory) == crate else set()

    shutil.copytree(crate, workdir, ignore=build_output)


def apply_overlay(overlay: Path, workdir: Path) -> None:
    shutil.copytree(overlay, workdir, dirs_exist_ok=True)


# --- processes --------------------------------------------------------------


def tool_env() -> dict[str, str]:
    """The inherited environment, with `~/.cargo/bin` added when cargo is not on PATH."""
    env = dict(os.environ)
    cargo_bin = Path.home() / ".cargo" / "bin"
    if shutil.which("cargo", path=env.get("PATH")) is None and shutil.which("cargo", path=str(cargo_bin)):
        env["PATH"] = os.pathsep.join(filter(None, [str(cargo_bin), env.get("PATH")]))
    return env


def require_tools(fixtures: list[Fixture], env: dict[str, str]) -> None:
    tools = sorted({argv[0] for fixture in fixtures for argv in fixture.grade_commands})
    for tool in tools:
        if shutil.which(tool, path=env.get("PATH")) is None:
            raise HarnessError(f"`{tool}` is needed by the grade commands but is not on PATH")


def kill_tree(process: subprocess.Popen) -> None:
    """Kills the process and, on POSIX, everything it started (cargo, rustc, test binaries)."""
    try:
        if os.name == "posix":
            os.killpg(process.pid, signal.SIGKILL)
        else:
            process.kill()
    except ProcessLookupError:
        pass


def run_process(
    argv: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    timeout: float,
    log_path: Path,
    stdin_path: Path | None = None,
) -> ProcessResult:
    """Runs `argv` with stdout and stderr in `log_path`. A timeout kills its process group."""
    started = time.monotonic()
    with open(log_path, "wb") as log, open(stdin_path or os.devnull, "rb") as stdin:
        try:
            process = subprocess.Popen(
                argv,
                cwd=cwd,
                env=env,
                stdin=stdin,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=os.name == "posix",
            )
        except OSError as error:
            raise HarnessError(f"cannot run {argv[0]}: {error}") from error
        try:
            exit_code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            exit_code = None
        finally:
            # Also reached on Ctrl-C: the child has its own session and would outlive us.
            if process.poll() is None:
                kill_tree(process)
                process.wait()
    return ProcessResult(exit_code, exit_code is None, round(time.monotonic() - started, 3))


def log_tail(path: Path) -> str:
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    return "\n".join(lines[-LOG_TAIL_LINES:])


# --- grading ----------------------------------------------------------------


def grade(
    fixture: Fixture,
    workdir: Path,
    scratch: Path,
    env: dict[str, str],
    timeout: float,
    *,
    label: str,
    stop_at_failure: bool,
) -> list[dict]:
    """Applies the hidden tests to `workdir` and runs the grade commands there."""
    apply_overlay(fixture.root / "grade", workdir)
    grade_env = {**env, "CARGO_TARGET_DIR": str(scratch / f"target-{label}")}
    results = []
    for index, argv in enumerate(fixture.grade_commands):
        log_path = scratch / f"{label}-grade-{index}.log"
        result = run_process(list(argv), cwd=workdir, env=grade_env, timeout=timeout, log_path=log_path)
        results.append(
            {
                "argv": list(argv),
                "exit_code": result.exit_code,
                "timed_out": result.timed_out,
                "seconds": result.seconds,
                "log": str(log_path),
            }
        )
        if stop_at_failure and result.exit_code != 0:
            break
    return results


def all_passed(fixture: Fixture, results: list[dict]) -> bool:
    """The contract's pass rule: every grade command ran and exited 0."""
    return len(results) == len(fixture.grade_commands) and all(
        result["exit_code"] == 0 for result in results
    )


def public_results(results: list[dict]) -> list[dict]:
    return [{key: value for key, value in result.items() if key != "log"} for result in results]


# --- self-check -------------------------------------------------------------


def check_fixture(root: Path, env: dict[str, str], grade_timeout: float, keep: bool) -> dict:
    """Checks that a fixture fails its grade commands as shipped and passes them with `solution/`."""
    started = time.monotonic()
    outcome = {"id": root.name, "ok": False, "problem": None, "detail": None, "broken": [], "solved": []}
    scratch = Path(tempfile.mkdtemp(prefix=f"vybrid-selfcheck-{root.name}-"))
    try:
        fixture = load_fixture(root)
        require_tools([fixture], env)

        broken = scratch / "broken"
        copy_crate(fixture, broken)
        outcome["broken"] = grade(
            fixture, broken, scratch, env, grade_timeout, label="broken", stop_at_failure=False
        )
        solved = scratch / "solved"
        copy_crate(fixture, solved)
        apply_overlay(fixture.root / "solution", solved)
        outcome["solved"] = grade(
            fixture, solved, scratch, env, grade_timeout, label="solved", stop_at_failure=False
        )

        failed_solved = [result for result in outcome["solved"] if result["exit_code"] != 0]
        if any(result["timed_out"] for result in outcome["broken"]):
            outcome["problem"] = "a grade command timed out in the broken state"
        elif all_passed(fixture, outcome["broken"]):
            outcome["problem"] = "the broken state passes every grade command"
        elif failed_solved:
            outcome["problem"] = "the reference solution does not pass every grade command"
            outcome["detail"] = log_tail(Path(failed_solved[0]["log"]))
        else:
            outcome["ok"] = True
    except HarnessError as error:
        outcome["problem"] = str(error)
    finally:
        if keep:
            outcome["workdir"] = str(scratch)
        else:
            shutil.rmtree(scratch, ignore_errors=True)
    outcome["seconds"] = round(time.monotonic() - started, 1)
    return outcome


def describe_commands(results: list[dict]) -> str:
    return ", ".join(
        f"{' '.join(result['argv'][:2])}={'timeout' if result['timed_out'] else result['exit_code']}"
        for result in results
    )


def self_check_line(outcome: dict) -> str:
    line = (
        f"{'ok' if outcome['ok'] else 'FAIL':<4} {outcome['id']:<24} "
        f"broken[{describe_commands(outcome['broken'])}] "
        f"solved[{describe_commands(outcome['solved'])}] {outcome['seconds']}s"
    )
    if outcome["problem"]:
        line += f" -- {outcome['problem']}"
    if outcome.get("workdir"):
        line += f" (kept {outcome['workdir']})"
    return line


def self_check(
    fixtures_dir: Path = DEFAULT_FIXTURES,
    only: list[str] | None = None,
    grade_timeout: float = 300.0,
    keep: bool = False,
) -> list[dict]:
    """Checks every fixture, printing one line each. Returns one outcome per fixture directory."""
    env = tool_env()
    outcomes = []
    for root in select_dirs(fixtures_dir, only):
        outcome = check_fixture(root, env, grade_timeout, keep)
        outcomes.append(outcome)
        print(self_check_line(outcome), flush=True)
        if outcome["detail"]:
            print(outcome["detail"], file=sys.stderr, flush=True)
    return outcomes


def self_check_passed(outcomes: list[dict]) -> bool:
    """True only if there is at least one fixture and every one is broken-then-solvable."""
    return bool(outcomes) and all(outcome["ok"] for outcome in outcomes)


# --- benchmark --------------------------------------------------------------


def git_baseline(workdir: Path, env: dict[str, str]) -> None:
    """Commits the fixture as it was handed to the agent. The `--ut` lifecycle needs a work tree."""
    commands = (
        ["git", "-c", "init.defaultBranch=main", "init", "--quiet"],
        ["git", "add", "--all"],
        ["git", *GIT_IDENTITY, "commit", "--quiet", "--message", "fixture baseline"],
    )
    for argv in commands:
        try:
            done = subprocess.run(argv, cwd=workdir, env=env, capture_output=True, text=True)
        except OSError as error:
            raise HarnessError(f"cannot run git: {error}") from error
        if done.returncode != 0:
            raise HarnessError(f"`{' '.join(argv)}` failed in {workdir}: {done.stderr.strip()}")


def agent_argv(args: argparse.Namespace, report_path: Path) -> list[str]:
    # A `.py` path is run with this interpreter, so the offline stand-in needs no executable bit.
    launcher = [sys.executable, str(args.vybrid)] if args.vybrid.suffix == ".py" else [str(args.vybrid)]
    argv = [*launcher, "run", "--report", str(report_path)]
    if args.ut:
        argv.append("--ut")
    if args.model:
        argv += ["--model", args.model]
    if args.max_rounds is not None:
        argv += ["--max-rounds", str(args.max_rounds)]
    return argv


def read_report(path: Path) -> tuple[dict, str]:
    """Returns the report and its state: `ok`, `missing` or `invalid`. Never raises."""
    try:
        raw = path.read_bytes()
    except OSError:
        return {}, "missing"
    try:
        report = json.loads(raw)
    except ValueError:
        return {}, "invalid"
    return (report, "ok") if isinstance(report, dict) else ({}, "invalid")


def count(value: object) -> int | None:
    """A non-negative integer from the report, or None for anything else."""
    return value if type(value) is int and value >= 0 else None


def report_fields(report: dict) -> dict:
    """The recorded report fields. Anything absent or malformed becomes None."""
    ledger = report.get("ledger")
    ledger = ledger if isinstance(ledger, dict) else {}
    lifecycle = report.get("lifecycle")
    decision = lifecycle.get("decision") if isinstance(lifecycle, dict) else None
    fields = {
        "tokens_all_agents": count(report.get("tokens_all_agents")),
        "elapsed_ms": count(report.get("elapsed_ms")),
    }
    fields.update({name: count(ledger.get(name)) for name in LEDGER_FIELDS})
    fields["lifecycle_decision"] = decision if decision in DECISIONS else None
    return fields


def run_fixture(fixture: Fixture, repetition: int, args: argparse.Namespace, env: dict[str, str]) -> dict:
    """One agent run on a fresh copy of the fixture, followed by grading."""
    scratch = Path(tempfile.mkdtemp(prefix=f"vybrid-bench-{fixture.id}-"))
    try:
        workdir = scratch / "work"
        report_path = scratch / "report.json"
        copy_crate(fixture, workdir)
        git_baseline(workdir, env)
        agent = run_process(
            agent_argv(args, report_path),
            cwd=workdir,
            env=env,
            timeout=args.timeout,
            log_path=scratch / "agent.log",
            stdin_path=fixture.root / "task.md",
        )
        report, report_state = read_report(report_path)
        config_error = agent.exit_code == AGENT_CONFIG_ERROR
        results = []
        if not config_error:
            results = grade(
                fixture, workdir, scratch, env, args.grade_timeout, label="run", stop_at_failure=True
            )
        return {
            "fixture": fixture.id,
            "repetition": repetition,
            "exit_code": agent.exit_code,
            "timed_out": agent.timed_out,
            "config_error": config_error,
            "graded": not config_error,
            "passed": all_passed(fixture, results),
            "wall_seconds": agent.seconds,
            "report": report_state,
            **report_fields(report),
            "grade": public_results(results),
            "workdir": str(scratch) if args.keep else None,
        }
    finally:
        if not args.keep:
            shutil.rmtree(scratch, ignore_errors=True)


def summarize(runs: list[dict], ut: bool) -> dict:
    """Scoreboard over every recorded run. Runs without token data count as zero tokens."""
    passed = sum(run["passed"] for run in runs)
    total_tokens = sum(run["tokens_all_agents"] or 0 for run in runs)
    by_fixture: dict[str, dict] = {}
    for run in runs:
        row = by_fixture.setdefault(run["fixture"], {"runs": 0, "passed": 0, "tokens": 0})
        row["runs"] += 1
        row["passed"] += run["passed"]
        row["tokens"] += run["tokens_all_agents"] or 0
    summary = {
        "runs": len(runs),
        "passed": passed,
        "pass_rate": passed / len(runs) if runs else None,
        "total_tokens": total_tokens,
        "tokens_per_verified_pass": total_tokens / passed if passed else None,
        "median_wall_seconds": statistics.median(run["wall_seconds"] for run in runs) if runs else None,
        "config_errors": sum(run["config_error"] for run in runs),
        "timeouts": sum(run["timed_out"] for run in runs),
        "runs_without_token_data": sum(run["tokens_all_agents"] is None for run in runs),
        "usage_missing_requests": sum(run["usage_missing_requests"] or 0 for run in runs),
        "by_fixture": by_fixture,
    }
    if ut:
        table = {
            decision: {"passed": 0, "failed": 0, "not_graded": 0} for decision in (*DECISIONS, NO_DECISION)
        }
        for run in runs:
            column = "not_graded" if not run["graded"] else "passed" if run["passed"] else "failed"
            table[run["lifecycle_decision"] or NO_DECISION][column] += 1
        summary["decision_vs_hidden_tests"] = table
    return summary


def write_results(args: argparse.Namespace, runs: list[dict], complete: bool) -> dict:
    """Writes every run so far plus the summary, atomically, so an aborted benchmark keeps its runs."""
    payload = {
        "schema": 1,
        "written_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "complete": complete,
        "options": {
            "vybrid": str(args.vybrid),
            "fixtures": str(args.fixtures),
            "only": args.only,
            "repeat": args.repeat,
            "ut": args.ut,
            "model": args.model,
            "max_rounds": args.max_rounds,
            "timeout": args.timeout,
            "grade_timeout": args.grade_timeout,
        },
        "summary": summarize(runs, args.ut),
        "runs": runs,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    temporary = args.out.with_name(args.out.name + ".tmp")
    temporary.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    os.replace(temporary, args.out)
    return payload


def run_line(position: str, run: dict) -> str:
    if run["config_error"]:
        verdict = "CONFIG ERROR"
    else:
        verdict = "PASS" if run["passed"] else "FAIL"
    exit_code = "timeout" if run["timed_out"] else run["exit_code"]
    tokens = "n/a" if run["tokens_all_agents"] is None else run["tokens_all_agents"]
    decision = f" decision={run['lifecycle_decision']}" if run["lifecycle_decision"] else ""
    return (
        f"[{position}] {run['fixture']} #{run['repetition']}: {verdict} exit={exit_code} "
        f"tokens={tokens} wall={run['wall_seconds']:.1f}s report={run['report']}{decision}"
    )


def print_summary(summary: dict) -> None:
    def number(value: float | None, digits: int) -> str:
        return "n/a" if value is None else f"{value:.{digits}f}"

    rate = "n/a" if summary["pass_rate"] is None else f"{summary['pass_rate']:.1%}"
    print("\nsummary")
    print(f"  pass rate                 {rate} ({summary['passed']}/{summary['runs']} runs)")
    print(f"  total tokens              {summary['total_tokens']}")
    print(f"  tokens per verified pass  {number(summary['tokens_per_verified_pass'], 1)}")
    print(f"  median wall seconds       {number(summary['median_wall_seconds'], 2)}")
    print(f"  timeouts                  {summary['timeouts']}")
    print(f"  configuration errors      {summary['config_errors']}")
    if summary["runs_without_token_data"] or summary["usage_missing_requests"]:
        print(
            f"  token totals are a lower bound: {summary['runs_without_token_data']} run(s) without "
            f"token data, {summary['usage_missing_requests']} request(s) without reported usage"
        )
    print(f"\n  {'fixture':<26}{'passed':>8}{'tokens':>12}")
    for fixture_id, row in summary["by_fixture"].items():
        print(f"  {fixture_id:<26}{str(row['passed']) + '/' + str(row['runs']):>8}{row['tokens']:>12}")
    table = summary.get("decision_vs_hidden_tests")
    if table:
        print(f"\n  {'lifecycle decision':<26}{'passed':>8}{'failed':>8}{'not graded':>12}")
        for decision, row in table.items():
            label = "(no decision)" if decision == NO_DECISION else decision
            print(f"  {label:<26}{row['passed']:>8}{row['failed']:>8}{row['not_graded']:>12}")


def benchmark(args: argparse.Namespace) -> int:
    env = tool_env()
    fixtures = [load_fixture(root) for root in select_dirs(args.fixtures, args.only)]
    require_tools(fixtures, env)
    if not args.vybrid.is_file():
        raise HarnessError(f"vybrid binary not found: {args.vybrid} (build it or pass --vybrid)")

    plan = [(fixture, repetition) for repetition in range(1, args.repeat + 1) for fixture in fixtures]
    runs: list[dict] = []
    interrupted = False
    try:
        for index, (fixture, repetition) in enumerate(plan, start=1):
            runs.append(run_fixture(fixture, repetition, args, env))
            write_results(args, runs, complete=False)
            print(run_line(f"{index}/{len(plan)}", runs[-1]), flush=True)
    except KeyboardInterrupt:
        interrupted = True
        print("interrupted: keeping the runs that finished", file=sys.stderr)

    summary = write_results(args, runs, complete=not interrupted)["summary"]
    print_summary(summary)
    print(f"\nresults written to {args.out}")
    if interrupted:
        return EXIT_INTERRUPTED
    return EXIT_FAILED if summary["config_errors"] else EXIT_OK


# --- command line -----------------------------------------------------------


def positive_int(text: str) -> int:
    value = int(text)
    if value < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return value


def positive_seconds(text: str) -> float:
    value = float(text)
    if value <= 0:
        raise argparse.ArgumentTypeError("must be greater than 0")
    return value


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Self-check the eval fixtures, or benchmark `vybrid run` against them.",
        epilog="Exit codes: 0 success, 1 self-check failure or agent configuration errors, 2 usage error.",
    )
    parser.add_argument(
        "--self-check",
        action="store_true",
        help="offline check that every fixture is broken as shipped and solved by its solution",
    )
    parser.add_argument("--vybrid", type=Path, default=DEFAULT_VYBRID, metavar="PATH", help="vybrid binary")
    parser.add_argument("--fixtures", type=Path, default=DEFAULT_FIXTURES, metavar="DIR")
    parser.add_argument("--only", nargs="+", metavar="ID", help="restrict to these fixture ids")
    parser.add_argument("--repeat", type=positive_int, default=1, metavar="N", help="runs per fixture")
    parser.add_argument("--ut", action="store_true", help="pass --ut to vybrid and tabulate its decisions")
    parser.add_argument("--model", metavar="ID", help="passed to vybrid as --model")
    parser.add_argument("--max-rounds", type=positive_int, metavar="N", help="passed to vybrid")
    parser.add_argument(
        "--timeout",
        type=positive_seconds,
        default=1800.0,
        metavar="SECONDS",
        help="limit for one agent run (default 1800)",
    )
    parser.add_argument(
        "--grade-timeout",
        type=positive_seconds,
        default=300.0,
        metavar="SECONDS",
        help="limit for one grade command (default 300)",
    )
    parser.add_argument(
        "--out", type=Path, default=DEFAULT_OUT, metavar="PATH", help=f"results JSON (default {DEFAULT_OUT})"
    )
    parser.add_argument("--keep", action="store_true", help="keep the temporary working copies and logs")
    args = parser.parse_args(argv)
    args.vybrid, args.fixtures, args.out = (path.resolve() for path in (args.vybrid, args.fixtures, args.out))
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        if not args.self_check:
            return benchmark(args)
        outcomes = self_check(args.fixtures, args.only, args.grade_timeout, args.keep)
        good = sum(outcome["ok"] for outcome in outcomes)
        print(f"{good}/{len(outcomes)} fixtures are broken-then-solvable")
        return EXIT_OK if self_check_passed(outcomes) else EXIT_FAILED
    except HarnessError as error:
        print(f"run_bench: {error}", file=sys.stderr)
        return EXIT_USAGE


if __name__ == "__main__":
    sys.exit(main())
