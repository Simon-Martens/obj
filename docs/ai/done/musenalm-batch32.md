# macOS ready-queue batch size

Remove the single-file handoff experiment and compare a 32-file cap with the previous 64-file cap.

## Implementation report

The macOS ready queue again publishes batches through its feeder. Readers stop at 32 files, the existing 256 KiB payload limit or the end of their segment group, whichever comes first. Oversized files still use the exclusive memory permit. The M5 runs used four readers and a shared ten-worker budget for parsing and indexing. The cap lives inside the macOS ready-queue module. Linux and other loader paths retain their existing limits.

Task `musenalm-batch32`, 2026-11-29. Base `2af2fc9a4a`, implementation `73db4b4771`, branch `integration/musenalm-ready-queue`. The worktree is retained at `/Users/simon/source/obj-integration-musenalm-ready-queue`.

## Comparison

The control comes from the original batched implementation at `7be9d2c58a`. The only source difference in the crates is the new cap on the ready queue's input range. Both release binaries used the same canonical fixture paths, shared parser queue, memory budget, field and FTS indexes, and untraced benchmark driver. The driver checked all seven collection counts on every build (148,486 files).

Apple M5, ten logical CPUs, macOS 27.2.1, Rust 1.100.0, battery power. Each run used a fresh process with warm caches. After a warm-up for each binary, 20 pairs alternated which cap ran first. Elapsed and process CPU times cover the seven builds from discovery through final assembly.

| File cap | Median build | Median process CPU | Median contents build |
| ---: | ---: | ---: | ---: |
| 32 | 1,325.5 ms | 7.245 s | 1,183.6 ms |
| 64 | 1,329.1 ms | 7.227 s | 1,179.7 ms |

The 32-file cap finished first in 12 of 20 pairs. It saved 6.8 ms at the median within-pair difference and 3.6 ms (0.27%) by the two full-build medians. The sixth and fifteenth ordered paired differences ranged from 30.5 ms faster to 33.6 ms slower with 32. The runs support similar build performance at both sizes. [Raw timings](../generated/musenalm-batch32/runs.csv)

Reproduce from the integration worktree with the fixture under `examples`.

```sh
experiment=docs/ai/generated/musenalm-batch32
sh "$experiment/build.sh"
python3 "$experiment/measure.py" > target/batch32/runs.csv
```

## Validation

The workspace passed 87 default tests, 88 all-feature tests, four documentation tests and formatting. The ordered-page fixture benchmark matched the saved 64-file results for all 150 queries, including totals, IDs, paths, ordinals and byte ranges. Both modes reproduced the existing jq-reference count differences on Q020 and Q027. [Query comparison patch](../generated/musenalm-ready-queue/parity.patch)

```sh
cargo test --workspace --all-targets --locked --offline
cargo test --workspace --all-targets --all-features --locked --offline
cargo test --workspace --all-features --doc --locked --offline
cargo fmt --all --check
```

## Final batch size

On 2026-11-29, commit `9e61ae1f36` restored the 64-file cap on `integration/musenalm-ready-queue` at the user's request. The crate sources match the measured 64-file control at `7be9d2c58a`. With the macOS feature enabled, four dedicated readers feed the shared queue on the M5 and parsing and indexing share the full ten-worker budget. After the revert, the formatting check, 88 all-feature workspace tests and four documentation tests passed.
