# Rust benchmark fixtures

Run commands from `vybrid-rust/` with Python 3.10+, Git, Cargo, rustfmt and Clippy.
See the [eight scenarios](../rust_agent_scenarios.md) for the rubric and the
[headless contract](../headless-run-contract.md) for fixture layout, reports and scoring.

## Offline checks

```sh
python3 evals/run_bench.py --self-check
python3 -m unittest discover -s evals/tests -v
```

The self-check grades two temporary copies of each crate. At least one command must fail
on the original and all must pass with the reference solution. Never run Cargo in the fixture directories.
The tests use a fake agent to exercise grading, timeouts, missing reports and UT decisions.

To test the real binary locally, start the scripted provider in one terminal.

```sh
cargo build --locked
python3 evals/scripted_provider.py --port 8765
```

In a second terminal, run the following command. Stop the provider with Ctrl+C afterward.

```sh
VYBRID_LLM_PROVIDER=lmstudio LM_STUDIO_BASE_URL=http://127.0.0.1:8765/v1 LM_STUDIO_MODEL=scripted \
  python3 evals/run_bench.py --vybrid target/debug/vybrid --ut
```

The scripted provider writes reference solutions, always passes verification and reports synthetic usage.
Use `--mode noop` on the provider to test unchanged crates.

## Benchmark

These commands use the configured provider and spend tokens. Follow the [comparison guide](../efficiency.md).

```sh
cargo build --release --locked
python3 evals/run_bench.py --repeat 3 --out results/plain.json
python3 evals/run_bench.py --ut --repeat 3 --out results/ut.json
```

The [runner](../run_bench.py) creates a fresh Git baseline, sends `task.md` to Vybrid, then applies
the hidden tests. It grades timeouts and failed attempts. Only agent exit code 2 skips grading.
Results update after each run. Check `complete` before comparing summaries.

Use `--only ID...` to select fixtures, `--keep` to inspect copies and logs, and `--help` for all options.
Runner exit codes are 0 for success, 1 for self-check or agent configuration failures and 2 for usage errors.
Read `pass_rate` in the results to assess correctness.

## Add a fixture

1. Match the directory name to `fixture.json`'s `id`. Follow the [fixture layout](../headless-run-contract.md#fixtures).
2. Keep the broken crate formatted and dependency-free. Ignore `/target/` and `Cargo.lock`.
3. Describe the symptom and required behavior in `task.md`. Keep the fix hidden.
4. Give hidden tests unique filenames and check observable behavior. Run grade commands with `--offline`.
5. Include only changed files in `solution/`. Run the self-check and fix any warnings in hidden tests.
