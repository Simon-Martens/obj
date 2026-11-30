# Repair `core-review-fixes-ii` Serde Hot-Path Regression

Fix the hot-path Serde traversal regression found during review of `integration/core-review-fixes-ii` (`4a612234b9`):

- In `bench_slot_intersections` (pinned to one CPU core with `taskset -c 0`), `integration/core-review-fixes-ii` regressed vs `main` (`78a6391b68`):
  - `build_seconds`: `0.0184 s -> 0.0218 s` (**+18.1%**)
  - `dense text then sparse`: `1,595.1 µs -> 2,808.9 µs` (**+76.1%**; `+54.7%` in the original report)
  - `dense then selective text`: `95.8 µs -> 131.8 µs` (**+37.5%**; `+34.1%` in the original report)
  - `sparse then dense text`: `3.44 µs -> 3.82 µs` (**+11.1%**)
- In `bench_musenalm_json`, `Q005` regressed `+14.2%`.
- In `bench_file_ingestion`, `packed 1w scan Bytes` showed `+13.4%` (`925 -> 1,049 µs`), which must also be re-checked with fixed CPU affinity.

## Workflow and branch rules

- Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`. Never write to `docs/human/`.
- **Reuse the existing integration branch and worktree:** `integration/core-review-fixes-ii` at `/home/simon/source/obj-integration-core-review-fixes-ii` (currently at `4a612234b9`). Do **not** create a second `integration/` branch.
- Do not modify `docs/ai/done/core-review-fixes-II.md`. When complete, move this repair task document to `docs/ai/done/core-review-fixes-ii-repair.md` with its own `## Implementation report`, commit, and push on `integration/core-review-fixes-ii`.
- Never commit or push to `main`.

---

## Root cause

1. **Spurious `ControlFlow::Break(())` on single-event scalar reads forces `Err(AdapterError::Stop)` unwinds on every map key, decimal, and scalar:**
   - `crates/core/src/helpers/serde.rs` (`map_key`, line 342) unconditionally returns `Ok(Break(()))` after reading every map key, even when `emit(name)` returned `Continue(())`. Because `send()` translates `Break(())` to `Err(AdapterError::Stop)`, every single key of every `serde_json::Value::Object` unwinds an `Err(AdapterError::Stop)` through `send -> serialize_str -> String::serialize -> finish_read`.
   - `crates/core/src/helpers/serde.rs` (`SerializeStruct::serialize_field`, `Mode::Decimal`, line 393) does the same on every decimal token inside `v.read(...)`.
   - `crates/core/src/storage/walk.rs` (`Walker::visit` scalar arm, line 196) returns `Ok(Break(()))` on every scalar value during `Collection::build`.
   - `crates/core/src/model/record.rs` (`any_span`, line 97), `crates/core/src/query/predicate.rs` (`visit_leaf`, line 412), `crates/core/src/model/mod.rs` (`ScalarKey::from_value`, line 52), and `crates/core/src/query/sort.rs` (`rank` line 97, `text` line 112) also return `Break(())` on scalar events that are already the sole event of their `Record::read` call.
   - `Break(())` is only useful on **container** events (`Event::Array`, `Event::Object`, `Event::Element`, `Event::Field`) where remaining children can actually be skipped.

2. **`AdapterError` embeds a 40-byte `Error` inline on every `Serializer` return path:**
   - `crates/core/src/helpers/serde.rs` defines `enum AdapterError { Stop, Message(String), Record(Error) }`. Because `crate::Error` is 40 bytes (`FilterSyntax { usize, String }`), every `Serializer` method returns a 40–48 byte `AdapterResult` via stack `sret`, and every `Err(AdapterError::Stop)` copies, matches, and runs `drop_in_place::<AdapterError>` across every frame on the stop path.
   - `AdapterError::Message(message)` is always converted into `Error::Reader(message)` in `finish_read`, so boxing the cold error payload into `Option<Box<Error>>` shrinks `AdapterError` to pointer size (8 bytes) and keeps `AdapterResult<()>` in registers.

---

## 1. Shrink `AdapterError` to pointer size and remove scalar `Break(())` in `helpers/serde.rs`

**Location:** `crates/core/src/helpers/serde.rs`

1. Replace `enum AdapterError` with a pointer-sized wrapper over `Option<Box<Error>>` (where `None` represents `ControlFlow::Break(())` and `Some(Box<Error>)` holds a cold error), and assert its size at compile time:
   ```rust
   /// Keeps the original visitor error while Serde drives the reader.
   /// `None` represents a normal early stop requested by `ControlFlow::Break(())`.
   #[derive(Debug)]
   struct AdapterError(Option<Box<Error>>);

   const _: () = assert!(std::mem::size_of::<AdapterError>() == std::mem::size_of::<usize>());

   impl AdapterError {
       const STOP: Self = Self(None);

       fn message(message: impl Into<String>) -> Self {
           Self(Some(Box::new(Error::Reader(message.into()))))
       }
   }
   ```
   Update the trait impls and helpers accordingly:
   ```rust
   impl fmt::Display for AdapterError {
       fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
           match &self.0 {
               None => f.write_str("visitor stopped"),
               Some(error) => error.fmt(f),
           }
       }
   }

   impl std::error::Error for AdapterError {}

   impl serde::ser::Error for AdapterError {
       fn custom<T: fmt::Display>(message: T) -> Self {
           Self::message(message.to_string())
       }
   }

   impl From<Error> for AdapterError {
       fn from(error: Error) -> Self {
           Self(Some(Box::new(error)))
       }
   }

   fn visitor_result(flow: ControlFlow<()>) -> AdapterResult {
       match flow {
           Continue(()) => Ok(()),
           Break(()) => Err(AdapterError::STOP),
       }
   }

   fn finish_read(result: AdapterResult) -> Result<(), Error> {
       match result {
           Ok(()) | Err(AdapterError(None)) => Ok(()),
           Err(AdapterError(Some(error))) => Err(*error),
       }
   }
   ```
   Update the three `AdapterError::Message(...)` call sites (`Reader::float`, `SerializeMap::serialize_value`, `SerializeMap::end`) to call `AdapterError::message(...)`.

2. In `map_key` (line 342), return `Ok(Continue(()))` instead of `Ok(Break(()))`:
   ```rust
   flow = emit(name)?;
   Ok(Continue(()))
   ```
   (A container key already errors in the `_` arm before reaching this line; scalar keys emit one event and complete cleanly without triggering `AdapterError::STOP`. If `emit(name)` returned `Break(())`, `visitor_result(flow)` still returns `Err(AdapterError::STOP)` to stop the enclosing `SerializeMap`.)

3. In `SerializeStruct::serialize_field` (`Mode::Decimal`, line 393), return `Ok(Continue(()))` instead of `Ok(Break(()))`:
   ```rust
   flow = (self.emit)(Event::Number(number))?;
   Ok(Continue(()))
   ```
   (`return visitor_result(flow)` still returns `Err(AdapterError::STOP)` to the decimal struct serializer whenever the outer visitor returned `Break(())`, so `stopping_a_decimal_ends_its_serializer_and_allows_the_parent_to_continue` continues to pass.)

---

## 2. Only return `ControlFlow::Break(())` on container events across internal visitors

Remove unnecessary `Break(())` returns on scalar events (which emit only one event and never have sibling events to skip):

1. **`crates/core/src/storage/walk.rs`** (`Walker::visit`, lines 194–197):
   ```rust
   scalar => {
       self.index_scalar(active.clone(), scalar)?;
   }
   ```
   (Falls through to `Ok(Continue(()))`. Container stops on lines 171 and 181 remain `return Ok(Break(()))`.)

2. **`crates/core/src/model/record.rs`** (`any_span`, lines 90–99):
   Only return `Break(())` when a match is found inside `Event::Field(_, child) | Event::Element(child)`:
   ```rust
   let mut found = false;
   record.read(&mut |event| {
       match event {
           Event::Text(span) | Event::Number(span) => {
               found = visit(span);
           }
           Event::Field(_, child) | Event::Element(child) => {
               if any_span(child, depth + 1, visit)? {
                   found = true;
                   return Ok(Break(()));
               }
           }
           _ => {}
       }
       Ok(Continue(()))
   })?;
   Ok(found)
   ```

3. **`crates/core/src/query/predicate.rs`** (`visit_leaf`, lines 409–413):
   ```rust
   scalar => {
       state.count += 1;
       emit(row, Some(scalar), scope)?;
       Ok(Continue(()))
   }
   ```
   (Container header stops on lines 402 and 406 remain `Ok(Break(()))`.)

4. **`crates/core/src/model/mod.rs`** (`ScalarKey::from_value`, lines 50–53):
   Only break after observing the first child of a container:
   ```rust
   Ok(match event {
       Event::Element(_) | Event::Field(_, _) => Break(()),
       _ => Continue(()),
   })
   ```

5. **`crates/core/src/query/sort.rs`** (`rank` line 97 and `text` line 112):
   - In `rank`, non-scalar events already return `Err(Error::ContainerSortKey { .. })`, so line 97 only executes for scalars. Return `Ok(Continue(()))` instead of `Ok(Break(()))`.
   - In `text`, `Event::Text` is a scalar. Return `Ok(Continue(()))` instead of `Ok(Break(()))`.
   - Update the import on line 3 from `ops::ControlFlow::Break` to `ops::ControlFlow::Continue`.

*(Keep `Literal::equals_at` in `crates/core/src/model/literal.rs` unchanged—it intentionally returns `Break(())` on mismatch, including malformed duplicate-event test readers.)*

---

## 3. Re-benchmark against `main` (`78a6391b68`) and verify no regression remains

Run apples-to-apples release benchmarks comparing `main` (`78a6391b68`) and the repaired `integration/core-review-fixes-ii` under fixed CPU affinity (`taskset -c 0` for single-threaded benchmarks; alternating runs if needed to rule out thermal/frequency drift):

1. `bench_slot_intersections`:
   - `build_seconds` must be at parity with or faster than `main`.
   - `dense text then sparse`, `dense then selective text`, and `sparse then dense text` must show no regression vs `main` (and `dense text then sparse` should now be faster than `main` because skipping `"x"` and `"y"` actually saves work).
2. `bench_file_ingestion` (`--features file-ingestion`):
   - Re-check `packed 1w scan Bytes` and all other rows under fixed CPU affinity (`taskset -c 0` for 1w rows, full-machine alternating runs for 4w rows) to confirm there is no genuine regression vs `main`.
3. `bench_musenalm_json`:
   - Re-run against `main` (`78a6391b68`) with identical schemas and check `Q005`, `Q150`, full query pass, and build times.

**If any material regression (> 5% reproducible across alternating runs) remains after Sections 1 and 2:** stop and investigate the remaining hot-path cause (e.g., check whether `map_key` or `send`/`finish_read` inlining, `ControlFlow` dispatch, or `Result<ControlFlow<()>, Error>` size is still causing extra work) and fix it before completing this task.

---

## Validation and Completion

1. `cargo fmt --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
4. `cargo test --workspace`
5. `cargo test --workspace --all-features`
6. `cargo test -p obj-core --lib`
7. Confirm every modified production function in `crates/core/src` stays `<= 70` lines and `<= 100` chars per line.
8. Record the alternating release benchmark results (`main` vs repaired `integration/core-review-fixes-ii`) for `bench_slot_intersections`, `bench_file_ingestion`, and `bench_musenalm_json` in the implementation report.
9. Move this task document to `docs/ai/done/core-review-fixes-ii-repair.md`, append `## Implementation report`, commit, and push on `integration/core-review-fixes-ii`.

## Implementation report

Completed the `core-review-fixes-ii-repair` follow-up on 2026-11-30 in the existing
`integration/core-review-fixes-ii` worktree. The repair starts at `4a612234b9`.
The performance baseline is `main` at `78a6391b68`.

### Implementation and investigation

- The Serde adapter represents an early stop with a null pointer and allocates only for
  actual errors. A compile-time assertion checks the adapter error is one pointer wide.
  A reader still returns the original visitor error to its caller.
- Serde keys and arbitrary-precision decimal tokens finish their scalar reads directly
  and propagate the enclosing visitor's stop to the map or decimal struct. Scalar indexing,
  predicates, sort keys, and text verification now continue after the single scalar event.
  A matching descendant can still stop its container, and a shape probe can stop after its
  first child. Literal mismatch handling retains its malformed-reader coverage.
- The scalar and error changes alone still left the dense-text-then-sparse probe roughly
  50% slower in the first CPU-0 comparison. Inspection of the linked release executable
  showed out-of-line `send` and `finish_read` calls. Allowing downstream Serde
  instantiations to inline the reader, event delivery, and stop conversion, and marking
  error boxing cold, removed the remaining dense-text slowdown.

### Verification

Ran `cargo fmt --check`, strict Clippy for all workspace targets with both default and all
features, and strict Clippy for core alone. Both workspace test configurations passed
138 core tests, 6 loader tests, and 5 doctests each. The core-only library run passed 106.
Checked all modified production functions against the 70-line and 100-column limits.

### Release benchmarks

Compared the saved release binaries for the specified main commit with fresh repair
binaries on the same Intel Core i9-13900K using rustc 1.100.0. Both revisions used
the same lockfile, release options, benchmark sources and Musenalm fixture paths.

```sh
cargo build --locked --release --features file-ingestion --example bench_file_ingestion --example bench_slot_intersections
cargo build --locked --release -p obj-loader-json --example bench_musenalm_json
```

Each benchmark had a warm-up pair. The execution order within each subsequent pair
alternated. The slot benchmark used CPU 0 and 24 measured pairs. The file benchmark used
32 measured pairs for each affinity, retaining the single-worker rows from CPU 0 and the
four-worker rows from unrestricted runs. File rows use the median of each invocation's
three internal samples, then the median across invocations. Musenalm used 12 measured
pairs on CPUs 0,2,4,6,8,10,12,14, one thread per performance core. Its build time sums
the seven collection wall times. Slot and file timings are in microseconds except where
marked. All Musenalm timings are in milliseconds. Negative changes are faster.

| Measurement | Main | Repaired | Change |
| --- | ---: | ---: | ---: |
| Slot build (ms) | 18.562 | 18.714 | +0.8% |
| sparse/sparse | 0.808 | 0.767 | -5.1% |
| sparse/dense | 0.733 | 0.695 | -5.2% |
| dense/sparse | 0.823 | 0.752 | -8.6% |
| dense/dense | 1.269 | 1.143 | -9.9% |
| sparse then dense text | 3.459 | 3.236 | -6.4% |
| sparse then selective text | 2.571 | 2.546 | -1.0% |
| dense text then sparse | 1629.563 | 1317.878 | -19.1% |
| dense then selective text | 97.304 | 83.942 | -13.7% |
| field OR and subtraction | 2.001 | 1.898 | -5.1% |
| packed 1w build | 1788.000 | 1738.500 | -2.8% |
| packed 1w scan Locator | 664.000 | 678.000 | +2.1% |
| packed 1w scan Bytes | 942.000 | 961.500 | +2.1% |
| packed 1w all Bytes | 459.500 | 467.000 | +1.6% |
| separate 1w build | 10159.000 | 10106.500 | -0.5% |
| separate 1w scan Locator | 4199.000 | 4249.500 | +1.2% |
| separate 1w scan Bytes | 4410.500 | 4443.500 | +0.7% |
| separate 1w all Bytes | 3858.000 | 3890.500 | +0.8% |
| packed 4w build | 1579.000 | 1531.000 | -3.0% |
| packed 4w scan Locator | 359.000 | 348.000 | -3.1% |
| packed 4w scan Bytes | 561.500 | 549.000 | -2.2% |
| packed 4w all Bytes | 484.000 | 487.000 | +0.6% |
| separate 4w build | 5154.000 | 5032.000 | -2.4% |
| separate 4w scan Locator | 2429.000 | 2547.500 | +4.9% |
| separate 4w scan Bytes | 2653.000 | 2733.500 | +3.0% |
| separate 4w all Bytes | 4971.500 | 5472.500 | +10.1% |
| Musenalm build, seven collections (ms) | 445.648 | 442.518 | -0.7% |
| query_pass_ms | 3193.297 | 3165.237 | -0.9% |
| total_ms | 3633.839 | 3608.554 | -0.7% |
| Q005 | 6.585 | 6.621 | +0.5% |
| Q150 | 1.604 | 1.223 | -23.8% |

Across the measured Musenalm runs, all 150 match, emitted, and candidate counts agreed
between revisions on the same 148,486 records. All page-size checks passed. Both revisions
retain the historical manifest differences for Q020 (165 versus 163) and Q027 (2,114
versus 215). The slot table uses a fresh CPU-0 series after the other benchmarks finished.
An earlier series had unstable short-query timings while a preliminary run was winding down.

### Four-worker file timing follow-up

The unrestricted separate-file all-bytes row rose 10.1% in the first series. That path
reads the page through a single delivery reader. To check repeatability, ran 32 further
alternating pairs unrestricted, and another 32 on four physical performance cores
(CPUs 0,2,4,6). The all-bytes difference reversed to −0.9% unrestricted and was +1.0%
on fixed cores. The two separate-file scan routes varied with affinity. The unrestricted
repeat measured +6.6% for locators and +5.7% for bytes, compared with +4.9% and +3.0%
in the first series. Both differences were below 1% in magnitude on fixed cores.
Unrestricted four-worker latency remains variable on this hybrid CPU.

| Repeat, unrestricted (µs) | Main | Repaired | Change |
| --- | ---: | ---: | ---: |
| packed 4w build | 1506.500 | 1503.500 | -0.2% |
| packed 4w scan Locator | 342.500 | 346.000 | +1.0% |
| packed 4w scan Bytes | 542.000 | 534.000 | -1.5% |
| packed 4w all Bytes | 465.000 | 476.000 | +2.4% |
| separate 4w build | 4915.000 | 5052.000 | +2.8% |
| separate 4w scan Locator | 2439.500 | 2600.500 | +6.6% |
| separate 4w scan Bytes | 2641.500 | 2792.500 | +5.7% |
| separate 4w all Bytes | 5360.500 | 5312.000 | -0.9% |

| Repeat, four fixed cores (µs) | Main | Repaired | Change |
| --- | ---: | ---: | ---: |
| packed 4w build | 1428.000 | 1401.000 | -1.9% |
| packed 4w scan Locator | 354.000 | 344.500 | -2.7% |
| packed 4w scan Bytes | 570.500 | 545.000 | -4.5% |
| packed 4w all Bytes | 320.000 | 324.000 | +1.2% |
| separate 4w build | 4507.500 | 4460.500 | -1.0% |
| separate 4w scan Locator | 2397.500 | 2409.000 | +0.5% |
| separate 4w scan Bytes | 2561.000 | 2551.500 | -0.4% |
| separate 4w all Bytes | 3948.000 | 3987.500 | +1.0% |

Implementation commit `d69156461c` was pushed to the existing integration branch.
No subtask worktrees were created. The integration worktree remains available at
`/home/simon/source/obj-integration-core-review-fixes-ii` for merge review.
