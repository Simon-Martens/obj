# JSON directory loader

Provide a JSON loader crate on the file-ingestion branch with directory, recursion, extension and index-schema options. Include an example that parses the Musenalm collection schemas and loads their data through the new loader.

## Implementation report

Completed 2026-11-29 on `integration/file-ingestion`. Base `944e58b107`, implementation `60f7777258`. The retained integration worktree is `/Users/simon/source/obj-integration-file-ingestion`. No subordinate worktrees were used.

`obj-loader-json` uses `obj_core::Settings` for indexed fields and the whole-record FTS index. By default it loads one regular file per record from immediate children with the case-sensitive extension `.json`. Callers can enable recursion and replace the extension list. Discovery orders results by path and skips symlink entries. The ID is the UTF-8 relative path without its final extension. Duplicate IDs fail collection construction.

Opening parses the borrowed file range into a temporary serde_json value. Scanning uses the same decoded JSON values, with the SIMD substring helper over strings and numeric spellings for FTS. File data and parsed trees are released after their callbacks. The example reads each fixture schema's collection directory, top-level index annotations and nested index paths. Standalone index paths reuse the core filter parser. The example enables FTS on all seven collections.

### Validation

- `cargo fmt --all --check` and strict workspace Clippy passed for all targets and features.
- Locked offline workspace tests with all features passed 80 unit tests and four doctests. The all-targets run also passed the existing Musenalm workload test. Loader coverage includes recursion and symlink handling, default and custom extensions, stable IDs and source ranges, duplicate stems, malformed JSON, indexed and unindexed predicates, large decimals, escaped strings and Unicode FTS.
- `cargo run --release --locked --offline -p obj-loader-json --example musenalm` loaded 148,486 records. The seven counts matched the fixture inventory, including 133,948 contents and 4,928 entries.
- On Apple M5, macOS arm64, Rust 1.100.0, the existing release `bench_musenalm` quick and full profiles passed 100 and 16 query cases respectively, with seven full count anchors. Direct build medians were 34.37 ms and 395.12 ms. The preceding file-ingestion report recorded 34.60 ms and 398.92 ms.
- The existing `bench_file_ingestion` benchmark passed for all four combinations of layout and worker count. For 4,096 individual 64-byte files, build and scan medians were 51.27 and 44.71 ms with one worker, and 24.24 and 21.93 ms with four workers. The preceding report measured 59.21 and 51.35 ms, and 27.38 and 24.89 ms respectively. These timings exercise the core file service with its plain-text benchmark loader.
