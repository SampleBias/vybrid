I am moving the `limits_config` crate from `Result<_, String>` to a proper `ConfigError` type. I wrote the error type and changed the signatures of `load` and `parse`, but the crate does not compile yet: every `?` on a standard library error is rejected.

Please finish the migration and explain your approach.

What operators need from the errors:

- A bad number must say which line and which key it is on.
- A file that cannot be read must say which path was tried.
- The underlying standard library error must stay reachable through `Error::source`.

Constraints:

- `load` and `parse` keep returning `Result<Limits, ConfigError>`.
- The public API and the existing tests must keep working.
- Keep the crate dependency-free.
