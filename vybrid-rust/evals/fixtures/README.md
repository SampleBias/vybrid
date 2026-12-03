# Eval fixtures

One directory per scenario in [`rust_agent_scenarios.md`](../rust_agent_scenarios.md). The layout, the `vybrid run` interface and the scoreboard are defined in [`headless-run-contract.md`](../headless-run-contract.md). The harness is [`run_bench.py`](../run_bench.py): Python 3.10+, standard library only.

| Fixture | Scenario | Broken state |
| --- | --- | --- |
| `01-moved-value` | 1 | `E0382`: a `String` is moved into a helper and used again |
| `02-overlapping-borrows` | 2 | `E0502`: mutable borrows while a shared borrow is live |
| `03-lifetime-relation` | 3 | `E0106`: returned references without a named lifetime |
| `04-trait-bound` | 4 | `E0599`: `to_string()` on an unbounded type parameter |
| `05-enum-exhaustiveness` | 5 | `E0004`: a new variant is missing from two matches |
| `06-async-send` | 6 | a `MutexGuard` is held across `.await` in a spawned task |
| `07-error-conversion` | 7 | `E0277`: `?` has no conversion into the public error type |
| `08-clippy-refactor` | 8 | compiles and passes tests, fails clippy with `-D warnings` |

## Self-check

```sh
python vybrid-rust/evals/run_bench.py --self-check
```

No network and no API key. For each fixture it copies `crate/` to a temporary directory twice: once with `grade/` applied, where the grade commands must fail, and once with `solution/` then `grade/` applied, where every grade command must pass. It prints one line per fixture with the exit code of each grade command and exits non-zero if any fixture is not broken-then-solvable. `--only ID...` restricts it to some fixtures and `--keep` keeps the temporary copies and logs.

## Benchmark

```sh
cargo build --release --manifest-path vybrid-rust/Cargo.toml
python vybrid-rust/evals/run_bench.py --repeat 3 --out results/plain.json
python vybrid-rust/evals/run_bench.py --ut --only 06-async-send --max-rounds 20
```

This calls the model provider and spends tokens. API keys are read by `vybrid` itself, from the inherited environment and `~/.vybrid/.env`.

Each run copies `crate/` to a fresh temporary directory, commits it as a git baseline, runs `vybrid run --report <path>` there with `task.md` on stdin, then applies `grade/` and runs the grade commands. A run is graded whatever the agent's exit code was, except exit code 2, which is recorded as a configuration error and not graded.

| Option | Meaning |
| --- | --- |
| `--vybrid PATH` | Binary to run. Default `vybrid-rust/target/release/vybrid`. A `.py` path is run with the current Python. |
| `--fixtures DIR` | Fixture directory. Default: this directory. |
| `--only ID...` | Run only these fixtures. |
| `--repeat N` | Runs per fixture. Default 1. |
| `--ut`, `--model ID`, `--max-rounds N` | Passed through to `vybrid run`. |
| `--timeout SECONDS` | Limit for one agent run. Default 1800. A run that is killed at the limit is still graded. |
| `--grade-timeout SECONDS` | Limit for one grade command. Default 300. |
| `--out PATH` | Results file. Default `vybrid-bench-results.json` in the current directory. |
| `--keep` | Keep each working copy, `report.json` and the logs. The path is recorded as `workdir`. |

The results file holds every run and a summary. It is rewritten after each run, so an interrupted benchmark keeps the runs that finished (`"complete": false`). The summary is also printed:

- `pass_rate`: runs that pass the hidden grade commands, divided by all runs.
- `total_tokens`: sum of `tokens_all_agents` over all runs. A run with a missing or invalid report counts as zero and is counted in `runs_without_token_data`, so the total is a lower bound when that count is not zero.
- `tokens_per_verified_pass`: `total_tokens` divided by the number of passing runs, `null` when nothing passes.
- `median_wall_seconds`: median wall time of the agent process, without grading.
- `decision_vs_hidden_tests` (with `--ut`): lifecycle decision against hidden-test result.

The exit code is 0 when the benchmark ran, 1 when any run was a configuration error, and 2 for a harness usage error such as a missing binary.

## Offline pipeline test

```sh
python -m unittest discover -s vybrid-rust/evals/tests -v
```

Runs the benchmark mode against `tests/fake_vybrid.py`, a stand-in for the binary that applies `solution/` or does nothing, depending on `FAKE_VYBRID_MODE` and `FAKE_VYBRID_PLAN`. It covers the scoreboard arithmetic, missing and invalid reports, exit code 2, timeouts and the `--ut` decision table. It needs cargo and git but no network.

## Pipeline check with the real binary

```sh
cargo build --manifest-path vybrid-rust/Cargo.toml
python vybrid-rust/evals/scripted_provider.py --port 8765 &
VYBRID_LLM_PROVIDER=lmstudio LM_STUDIO_BASE_URL=http://127.0.0.1:8765/v1 LM_STUDIO_MODEL=scripted \
  python vybrid-rust/evals/run_bench.py --vybrid vybrid-rust/target/debug/vybrid --ut
```

`scripted_provider.py` is a local stand-in for the model provider. Its implementer writes each fixture's `solution/` files, or nothing with `--mode noop`. Its verifier always answers PASS, and every reply reports the same made-up token usage. Use it to check that the real binary, the lifecycle, the run report and the grading still fit together, with no network and no API key. Its pass rates and token totals say nothing about a model.

## Adding a fixture

1. Create `<id>/` with the layout from the contract. `id` in `fixture.json` must equal the directory name.
2. `crate/` is a dependency-free Cargo package in the broken state, with a `.gitignore` for `/target/` and `Cargo.lock` so that the agent's git work tree stays clean. Keep it formatted with rustfmt.
3. `task.md` states the symptom or goal the way a user would, without naming the fix, and says what must keep working.
4. `grade/` is copied over the agent's working copy, so name hidden test files so that they cannot collide with the crate's own (`tests/hidden_grade.rs`). Test observable behavior and the API intent the rubric cares about.
5. `solution/` holds only the files the reference fix changes.
6. Give every grade command `--offline`. Clippy commands lint the hidden tests too, so keep those warning-free.
7. Run the self-check. Never run cargo inside `fixtures/`: the harness works on temporary copies.
