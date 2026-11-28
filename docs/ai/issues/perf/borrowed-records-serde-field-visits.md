# Cost of field visits through the generic Serde reader

Performance issue from the borrowed-records implementation on `integration/borrowed-records`, commit `afb1751f1a`.

The full Musenalm workload uses the same resident records with both implementations. On the Apple M5, summed resident-scan search medians for the 16 queries increased from 235.22 ms at `2a0b878bc9` to 268.32 ms. The year equality scan increased from 0.428 ms to 0.900 ms and the numbering fraction scan from 33.616 ms to 43.299 ms. Ordered record identities, pages and all seven independent count anchors agree.

The original JSON reader could look up an object property by name. The new generic reader enumerates fields that Serde exposes and visits the selected child. This difference is visible in `model/record.rs` and `helpers/serde.rs`. The proportion of the measured overhead attributable to field enumeration, callback dispatch and repeated numeric formatting has not been isolated.

Reproduce with the release `bench_musenalm full` example on each revision. Compare each case's scan mode and search sink. The expected goal is to reduce field access overhead while retaining borrowed source records and identical query semantics. A future experiment could measure looking up several configured paths in one record visit or letting a loader supply direct field access. The implementation uses one shallow reader contract pending that measurement.
