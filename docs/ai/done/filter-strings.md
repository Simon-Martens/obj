# Core filter strings

Implement the prototype’s membership filter language for JSON records in obj-core. Include case-sensitive whole-record FTS as a quoted leaf, Boolean composition, a structured programmatic input, example integration and extensive tests. Defer colon modifiers and temporal expressions.

## Implementation report

Completed on 2026-11-28 on `integration/filter-strings` from `bf22888292`. Implementation commit `d416d153e7`. Worktree retained at `/Users/simon/source/obj-integration-filter-strings`. One implementation branch, with no subordinate worktrees.

- `Query::parse` accepts a membership filter. `parse_filter` returns its public `Term` tree. Rust callers can construct or deserialize the same tree or a complete request, and `parse_filter_with` resolves value parameters without interpolating syntax. Sort, offset and limit are request fields.
- The parser follows the prototype’s precedence, paths, quote rules, exact numeric and byte-size operands, field comparisons, containment patterns, and ordinary and existential operators. A quoted leaf searches string and number spans with literal case-sensitive matching. Typed FTS still offers explicit case selection.
- A missing path fails a comparison. A present empty array satisfies universal comparisons except substring operations and fails existential comparisons. Heterogeneous records have no declared field schema. A scalar is one selection for either quantifier. Shared explicit wildcards pair field operands by array element. The original typed comparison retains explicit traversal and any-occurrence matching.
- The planner binds every leaf before execution and preserves caller order. Segment-local Boolean operations use verified matches. Each leaf keeps its own index, scan fallback and diagnostics. A field dictionary also tracks whether implicit array expansion would make its explicit postings incomplete.
- The Musenalm benchmark uses the library parser for field, range, array and FTS cases. The quick profile retains its 100 cases. Four extra mixed and Boolean cases exercise the independent jq smoke test. The source guide and crate docs describe the entry points.

### Validation

`cargo test --workspace --all-targets` passed 70 library tests and one example test. `cargo test --workspace --doc` passed three examples. `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all --check` passed.

The new tests exercise fixed expected ordinals on indexed and scan-only collections, including FTS false positives under negation, overlapping OR branches, empty and missing selections, all eight operators and their existential forms, field scope pairing, pagination and diagnostics. They also cover decimal precision, quoted keys, bound parameters, deserialized trees, invalid and deferred syntax, depth bounds and 1,024 generated parser inputs.

`cargo run --release -p obj-core --example bench_musenalm -- jq-smoke` matched all 104 cases, 110 collection queries over 2,778 records. Both timed profiles passed indexed/scan parity for full ordering and page results. Full also passed all seven known count anchors.

### Release benchmarks

Ran `cargo run --release -p obj-core --example bench_musenalm -- quick` and `full` on both revisions on the same Apple M5, macOS arm64, Rust 1.100.0. Quick uses 100 cases over 2,778 records. Full uses 16 cases over 148,486 records. Build times are medians of three resident builds. Search and JSON delivery times sum the per-case medians of five executions. Query text is parsed once during workload construction, outside timed search.

| Operation (ms) | Quick base | Quick feature | Full base | Full feature |
| --- | ---: | ---: | ---: | ---: |
| Build, automatic workers | 34.54 | 34.72 | 406.18 | 407.19 |
| Build, one worker | 34.55 | 34.96 | 1,184.73 | 1,182.01 |
| Indexed search | 5.14 | 5.26 | 32.01 | 39.82 |
| Resident scan | 15.63 | 15.86 | 286.42 | 277.02 |
| Indexed search with JSON delivery | 15.44 | 15.54 | 143.40 | 143.56 |
| Resident scan with JSON delivery | 25.97 | 26.16 | 388.56 | 381.49 |

The first pair of full runs differed mostly on the numeric range `numbering > 1 && numbering < 2` (13.38 ms versus 21.86 ms). Both revisions used the same two exact index routes, with identical observed slot counts and zero candidate checks or record scans. The feature repeat measured 21.28 ms. A same-process comparison on the same indexes measured 16.24 ms for the original typed form and 15.74 ms for the parsed form. The temporary comparison cases were removed before delivery.

A second full run on the base revision measured 17.81 ms for that range and 36.45 ms across the 16 indexed searches. The feature repeat totaled 39.32 ms. The runs show variability between builds and a higher full indexed total on the feature branch in both comparisons. The measurements do not isolate a cause for that remaining difference.
