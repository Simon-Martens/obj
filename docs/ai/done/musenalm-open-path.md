# Musenalm file-open path experiment

Measure the effect of collection-directory canonicalization and directory-relative child opens on warm-cache Musenalm ingestion on the M5. Compare untraced full builds and CPU charged to opens at one and ten workers. Include a direct Terminal control for the original release binaries.

## Implementation report

Canonicalizing the seven collection paths saved 104 ms at one worker and 48 ms at ten workers in the median untraced build. At ten workers it reduced mean CPU per open by 6.9%. Opening children relative to a directory descriptor produced a smaller ten-worker elapsed-time difference. Neither experiment explains most of the rise in CPU per open with parallelism.

| Workers | Path used for child opens | Mean CPU per open (µs) | Median untraced build (ms) | Median last-workers’ open time (ms) |
| ---: | --- | ---: | ---: | ---: |
| 1 | Original | 13.57 | 3,508 | 1,990 |
| 1 | Canonical | 12.95 | 3,404 | 1,891 |
| 1 | Directory-relative | 12.76 | 3,402 | 1,880 |
| 10 | Original | 53.00 | 1,402 | 910 |
| 10 | Canonical | 49.35 | 1,354 | 868 |
| 10 | Directory-relative | 50.53 | 1,389 | 867 |

Against the original in the same round, canonicalization won seven of eight untraced comparisons at each worker count. Median paired savings were 84 ms and 34 ms, respectively. The directory-relative variant won six of eight at one worker and five of eight at ten, with median paired savings of 90 ms and 20 ms. At ten workers its untraced times ranged from 1.31 to 2.42 seconds. All observations, including slow runs, are retained. The two alternatives were close on last-worker open time, with no consistent additional build-time gain from the descriptor.

The earlier open-CPU means were 13.9 and 49.6 µs. The matched baseline here was 13.57 and 53.00 µs. After canonicalization, each ten-worker open still used 3.8 times as much CPU as a one-worker open. A canonical collection root is a reasonable benchmark default for this fixture. The small directory-relative difference gives little performance justification for changing the general loader on this evidence. The experiment covers a single Mac and filesystem workload. [Earlier M5 profile](musenalm-loader-profile.md)

### Direct Terminal control

Terminal.app launched the identical original untraced and traced binaries against the same symlink and fixture after the interleaved experiment. With one worker it measured 13.84 µs per open and a 3,718 ms median untraced build. With ten it measured 51.20 µs and 1,394 ms. The ten-worker slowdown in open CPU reproduced directly from Terminal. The original report does not establish its launch policy. The new agent session used unrestricted filesystem permissions, and the Terminal control ran in a separate time block, so these measurements cannot quantify Seatbelt overhead.

### Environment

Apple M5, ten logical CPUs, macOS 27.2.1 (26B131), AC power, Rust 1.100.0. The experiment branched from the profiling report at `633305f33c`. All six executables used the same manifest directory in the new worktree. Its `examples` symlink pointed to `../obj-integration-musenalm-loader-profile/examples`. The indirect fixture path also contained the driver's literal `../../`. Of 148,486 files, 133,948 reside in the contents collection.

## Reproduction

Use a disposable sibling checkout of the report branch. From the existing profiling worktree, the following commands keep all three variants on the same underlying files and reproduce the indirect path through the measurement checkout.

```sh
fixture=$(pwd -P)/examples
git worktree add --detach --no-checkout ../obj-open-path-repeat integration/musenalm-open-path
cd ../obj-open-path-repeat
git sparse-checkout init --cone
git sparse-checkout set crates docs
git checkout
ln -s "$fixture" examples
experiment=docs/ai/generated/musenalm-open-path
sh "$experiment/build.sh"
python3 "$experiment/measure.py" target/comparison > target/comparison/runs.csv
```

The build script applies the earlier profiling driver's patch, builds each uninstrumented release binary, then builds a second copy with the original profiling probes. The canonical variant adds one call immediately before each loader construction, inside the build timer. The independent Unix variant starts with the original indirect paths, opens the flat parent once per collection, verifies that every child shares that parent, and opens each NUL-terminated basename with `O_RDONLY | O_CLOEXEC`. The full path stays in each catalog entry and in open-error diagnostics. The benchmark includes parent validation and basename conversion. The descriptor is closed after the workers join. The flat-parent assertion limits the patch to this experiment.

The measurement driver runs one discarded warm-up and eight measured fresh processes per worker count, variant and instrumentation setting. It rotates the path variants and reverses the worker-count order each round. Untraced elapsed time covers discovery through construction of all seven catalogs and indexes. Open CPU includes the thread-clock probe overhead. Each traced build samples one ordinal in eight. Summing the eight offsets' CPU and dividing by their combined 148,486 opens gives the mean CPU per open. The last-worker measure sums the open elapsed time on the last-finishing worker of each serial collection. All builds use the full indexing and FTS settings, and all collection counts were checked.

[Per-process measurements](../generated/musenalm-open-path/runs.csv) include warm-ups as round -1. Only traced rows carry open CPU, sampled call counts and last-worker open time. [Terminal control measurements](../generated/musenalm-open-path/terminal.csv) use the same format.

## Validation and delivery

On 2026-11-29, the reproduction script rebuilt all six saved executables with matching SHA-256 hashes. The 108 main runs and 36 Terminal runs include warm-ups. All matched the seven expected catalog sizes. Each eight-offset series covered exactly 148,486 opens. Workspace checks passed with `cargo test --workspace --all-features --all-targets --locked --offline` (87 tests) and `cargo test --workspace --all-features --doc --locked --offline` (4 tests).

The experiment and report share the branch `integration/musenalm-open-path`. The retained worktree at `/Users/simon/source/obj-integration-musenalm-open-path` keeps the local fixture symlink and the six binaries in `target/comparison` for reruns. The committed experimental changes are reproducible patches under `docs/ai/generated/musenalm-open-path`.
