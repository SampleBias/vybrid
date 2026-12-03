# Headless run and benchmark contract

This file is the interface between `vybrid run`, the fixtures in `evals/fixtures/`, and `evals/run_bench.py`.

## `vybrid run`

```text
vybrid run [OPTIONS] [TASK]

TASK                 Task text. Read from stdin when omitted or "-".
--ut                 Run the task through the built-in lifecycle (gates, verifier, QC decision).
--role <ROLE>        implementer (default) or verifier.
--model <ID>         Override the active provider's model for this run.
--max-rounds <N>     Tool-round limit for each turn.
--report <PATH>      Write the JSON run report to PATH.
```

The project root is the current directory. The command never prompts: when the tool-round limit is reached the model is asked for a final tool-free summary, and commands that tools start get an empty standard input. Options go after `run`; an option before it is a usage error. A `--report` path that cannot be written is a usage error before the first model request.

Standard output and standard error carry progress for a person and are not part of this interface. When either is closed during a run, the run continues, the report is written and the exit code is unchanged.

With `--ut`, `--model` also sets the verifier's model unless `VYBRID_VERIFIER_MODEL` names another. The lifecycle runs all four gates whatever `VYBRID_GATES` says.

Exit codes:

| Code | Plain run | With `--ut` |
| ---: | --- | --- |
| 0 | The agent loop returned normally | Decision `ACCEPT` |
| 1 | Agent or provider error | Decision `REJECT` |
| 2 | Usage or configuration error | Usage or configuration error |
| 3 | Not used | Decision `BLOCKED` |

Exit code 0 on a plain run means the loop finished. It does not mean the patch is correct.

## Run report

Written atomically to `--report` when the run ends, including on agent errors. Consumers must ignore unknown fields and tolerate a missing report.

```json
{
  "schema": 1,
  "task_id": "uuid",
  "role": "implementer",
  "provider": "groq",
  "model": "openai/gpt-oss-120b",
  "status": "completed",
  "error": null,
  "final_message": "last assistant text, or null",
  "elapsed_ms": 0,
  "tokens_all_agents": 0,
  "ledger": {
    "requests": 0,
    "incomplete_requests": 0,
    "usage_missing_requests": 0,
    "prompt_tokens": 0,
    "cached_tokens": 0,
    "completion_tokens": 0,
    "total_tokens": 0,
    "first_chunk_ms": null,
    "tool_calls": 0,
    "tool_failures": 0,
    "tools": {
      "read_file": { "calls": 0, "failures": 0, "returned_bytes": 0, "elapsed_ms": 0 }
    }
  },
  "lifecycle": null
}
```

- `status` is `completed` or `error`; `error` holds the message when it is `error`.
- Token fields are sums of provider-reported usage. Requests whose usage the provider did not report are counted in `usage_missing_requests` and contribute zero, so totals are a lower bound when that count is non-zero.
- `model` is the model the last implementer turn started on. A rate-limit fallback during a turn is not reflected.
- `tokens_all_agents` is `ledger.total_tokens` plus the total tokens of every verifier process the run started, including one that ended in an error. A verifier killed at its time limit reports none. On Unix it is killed together with the processes it started.
- `lifecycle` is an object only with `--ut`. It always has `decision` (`ACCEPT`, `REJECT` or `BLOCKED`), `state`, `score` (0 to 100, or null when it could not be scored) and `repairs`.
- `lifecycle.state` is `READY_FOR_HUMAN_TESTING` after `ACCEPT`, `REPAIR` after a `REJECT` with no repair turn left, `VERIFYING` when verification could not be completed, and `IMPLEMENTING` when an implementer turn failed (reported as `BLOCKED` with `status` `error`, exit code 3, and without the gates, candidate or review of an earlier turn).
- `lifecycle` also carries `reasons`, `baseline` and `candidate` (snapshot IDs, or null), `gates`, `review`, `verifier_tokens` and `evidence` (path of the saved lifecycle report).
- A snapshot ID is a git tree ID. When the project contains nested git repositories it is a git blob ID over the tree IDs of the project and of each nested repository.
- `gates` holds one entry for each of `fmt`, `check`, `clippy` and `test`, with `gate`, `command`, `status` (`PASS`, `FAIL`, `BLOCKED` or `SKIPPED`), `elapsed_ms` and `detail`. It is empty when the implementer changed no files or its turn failed.
- `review` is null when no verifier was due. Otherwise it has the verifier's `verdict`, `findings`, `summary`, `model` (the model the verifier reported, or the one it was started with), `independence` (`same-model-fresh-context` when that model equals the implementer's, else `different-model`), `tokens`, and `log` (null when no verifier process was started).

## Fixtures

```text
evals/fixtures/<id>/
  fixture.json   {"id", "title", "scenario", "grade_commands": [[argv...], ...]}
  task.md        Prompt given to the agent. Must not reveal the fix.
  crate/         Dependency-free Cargo package in the broken state.
  grade/         Overlay with hidden tests, copied over the working copy after the agent finishes.
  solution/      Overlay of reference-fixed files that proves the fixture is solvable.
```

A run passes when every grade command exits 0 in the working copy after the `grade/` overlay is applied.

## Scoreboard

`tokens_per_verified_pass` is the sum of `tokens_all_agents` over every run, including failed runs, divided by the number of runs that pass the hidden grade commands. It is undefined when no run passes.
