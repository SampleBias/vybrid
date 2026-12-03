`Warehouse::transfer` in the `stockroom` crate does not compile. The borrow checker rejects it and I cannot see how to make it happy without rewriting half the type.

Please fix it and explain the cause.

Constraints:

- A refused transfer must leave every bin and the journal untouched.
- The public API and the existing tests must keep working.
- Keep the crate dependency-free.
