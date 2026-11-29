# Allow repeated loader-provided record IDs

Keep IDs as a convenience for callers. Admit records that share an ID within or across files and return every visible match on ID lookup.

## Implementation report

Completed on 2026-11-29 on `integration/remove-record-ids`, using the existing experiment worktree at `/Users/simon/source/obj-integration-remove-record-ids`. Base commit `006919eee9`. Implementation commit `142507b3b4`. The worktree is retained for review.

`FileCatalog::metadata(id)` now returns a `Vec<FileHit>` in the snapshot's logical input order. Callers previously receiving an `Option<FileHit>` must iterate the matches. Each hit has its own handle, file path and byte range. An unknown ID yields an empty vector. The reverse lookup still takes an exact path and range and returns the ID attached to that record.

The publisher adds ID routes when it commits sealed segments. It stores the first physical row per ID and allocates additional postings only for repeated IDs. Earlier snapshots limit the postings they read to their own published row count. File validation still rejects duplicate ranges within a file, and a failed file contributes zero ID postings. Duplicate source paths still fail discovery.

All 94 workspace tests and five documentation tests passed on the M5. The regression cases cover repeats within a file, across files and segment boundaries, deterministic order after out-of-order publication, pinned snapshots, failed-file rollback and two JSON files with the same stem. Formatting and Clippy with warnings denied passed.

```sh
cargo fmt --all --check
cargo test --workspace --all-features --all-targets --locked --offline
cargo test --workspace --all-features --doc --locked --offline
cargo clippy --workspace --all-features --all-targets --locked --offline -- -D warnings
```

The existing release benchmark used the same Musenalm fixture and schemas on both revisions. One warm-up per revision preceded four alternating build-only pairs. Median wall time for 148,486 records was 1.705 s on main and 1.458 s on the branch. Individual build times in seconds were 2.349, 1.445, 1.835, 1.576 on main and 1.439, 1.379, 1.597, 1.478 on the branch. The fixture exercises the common unique-ID case. The adversarial tests exercise collisions.

```sh
cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json
target/release/examples/bench_musenalm_json --build-only
target/release/examples/bench_musenalm_json
```

All 150 queries returned the same total and page length on both revisions, including both ID lookups (Q034 and Q047). One full query pass took 27.64 s on main and 22.91 s on the branch. The existing numeric full-text oracle differences for Q020 and Q027 appeared on both revisions.
