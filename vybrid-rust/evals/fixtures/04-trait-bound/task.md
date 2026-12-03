I made `Column` in the `text_table` crate generic so it can hold numbers as well as strings. Since then the crate does not compile: the compiler rejects the `to_string()` calls.

Please make it compile again and explain the cause.

Constraints:

- Cells must look the same as before: text is printed as it is, without quotes.
- `Column` is also used as a plain container in other code. Whatever could be done with a `Column<T>` before must still be possible.
- The public API and the existing tests must keep working.
- Keep the crate dependency-free.
