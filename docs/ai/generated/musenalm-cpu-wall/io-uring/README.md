# Batching Musenalm file opens with io_uring on Linux

With all **16 loader workers**, the median full build took **685.0 ms using ordinary opens** and **680.4 ms submitting four opens at a time through io_uring**. Each won three of the six paired rounds. At 64 opens per batch the build took **722.7 ms**, slower than ordinary opens in all six rounds. A final 16-pair run at depth four measured a median saving of **3.4 ms per pair** (about 0.5%). The branch's ordinary loader uses the original, versioned file path. Commit `e07a99b4c2` reverted the filename-only experiment. [Measurements and validation](samples.json)

## Worker count and batch size

Medians in milliseconds over 148,486 warm JSON files and seven serial collection builds. Each build includes discovery, opening, metadata, reading, JSON parsing, and catalog construction. Field indexes and whole-record FTS are enabled as indicated.

| Opens per submission, 16 workers | Catalog, no indexes | Catalog and field postings | Catalog, postings and FTS |
|---|---:|---:|---:|
| Ordinary opens | 411.6 | 515.5 | 685.0 |
| 4 | 416.8 | 518.1 | 680.4 |
| 8 | 418.4 | 519.8 | 686.3 |
| 16 | 438.7 | 534.9 | 701.7 |
| 32 | 445.6 | 552.9 | 712.8 |
| 64 | 461.9 | 562.9 | 722.7 |

The ordinary full builds ranged from 673.1 to 693.7 ms. The four-open builds ranged from 675.7 to 690.0 ms. An independent rotation repeated the best observed batch size at three worker limits. Its process timer also included startup, collection destruction, and Tokio and ring teardown.

| Worker limit | Ordinary build, ms | Four-open build, ms | Ordinary whole process, ms | Four-open whole process, ms |
|---:|---:|---:|---:|---:|
| 1 | 3,827.5 | 3,833.0 | 3,976.6 | 3,975.9 |
| 8 | 840.6 | 833.1 | 1,008.1 | 1,000.1 |
| 16 | 687.0 | 682.1 | 866.5 | 869.2 |

A final check used only ordinary opens and four-open batches, with all 16 workers, full indexes, one warm-up per backend and 16 fresh processes per backend. Which backend ran first alternated by pair. The build medians were **687.2 ms ordinary** and **679.0 ms with io_uring**. Depth four won 10 of 16 pairs. Taking the difference within each pair and then the median gives **3.4 ms saved**. The equivalent whole-process paired saving was **1.8 ms**, with nine wins in 16 pairs.

### Small batches and forced asynchronous dispatch

A separate six-round rotation used 16 workers and all indexes. It included `IOSQE_ASYNC` as a control for explicitly sending every open through asynchronous kernel execution. Each row gives the median from the same rotation.

| Open strategy | Full build, ms |
|---|---:|
| Ordinary | 706.7 |
| Ring, one open | 728.1 |
| Ring, two opens | 692.2 |
| Ring, four opens | 689.1 |
| Ring, four opens with forced async | 760.8 |
| Ring, 64 opens with forced async | 760.3 |

Four opens finished ahead of ordinary opens in five of six rounds in this series. Forcing asynchronous dispatch increased elapsed time in every round. Set `PROFILE_FORCE_ASYNC=1` when running the build script with a new output directory to compile this control.

## What reached the kernel

Each ingestion worker keeps an ordered queue of open results. On refill, its Tokio blocking thread submits a batch of independent `IORING_OP_OPENAT` requests and waits for the batch. One ring belongs to each issuing blocking thread and is reused across batches. Each completion carries the file's slot, so the original path order survives out-of-order completions. Workers retain already opened handles across byte-window boundaries. The original loader then observes metadata, reads the file, closes it and builds the catalog and indexes. Only opens are queued on the ring. This experiment waits for each whole batch before consuming it. [Worker integration](open-batch.patch) · [liburing shim](open_batch.c) · [liburing OPENAT reference](https://man7.org/linux/man-pages/man3/io_uring_prep_openat.3.html)

Separate `strace -ff` runs captured a full build with the 16-worker limit. Counts below span all threads and include process and runtime setup.

| Observed calls or submissions | Ordinary | Four opens | 64 opens |
|---|---:|---:|---:|
| Ordinary `openat` calls | 148,614 | 129 | 128 |
| `io_uring_enter` calls | 0 | 37,148 | 2,370 |
| Open requests submitted via the ring | 0 | 148,486 | 148,486 |
| `statx` calls | 148,583 | 148,583 | 148,583 |
| Distinct threads that submitted opens during the process | 0 | 23 | 17 |

A Tokio blocking pool can use different threads across successive batches even with at most 16 concurrent ingestion workers. At depth 64, 2,282 submissions contained 64 opens each. Smaller submissions cover group tails and small collections. Batching eliminated nearly all userspace `openat` calls, but the kernel still had to resolve and open every path.

## Validation and reproduction

The ordinary and four-open builds matched on all 150 file-backed Musenalm queries, including counts and all **6,153 ordered result rows** (path, ID, ordinal and byte range). Each verification process also walked the catalogs, checked file length and modification time against the fixture, validated both lookup directions, and accounted for **193,297,230 bytes**. Q020 and Q027 had the previously documented prototype count differences on both backends. The restored branch and the experimental build passed workspace all-target tests and doc tests. The experimental tests also ran at depth 64, including the oversized-input, error, stale-file and file-order cases. [Verification instrumentation](parity.patch)

Tested on a Ryzen 7 5700G (8 cores, 16 logical CPUs), Fedora 44, kernel 7.2.13, Rust 1.100.1 and liburing 2.13. The checked-in fixture was on Btrfs over LUKS on a Samsung 980 PRO. The temporary build directory used a symlink to that fixture. Runs used warm filesystem caches and release binaries with debug information. The depth, worker and forced-async sweeps warmed every configuration once, then rotated the starting position through six fresh-process rounds. Each timed process verified the seven record counts in the surrounding harness. The fixture-wide metadata and query checks, tests, and syscall traces ran outside the timing series.

From the repository root, with the system liburing development headers, a C compiler, and the locked Cargo dependencies available, run the following. The build script creates the supplied output directory and builds both backends from the reverted source revision. This host used the installed liburing runtime and the matching Fedora liburing-devel headers unpacked locally, with `CPATH` pointing to their `usr/include`. The ring uses single-issuer and deferred-task-run flags. Ring setup or transport failures end the experimental run. Per-file open errors stay associated with their input position.

```sh
docs/ai/generated/musenalm-cpu-wall/io-uring/build.sh /tmp/obj-open-test
cd /tmp/obj-open-test
PROFILE_WORKERS=16 ./baseline full
PROFILE_WORKERS=16 PROFILE_OPEN_BATCH=4 ./ring full
PROFILE_WORKERS=16 PROFILE_OPEN_BATCH=64 ./ring no-index
PROFILE_OPEN_BATCH=4 ./query-ring
./query-baseline
```

Use `no-fts` for field postings only. The direct driver times the interval from immediately before the first collection through completion of the seventh, with all indexes resident. Whole-process times were measured around the child process in the harness. The experimental implementation and its build inputs are confined to this report directory. [Build script](build.sh)
