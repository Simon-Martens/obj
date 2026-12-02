# Canonical compact export throughput

Task `cli-tui-json-export`, integration commit `e8dda81416`, base `735420ae14`.
The CLI uses decoded records for compact output so configured fields, relations and number
spellings survive export. The base compact formatter removed whitespace from source bytes.

## Release measurements

Both binaries ran against the same open Musenalm cache on an i9-13900K with Rust 1.100.0.
A single `--fts Goethe --limit 50` query matched 541 rows. With diagnostics enabled, ten
interleaved warm process runs gave median wall times of 110.81 ms on base and 113.49 ms on
integration for compact. NDJSON took 117.90 ms on base and 113.40 ms on integration.

For a startup-amortized measurement, put thirty lines containing `"Goethe"` into a query
file and run each release binary from the same directory with output redirected to
`/dev/null`. Use `--config examples/musenalm/obj.json --query-file <file> --limit 50`
with `--format compact` or `--format ndjson`. Six measured interleaved pairs after warm-up
gave median process wall times as follows.

| Format | Base | Integration |
| --- | ---: | ---: |
| Compact | 248.82 ms | 341.74 ms |
| NDJSON | 400.36 ms | 337.63 ms |

The compact throughput criterion remains open. Query diagnostics showed identical scan and
delivery I/O counters. A cycles profile of the compact batch identified Sonic parsing, record
preparation and case folding as large contributors. A prototype bulk string-escaping check
did not close the gap and was discarded. Profiling identifies candidates for further work
but does not establish the speedup a loader change would deliver.

The functional implementation streams through the borrowed record visitor. Returning to raw
source-byte compaction would discard the required typed-field behavior. A loader optimization
would need to retain exact decimals, last-key-wins handling, schema conversions, bounded depth
and parse-error behavior while lowering the cost of decoding and traversing nested records.

## Resolution

The user authorized JSON-loader optimization. Commits `e392106ad6` and `23462990bc`
address the measured gap while retaining typed record delivery. On the final branch the
30-query compact batch took 234.37 ms against 244.47 ms
on base. The NDJSON batch took 222.91 ms against 406.44 ms.
The complete comparison and correctness checks are in the [implementation report](../../done/cli-tui-json-export.md#implementation-report).
