# Amazon Reviews first-build comparison on macOS

Compare the default branch with the four-reader macOS loader on the full Amazon Reviews 2023 Musical Instruments fixture.

## Implementation report

The benchmark reuses the existing process CPU and elapsed timers around a single release-mode call to `JsonLoader::load`. It compares `main` at `5e9a52a780` with `integration/musenalm-ready-queue` at `fa9b0f6813` with `macos-ready-queue` enabled. Both binaries request ten workers. The feature build opens and reads files with up to four dedicated threads, hands off up to 64 files per batch, and gives parsing and indexing a shared ten-worker budget.

The loader selects the new route only on macOS with the feature enabled. Linux continues to call the standard `FileCollection::build` entry point even if a caller enables the Cargo feature. This platform check was verified from the source. All timings below are from the Mac.

## Results

| Median per whole build | Main | Four readers, 64-file batches |
| --- | ---: | ---: |
| Elapsed | 27.05 s | 35.99 s |
| Process CPU | 126.41 s | 70.64 s |
| User CPU | 13.88 s | 8.95 s |
| System CPU | 112.54 s | 61.69 s |

The branch took 33.1% longer and used 44.1% less process CPU by the medians. Main finished first in 8 of eight pairs. The branch used less CPU in 8 of eight. The median within-pair increase in elapsed time was 8.54 s. These build-level measurements do not identify which loader stage accounted for the difference. [Raw timings, including warm-ups](../generated/amazon-ready-queue/runs.csv)

## Workload and method

Apple M5, ten logical CPUs, 16 GiB RAM, macOS 27.2.1, Rust 1.100.0, on battery power. The fixture contains one million loose review JSON files in a single directory. The local copy supplies no collection schema. Both loaders build field indexes on `rating` and `helpful_vote` and enable whole-record full-text indexing. The directory is canonicalized before the clock starts.

Each process builds the collection from scratch. Timings cover discovery, parsing, indexing and final catalog assembly. CPU is the sum of user and system CPU consumed during the same interval. Each process verifies the million-record catalog and the first, middle and last sampled record IDs and ordinals after the timer stops. The harness runs a warm-up for each binary, then eight measured pairs alternating run order. It does not purge the OS cache or assume all files fit in it.

To reproduce on macOS, run the following in the integration worktree and supply the reviews directory in the original checkout.

```sh
experiment=docs/ai/generated/amazon-ready-queue
sh "$experiment/build.sh"
python3 "$experiment/measure.py" ../obj/examples/amazon-reviews-2023/data/reviews \
    > target/amazon-ready-queue/runs.csv
```

Task `amazon-ready-queue`, 2026-11-29. The driver and both executables live outside the production loader. The integration worktree is retained at `/Users/simon/source/obj-integration-musenalm-ready-queue`.
