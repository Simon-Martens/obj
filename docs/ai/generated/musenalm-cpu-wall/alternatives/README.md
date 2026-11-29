# What slows down the Linux Musenalm catalog?

Building just the catalog still decodes **148,486 complete JSON documents** into owned strings, objects and arrays, then drops them. The stock build made **10.65 million allocations** with all indexes disabled. A prototype that validates the same documents without retaining their values made **1.09 million** and cut the catalog build from **374 to 305 ms**. The next simplest win for a fully indexed build was to use the installed TCMalloc allocator for this process. That took the same executable from **637 to 554 ms**. All timings here use the Linux machine's maximum of **16 workers** and warm filesystem caches. [Individual measurements](samples.jsonl)

## How fast can the machine read these files?

Eight rotated rounds used the same seven Btrfs directories and timed complete processes, including teardown. Ripgrep 15.2.0 listed all 148,486 filenames in **115 ms** with output sent to `/dev/null`. Searching for an absent fixed string took **154 ms**. Ripgrep's statistics confirmed **148,486 files and 193,297,230 bytes searched**. The stock loader took **397 ms** for the catalog and **805 ms** for a full build on that same clock. Listing skips file contents. The text search reads them. The loader also sorts paths, validates JSON, records versions and ranges, and creates lookup tables. The full build adds field postings and whole-record text search.

The earlier io_uring implementation did submit independent opens concurrently. The trace accounted for all 148,486 opens, with 37,148 ring enters at depth four and 2,370 at depth 64. The full builds agreed on the query results. At depth four the median saving was **3.4 ms across 16 paired full builds**, with ten wins. It waited for each batch before doing ordinary reads, so this evidence covers batched opens specifically. Commit `b5d5da5488` reverts that experiment. Its source, trace counts and timings remain available in Git at `d7bfc1efed`. The M5's much higher open cost was measured separately. [Linux and M5 stage profiles](../linux.md)

## What does each index add?

The loader processes each record once and feeds its configured field and FTS indexes during that build. These are median elapsed milliseconds from nine interleaved fresh processes per cell. The last two columns subtract configuration medians to estimate the incremental cost, including index finalization. They are workload differences, so they can also include interactions between stages.

| Configuration | Catalog only | With field postings | With field postings and FTS | Added by fields | Added by FTS |
|---|---:|---:|---:|---:|---:|
| Stock | 373.7 | 470.6 | 636.6 | 96.9 | 166.0 |
| Stock binary, TCMalloc | 330.6 | 409.9 | 552.3 | 79.3 | 142.4 |
| Direct range lookup, TCMalloc | 306.1 | 384.1 | 529.9 | 78.0 | 145.7 |

## Which changes pay off?

The full-build comparison below used ten rotated rounds on canonical fixture paths. Peak RSS covers the whole process. The catalog and lookup comparisons ran in independent six-round rotations.

| Full build | Build, ms | Whole process, ms | Peak RSS, MiB |
|---|---:|---:|---:|
| Stock | 636.6 | 806.3 | 423.7 |
| Stock binary, TCMalloc | 553.9 | 667.0 | 398.9 |
| Stock binary, jemalloc | 598.2 | 692.2 | 456.4 |
| Direct range lookup | 612.5 | 777.0 | 417.8 |
| Direct range lookup, TCMalloc | 531.6 | 645.1 | 389.6 |
| Sorted catalog with binary search | 547.0 | 704.1 | 405.9 |
| Sorted catalog with binary search, TCMalloc | 483.9 | 587.9 | 386.7 |

- **Process allocator.** TCMalloc saved 13.0% of full build time on this machine. The stock binary with TCMalloc beat ordinary glibc in all ten rounds. The dynamic linker's bindings confirmed that the executable's `malloc` and `free` resolved to `libtcmalloc_minimal.so.4`. In a separate eight-round run on the stock binary, setting glibc's `tcache_count` to 64 or 256 gave 626 and 619 ms, versus 637 ms at its default and 556 ms with TCMalloc. An allocator change applies to the whole process. These measurements cover this Linux workload.
- **Direct range lookup.** The standard catalog hashes every record's file index and byte range into a second table. When file and record ordinals coincide, the existing row array answers that lookup with an exact range check. The prototype uses the original hash table for other layouts, including files with multiple records. It saved 24 ms on the full build and 24 ms on the catalog alone. A shuffled sweep of all 148,486 reverse lookups improved from 67.3 to 49.1 ms. The sweep by ID took 43.6 and 45.3 ms respectively. Both tables were exercised in the workspace tests. [Catalog patch](aligned-ranges.patch)
- **Sorted catalog.** Reusing sorted storage for paths and IDs cut the full build further, but reverse lookups took 265.4 ms with glibc and 266.2 ms with TCMalloc. ID lookup also slowed to 70.1 and 61.2 ms. The direct range change keeps the fast path and ID hash lookups.
- **File access and scheduling.** On canonical fixture paths, opening relative to a cached parent directory descriptor took 622.9 ms. Raising the file-count cap per read batch from 64 to 256 with the same byte cap took 621.8 ms. Moving the entire ingestion worker to the blocking pool took 586.0 ms, but the existing test that overlaps two callbacks with one blocking thread timed out. That scheduling change breaks a supported configuration. [Linux openat semantics](https://man7.org/linux/man-pages/man2/open.2.html)
- **Benchmark path overhead.** The original driver passes a fixture path containing a symlink and `../..`. The nine-round screen measured 651 ms stock, 630 ms when resolving the directory at loader construction and 628 ms with relative opens. This affects absolute timings. The canonical-path series above avoids repeatedly traversing those extra components. In the original-path screen, sorting filenames before joining their parent took 654 ms, visiting the already-decoded JSON directly took 646 ms and release ThinLTO took 644 ms. [Cargo LTO settings](https://doc.rust-lang.org/cargo/reference/profiles.html#lto)

## Can the catalog validate JSON more cheaply?

For schemas with no fields and no FTS, the prototype validates tokens using the configured serde_json parser and emits the ID and byte range. Errors and serde_json's special arbitrary-precision representation fall back to the ordinary value parser. Indexed builds and later content scans use the ordinary decode path. This prototype selects the optimization in `JsonLoader::load`. Wrappers that call the generic `FileCollection::build` directly still take the ordinary path. [Catalog-only validation patch and regression test](validate-json.patch)

| Catalog build, six rounds | Build, ms | Whole process, ms | Peak RSS, MiB |
|---|---:|---:|---:|
| Stock | 373.9 | 396.7 | 79.6 |
| Stock binary, TCMalloc | 329.9 | 355.5 | 80.4 |
| Validate JSON without building its value tree | 305.2 | 328.4 | 78.4 |
| Validation and TCMalloc | 278.3 | 303.3 | 77.2 |
| Validation and direct range lookup | 283.8 | 304.8 | 69.2 |
| Validation, direct range lookup and TCMalloc | 254.7 | 279.1 | 68.1 |

The combined prototype saved **32%** on catalog construction. A separate run compared every catalog row and an unindexed search for “Goethe” between stock and the combined prototype. All paths, IDs, ordinals, byte ranges, length and modification times matched. Both produced the same 516 search hits in the same order. The regression test also compares parser results and error messages for malformed UTF-8, escapes, large numbers, reserved keys, excessive nesting, trailing tokens and single-byte mutations.

Allocation counts below came from separate instrumentation runs over the build interval. Requested bytes sum allocation sizes, including the new sizes on reallocation. Peak RSS is reported in the timing tables.

| Build configuration | Allocations | Reallocations | Requested bytes |
|---|---:|---:|---:|
| Stock, full | 12,544,537 | 1,866,774 | 1,714,635,166 |
| Stock, field postings | 11,646,997 | 648,636 | 970,263,733 |
| Stock, catalog | 10,653,266 | 172,376 | 897,582,581 |
| Validate JSON without building its value tree, catalog | 1,093,522 | 158,600 | 164,998,724 |
| Diagnostic control that skips decoding, catalog | 597,754 | 148,997 | 152,040,983 |

The last control still discovers, opens and reads each file, observes its metadata and inserts its ID and range. It substitutes a null value without checking the input. It isolates how many allocations the standard decoder introduces on this known-valid fixture. Only the validating configurations are candidates.

## Reproduction and verification

Measured on 2026-11-29 at `b5d5da5488`. The fixture lives on Btrfs on a Samsung 980 PRO. The Ryzen 7 5700G has eight cores and 16 hardware threads. Fedora 44 supplied Linux 7.2.13, glibc 2.43, gperftools 2.18.1 and jemalloc 5.3.0. Rust was 1.100.1. Each series warmed every variant once, then rotated the first configuration each round, using one process at a time. In-process build times include seven sequential collection builds with discovery, decode, index finalization and catalog publication. Process timing includes startup and teardown. Comparisons should use matched series on the same machine.

In a disposable checkout with the Musenalm fixture available, run the following from the repository root. The second patch resolves the fixture root before the clock starts and adds the optional shuffled lookup probe. The compiler embeds the fixture location, so keep the checkout available while running the binary.

```sh
report=docs/ai/generated/musenalm-cpu-wall
git apply "$report/driver.patch"
git apply "$report/alternatives/driver-paths-lookups.patch"
export CARGO_PROFILE_RELEASE_DEBUG=1
cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm
export PROFILE_WORKERS=16
driver=target/release/examples/profile_musenalm
"$driver" full
LD_PRELOAD=/lib64/libtcmalloc_minimal.so.4 "$driver" full
"$driver" no-fts
"$driver" no-index
PROFILE_LOOKUPS=1 "$driver" full
```

Apply either candidate patch in the disposable checkout and rebuild with the same command to repeat its row. The two patches also apply together. Use `LD_PRELOAD` only on the invocation being compared. For ripgrep use `--no-config --threads 16 --no-ignore --hidden -g '*.json'` and pass the seven fixture directories. For listing add `--files` and discard stdout. For the full read add `--stats --text --no-mmap -F obj_nonexistent_marker_8fca3251462`. The wrappers validated the per-collection counts on each loader run and ripgrep's byte totals on each full read.

The restored branch, the direct range prototype, the sorted catalog and the combined validation/range prototype passed workspace all-target and doc tests. Full-index validation compared the stock build against TCMalloc, direct ranges with TCMalloc and the sorted catalog with TCMalloc. All 150 queries agreed on counts and on 6,153 ordered result rows. Q020 and Q027 reproduced the two existing differences from the reference counts. The catalog-only validation and scan were checked separately as described above. [Existing count discrepancies](../../../done/unicode-bigram-storage.md)

The raw JSONL contains a row per process. `build_ns` holds elapsed, user CPU and system CPU time. `wall_ns` covers the whole process, `peak_kib` is maximum RSS, and `lookup_ns` holds ID then reverse lookup time. Build modes are `full`, `no-fts` and `no-index`. In variant names, `base` is stock, `tc` is TCMalloc, `jem` is jemalloc, `ranges` is direct range lookup, `compact` is the sorted catalog and `checked` is the validating JSON prototype. Allocation counts and validation digests follow the timing rows. [Raw samples](samples.jsonl)
