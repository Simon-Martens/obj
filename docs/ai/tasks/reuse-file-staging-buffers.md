# Reuse file-staging buffers across files

On main at `4437a2c2b0`, each worker reuses its file-read buffer. Move the staging vector currently created inside each call to parse into the worker. For a million one-record files the target is one initial capacity growth per active worker.

## Change

- Give each worker one private staging object holding the existing private segment builder, the vector of pending records, and the vector of sealed segment pieces. Start the vectors empty and grow them on demand.
- On success, drain pending records into the output batch and append the sealed pieces. Preserve both worker vector capacities.
- On a recoverable parse or validation failure, clear both vectors before processing another file. Drop rejected records, strings, and private segments. Fatal errors and cancellation drop the worker and its staging object.
- Preserve file-atomic publication and the public API. Published segments own their catalog rows and indexes. Individual JSON values, field projections and text strings retain their existing allocation behavior.

## Verification

- In a test build, count staging-tail capacity growth across consecutive one-record files on one worker. Expect one growth on the first file and zero on subsequent files.
- On one worker, process a valid file, a file that fails after emitting 8,193 records, an empty file, and another valid file in that order. Check that both valid files are searchable, the empty file reports zero records, and the failed file contributes no normal records or ID matches.
- Run workspace tests, documentation tests, formatting and Clippy, including existing coverage for live snapshots, duplicate IDs and files spanning segment boundaries.

## Measurement

Use an integration/reuse-file-staging-buffers worktree. Compare release binaries on the M5 against the branch point, using Musenalm's 148,486 records and Amazon's million files. Use ten workers, identical settings, one warm-up per revision per fixture, and four alternating measured pairs per fixture. Record median build wall time, peak RSS and final record counts. Acceptance requires verified allocation reuse and correct publication and rollback. Report measured time and memory independently.
