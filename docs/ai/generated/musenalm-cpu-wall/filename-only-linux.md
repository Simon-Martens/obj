# Does file metadata explain the Musenalm catalog build time?

On this Ryzen 7 5700G with 16 workers, removing one metadata lookup per JSON file saved **10 ms** on the median warm catalog build (434 → 424 ms). With all field indexes and whole-record FTS enabled, the difference was **6 ms** (725 → 719 ms). The sorted filename list alone took **71 ms**. All runs used the same 148,486 files across seven collections, containing 193,297,230 bytes. [Individual samples and syscall counts](filename-only-linux.json) · [Earlier Linux and M5 profile](linux.md)

## Listing, searching and building a catalog

| Work on the same fixture | Median elapsed, ms | Min–max, ms |
|---|---:|---:|
| Obj discover, sort and retain paths | 70.6 | 69.3–73.8 |
| ripgrep list matching filenames | 115.3 | 112.9–118.6 |
| ripgrep search every file for an absent literal | 164.2 | 161.4–167.5 |
| Obj build JSON record catalog, versioned | 434.3 | 426.7–441.4 |
| Obj build JSON record catalog, filename-only | 424.4 | 418.2–510.7 |
| Obj build catalog, field indexes and FTS, versioned | 724.8 | 715.0–752.4 |
| Obj build catalog, field indexes and FTS, filename-only | 719.0 | 707.1–736.4 |

The filename-only record catalog still opens each file, reads it, parses JSON, derives its record ID, and builds lookups in both directions between IDs and file ranges. In wall-clock terms, ripgrep searched about **904,000 files/s** for one literal on this fixture. Obj enumerated about **2.10 million paths/s**. The two commands perform different work once file contents enter the measurement.

A separate eight-round series timed the following phases in the two catalog builds, with field indexes and FTS disabled. Each row gives the median of per-process sums across the seven collections.

| Catalog build phase | Versioned, ms | Filename-only, ms |
|---|---:|---:|
| Discover and sort paths | 71.7 | 70.3 |
| Allocate source entries and build the path lookup | 63.6 | 63.8 |
| Worker pool, including open, read, JSON parse, ID derivation and locator capture | 246.6 | 244.4 |
| Build final ID and byte-range lookups | 51.9 | 52.8 |

About **117 ms** of the filename-only build went into the two lookup-table stages alone. The worker pool was the largest stage at **244 ms**. A filename listing finishes before either of those operations.

## What the metadata call costs

The versioned reader observes length and modification time on the open handle, then reads the known number of bytes. The filename-only reader accumulates bytes until EOF and derives record ranges from the bytes consumed. A separate process-level syscall trace confirmed exactly **148,486 fewer `statx` calls** and **150,742 more `read` calls**. Small files typically need a second read to establish EOF. The trace includes process setup and verification. It ran separately from all wall-time measurements.

| Whole-process syscall count, catalog workload | Versioned | Filename-only |
|---|---:|---:|
| `openat` | 148,616 | 148,616 |
| `statx` | 148,583 | 97 |
| `fstat` | 13 | 13 |
| `read` | 148,661 | 299,403 |

To isolate the metadata lookup from the change in read strategy, a third binary used the identical EOF reader, called `version(&file)?` once on every newly opened payload handle, and discarded the result through `std::hint::black_box`. Restoring that call moved the median from **424.4 to 442.0 ms** for the catalog and from **719.0 to 728.7 ms** for the fully indexed build. Those deltas estimate the call's wall-time cost with the EOF reader. The smaller 434 → 424 ms comparison includes both the removed metadata call and the extra EOF reads. The filename-only build finished ahead of the versioned reader in seven of nine catalog rounds and six of nine fully indexed rounds. The Linux measurements support a small net effect on this warm fixture.

## Postings and FTS

A separate six-round rotation compared the three index settings for both readers. The incremental columns use differences between median complete builds within this series.

| Reader | Catalog, ms | With field postings, ms | With postings and FTS, ms | Increment for postings, ms | Further increment for FTS, ms |
|---|---:|---:|---:|---:|---:|
| Versioned | 442.2 | 550.5 | 738.7 | 108.4 | 188.1 |
| Filename-only | 433.3 | 542.8 | 719.8 | 109.5 | 177.0 |

## Branch behavior and reproduction

The branch adds `FileCollection::build_filename_only` for buffered ingestion from stable files. The catalog retains the source path, record IDs, ordinals and byte ranges. Length and modification time are absent as filesystem metadata, and this mode cannot detect edits when reopening a file. The regular buffered and mapped constructors still capture and check versions. The public `FileInput::version` and `FileHit::version` fields are now `Option<FileVersion>`, so callers accessing those fields must handle the filename-only case. The catalog keeps the existing per-source slot empty in this mode.

Run the example from the profiling branch. Allowed index settings are `no-index`, `no-fts` and `full`.

```sh
export PROFILE_WORKERS=16 CARGO_PROFILE_RELEASE_DEBUG=1
cargo build --release --locked --offline -p obj-loader-json --example bench_filename_catalog
target/release/examples/bench_filename_catalog names no-index
target/release/examples/bench_filename_catalog versioned no-index
target/release/examples/bench_filename_catalog filename-only no-index
target/release/examples/bench_filename_catalog filename-only full
```

Measurements used Fedora 44, Linux 7.2.13, Rust 1.100.1, eight physical cores with SMT, and the checked-in Musenalm fixture on Btrfs over LUKS on a Samsung 980 PRO NVMe SSD. The experiment started from `676cddbae3`. Binaries ran from a disposable build directory with an `examples` symlink to the worktree, using warm filesystem caches. A fresh process ran for each sample. The nine configurations, including the two metadata-call controls and two ripgrep commands, ran once for warm-up and then in nine rounds with the starting position rotated each round. The separate phase series alternated reader order, and the postings/FTS series rotated six configurations after warm-up.

Obj's timer starts after schema and Tokio setup and stops with the seven collections or filename lists still resident. After timing, the driver verifies the seven counts. For built collections it also checks every emitted ID, range-to-ID lookup, version presence, and the aggregate byte count. A regression test exercises scan results and range lookup across exact buffer boundaries and oversized files. The syscall totals came from `strace -f -c` on separate no-index runs.

ripgrep 15.2.0 received the seven collection directories, with `--no-config --threads 16 --hidden --no-ignore --max-depth 1 -g '*.json'`. The listing used `--files`. The content search used `--text --no-mmap -F --count-matches __objekt_filename_benchmark_absent_9bc2380e__` and returned exit status 1 (no matches). These times include process startup and exit with stdout redirected to `/dev/null`. A separate NUL-delimited listing verified the exact set of fixture paths. [Benchmark driver](../../../../crates/loader-json/examples/bench_filename_catalog.rs)

Workspace all-target and doc tests passed (88 tests and 4 doc tests), as did formatting, Clippy with warnings denied, and the existing `bench_file_ingestion` benchmark.
