# Musenalm benchmark with the JSON file loader

Run the prototype's 150-query workload against the full Musenalm dataset using the new JSON loader on the file-ingestion branch. Print phase and query timings.

## Implementation report

Completed 2026-11-29 on `integration/file-ingestion`. Task identifier `musenalm-json-loader-benchmark`. Base revision `c56c335a2d`. The benchmark implementation is `80d42ba964`. The integration worktree at `/Users/simon/source/obj-integration-file-ingestion` is retained. This task used one worktree.

The release example builds seven file-backed collections from the shared Musenalm fixture schema configuration. Timing wraps the production JSON loader's discovery, open and scan callbacks. Each process measures setup, collection builds, query preparation, first result, complete requests and the full pass. The output includes cumulative worker intervals for decoding, record insertion and candidate verification. The benchmark marks requests that need client-side filtering, sorting or payload retrieval.

Three release-mode runs each loaded 148,486 records and completed all 150 requests with the expected page sizes. Counts matched the jq baseline on 148 requests. An independent traversal of source values reproduced both differences for numeric FTS on `1808`. Prototype match evidence and ordering parity are outside the measured checks. The existing direct-ingestion benchmark exercises a different API and workload. [Results, reproduction command and individual timings](../generated/musenalm-json-loader-150.md) · [Machine-readable samples](../generated/musenalm-json-loader-150-samples.json).

Validation passed with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings`, `cargo test --workspace --all-targets --all-features --locked --offline` and `cargo test --workspace --doc --all-features --locked --offline`. The manifest and reference counts match the prototype files byte for byte.
