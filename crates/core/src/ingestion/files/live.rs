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

/// Generate a non-zero per-collection lineage UID unique across builds in the same or separate runs.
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
/// Status of a discovered file at a particular revision.
#[derive(Debug, Clone)]
pub enum FileStatus {
    /// Metadata is available. Reading, parsing, or publication is still in progress.
    Parsing,
    /// The file is published, with this many searchable records (possibly zero).
    Indexed(usize),
    /// The file failed to open, read, or index. The diagnostic describes the failure.
    Failed(FailedFile),
}
/// One GUI file-list entry. The handle remains stable until the session is discarded.
#[derive(Debug, Clone)]
pub struct FileEntry {
    pub handle: usize,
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
#[derive(Debug, Clone)]
pub struct BuildProgress {
    pub revision: u64,
    pub state: BuildState,
    pub visible_files: usize,
    pub failed_files: usize,
    pub segments: usize,
    pub records: usize,
}
/// Mutable append-only publication log guarded by the session mutex.
pub(super) struct State {
    visible_files: usize,
    pub revision: u64,
    pub next_segment_id: u64,
    pub collection_uid: u64,
    pub state: BuildState,
    pub completed_at: Option<SystemTime>,
    pub files: FileTable,
    final_bases: Option<Arc<FileOrder>>,
    pub chunks: Vec<Arc<Segment>>,
    pub ranges: Vec<SegmentRange>,
    pub failures: Vec<FailedFile>,
    changes: Vec<(u64, usize)>,
}
/// Shared state owned by the session and its supervised workers.
pub(super) struct Publisher {
    /// Set only after the sole session is consumed with no live revision receivers.
    pub(super) batch_open_events: AtomicBool,
    /// Giant-file collisions that needed previously sealed postings rebased.
    #[cfg(test)]
    pub repack_calls: std::sync::atomic::AtomicUsize,
    /// Source handles whose records grew the worker's staging tail during tests.
    #[cfg(test)]
    pub tail_growth_files: Mutex<Vec<usize>>,
    pub state: Mutex<State>,
    pub routes: Arc<RwLock<Routes>>,
    pub notify: watch::Sender<u64>,
    pub settings: Settings,
    pub options: BuildOptions,
    pub mapped: bool,
    pub path_order: bool,
}
impl Publisher {
    pub fn new(settings: Settings, options: BuildOptions, mapped: bool, path_order: bool) -> Self {
        Self {
            #[cfg(test)]
            repack_calls: Default::default(),
            batch_open_events: AtomicBool::new(false),
            #[cfg(test)]
            tail_growth_files: Mutex::default(),
            state: Mutex::new(State {
                revision: 0,
                next_segment_id: 1,
                collection_uid: next_collection_uid(),
                visible_files: 0,
                state: BuildState::Building,
                completed_at: None,
                files: FileTable::default(),
                final_bases: None,
                chunks: vec![],
                ranges: vec![],
                failures: vec![],
                changes: vec![],
            }),
            routes: Default::default(),
            notify: watch::channel(0).0,
            settings,
            options,
            mapped,
            path_order,
        }
    }
    fn advance(&self, s: &mut State, files: impl IntoIterator<Item = usize>) {
        s.revision += 1;
        s.changes.extend(files.into_iter().map(|i| (s.revision, i)));
        if self.notify.receiver_count() > 0 {
            self.notify.send_replace(s.revision);
        }
    }
    pub fn register(&self, paths: Vec<PathBuf>) -> Result<Vec<(usize, Arc<Path>)>, Error> {
        let mut s = self.state.lock().unwrap();
        if s.state != BuildState::Building {
            return Err(Error::Cancelled);
        }
        let mut routes = self.routes.write().unwrap();
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let path: Arc<Path> = path.into();
            let id = s.files.len();
            let std::collections::hash_map::Entry::Vacant(entry) = routes.paths.entry(path.clone())
            else {
                return Err(Error::Reader(format!(
                    "duplicate source path {}",
                    path.display()
                )));
            };
            entry.insert(id);
            s.files.push(Source::new(path.clone()));
            out.push((id, path));
        }
        Ok(out)
    }
    pub fn opened(&self, files: impl Iterator<Item = (usize, FileVersion)>) -> Result<(), Error> {
        let mut s = self.state.lock().unwrap();
        if s.state != BuildState::Building {
            return Err(Error::Cancelled);
        }
        // Keep one revision per file even when an unobserved build amortizes locking.
        for (file, version) in files {
            let revision = s.revision + 1;
            let source = &s.files[file];
            source.version.set(version).unwrap();
            source.opened.set(revision).unwrap();
            s.visible_files += 1;
            s.revision = revision;
            s.changes.push((revision, file));
        }
        if self.notify.receiver_count() > 0 {
            self.notify.send_replace(s.revision);
        }
        Ok(())
    }
    pub fn failed(&self, file: usize, error: FailedFile) {
        let mut s = self.state.lock().unwrap();
        if s.state != BuildState::Building {
            return;
        }
        if s.files[file].opened.get().is_none() {
            s.visible_files += 1;
        }
        s.files[file]
            .failure
            .set(Box::new((s.revision + 1, error.clone())))
            .unwrap();
        s.failures.push(error);
        self.advance(&mut s, [file]);
    }
    pub fn publish(
        &self,
        segments: Vec<Arc<Segment>>,
        files: Vec<FileExtent>,
    ) -> Result<(), Error> {
        let mut s = self.state.lock().unwrap();
        if s.state != BuildState::Building {
            return Err(Error::Cancelled);
        }
        u32::try_from(
            s.ranges
                .len()
                .checked_add(segments.len())
                .ok_or(Error::TooManySegments)?,
        )
        .map_err(|_| Error::TooManySegments)?;
        let revision = s.revision + 1;
        let mut first = s.ranges.last().map_or(0, |r| r.ordinals().end);
        let mut next_row = first;
        let mut routes = self.routes.write().unwrap();
        for mut segment in segments {
            assert_eq!(segment.rows.len(), segment.indexes.count as usize);
            for row in &segment.rows {
                routes.index_id(&row.id, next_row);
                next_row += 1;
            }
            let disk_id = s.next_segment_id;
            s.next_segment_id += 1;
            Arc::get_mut(&mut segment)
                .expect("freshly sealed segment has one owner")
                .disk_id = disk_id;
            assert!(segment.disk_id > 0);
            segmentation::append(&mut s.ranges, segment.indexes.count)?;
            s.chunks.push(segment);
        }
        drop(routes);
        let mut changed = Vec::with_capacity(files.len());
        for FileExtent {
            file: id,
            count,
            range_order,
            content_hash,
        } in files
        {
            if let Some(hash) = content_hash {
                let _ = s.files[id].content_hash.set(hash);
            }
            assert!(
                s.files[id]
                    .placed
                    .set(Placement {
                        first,
                        count,
                        revision,
                        range_order
                    })
                    .is_ok()
            );
            changed.push(id);
            first += count;
        }
        assert_eq!(first, next_row);
        self.advance(&mut s, changed);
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
        let mut s = self.state.lock().unwrap();
        if s.state == BuildState::Building {
            s.state = status;
            s.completed_at = completed_at;
            s.final_bases = bases;
            self.advance(&mut s, []);
        }
    }
    fn changes(&self, since: u64) -> FileChanges {
        let (revision, state, table, ids) = {
            let s = self.state.lock().unwrap();
            let start = s.changes.partition_point(|&(r, _)| r <= since);
            let ids = (since != 0).then(|| {
                s.changes[start..]
                    .iter()
                    .map(|&(_, id)| id)
                    .collect::<Vec<_>>()
            });
            (s.revision, s.state.clone(), s.files.clone(), ids)
        };
        let files = if let Some(ids) = ids {
            let mut seen = std::collections::HashSet::new();
            ids.into_iter()
                .filter(|id| seen.insert(*id))
                .filter_map(|i| table[i].entry(i, revision))
                .collect()
        } else {
            (0..table.len())
                .filter_map(|i| table[i].entry(i, revision))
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
            completed_at,
            failures,
            bases,
        ) = {
            let s = self.state.lock().unwrap();
            (
                Sources {
                    files: s.files.clone(),
                    chunks: s.chunks.clone(),
                    ranges: s.ranges.clone(),
                    mapped: self.mapped,
                },
                s.revision,
                s.next_segment_id,
                s.collection_uid,
                s.state.clone(),
                s.completed_at,
                s.failures.clone(),
                s.final_bases.clone(),
            )
        };
        let indexes = SegmentIndexes::assemble(
            self.settings.clone(),
            sources.chunks.iter().map(|s| s.indexes.clone()).collect(),
            None,
        );
        let segments = sources.ranges.clone();
        let tombstones = tombstones::Tombstones::new(segments.len());
        FileCollection {
            workers: self.options.workers(usize::MAX).max(1),
            loader,
            settings: self.settings.clone(),
            options: self.options,
            indexes,
            segments,
            state,
            failures,
            catalog: Arc::new(FileCatalog {
                sources,
                routes: self.routes.clone(),
                path_order: self.path_order,
                revision,
                source_revision: revision,
                next_segment_id,
                collection_uid,
                saved_at: completed_at,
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
        crate::collection::validate_fields(&settings.fields)?;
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
        let p = publisher.clone();
        let l = loader.clone();
        let task = tokio::spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            jobs.spawn(super::build::run(l, p.clone()));
            let result = jobs.join_next().await.unwrap();
            p.end(match result {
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
    pub(super) fn repack_calls(&self) -> usize {
        self.publisher
            .repack_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn progress(&self) -> BuildProgress {
        let s = self.publisher.state.lock().unwrap();
        BuildProgress {
            revision: s.revision,
            state: s.state.clone(),
            visible_files: s.visible_files,
            segments: s.chunks.len(),
            records: s.ranges.last().map_or(0, |r| r.ordinals().end),
            failed_files: s.failures.len(),
        }
    }
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        let s = self.publisher.state.lock().unwrap();
        // Advance elides watch traffic when nobody is listening. Capture the latest
        // revision under the same lock before the first observer starts watching.
        if self.publisher.notify.receiver_count() == 0 {
            self.publisher.notify.send_replace(s.revision);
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
            self.publisher
                .batch_open_events
                .store(true, Ordering::Relaxed);
        }
        let joined = (&mut self.task).await;
        let status = self.publisher.state.lock().unwrap().state.clone();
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
