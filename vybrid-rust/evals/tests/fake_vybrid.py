"""Offline stand-in for the `vybrid` binary, used to test `run_bench.py` end to end.

It accepts the flags of `vybrid run` from `headless-run-contract.md`, finds the
fixture whose crate it was started in (by Cargo package name), and then follows
a mode instead of calling a model. It makes no network requests.

Environment:

    FAKE_VYBRID_MODE      mode for every fixture (default: solve)
    FAKE_VYBRID_PLAN      JSON object {"<fixture id>": "<mode>"} overriding the mode per fixture
    FAKE_VYBRID_FIXTURES  fixtures directory (default: ../fixtures next to this file)

Modes:

    solve           apply solution/, completed report, exit 0      (--ut: ACCEPT, exit 0)
    noop            change nothing, completed report, exit 0       (--ut: REJECT, exit 1)
    noop-accept     change nothing, completed report, exit 0       (--ut: ACCEPT, exit 0)
    solve-blocked   apply solution/, completed report, exit 0      (--ut: BLOCKED, exit 3)
    agent-error     change nothing, error report, exit 1           (--ut: REJECT, exit 1)
    no-report       apply solution/, write no report, exit 0
    invalid-report  apply solution/, write a report that is not JSON, exit 0
    usage-error     change nothing, write no report, exit 2
    hang            change nothing, write no report, never exit

Token usage is fixed so that scoreboard numbers can be checked by hand: a run
that applies the solution reports SOLVE_USAGE, any other run IDLE_USAGE, and
`--ut` adds VERIFIER_TOKENS to `tokens_all_agents` for the verifier process.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import time
import uuid
from pathlib import Path

DEFAULT_FIXTURES = Path(__file__).resolve().parents[1] / "fixtures"

SOLVE_USAGE = {"requests": 4, "prompt_tokens": 1200, "cached_tokens": 300, "completion_tokens": 250, "tool_calls": 5}
IDLE_USAGE = {"requests": 2, "prompt_tokens": 600, "cached_tokens": 0, "completion_tokens": 50, "tool_calls": 1}
VERIFIER_TOKENS = 500

# mode -> (applies the solution, report kind, lifecycle decision under --ut)
MODES = {
    "solve": (True, "completed", "ACCEPT"),
    "noop": (False, "completed", "REJECT"),
    "noop-accept": (False, "completed", "ACCEPT"),
    "solve-blocked": (True, "completed", "BLOCKED"),
    "agent-error": (False, "error", "REJECT"),
    "no-report": (True, "none", "ACCEPT"),
    "invalid-report": (True, "garbage", "ACCEPT"),
}
DECISION_EXIT_CODES = {"ACCEPT": 0, "REJECT": 1, "BLOCKED": 3}
USAGE_ERROR = 2


def usage_error(message: str) -> int:
    print(f"fake vybrid: {message}", file=sys.stderr)
    return USAGE_ERROR


def package_name(manifest: Path) -> str | None:
    for line in manifest.read_text(encoding="utf-8").splitlines():
        key, _, value = line.partition("=")
        if key.strip() == "name":
            return value.strip().strip('"')
    return None


def find_fixture(workdir: Path, fixtures_dir: Path) -> Path | None:
    """The fixture whose crate has the same package name as the crate in `workdir`."""
    manifest = workdir / "Cargo.toml"
    if not manifest.is_file():
        return None
    name = package_name(manifest)
    for candidate in sorted(fixtures_dir.iterdir()):
        candidate_manifest = candidate / "crate" / "Cargo.toml"
        if candidate_manifest.is_file() and package_name(candidate_manifest) == name:
            return candidate
    return None


def build_report(args: argparse.Namespace, solved: bool, kind: str, decision: str, started: float) -> dict:
    usage = SOLVE_USAGE if solved else IDLE_USAGE
    total = usage["prompt_tokens"] + usage["completion_tokens"]
    failed = kind == "error"
    lifecycle = None
    if args.ut:
        lifecycle = {
            "decision": decision,
            "state": "done",
            "score": {"ACCEPT": 90, "REJECT": 40, "BLOCKED": None}[decision],
            "repairs": 0,
        }
    return {
        "schema": 1,
        "task_id": str(uuid.uuid4()),
        "role": args.role,
        "provider": "fake",
        "model": args.model or "fake-model",
        "status": "error" if failed else "completed",
        "error": "simulated provider failure" if failed else None,
        "final_message": None if failed else "Applied the fix." if solved else "No changes made.",
        "elapsed_ms": int((time.monotonic() - started) * 1000),
        "tokens_all_agents": total + (VERIFIER_TOKENS if args.ut else 0),
        "ledger": {
            "requests": usage["requests"],
            "incomplete_requests": 0,
            "usage_missing_requests": 0,
            "prompt_tokens": usage["prompt_tokens"],
            "cached_tokens": usage["cached_tokens"],
            "completion_tokens": usage["completion_tokens"],
            "total_tokens": total,
            "first_chunk_ms": 1,
            "tool_calls": usage["tool_calls"],
            "tool_failures": 0,
            "tools": {
                "read_file": {"calls": usage["tool_calls"], "failures": 0, "returned_bytes": 0, "elapsed_ms": 0}
            },
        },
        "lifecycle": lifecycle,
    }


def write_atomically(path: Path, text: str) -> None:
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(text, encoding="utf-8")
    os.replace(temporary, path)


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(prog="vybrid")
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("run")
    run.add_argument("task", nargs="?", default="-")
    run.add_argument("--ut", action="store_true")
    run.add_argument("--role", choices=("implementer", "verifier"), default="implementer")
    run.add_argument("--model")
    run.add_argument("--max-rounds", type=int)
    run.add_argument("--report", type=Path)
    return parser.parse_args(argv)  # argparse exits with 2 on a usage error, as the contract requires


def main(argv: list[str] | None = None) -> int:
    started = time.monotonic()
    args = parse_args(argv)
    workdir = Path.cwd()

    task = sys.stdin.read() if args.task == "-" else args.task
    if not task.strip():
        return usage_error("no task text on stdin")
    if args.ut and not (workdir / ".git").exists():
        return usage_error("--ut needs a git work tree in the current directory")
    if args.report and workdir in args.report.resolve().parents:
        return usage_error("the report path must be outside the working copy")

    fixtures_dir = Path(os.environ.get("FAKE_VYBRID_FIXTURES", DEFAULT_FIXTURES))
    fixture = find_fixture(workdir, fixtures_dir)
    if fixture is None:
        return usage_error(f"the current directory is not a copy of a fixture crate from {fixtures_dir}")

    plan = json.loads(os.environ.get("FAKE_VYBRID_PLAN", "{}"))
    mode = plan.get(fixture.name, os.environ.get("FAKE_VYBRID_MODE", "solve"))
    if mode == "usage-error":
        return usage_error("simulated configuration error")
    if mode == "hang":
        while True:
            time.sleep(3600)
    if mode not in MODES:
        return usage_error(f"unknown mode {mode!r}")

    solves, kind, decision = MODES[mode]
    if solves:
        shutil.copytree(fixture / "solution", workdir, dirs_exist_ok=True)
    if args.report and kind == "garbage":
        write_atomically(args.report, "{ this is not JSON")
    elif args.report and kind != "none":
        report = build_report(args, solves, kind, decision, started)
        write_atomically(args.report, json.dumps(report, indent=2) + "\n")

    if args.ut:
        return DECISION_EXIT_CODES[decision]
    return 1 if kind == "error" else 0


if __name__ == "__main__":
    sys.exit(main())
