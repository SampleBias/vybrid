# Measuring Vybrid efficiency

Compare **tokens per verified pass** alongside the hidden-test pass rate.
The [scoreboard contract](headless-run-contract.md#scoreboard) counts every agent, including failed attempts.
Missing reports or usage make token totals lower bounds. With no passes the ratio is undefined.

## Compare runs

1. Run the [CI checks](../AGENTS.md#verify-and-report) and [fixture self-check](fixtures/README.md#offline-checks).
   Provider and headless tests need loopback sockets. Headless tests also need Git, Cargo, rustfmt and Clippy.
2. Record both revisions. Use the same fixtures, model, reasoning settings, round limits and repetitions.
   Separate cold and warm cache runs. Agree on a spending limit before using a paid provider.
3. Follow the [benchmark instructions](fixtures/README.md#benchmark). Save separate results per revision and mode.
   For UT, inspect `decision_vs_hidden_tests` for accepted patches that failed hidden tests.
4. Set `VYBRID_METRICS_FILE` to a separate JSONL path per run. Compare retries, compaction, tool calls
   and time to first chunk. Measure peak memory separately. Price uncached input, cached input and output
   at their respective rates. Local scripted results cannot establish production savings.

## Ordinary interactive chat

To count model requests per user turn, launch `VYBRID_METRICS_FILE="$HOME/.vybrid/chat.jsonl" vybrid`.
Use a fresh log for each comparison. This `jq` command includes failed attempts and excludes
mesh, UT and headless tasks.

```sh
jq -s '
  map(select(.event == "task" and .interactive_chat == true))
  | if length == 0 then "No completed chat turns"
    else {turns: length, requests: (map(.requests) | add),
          requests_per_turn: ((map(.requests) | add) / length),
          incomplete_requests: (map(.incomplete_requests) | add),
          tool_failures: (map(.tool_failures) | add)}
    end
' "$HOME/.vybrid/chat.jsonl"
```

Compare identical tasks, final answers and on-disk results. A response can request
several tools together. Count that as one model request. A local `file_context` event
reports a bounded read before generation. Match its `task_id` to the task record.
Jev decisions and catalog lookups are separate from model generation. Check the
`phase` field of individual `request` events for compaction calls. Abandoned turns
may lack a final `task` event, so check for unmatched request IDs before drawing conclusions.

## Regression cases

Exercise the [eight Rust scenarios](rust_agent_scenarios.md) and these boundaries.

- Carry the first task and the latest follow-up past 36k estimated history tokens. A constraint that appears only in a middle turn stays visible while it is inside the active window or a summary.
- Reuse 8k characters of docs and 4k of memory, then change the docs and switch directories.
- Edit several files with key evidence in the middle and a test failure near the end of the log.
- Continue reading a long line containing multibyte identifiers across byte boundaries.
- Find a real compiler error among large Cargo JSON artifacts.
- Retry a local tool request after a simulated rate limit or interrupted stream.
- Query Rust Analyzer before and after an edit to the same file.
