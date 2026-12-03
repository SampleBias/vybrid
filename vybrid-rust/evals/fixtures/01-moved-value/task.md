The `audit_trail` crate stopped compiling after the last refactor of `AuditTrail::record`. `cargo test` fails before any test runs.

Please get it building and passing again. Explain what went wrong and why you chose your fix.

Constraints:

- The public API and the existing tests must keep working.
- Digests of already stored trails must not change.
- Keep the crate dependency-free.
