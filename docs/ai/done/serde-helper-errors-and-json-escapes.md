# Serde helper errors and JSON escapes

## Implementation report

Completed 2026-11-28 directly on `main` in `/Users/simon/source/obj`, as requested. Base `2c3162db7e`, implementation `0bdabab4db`. Work used the existing checkout.

The JSON string helpers delegate escape decoding to the existing `serde_json` dependency. Both quoted tokens and unquoted string contents still borrow plain UTF-8 text. For escaped input supplied without quotes, the helper constructs a temporary quoted token. Invalid input returns an I/O error of kind `InvalidData`.

The Serde adapter in `helpers/serde.rs` owns its serializer error type. A serializer's custom message becomes a reader error at the public record boundary. An error supplied by a visitor retains its original variant. The public library error no longer implements the Serde serializer error trait.

Formatting, strict workspace Clippy, 58 workspace tests and two doctests passed with the locked, offline dependencies. Release Musenalm runs covered 100 quick cases and 16 full cases. The ordered results, pages, inventories and work counters agreed with the corresponding index-backend benchmark. The jq smoke run agreed on all 106 collection queries over 2,778 records. These workloads exercise the Serde record reader. The decoder's quoted and unquoted input contracts are covered by the helper tests.

On the Apple M5 release build, the full build median was 1570.13 ms on the first run and 405.84 ms on repeat. The earlier base runs measured 428.17 and 422.83 ms. Indexed search summed across the 16 per-query medians measured 32.66 and 31.47 ms here. The large spread in build samples limits timing comparisons.
