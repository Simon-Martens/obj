//! Publication is serialized briefly; parsing, reads and index sealing run outside the lock.
use super::{catalog::*, failure::FailedFile, *};
use std::{
    sync::{
        Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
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

/// Completion state at one revision. A failed or cancelled build retains its last publications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildState {
    Building,
    Complete,
    Failed(Error),
    Cancelled,
}

impl serde::Serialize for BuildState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Building => serializer.serialize_str("building"),
            Self::Complete => serializer.serialize_str("complete"),
            Self::Cancelled => serializer.serialize_str("cancelled"),
            Self::Failed(err) => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("failed", &err.to_string())?;
                map.end()
            }
        }
    }
}

/// Status of a discovered file at a particular revision.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    /// Metadata is available. Reading, parsing, or publication is still in progress.
    Parsing,
    /// The file is published, with this many searchable records (possibly zero).
    Indexed(usize),
    /// The file failed to open, read, or index. The diagnostic describes the failure.
    Failed(FailedFile),
}

fn serialize_arc_path<S: serde::Serializer>(
    path: &Arc<Path>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serde::Serialize::serialize(path.as_ref(), serializer)
}

/// One GUI file-list entry. The handle remains stable until the session is discarded.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileEntry {
    pub handle: usize,
    #[serde(serialize_with = "serialize_arc_path")]
    pub path: Arc<Path>,
    pub version: Option<FileVersion>,
    pub status: FileStatus,
}

/// Coalescible notification cursor; use changes_since to catch up without polling every file.
#[derive(Debug, Clone)]
pub struct FileChanges {
    pub revision: u64,
    pub state: BuildState,
    pub files: Vec<FileEntry>,
}

/// Counters for GUI progress without copying catalog or file rows.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BuildProgress {
    pub revision: u64,
    pub state: BuildState,
    pub visible_files: usize,
    pub failed_files: usize,
    pub segments: usize,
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
    pub(super) build_stats: Option<crate::FileBuildStats>,
}

/// Shared state owned by the session and its supervised workers.
pub(super) struct Publisher {
    pub(super) seen: Mutex<crate::storage::paths::SeenPathTrie>,
    /// A consumed session without receivers and internal delta builds have no change-log readers.
    pub(super) unobserved: AtomicBool,
    pub(super) started: Instant,
    pub(super) discover_ns: AtomicU64,
    pub(super) workers_used: AtomicU32,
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
            started: Instant::now(),
            discover_ns: AtomicU64::new(0),
            workers_used: AtomicU32::new(0),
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
                build_stats: None,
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
        let total_ns = self.started.elapsed().as_nanos();
        let mut state = self.state.lock().unwrap();
        if state.state == BuildState::Building {
            if status == BuildState::Complete {
                state.build_stats = Some(self.build_stats_locked(&state, total_ns));
            }
            state.state = status;
            state.completed_at = completed_at;
            state.final_bases = bases;
            self.advance(&mut state, []);
        }
    }

    fn build_stats_locked(&self, state: &State, total_ns: u128) -> crate::FileBuildStats {
        let mut source_bytes_read = 0u64;
        for id in 0..state.files.len() {
            if let Some(version) = state.files.delta_source(id).version.get() {
                source_bytes_read = source_bytes_read.saturating_add(version.len);
            }
        }
        let files_discovered = state.files.len() as u64;
        let files_failed = state.failures.len() as u64;
        let files_indexed = files_discovered.saturating_sub(files_failed);
        let records = state
            .ranges
            .last()
            .map_or(0, |range| range.ordinals().end as u64);
        let segments = u32::try_from(state.chunks.len() + state.spilled_segments.len())
            .expect("segment count fits u32");
        let workers = self.workers_used.load(Ordering::Relaxed);
        assert!(files_indexed + files_failed == files_discovered);
        crate::FileBuildStats {
            origin: if self.spill.is_some() {
                crate::LoadOrigin::BuiltToCache
            } else {
                crate::LoadOrigin::Built
            },
            total_ns,
            discover_ns: u128::from(self.discover_ns.load(Ordering::Relaxed)),
            files_discovered,
            files_indexed,
            files_failed,
            records,
            segments,
            workers,
            source_bytes_read,
            cache_bytes_mapped: 0,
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
        let (
            sources,
            revision,
            next_segment_id,
            collection_uid,
            state,
            saved_at,
            failures,
            bases,
            build_stats,
        ) = {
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
                st.build_stats,
            )
        };
        let indexes = SegmentIndexes::assemble(
            self.settings.clone(),
            sources.chunks.iter().map(|s| s.indexes.clone()).collect(),
            None,
        );
        let segments = sources.ranges.clone();
        let tombstones = tombstones::Tombstones::new(segments.len());
        let (seen_paths, seen_path_types, seen_relations, seen_paths_complete) = {
            let seen = self.seen.lock().unwrap();
            let (paths, types) = seen.to_paths_and_types();
            (
                paths.into(),
                types.into(),
                seen.to_relations().into(),
                self.settings.auto_fts && seen.is_complete(),
            )
        };
        FileCollection {
            name: None,
            path_root: None,
            workers: self.options.workers(usize::MAX).max(1),
            build_stats,
            loader,
            settings: self.settings.clone(),
            options: self.options,
            cache_options: super::CacheOptions::default(),
            indexes,
            segments,
            state,
            failures,
            catalog: Arc::new(FileCatalog {
                has_duplicate_ids: false,
                seen_paths_complete,
                seen_paths,
                seen_path_types,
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

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        let state = self.publisher.state.lock().unwrap();
        // Advance elides watch traffic when nobody is listening. Capture the latest
        // revision under the same lock before the first observer starts watching.
        if self.publisher.notify.receiver_count() == 0 {
            self.publisher.notify.send_replace(state.revision);
        }
        self.publisher.notify.subscribe()
    }

    pub fn changes_since(&self, revision: u64) -> FileChanges {
        self.publisher.changes(revision)
    }

    pub fn snapshot(&self) -> FileCollection<L> {
        self.publisher.snapshot(self.loader.clone())
    }

    pub fn cancel(&self) {
        self.publisher.end(BuildState::Cancelled);
        self.task.abort();
    }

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
