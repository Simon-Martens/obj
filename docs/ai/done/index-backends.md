# Replaceable index backends

Keep one logical index per configured field or whole-record text target. Give it metadata and an abstract storage backend. Put concrete query preparation, posting lookup and candidate verification behind that interface.

## Implementation report

Completed 2026-11-28 on `integration/index-backends`. Task identifier `index-backends`. Base `271b0075a4`, implementation `4967314dba`. The integration worktree is `/Users/simon/source/obj-integration-index-backends`. It is retained for review. All work took place on that branch.

Each logical index owns one backend spanning its covered segments. Field posting dictionaries and whole-record bigram postings live in storage. For a term, the backend can decline, return conclusive slots, or return candidate slots with its own record check. The executor intersects slots in caller order and counts the work. Uncovered segments and terms declined by every matching index use the resident scan. The storage factory selects the built-in implementations. Backend selection is crate-internal.

A test adds a second text backend for the same target. The built-in bigram backend declines a single-character query and the alternative answers exactly. For a longer query the alternative supplies its own record check, which rejects a false positive. Other tests verify worker posting parity, alternate dictionaries, partial coverage and propagation of storage read errors.

### Validation

Ran `cargo fmt --all --check`, workspace Clippy for all targets with warnings denied, and `cargo test --workspace --all-targets` in debug and release. All 55 library tests and one example test passed in each profile. Both doctests passed with `cargo test --workspace --doc`. Cargo dependencies were locked and offline.

Built `bench_musenalm` in release mode and ran its `quick`, `full` and `jq-smoke` commands. Quick verified ordered result and page parity for 100 cases. Full verified 16 cases and seven count anchors on the same 148,486 Musenalm records. All index inventories and all per-query diagnostics excluding times matched the base, including per-segment candidate checks and scans. jq matched all 106 collection queries on the 2,778-record quick corpus.

The full benchmark ran twice per revision on an Apple M5 with Rust 1.100.0, first base then implementation, then in reverse order. Build figures are medians of three builds on resident input. Search figures sum the 16 per-query medians with the search sink. All values are milliseconds.

| Full workload | Base, first | Implementation, first | Implementation, repeat | Base, repeat |
| --- | ---: | ---: | ---: | ---: |
| Automatic-worker build | 421.28 | 428.17 | 422.83 | 446.82 |
| Single-worker build | 1171.69 | 2247.17 | 1204.47 | 1199.61 |
| Indexed search | 33.86 | 35.41 | 51.62 | 52.74 |
| Resident scan | 269.45 | 282.31 | 299.33 | 1454.08 |

The unusually slow first single-worker implementation build did not repeat. The base scan also varied considerably between runs. These runs establish result and work-count parity. Their timings do not establish a consistent speed change.
