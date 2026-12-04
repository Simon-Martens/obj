//! Publication is serialized briefly; parsing, reads and index sealing run outside the lock.
use super::{catalog::*, failure::FailedFile, *};
use std::{
    sync::{
        Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

static NEXT_COLLECTION_UID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generate a non-zero per-collection lineage UID unique across builds in the same or separate
/// runs.
pub(super) fn next_collection_uid() -> u64 {
    let seq = NEXT_COLLECTION_UID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mixed =
        (nanos ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let uid = (mixed ^ (mixed >> 31)) | 1;
    assert_ne!(uid, 0);
    uid
}

/// Completion state of a [`LiveBuild`] or [`FileCollection`] snapshot.
///
/// A failed or cancelled build retains all segments and file diagnostics published prior to
/// stopping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildState {
    /// Discovery and worker ingestion are still running.
    Building,
    /// All discovered files were processed and final ordering was published.
    Complete,
    /// A fatal error terminated ingestion (individual malformed files are instead recorded as
    /// [`FailedFile`] entries).
    Failed(Error),
    /// Ingestion was cancelled via [`LiveBuild::cancel`] or dropping the session.
    Cancelled,
}

/// Status of a discovered file at a particular [`LiveBuild`] or snapshot revision.
#[derive(Debug, Clone)]
pub enum FileStatus {
    /// Metadata is available. Reading, parsing, or publication is still in progress.
    Parsing,
    /// The file is published, with this many searchable records (possibly zero).
    Indexed(usize),
    /// The file failed to open, read, or index. The diagnostic describes the failure.
    Failed(FailedFile),
}

/// One file-list entry reported by [`LiveBuild::changes_since`] and [`FileCollection::files`].
///
/// `handle` remains stable across revisions for the lifetime of the build session.
#[derive(Debug, Clone)]
pub struct FileEntry {
    /// Stable integer handle identifying this source file within the session.
    pub handle: usize,
    /// Path of the discovered source file.
    pub path: Arc<Path>,
    /// Captured OS metadata once the file has been opened.
    pub version: Option<FileVersion>,
    /// Current ingestion status of this file at the reported revision.
    pub status: FileStatus,
}

/// Incremental file-status diff returned by [`LiveBuild::changes_since`].
///
/// Callers can store `revision` and pass it back on the next notification to coalesce updates
/// without re-scanning every file.
#[derive(Debug, Clone)]
pub struct FileChanges {
    /// Latest publication revision reflected in `state` and `files`.
    pub revision: u64,
    /// Overall build state at `revision`.
    pub state: BuildState,
    /// Deduplicated file entries whose status changed after the requested revision (or all
    /// visible files when `since == 0`).
    pub files: Vec<FileEntry>,
}

/// Lightweight progress counters returned by [`LiveBuild::progress`] without copying file rows.
#[derive(Debug, Clone)]
pub struct BuildProgress {
    /// Current publication revision.
    pub revision: u64,
    /// Current build state.
    pub state: BuildState,
    /// Number of discovered files opened or failed so far.
    pub visible_files: usize,
    /// Number of files recorded as failed so far.
    pub failed_files: usize,
    /// Number of sealed segments published so far.
    pub segments: usize,
    /// Total records published across all sealed segments so far.
    pub records: usize,
}

/// One sealed segment ready for publication: heap-resident or already spilled to disk.
pub(super) enum PublishedSegment {
    InMemory(Arc<Segment>),
    Spilled(super::persist::SpilledSegment),
}

/// Mutable append-only publication log guarded by the session mutex.
pub(super) struct State {
    pub(super) visible_files: usize,
    pub revision: u64,
    pub next_segment_id: u64,
    pub collection_uid: u64,
    pub state: BuildState,
    pub completed_at: Option<SystemTime>,
    pub files: FileTable,
    pub(super) final_bases: Option<Arc<FileOrder>>,
    pub(super) spilled_segments: Vec<(u64, u32)>,
    pub(super) spilled_id_index: Vec<(u64, u32)>,
    pub chunks: Vec<Arc<Segment>>,
    pub ranges: Vec<SegmentRange>,
    pub failures: Vec<FailedFile>,
    pub(super) changes: Vec<(u64, usize)>,
}

/// Shared state owned by the session and its supervised workers.
pub(super) struct Publisher {
    pub(super) seen: Mutex<crate::storage::paths::SeenPathTrie>,
    /// A consumed session without receivers and internal delta builds have no change-log readers.
    pub(super) unobserved: AtomicBool,
    pub state: Mutex<State>,
    pub routes: Arc<RwLock<Routes>>,
    pub notify: watch::Sender<u64>,
    pub settings: Settings,
    pub options: BuildOptions,
    pub(super) spill: Option<Arc<super::persist::SegmentSpillSink>>,
    pub(super) cancel: crate::CancelToken,
    pub mapped: bool,
    pub path_order: bool,
}

impl Publisher {
    pub fn new(settings: Settings, options: BuildOptions, mapped: bool, path_order: bool) -> Self {
        Self {
            seen: Default::default(),
            unobserved: AtomicBool::new(false),
            state: Mutex::new(State {
                revision: 0,
                next_segment_id: 1,
                collection_uid: next_collection_uid(),
                visible_files: 0,
                state: BuildState::Building,
                completed_at: None,
                files: FileTable::default(),
                final_bases: None,
                spilled_segments: vec![],
                spilled_id_index: vec![],
                chunks: vec![],
                ranges: vec![],
                failures: vec![],
                changes: vec![],
            }),
            routes: Default::default(),
            notify: watch::channel(0).0,
            settings,
            options,
            spill: None,
            cancel: crate::CancelToken::none(),
            mapped,
            path_order,
        }
    }

    pub(super) fn new_spilled(
        settings: Settings,
        options: BuildOptions,
        path_order: bool,
        collection_uid: u64,
        sink: Arc<super::persist::SegmentSpillSink>,
        cancel: crate::CancelToken,
    ) -> Self {
        let mut publisher = Self::new(settings, options, false, path_order);
        publisher.state.get_mut().unwrap().collection_uid = collection_uid;
        publisher.spill = Some(sink);
        publisher.cancel = cancel;
        *publisher.unobserved.get_mut() = true;
        publisher
    }

    fn advance(&self, state: &mut State, files: impl IntoIterator<Item = usize>) {
        assert!(state.visible_files <= state.files.len());
        assert!(state.revision < u64::MAX);
        state.revision += 1;
        if !self.unobserved.load(Ordering::Relaxed) {
            state
                .changes
                .extend(files.into_iter().map(|file| (state.revision, file)));
        }
        if self.unobserved.load(Ordering::Relaxed) {
            debug_assert!(state.changes.is_empty());
        }
        if self.notify.receiver_count() > 0 {
            self.notify.send_replace(state.revision);
        }
    }

    pub fn register(&self, paths: Vec<PathBuf>) -> Result<Vec<(usize, Arc<Path>)>, Error> {
        self.cancel.check()?;
        let mut state = self.state.lock().unwrap();
        if state.state != BuildState::Building {
            return Err(Error::Cancelled);
        }
        let mut routes = self.routes.write().unwrap();
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let path: Arc<Path> = path.into();
            let id = state.files.len();
            let std::collections::hash_map::Entry::Vacant(entry) = routes.paths.entry(path.clone())
            else {
                return Err(Error::Reader(format!(
                    "duplicate source path {}",
                    path.display()
                )));
            };
            entry.insert(id);
            state.files.push(Source::new(path.clone()));
            out.push((id, path));
        }
        Ok(out)
    }

    pub fn opened(&self, files: impl Iterator<Item = (usize, FileVersion)>) -> Result<(), Error> {
        self.cancel.check()?;
        let mut state = self.state.lock().unwrap();
        if state.state != BuildState::Building {
            return Err(Error::Cancelled);
        }
        // Keep one revision per file even when an unobserved build amortizes locking.
        assert!(state.visible_files <= state.files.len());
        let observed = !self.unobserved.load(Ordering::Relaxed);
        for (file, version) in files {
            assert!(state.revision < u64::MAX);
            let revision = state.revision + 1;
            let source = state.files.delta_source(file);
            source.version.set(version).unwrap();
            source.opened.set(revision).unwrap();
            state.visible_files += 1;
            state.revision = revision;
            if observed {
                state.changes.push((revision, file));
            }
        }
        if self.unobserved.load(Ordering::Relaxed) {
            debug_assert!(state.changes.is_empty());
        }
        if self.notify.receiver_count() > 0 {
            self.notify.send_replace(state.revision);
        }
        Ok(())
    }

    pub fn failed(&self, file: usize, error: FailedFile) {
        let mut state = self.state.lock().unwrap();
        if state.state != BuildState::Building {
            return;
        }
        if state.files.delta_source(file).opened.get().is_none() {
            state.visible_files += 1;
        }
        state
            .files
            .delta_source(file)
            .failure
            .set(Box::new((state.revision + 1, error.clone())))
            .unwrap();
        state.failures.push(error);
        self.advance(&mut state, [file]);
    }

    pub fn publish(
        &self,
        segments: Vec<PublishedSegment>,
        files: Vec<FileExtent>,
    ) -> Result<(), Error> {
        self.cancel.check()?;
        let mut state = self.state.lock().unwrap();
        if state.state != BuildState::Building {
            return Err(Error::Cancelled);
        }
        u32::try_from(
            state
                .ranges
                .len()
                .checked_add(segments.len())
                .ok_or(Error::TooManySegments)?,
        )
        .map_err(|_| Error::TooManySegments)?;
        let revision = state.revision + 1;
        let first = state.ranges.last().map_or(0, |range| range.ordinals().end);
        let mut next_row = first;
        if self.spill.is_some() {
            for item in segments {
                let PublishedSegment::Spilled(segment) = item else {
                    unreachable!()
                };
                assert_eq!(segment.row_hashes.len(), segment.count as usize);
                state.spilled_id_index.reserve(segment.row_hashes.len());
                for hash in segment.row_hashes {
                    let physical = u32::try_from(next_row)
                        .map_err(|_| Error::Storage("record count exceeds u32".into()))?;
                    state.spilled_id_index.push((hash, physical));
                    next_row += 1;
                }
                state
                    .spilled_segments
                    .push((segment.disk_id, segment.count));
                segmentation::append(&mut state.ranges, segment.count)?;
            }
        } else {
            let mut routes = self.routes.write().unwrap();
            for item in segments {
                let PublishedSegment::InMemory(mut segment) = item else {
                    unreachable!()
                };
                assert_eq!(segment.rows.len(), segment.indexes.count as usize);
                segment.rows.index_into(&mut routes, next_row);
                next_row += segment.indexes.count as usize;
                let disk_id = state.next_segment_id;
                state.next_segment_id += 1;
                Arc::get_mut(&mut segment)
                    .expect("freshly sealed segment has one owner")
                    .disk_id = disk_id;
                assert!(segment.disk_id > 0);
                segmentation::append(&mut state.ranges, segment.indexes.count)?;
                state.chunks.push(segment);
            }
        }
        let observed = !self.unobserved.load(Ordering::Relaxed);
        let changed =
            record_file_placements(&mut state, files, first, next_row, revision, observed);
        self.advance(&mut state, changed);
        Ok(())
    }

    pub fn end(&self, status: BuildState) {
        // Sort outside the publication lock, so the GUI can query during final ordering.
        let bases = if status == BuildState::Complete {
            let files = self.state.lock().unwrap().files.clone();
            Some(files.order(u64::MAX, self.path_order))
        } else {
            None
        };
        let completed_at = (status == BuildState::Complete).then(SystemTime::now);
        let mut state = self.state.lock().unwrap();
        if state.state == BuildState::Building {
            state.state = status;
            state.completed_at = completed_at;
            state.final_bases = bases;
            self.advance(&mut state, []);
        }
    }

    fn changes(&self, since: u64) -> FileChanges {
        let (revision, state, table, ids) = {
            let state = self.state.lock().unwrap();
            let start = state
                .changes
                .partition_point(|&(revision, _)| revision <= since);
            let ids = (since != 0).then(|| {
                state.changes[start..]
                    .iter()
                    .map(|&(_, id)| id)
                    .collect::<Vec<_>>()
            });
            (
                state.revision,
                state.state.clone(),
                state.files.clone(),
                ids,
            )
        };
        let files = if let Some(ids) = ids {
            let mut seen = std::collections::HashSet::new();
            ids.into_iter()
                .filter(|id| seen.insert(*id))
                .filter_map(|i| table.delta_source(i).entry(i, revision))
                .collect()
        } else {
            (0..table.len())
                .filter_map(|i| table.delta_source(i).entry(i, revision))
                .collect()
        };
        FileChanges {
            revision,
            state,
            files,
        }
    }

    pub fn snapshot<L: FileLoader>(&self, loader: Arc<L>) -> FileCollection<L> {
        let (sources, revision, next_segment_id, collection_uid, state, saved_at, failures, bases) = {
            let st = self.state.lock().unwrap();
            let sources = Sources::new(
                st.files.clone(),
                st.chunks.clone(),
                st.ranges.clone(),
                self.mapped,
            );
            (
                sources,
                st.revision,
                st.next_segment_id,
                st.collection_uid,
                st.state.clone(),
                st.completed_at,
                st.failures.clone(),
                st.final_bases.clone(),
            )
        };
        let indexes = SegmentIndexes::assemble(
            self.settings.clone(),
            sources.chunks.iter().map(|s| s.indexes.clone()).collect(),
            None,
        );
        let segments = sources.ranges.clone();
        let tombstones = tombstones::Tombstones::new(segments.len());
        let (seen_paths, seen_relations) = {
            let seen = self.seen.lock().unwrap();
            (seen.to_paths().into(), seen.to_relations().into())
        };
        FileCollection {
            name: None,
            path_root: None,
            workers: self.options.workers(usize::MAX).max(1),
            loader,
            settings: self.settings.clone(),
            options: self.options,
            indexes,
            segments,
            state,
            failures,
            catalog: Arc::new(FileCatalog {
                has_duplicate_ids: false,
                seen_paths,
                seen_relations,
                sources,
                routes: self.routes.clone(),
                path_order: self.path_order,
                revision,
                source_revision: revision,
                next_segment_id,
                collection_uid,
                saved_at,
                bases: bases.map(OnceLock::from).unwrap_or_default(),
                tombstones,
            }),
        }
    }
}

/// Live build. Drop or cancel the session to stop outstanding discovery and workers.
pub struct LiveBuild<L: FileLoader> {
    publisher: Arc<Publisher>,
    loader: Arc<L>,
    task: tokio::task::JoinHandle<()>,
}

impl<L: FileLoader> LiveBuild<L> {
    pub(super) fn start(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        mapped: bool,
    ) -> Result<Self, Error> {
        crate::collection::validate_settings(&settings)?;
        loader.validate_custom_fts(&settings.fts_indexes)?;
        let segment_records = options.resolve_segment_records()?;
        let segment_bytes = options.resolve_segment_bytes()?;
        assert!(segment_records > 0);
        assert!(segment_bytes > 0);
        let publisher = Arc::new(Publisher::new(
            settings,
            options,
            mapped,
            loader.path_order(),
        ));
        let loader = Arc::new(loader);
        let task_publisher = publisher.clone();
        let task_loader = loader.clone();
        let task = tokio::spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            jobs.spawn(super::build::run(
                task_loader,
                task_publisher.clone(),
                (segment_records, segment_bytes),
            ));
            let result = jobs.join_next().await.unwrap();
            task_publisher.end(match result {
                Ok(Ok(())) => BuildState::Complete,
                Ok(Err(e)) => BuildState::Failed(e),
                Err(e) => BuildState::Failed(Error::Storage(e.to_string())),
            });
        });
        Ok(Self {
            loader,
            publisher,
            task,
        })
    }

    #[cfg(test)]
    pub(super) fn publisher(&self) -> &Arc<Publisher> {
        &self.publisher
    }

    /// Read a lightweight snapshot of build counters without copying file entries.
    pub fn progress(&self) -> BuildProgress {
        let state = self.publisher.state.lock().unwrap();
        BuildProgress {
            revision: state.revision,
            state: state.state.clone(),
            visible_files: state.visible_files,
            segments: state.chunks.len() + state.spilled_segments.len(),
            records: state.ranges.last().map_or(0, |range| range.ordinals().end),
            failed_files: state.failures.len(),
        }
    }

    /// Subscribe to coalesced publication revision notifications via a Tokio `watch` channel.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        let state = self.publisher.state.lock().unwrap();
        // Advance elides watch traffic when nobody is listening. Capture the latest
        // revision under the same lock before the first observer starts watching.
        if self.publisher.notify.receiver_count() == 0 {
            self.publisher.notify.send_replace(state.revision);
        }
        self.publisher.notify.subscribe()
    }

    /// Return all files whose status changed after `revision` (pass `0` for all visible files).
    pub fn changes_since(&self, revision: u64) -> FileChanges {
        self.publisher.changes(revision)
    }

    /// Capture an immutable, immediately queryable [`FileCollection`] pinned to the latest
    /// published revision.
    pub fn snapshot(&self) -> FileCollection<L> {
        self.publisher.snapshot(self.loader.clone())
    }

    /// Cancel outstanding discovery and worker tasks; previously published segments remain intact.
    pub fn cancel(&self) {
        self.publisher.end(BuildState::Cancelled);
        self.task.abort();
    }

    /// Wait for the build to reach a terminal state and return the final [`FileCollection`].
    pub async fn finish(mut self) -> Result<FileCollection<L>, Error> {
        // Only live observers need metadata revisions. The coordinator publishes terminal state
        // before it exits, so waiting for completion needs a single wakeup.
        if self.publisher.notify.receiver_count() == 0 {
            let mut state = self.publisher.state.lock().unwrap();
            assert!(!self.publisher.unobserved.load(Ordering::Relaxed));
            state.changes = Vec::new();
            self.publisher.unobserved.store(true, Ordering::Relaxed);
        }
        let joined = (&mut self.task).await;
        let state = self.publisher.state.lock().unwrap();
        if self.publisher.unobserved.load(Ordering::Relaxed) {
            assert!(state.changes.is_empty());
        }
        let status = state.state.clone();
        drop(state);
        match status {
            BuildState::Complete => Ok(self.snapshot()),
            BuildState::Failed(e) => Err(e),
            BuildState::Cancelled => Err(Error::Cancelled),
            BuildState::Building => Err(Error::Storage(format!(
                "build coordinator exited before publication: {joined:?}"
            ))),
        }
    }
}

impl<L: FileLoader> Drop for LiveBuild<L> {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn record_file_placements(
    state: &mut State,
    files: Vec<FileExtent>,
    mut first: usize,
    expected_end: usize,
    revision: u64,
    observed: bool,
) -> Vec<usize> {
    let mut changed = Vec::with_capacity(if observed { files.len() } else { 0 });
    for FileExtent {
        failure,
        file: id,
        count,
        range_order,
        content_hash,
    } in files
    {
        if let Some(failure) = failure {
            let failure = *failure;
            state
                .files
                .delta_source(id)
                .failure
                .set(Box::new((revision, failure.clone())))
                .unwrap();
            state.failures.push(failure);
        }
        assert!(
            state
                .files
                .delta_source(id)
                .content_hash
                .set(content_hash)
                .is_ok()
        );
        assert!(
            state
                .files
                .delta_source(id)
                .placed
                .set(Placement {
                    first,
                    count,
                    revision,
                    range_order,
                })
                .is_ok()
        );
        if observed {
            changed.push(id);
        }
        first += count;
    }
    assert_eq!(first, expected_end);
    changed
}
