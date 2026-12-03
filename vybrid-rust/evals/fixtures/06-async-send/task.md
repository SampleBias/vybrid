`ingest_all` in the `feed_ingest` crate used to run the feeds one after another with `block_on`. I changed it to start one task per feed with `executor::spawn`, and now the crate does not compile. The error is long and says something about `Send`.

Please fix it and explain what the compiler objects to.

Constraints:

- Feeds must be ingested concurrently, one spawned task per feed, all updating the same shared totals.
- `src/executor.rs` is our vendored mini runtime. Leave it as it is, including the bounds on `spawn`.
- No `unsafe` code.
- The public API and the existing tests must keep working.
- Keep the crate dependency-free.
