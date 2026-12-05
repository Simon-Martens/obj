//! Thread-safe single-writer handles over [`FileCollection`] and [`FileIndex`].
//!
//! Readers acquire an `Arc` snapshot without waiting on maintenance or writes.
//! All mutations, `refresh()`, `compact()`, and `save()` operations serialize asynchronously
//! on an internal FIFO write gate so concurrent modifications wait cleanly and always apply
//! against the latest published snapshot.

use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{
    CacheOptions, CompactPolicy, CompactSummary, FileCollection, FileIndex, FileLoader,
    FileMutation, IndexLoader, OpenError, RecordHandle, RefreshSummary,
};
use crate::{BuildOptions, CancelToken, Error, Record, Settings};

/// Swap under the slot lock and drop the previous snapshot after readers can enter again.
fn publish_snapshot<T>(
    slot: &RwLock<Arc<T>>,
    gate: &Arc<Mutex<()>>,
    permit: &OwnedMutexGuard<()>,
    working: T,
) {
    assert!(Arc::ptr_eq(gate, OwnedMutexGuard::mutex(permit)));
    assert!(gate.try_lock().is_err());
    let next = Arc::new(working);
    let previous = std::mem::replace(&mut *slot.write().unwrap(), next);
    drop(previous);
}

/// Shared snapshot slot and FIFO async write gate backing [`SharedFileCollection`].
struct SharedCollectionInner<L> {
    snapshot: RwLock<Arc<FileCollection<L>>>,
    write_gate: Arc<Mutex<()>>,
}

/// Thread-safe, cheaply cloneable single-writer handle over a [`FileCollection`].
///
/// Cloning shares the same live collection state across threads and tasks.
/// Reads via [`Self::snapshot`] are synchronous and lock-free with respect to maintenance.
/// All modifying and maintenance methods (`refresh`, `compact`, `save`, `apply_changes`,
/// `add_file`, `update_file`, `add`, `add_record`, `delete_handle`, `delete_by_id`,
/// `remove_file`, `set_path_root`, and `write`) await the internal write gate in FIFO order.
pub struct SharedFileCollection<L> {
    inner: Arc<SharedCollectionInner<L>>,
}

impl<L> Clone for SharedFileCollection<L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<L> From<FileCollection<L>> for SharedFileCollection<L> {
    fn from(collection: FileCollection<L>) -> Self {
        Self::new(collection)
    }
}

/// Exclusive write session on a [`SharedFileCollection`].
///
/// While held, all other modifications, `refresh()`, `compact()`, and `save()` calls await
/// release in FIFO order while readers continue querying the last published snapshot.
/// Call [`Self::commit`] to publish changes and release the gate, or [`Self::publish`] to
/// expose intermediate state while keeping mutations halted. Dropping without calling
/// [`Self::commit`] discards unpublished changes and releases the gate.
pub struct FileCollectionWriteGuard<L> {
    inner: Arc<SharedCollectionInner<L>>,
    _gate: Arc<OwnedMutexGuard<()>>,
    save_gate: Arc<Mutex<()>>,
    working: FileCollection<L>,
}

impl<L> Deref for FileCollectionWriteGuard<L> {
    type Target = FileCollection<L>;

    fn deref(&self) -> &Self::Target {
        &self.working
    }
}

impl<L> DerefMut for FileCollectionWriteGuard<L> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.working
    }
}

/// Shared snapshot slot and FIFO async write gate backing [`SharedFileIndex`].
struct SharedIndexInner<L: IndexLoader> {
    snapshot: RwLock<Arc<FileIndex<L>>>,
    write_gate: Arc<Mutex<()>>,
}

/// Thread-safe, cheaply cloneable single-writer handle over a multi-collection [`FileIndex`].
///
/// Cloning shares the same live index state across threads and tasks.
/// Reads via [`Self::snapshot`] are synchronous and never block behind maintenance or writes.
/// All collection mutations, `refresh_*`, `compact_*`, `save`, and `write` calls serialize in
/// FIFO order on the internal async write gate.
pub struct SharedFileIndex<L: IndexLoader> {
    inner: Arc<SharedIndexInner<L>>,
}

impl<L: IndexLoader> Clone for SharedFileIndex<L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<L: IndexLoader> Default for SharedFileIndex<L> {
    fn default() -> Self {
        Self::new(FileIndex::new())
    }
}

impl<L: IndexLoader> From<FileIndex<L>> for SharedFileIndex<L> {
    fn from(index: FileIndex<L>) -> Self {
        Self::new(index)
    }
}

/// Exclusive write session on a [`SharedFileIndex`].
///
/// While held, all other modifications, refreshes, compactions, and saves wait in FIFO order
/// while readers continue querying the last published snapshot.
/// Call [`Self::commit`] to publish changes and release the gate, or [`Self::publish`] to
/// expose intermediate state while keeping mutations halted. Dropping without calling
/// [`Self::commit`] discards unpublished changes and releases the gate.
pub struct FileIndexWriteGuard<L: IndexLoader> {
    inner: Arc<SharedIndexInner<L>>,
    _gate: Arc<OwnedMutexGuard<()>>,
    save_gate: Arc<Mutex<()>>,
    working: FileIndex<L>,
}

impl<L: IndexLoader> Deref for FileIndexWriteGuard<L> {
    type Target = FileIndex<L>;

    fn deref(&self) -> &Self::Target {
        &self.working
    }
}

impl<L: IndexLoader> DerefMut for FileIndexWriteGuard<L> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.working
    }
}

impl<L> FileCollection<L> {
    /// Wrap this snapshot in a shared single-writer handle.
    pub fn into_shared(self) -> SharedFileCollection<L> {
        SharedFileCollection::new(self)
    }
}

impl<L> SharedFileCollection<L> {
    /// Publish the initial snapshot and create its writer gate.
    pub fn new(collection: FileCollection<L>) -> Self {
        Self {
            inner: Arc::new(SharedCollectionInner {
                snapshot: RwLock::new(Arc::new(collection)),
                write_gate: Arc::new(Mutex::new(())),
            }),
        }
    }

    /// Acquire the latest published snapshot.
    pub fn snapshot(&self) -> Arc<FileCollection<L>> {
        Arc::clone(&self.inner.snapshot.read().unwrap())
    }

    /// Return whether a writer currently holds the gate.
    pub fn is_busy(&self) -> bool {
        self.inner.write_gate.try_lock().is_err()
    }
}

impl<L> FileCollectionWriteGuard<L> {
    /// Publish intermediate changes and retain the write gate.
    pub fn publish(&mut self) {
        publish_snapshot(
            &self.inner.snapshot,
            &self.inner.write_gate,
            &self._gate,
            self.working.clone(),
        );
    }

    /// Publish the working snapshot and release the write gate.
    pub fn commit(self) {
        publish_snapshot(
            &self.inner.snapshot,
            &self.inner.write_gate,
            &self._gate,
            self.working,
        );
    }
}

impl<L: FileLoader> FileCollectionWriteGuard<L> {
    /// Persist the working snapshot on a blocking worker, keeping publication explicit.
    /// Cancelling the await leaves the working snapshot usable. A retry or subsequent writer
    /// waits for the detached disk operation to release its permits.
    pub async fn save(&mut self, cache_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = cache_dir.as_ref().to_path_buf();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty cache directory".into()));
        }
        // A cancelled await leaves the blocking job running. Keep both permits with the job.
        let save_permit = Arc::clone(&self.save_gate).lock_owned().await;
        let gate_hold = Arc::clone(&self._gate);
        let mut snapshot = self.working.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let _permits = (gate_hold, save_permit);
            snapshot.save(&dir)?;
            Ok::<_, Error>(snapshot)
        })
        .await
        .map_err(|e| Error::Storage(e.to_string()))??;
        assert_eq!(self.working.revision(), saved.revision());
        self.working = saved;
        Ok(())
    }
}

impl<L: FileLoader> SharedFileCollection<L> {
    /// Open a persisted cache as a managed handle.
    pub fn open(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
    ) -> Result<Self, OpenError> {
        FileCollection::open(loader, settings, options, cache_dir, cache_options).map(Self::new)
    }

    /// Build a collection and publish its initial snapshot.
    pub async fn build(
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<Self, Error> {
        FileCollection::build(loader, settings, options)
            .await
            .map(Self::new)
    }

    /// Build directly to disk and publish the reopened collection.
    pub async fn build_to_cache(
        loader: L,
        settings: Settings,
        options: BuildOptions,
        cache_dir: impl AsRef<Path>,
        cache_options: CacheOptions,
        cancel: &CancelToken,
    ) -> Result<Self, Error> {
        FileCollection::build_to_cache(loader, settings, options, cache_dir, cache_options, cancel)
            .await
            .map(Self::new)
    }

    /// Wait for the writer gate and fork the latest published snapshot.
    pub async fn write(&self) -> FileCollectionWriteGuard<L> {
        let gate = Arc::clone(&self.inner.write_gate).lock_owned().await;
        let snapshot = self.snapshot();
        let working = (*snapshot).clone();
        assert_eq!(working.revision(), snapshot.revision());
        assert!(self.is_busy());
        FileCollectionWriteGuard {
            inner: Arc::clone(&self.inner),
            _gate: Arc::new(gate),
            save_gate: Arc::new(Mutex::new(())),
            working,
        }
    }

    /// Persist and publish under the gate, even if the awaiting caller is cancelled.
    pub async fn save(&self, cache_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = cache_dir.as_ref().to_path_buf();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty cache directory".into()));
        }
        let gate = Arc::clone(&self.inner.write_gate).lock_owned().await;
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let published = Arc::clone(&inner.snapshot.read().unwrap());
            let mut working = (*published).clone();
            drop(published);
            assert!(inner.write_gate.try_lock().is_err());
            working.save(&dir)?;
            publish_snapshot(&inner.snapshot, &inner.write_gate, &gate, working);
            Ok::<_, Error>(())
        })
        .await
        .map_err(|e| Error::Storage(e.to_string()))?
    }

    /// Refresh from disk under the writer gate and publish on success (rolls back on error).
    pub async fn refresh(&self) -> Result<RefreshSummary, Error> {
        let mut guard = self.write().await;
        let summary = guard.refresh().await?;
        guard.commit();
        Ok(summary)
    }

    /// Compact segments under the writer gate and publish on success (rolls back on error).
    pub async fn compact(&self, policy: CompactPolicy) -> Result<CompactSummary, Error> {
        let mut guard = self.write().await;
        let summary = guard.compact(policy).await?;
        guard.commit();
        Ok(summary)
    }

    /// Apply file additions, updates, and removals atomically under the writer gate.
    pub async fn apply_changes(&self, mutation: FileMutation) -> Result<RefreshSummary, Error> {
        let mut guard = self.write().await;
        let summary = guard.apply_changes(mutation).await?;
        guard.commit();
        Ok(summary)
    }

    /// Index a new (or updated) disk file under the writer gate and publish on success.
    pub async fn add_file(&self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error> {
        let mut guard = self.write().await;
        let summary = guard.add_file(path).await?;
        guard.commit();
        Ok(summary)
    }

    /// Re-index an existing disk file under the writer gate and publish on success.
    pub async fn update_file(&self, path: impl Into<PathBuf>) -> Result<RefreshSummary, Error> {
        let mut guard = self.write().await;
        let summary = guard.update_file(path).await?;
        guard.commit();
        Ok(summary)
    }

    /// Index an in-memory payload under the writer gate and publish on success.
    pub async fn add(
        &self,
        payload: impl Into<Vec<u8>>,
        id: impl Into<Arc<str>>,
    ) -> Result<Vec<RecordHandle>, Error> {
        let mut guard = self.write().await;
        let handles = guard.add(payload, id).await?;
        guard.commit();
        Ok(handles)
    }

    /// Index one `Sync` in-memory [`Record`] under the writer gate and publish on success.
    /// Callers with `!Sync` records can call [`FileCollection::add_record`] via [`Self::write`].
    pub async fn add_record(
        &self,
        id: impl Into<Arc<str>>,
        payload: impl Into<Vec<u8>>,
        tags: &[&str],
        record: &(dyn Record + Sync),
    ) -> Result<RecordHandle, Error> {
        let mut guard = self.write().await;
        let handle = guard.add_record(id, payload, tags, record)?;
        guard.commit();
        Ok(handle)
    }

    /// Tombstone one record handle under the writer gate; skips publishing if already deleted.
    pub async fn delete_handle(&self, handle: RecordHandle) -> bool {
        let mut guard = self.write().await;
        let deleted = guard.delete_handle(handle);
        if deleted {
            guard.commit();
        }
        deleted
    }

    /// Tombstone all live records matching `id` under the writer gate; skips publishing on 0 hits.
    pub async fn delete_by_id(&self, id: &str) -> u64 {
        let mut guard = self.write().await;
        let deleted = guard.delete_by_id(id);
        if deleted > 0 {
            guard.commit();
        }
        deleted
    }

    /// Logically remove one file under the writer gate; skips publishing if `path` is not active.
    pub async fn remove_file(&self, path: impl AsRef<Path>) -> Option<u64> {
        let mut guard = self.write().await;
        let deleted = guard.remove_file(path);
        if deleted.is_some() {
            guard.commit();
        }
        deleted
    }

    /// Override the relative metadata root under the writer gate and publish.
    pub async fn set_path_root(&self, root: impl AsRef<Path>) {
        let mut guard = self.write().await;
        guard.set_path_root(root);
        guard.commit();
    }
}

impl<L: IndexLoader> FileIndex<L> {
    /// Wrap this snapshot in a shared single-writer handle.
    pub fn into_shared(self) -> SharedFileIndex<L> {
        SharedFileIndex::new(self)
    }
}

impl<L: IndexLoader> SharedFileIndex<L> {
    /// Publish the initial snapshot and create its writer gate.
    pub fn new(index: FileIndex<L>) -> Self {
        Self {
            inner: Arc::new(SharedIndexInner {
                snapshot: RwLock::new(Arc::new(index)),
                write_gate: Arc::new(Mutex::new(())),
            }),
        }
    }

    /// Acquire the latest published snapshot.
    pub fn snapshot(&self) -> Arc<FileIndex<L>> {
        Arc::clone(&self.inner.snapshot.read().unwrap())
    }

    /// Return whether a writer currently holds the gate.
    pub fn is_busy(&self) -> bool {
        self.inner.write_gate.try_lock().is_err()
    }
}

impl<L: IndexLoader> FileIndexWriteGuard<L> {
    /// Publish intermediate changes and retain the write gate.
    pub fn publish(&mut self) {
        publish_snapshot(
            &self.inner.snapshot,
            &self.inner.write_gate,
            &self._gate,
            self.working.clone(),
        );
    }

    /// Publish the working snapshot and release the write gate.
    pub fn commit(self) {
        publish_snapshot(
            &self.inner.snapshot,
            &self.inner.write_gate,
            &self._gate,
            self.working,
        );
    }
}

impl<L: IndexLoader> FileIndexWriteGuard<L> {
    /// Persist the working snapshot on a blocking worker, keeping publication explicit.
    /// Cancelling the await leaves the working snapshot usable. A retry or subsequent writer
    /// waits for the detached disk operation to release its permits.
    pub async fn save(&mut self, index_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = index_dir.as_ref().to_path_buf();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty index directory".into()));
        }
        // A cancelled await leaves the blocking job running. Keep both permits with the job.
        let save_permit = Arc::clone(&self.save_gate).lock_owned().await;
        let gate_hold = Arc::clone(&self._gate);
        let mut snapshot = self.working.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let _permits = (gate_hold, save_permit);
            snapshot.save(&dir)?;
            Ok::<_, Error>(snapshot)
        })
        .await
        .map_err(|e| Error::Storage(e.to_string()))??;
        assert_eq!(self.working.revision(), saved.revision());
        self.working = saved;
        Ok(())
    }
}

impl<L: IndexLoader> SharedFileIndex<L> {
    /// Open a persisted cache as a managed handle.
    pub fn open(
        index_dir: impl AsRef<Path>,
        options: BuildOptions,
        cache_options: CacheOptions,
    ) -> Result<Self, OpenError> {
        FileIndex::open(index_dir, options, cache_options).map(Self::new)
    }

    /// Configure each loader while reopening the managed index.
    pub fn open_with(
        index_dir: impl AsRef<Path>,
        options: BuildOptions,
        cache_options: CacheOptions,
        configure: impl FnMut(&str, L, &mut Settings) -> Result<L, Error>,
    ) -> Result<Self, OpenError> {
        FileIndex::open_with(index_dir, options, cache_options, configure).map(Self::new)
    }

    /// Wait for the writer gate and fork the latest published snapshot.
    pub async fn write(&self) -> FileIndexWriteGuard<L> {
        let gate = Arc::clone(&self.inner.write_gate).lock_owned().await;
        let snapshot = self.snapshot();
        let working = (*snapshot).clone();
        assert_eq!(working.revision(), snapshot.revision());
        assert!(self.is_busy());
        FileIndexWriteGuard {
            inner: Arc::clone(&self.inner),
            _gate: Arc::new(gate),
            save_gate: Arc::new(Mutex::new(())),
            working,
        }
    }

    /// Persist and publish under the gate, even if the awaiting caller is cancelled.
    pub async fn save(&self, index_dir: impl AsRef<Path>) -> Result<(), Error> {
        let dir = index_dir.as_ref().to_path_buf();
        if dir.as_os_str().is_empty() {
            return Err(Error::Storage("empty index directory".into()));
        }
        let gate = Arc::clone(&self.inner.write_gate).lock_owned().await;
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let published = Arc::clone(&inner.snapshot.read().unwrap());
            let mut working = (*published).clone();
            drop(published);
            assert!(inner.write_gate.try_lock().is_err());
            working.save(&dir)?;
            publish_snapshot(&inner.snapshot, &inner.write_gate, &gate, working);
            Ok::<_, Error>(())
        })
        .await
        .map_err(|e| Error::Storage(e.to_string()))?
    }

    /// Refresh one named collection under the writer gate.
    /// Returns [`Error::InvalidPredicate`] if `name` is not loaded; rolls back on error.
    pub async fn refresh_collection(&self, name: &str) -> Result<RefreshSummary, Error> {
        let mut guard = self.write().await;
        let col = guard
            .collection_mut(name)
            .ok_or(Error::InvalidPredicate("collection is not loaded"))?;
        let summary = col.refresh().await?;
        guard.commit();
        Ok(summary)
    }

    /// Refresh every collection in sorted name order under one writer gate; rolls back all
    /// collections atomically if any refresh fails.
    pub async fn refresh_all(&self) -> Result<Vec<(String, RefreshSummary)>, Error> {
        let mut guard = self.write().await;
        let names: Vec<_> = guard
            .collections()
            .map(|(name, _)| name.to_owned())
            .collect();
        assert_eq!(names.len(), guard.len());
        let mut summaries = Vec::with_capacity(names.len());
        for name in names {
            let collection = guard
                .collection_mut(&name)
                .expect("listed collection exists");
            summaries.push((name, collection.refresh().await?));
        }
        assert_eq!(summaries.len(), guard.len());
        guard.commit();
        Ok(summaries)
    }

    /// Compact one named collection under the writer gate.
    /// Returns [`Error::InvalidPredicate`] if `name` is not loaded; rolls back on error.
    pub async fn compact_collection(
        &self,
        name: &str,
        policy: CompactPolicy,
    ) -> Result<CompactSummary, Error> {
        let mut guard = self.write().await;
        let col = guard
            .collection_mut(name)
            .ok_or(Error::InvalidPredicate("collection is not loaded"))?;
        let summary = col.compact(policy).await?;
        guard.commit();
        Ok(summary)
    }

    /// Compact every collection in sorted name order under one writer gate; rolls back all
    /// collections atomically if any compaction fails.
    pub async fn compact_all(
        &self,
        policy: CompactPolicy,
    ) -> Result<Vec<(String, CompactSummary)>, Error> {
        let mut guard = self.write().await;
        let names: Vec<_> = guard
            .collections()
            .map(|(name, _)| name.to_owned())
            .collect();
        assert_eq!(names.len(), guard.len());
        let mut summaries = Vec::with_capacity(names.len());
        for name in names {
            let collection = guard
                .collection_mut(&name)
                .expect("listed collection exists");
            summaries.push((name, collection.compact(policy).await?));
        }
        assert_eq!(summaries.len(), guard.len());
        guard.commit();
        Ok(summaries)
    }

    /// Build and insert a named collection while holding the writer gate across ingestion.
    /// To build without blocking edits to other collections, call [`FileCollection::build`]
    /// first and publish it with [`Self::insert_collection`].
    pub async fn build_collection(
        &self,
        name: impl Into<String>,
        loader: L,
        settings: Settings,
        options: BuildOptions,
    ) -> Result<(), Error> {
        let mut guard = self.write().await;
        guard
            .build_collection(name, loader, settings, options)
            .await?;
        guard.commit();
        Ok(())
    }

    /// Insert or replace a pre-built collection under the writer gate and publish.
    pub async fn insert_collection(
        &self,
        name: impl Into<String>,
        collection: FileCollection<L>,
    ) -> Option<FileCollection<L>> {
        let mut guard = self.write().await;
        let prev = guard.insert_collection(name, collection);
        guard.commit();
        prev
    }

    /// Remove a named collection under the writer gate; skips publishing if `name` is absent.
    pub async fn remove_collection(&self, name: &str) -> Option<FileCollection<L>> {
        let mut guard = self.write().await;
        let prev = guard.remove_collection(name);
        if prev.is_some() {
            guard.commit();
        }
        prev
    }

    /// Update the workspace path root on all collections under the writer gate and publish.
    pub async fn set_path_root(&self, root: impl AsRef<Path>) {
        let mut guard = self.write().await;
        guard.set_path_root(root);
        guard.commit();
    }
}
