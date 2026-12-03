CI for the `setlist` crate now runs `cargo clippy --all-targets -- -D warnings`, and the crate fails it. The tests pass.

Please make the crate clippy-clean and summarize what you changed and why.

Constraints:

- Fix the code. Do not silence the lints with `allow` attributes or lint configuration.
- Behavior must not change, and methods that hand out owned copies must keep doing so.
- The public API and the existing tests must keep working.
- Keep the crate dependency-free.
