I split the lookup helpers of the `layered_settings` crate out of `Profile` into free functions in `src/resolve.rs`, and now the crate does not compile. The compiler complains about the functions that return `&str`.

Please make it compile and explain how the returned references relate to the arguments.

Constraints:

- The functions must keep returning borrowed data. Do not switch them to `String`.
- The public API and the existing tests must keep working.
- Keep the crate dependency-free.
