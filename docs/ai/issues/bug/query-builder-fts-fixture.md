# Query-builder FTS assertion uses an absent term

Category: bug. Found during compact-mmap-file-catalog validation on base f80b1ae3f8.

In `crates/core/src/query/query.test.rs`, the test
`collection_query_builder_collect_for_each_count_and_diagnostics` searches for
`faust` and expects one result. None of the five rows from `worked_records()`
contain that term. The query returns zero.

Reproduce on the base revision with
`cargo test -p obj-core --all-features --locked --offline collection_query_builder_collect_for_each_count_and_diagnostics`.
The same assertion fails in both required core test configurations on the
integration branch. The user requested that this baseline failure be reported
and left in place. A future test correction could use `ger`, which occurs in
one record.
