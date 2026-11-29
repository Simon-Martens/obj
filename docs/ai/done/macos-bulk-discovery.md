# macOS bulk directory metadata experiment

Test whether macOS bulk directory metadata fetching, as used by FFF through zlob, helps the first JSON collection build from loose files. Check whether the loader can reuse its read buffer.

## Implementation report

Completed 2026-11-29 on `integration/macos-bulk-discovery`, based on `main` at `5e9a52a780`. The integration worktree is retained at `/Users/simon/source/obj-integration-macos-bulk-discovery`.

The JSON loader can enumerate names and file types with Darwin’s `getattrlistbulk` behind the `obj-loader-json/macos-bulk-discovery` Cargo feature. A single 64 KiB buffer serves the entire walk. The implementation uses Rust and the existing locked version of libc. The walker retains extension filtering, symlink handling and deterministic ordering. Filesystems that cannot supply the requested attributes use the portable walker. Commits `07b3053a1f` and `acabd30f48` implement the walker and make it opt-in on macOS, respectively. Commit `4b98238bd8` keeps the original portable traversal and per-path error messages. [Directory discovery](../../../crates/loader-json/src/discovery.rs) · [Darwin implementation](../../../crates/loader-json/src/discovery/bulk.rs)

FFF asks zlob for size and modification time as it discovers files. In obj, directory discovery consumes only names and types, which the standard walker can obtain from the directory entry. Ingestion observes size and modification time when it opens each file. A file can be replaced between discovery and opening, so using the earlier observation could associate a catalog version and byte range with a different file. We measured both use cases separately. [FFF walker](https://github.com/dmtrKovalenko/fff/blob/eb584015bb6bb77a3f93e84520a8e47379ab8435/crates/fff-core/src/walk/zlob.rs) · [zlob Darwin walker](https://github.com/dmtrKovalenko/zlob/blob/v1.8.0/src/walker/scan.zig) · [obj file ingestion](../../../crates/core/src/ingestion/files/input.rs)

## Amazon Reviews first build

One million loose JSON files in one directory on the M5 Mac, ten configured build workers, indexes for `rating` and `helpful_vote`, and whole-record full-text indexing. Both release binaries use the same reader and indexing code. One warm-up build per binary precedes six measured pairs with alternating order, each in a fresh process. Cache contents were left in place. Walker time includes filtering and sorting. Full wall time covers `JsonLoader::load`, including constructing the source catalog, reading and parsing the files, building the indexes and finalizing the collection. Catalog verification runs after the clock stops. [Timed driver](../generated/macos-bulk-discovery/profile_bulk.rs) · [Timer boundaries](../generated/macos-bulk-discovery/timer.patch) · [Raw runs](../generated/macos-bulk-discovery/runs.csv)

| Median across six runs | Main | Bulk walker | Median paired increase |
| --- | ---: | ---: | ---: |
| Discover and sort | 0.84 s | 3.50 s | 2.65 s |
| Full build, elapsed | 21.91 s | 26.06 s | 2.36 s |
| Full build, process CPU | 91.65 s | 103.18 s | 0.43 s |

Discovery and full build wall time increased in all six pairs. Full builds varied from 17.50–25.79 s on main and 20.05–51.80 s with the bulk walker. The paired increase compares each build with its neighbor in the same round, which limits the influence of variation across rounds. Both binaries verified every expected ID, ordinal and byte range and produced the same fingerprint over all IDs, paths, lengths and modification times. The discovery timer stops before source-catalog construction, so broader figures that combine those stages cannot be attributed entirely to directory enumeration.

## Size and modification time

A separate single-threaded scan of the same directory compared `readdir` plus one `fstatat` per name with `getattrlistbulk` requesting name, type, size and nanosecond modification time together. Both computed a fingerprint of those values. The timing excludes sorting, opening file contents, parsing and indexing. One warm-up per method preceded four alternating measured pairs. [Control implementation](../generated/macos-bulk-discovery/profile_attributes.c) · [Raw runs](../generated/macos-bulk-discovery/attributes.csv)

| Median scan time, four runs | Elapsed | Range |
| --- | ---: | ---: |
| Standard listing + one path-relative stat per entry | 40.50 s | 39.61–42.03 s |
| Bulk name, type, size and modification time | 3.65 s | 1.45–5.88 s |

Both methods reported 1,000,000 regular files, 533,710,895 bytes and the same metadata fingerprint in every run. Bulk fetching won four of four pairs. Its elapsed times span two groups, 5.85–5.88 s immediately after a path-relative stat scan, and 1.45–1.46 s immediately after a bulk scan. This control measures the potential savings for a consumer that would otherwise issue a path-based stat while listing. The JSON loader takes its metadata observation from an already-open descriptor and still needs the JSON bytes to build the indexes.

## Read-buffer ownership

On main, every build worker already owns one reusable input buffer. It clears the length after a normal batch, retains capacity and reads the next batch into that allocation. A normal batch holds up to 64 files within a 256 KiB window. An oversized input releases its backing allocation after use. The experimental four-reader branch also recycles its buffers between the read and indexing stages. The 64 KiB metadata buffer in this experiment is separate from JSON payload storage. [Input storage](../../../crates/core/src/ingestion/files/input.rs) · [Worker lifetime](../../../crates/core/src/ingestion/files/build.rs)

## Reproduction and checks

Recorded on an Apple M5 with ten CPU cores, 16 GiB RAM, macOS 27.2.1 and Rust 1.100.0, running on battery. From the integration worktree, use the path to the same fixture for each command. The build script compiles the pinned main and native-walker revisions with identical instrumentation and asserts that the native implementation runs on the test volume.

```sh
fixture=../obj/examples/amazon-reviews-2023/data/reviews
bench=docs/ai/generated/macos-bulk-discovery
sh "$bench/build.sh"
python3 "$bench/measure.py" "$fixture"
cc -std=c11 -D_DARWIN_C_SOURCE -O2 -Wall -Wextra -Werror "$bench/profile_attributes.c" -o target/bulk-bench/attributes
python3 "$bench/measure_attributes.py" "$fixture"
cargo test --workspace --all-targets --offline --locked
cargo test --workspace --all-features --all-targets --offline --locked
cargo test --workspace --all-features --doc --offline --locked
cargo fmt --all --check
```

The default workspace suite passed 87 tests, the all-features suite passed 88, and all four doc tests passed. The formatting check passed. The native record test covers non-UTF-8 names, invalid offsets and missing returned attributes. An additional feature-enabled release build at `4b98238bd8` verified all one million IDs and reproduced the same catalog fingerprint. All validation ran on macOS. To repeat the final feature-enabled catalog check, run these commands after the paired benchmark.

```sh
sh "$bench/build.sh" 4b98238bd8
REQUIRE_BULK=1 target/bulk-bench/bulk-final "$fixture"
```
