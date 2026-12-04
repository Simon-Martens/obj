# In-memory FTS tail packing at EOF

Performance finding from `worker-local-direct-ingestion`, integration commit `3278dbadbb`.
On the 32-CPU Amazon 1M fixture, the median FTS build plus save took 2,031 ms against
1,925 ms on base `195bfcc7d5`. Both wrote 245 segments and returned identical ordered hits.

In a separate release comparison, timing the final EOF work in `run_workers` after
`join_workers` measured 1.7 ms on base and 88.1 ms on the branch. All three measured
branch runs handed 82,496 rows to the EOF packer. Median build times on that instrumented
comparison were 1,222 ms and 1,358 ms respectively.

To reproduce, build the release example `bench_amazon_reviews`, then run with
`--data-dir DIR --save-cache CACHE` on the 1M review fixture with FTS enabled. Use a fresh
tmpfs cache for each sample. The corresponding code is in
`crates/core/src/ingestion/files/build.rs` (`publish_eof_tails`) and `pack.rs`
(`segments`, `plan_jobs`, `seal_jobs`).

Cross-worker packing at EOF is part of the approved file-atomic publication design. A possible
follow-up is to profile posting slices in the packer and test whether copying fewer unchanged
postings improves build time while preserving exact record and field-byte boundaries. That
optimization has not been measured. The benchmark artifact contains the raw paired and EOF samples.

[Measurements](../../generated/worker-local-direct-ingestion.json)
