//! Pause the loader at a known operation and poll queued writers before releasing it.
use super::persist_tests::{TestDir, assert_segment_backing, base_settings, opts};
use super::*;
use crate::Query;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::Poll;
use tokio::sync::{Notify, oneshot};

/// One-shot rendezvous for an asynchronous discovery or record callback.
#[derive(Default)]
struct Pause {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl Pause {
    fn arm(&self) {
        assert!(!self.armed.swap(true, Ordering::SeqCst));
    }

    async fn wait(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }
}

/// One-shot rendezvous inside the blocking cache writer's manifest serialization.
type DiskPause = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// One record per input, with controllable discovery, compaction, and disk publication.
struct GatedLoader {
    dir: PathBuf,
    discovery: Pause,
    records: Pause,
    disk: StdMutex<Option<DiskPause>>,
    fail: AtomicBool,
}

impl GatedLoader {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            discovery: Pause::default(),
            records: Pause::default(),
            disk: StdMutex::new(None),
            fail: AtomicBool::new(false),
        }
    }

    fn pause_save(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        assert!(
            self.disk
                .lock()
                .unwrap()
                .replace((entered_tx, release_rx))
                .is_none()
        );
        (entered, release)
    }
}

impl FileLoader for GatedLoader {
    type Scratch = ();

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "txt") {
                paths.push(path);
            }
        }
        paths.sort();
        sender.ordered(paths.into_iter()).await
    }

    async fn discover_metadata(&self) -> Result<Vec<DiscoveredFile>, Error> {
        self.discovery.wait().await;
        if self.fail.load(Ordering::SeqCst) {
            return Err(Error::Reader("discovery failed".into()));
        }
        super::delta::default_discover_metadata(self).await
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut (),
        mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.records.wait().await;
        let id = std::str::from_utf8(input.bytes).unwrap();
        assert!(!id.is_empty());
        assert_eq!(id.len() as u64, input.version.len);
        emit(
            0..input.version.len,
            id,
            &[],
            &serde_json::json!({"group": id}),
        )
    }

    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut (),
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        emit(&serde_json::json!({"group": std::str::from_utf8(bytes).unwrap()}))
    }

    fn schema_fingerprint(&self, _: &mut Vec<u8>) {
        let pause = self.disk.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            entered.send(()).unwrap();
            release.blocking_recv().unwrap();
        }
    }
}

impl IndexLoader for GatedLoader {
    fn source_dir(&self) -> &Path {
        &self.dir
    }

    fn decode_config(dir: PathBuf, config: &[u8]) -> Result<Self, Error> {
        assert!(config.is_empty());
        assert!(!dir.as_os_str().is_empty());
        Ok(Self::new(dir))
    }
}

async fn collection(dir: &TestDir) -> SharedFileCollection<GatedLoader> {
    dir.write("first.txt", b"first");
    dir.write("second.txt", b"second");
    SharedFileCollection::build(
        GatedLoader::new(dir.0.clone()),
        base_settings(),
        opts(1, Some(64)),
    )
    .await
    .unwrap()
}

async fn ids(col: &FileCollection<GatedLoader>) -> Vec<String> {
    let mut ids = Vec::new();
    let result = col
        .query(Query::default())
        .for_each(|r| ids.push(r.hit.id.to_owned()))
        .await
        .unwrap();
    assert!(result.complete);
    assert_eq!(result.total, ids.len() as u64);
    ids.sort();
    ids
}

/// Poll once to establish FIFO ordering and verify the writer genuinely suspended.
async fn pending<F: Future>(mut future: Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

/// Spawn a writer and confirm its first poll registered a waiter before returning.
async fn queued<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (ready, entered) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut future = Box::pin(future);
        pending(future.as_mut()).await;
        ready.send(()).unwrap();
        future.await
    });
    entered.await.unwrap();
    assert!(!task.is_finished());
    task
}

#[test]
fn shared_handles_are_send_sync_clone_static() {
    fn handle<T: Send + Sync + Clone + 'static>() {}
    fn guard<T: Send + 'static>() {}
    handle::<SharedFileCollection<GatedLoader>>();
    handle::<SharedFileIndex<GatedLoader>>();
    guard::<FileCollectionWriteGuard<GatedLoader>>();
    guard::<FileIndexWriteGuard<GatedLoader>>();
}

#[tokio::test]
async fn queries_run_lock_free_and_mutations_wait_during_refresh() {
    let data = TestDir::new("shared-refresh");
    let shared = collection(&data).await;
    let old = shared.snapshot();
    data.write("second.txt", b"updated");
    let extra = data.write("extra.other", b"extra");
    old.loader().discovery.arm();
    let writer = shared.clone();
    let refresh = tokio::spawn(async move { writer.refresh().await.unwrap() });
    old.loader().discovery.entered.notified().await;
    assert!(shared.is_busy());
    assert_eq!(ids(&shared.snapshot()).await, ["first", "second"]);
    let writer = shared.clone();
    let delete = queued(async move { writer.delete_by_id("first").await }).await;
    let writer = shared.clone();
    let add = queued(async move { writer.add_file(extra).await.unwrap() }).await;
    old.loader().discovery.release.notify_one();
    assert_eq!(refresh.await.unwrap().files_updated, 1);
    assert_eq!(delete.await.unwrap(), 1);
    assert_eq!(add.await.unwrap().files_added, 1);
    assert!(!shared.is_busy());
    assert_eq!(ids(&shared.snapshot()).await, ["extra", "updated"]);
}

#[tokio::test]
async fn mutations_wait_during_compact_and_apply_to_compacted_state() {
    let data = TestDir::new("shared-compact");
    let shared = collection(&data).await;
    assert_eq!(shared.delete_by_id("first").await, 1);
    let old = shared.snapshot();
    old.loader().records.arm();
    let writer = shared.clone();
    let compact =
        tokio::spawn(async move { writer.compact(CompactPolicy::default()).await.unwrap() });
    old.loader().records.entered.notified().await;
    assert_eq!(ids(&shared.snapshot()).await, ["second"]);
    let mut delete = Box::pin(shared.delete_by_id("second"));
    let mut add = Box::pin(shared.add(b"inline".to_vec(), "inline"));
    pending(delete.as_mut()).await;
    pending(add.as_mut()).await;
    old.loader().records.release.notify_one();
    assert_eq!(compact.await.unwrap().segments_rebuilt, 1);
    let (deleted, added) = tokio::join!(delete, add);
    assert_eq!(deleted, 1);
    assert_eq!(added.unwrap().len(), 1);
    assert_eq!(ids(&shared.snapshot()).await, ["inline"]);
}

#[tokio::test]
async fn save_halts_mutations_and_remaps_live_snapshot_to_mmap() {
    let data = TestDir::new("shared-save");
    let cache = TestDir::new("shared-cache");
    let shared = collection(&data).await;
    assert_segment_backing(&shared.snapshot(), false);
    shared.save(&cache.0).await.unwrap();
    assert_segment_backing(&shared.snapshot(), true);
    data.write("third.txt", b"third");
    shared.refresh().await.unwrap();
    let extra = data.write("extra.other", b"extra");
    let (entered, release) = shared.snapshot().loader().pause_save();
    let mut save = Box::pin(shared.save(&cache.0));
    pending(save.as_mut()).await;
    entered.await.unwrap();
    let mut add = Box::pin(shared.add_file(extra));
    pending(add.as_mut()).await;
    release.send(()).unwrap();
    save.await.unwrap();
    assert_segment_backing(&shared.snapshot(), true);
    add.await.unwrap();
    assert_eq!(
        ids(&shared.snapshot()).await,
        ["extra", "first", "second", "third"]
    );
}

#[tokio::test]
async fn write_guard_compound_maintenance_publish_commit_and_rollback() {
    let data = TestDir::new("shared-compound");
    let cache = TestDir::new("shared-cache");
    let shared = collection(&data).await;
    let mut guard = shared.write().await;
    data.write("third.txt", b"third");
    guard.refresh().await.unwrap();
    guard.publish();
    assert!(shared.is_busy());
    assert_eq!(ids(&shared.snapshot()).await, ["first", "second", "third"]);
    let mut delete = Box::pin(shared.delete_by_id("second"));
    pending(delete.as_mut()).await;
    guard.compact(CompactPolicy::default()).await.unwrap();
    guard.save(&cache.0).await.unwrap();
    assert_segment_backing(&guard, true);
    guard.commit();
    assert_eq!(delete.await, 1);
    assert!(!shared.is_busy());
    let mut guard = shared.write().await;
    assert_eq!(guard.delete_by_id("first"), 1);
    drop(guard);
    assert_eq!(ids(&shared.snapshot()).await, ["first", "third"]);
    assert!(!shared.is_busy());
}

#[tokio::test]
async fn cancelled_save_keeps_gate_until_disk_write_finishes() {
    let data = TestDir::new("shared-cancel");
    let cache = TestDir::new("shared-cache");
    let shared = collection(&data).await;
    let (entered, release) = shared.snapshot().loader().pause_save();
    let mut first = Box::pin(shared.save(&cache.0));
    pending(first.as_mut()).await;
    entered.await.unwrap();
    drop(first);
    assert!(shared.is_busy());
    let mut second = Box::pin(shared.save(&cache.0));
    pending(second.as_mut()).await;
    release.send(()).unwrap();
    second.await.unwrap();
    assert_segment_backing(&shared.snapshot(), true);
}

#[tokio::test]
async fn cancelled_guard_save_serializes_retry_and_survives_guard_drop() {
    let data = TestDir::new("shared-guard-cancel");
    let cache = TestDir::new("shared-cache");
    let shared = collection(&data).await;
    for retry in [true, false] {
        let mut guard = shared.write().await;
        let (entered, release) = guard.loader().pause_save();
        let mut first = Box::pin(guard.save(&cache.0));
        pending(first.as_mut()).await;
        entered.await.unwrap();
        drop(first);
        if retry {
            let mut second = Box::pin(guard.save(&cache.0));
            pending(second.as_mut()).await;
            release.send(()).unwrap();
            second.await.unwrap();
            guard.commit();
        } else {
            drop(guard);
            assert!(shared.is_busy());
            let mut second = Box::pin(shared.save(&cache.0));
            pending(second.as_mut()).await;
            release.send(()).unwrap();
            second.await.unwrap();
        }
        assert!(!shared.is_busy());
        assert_segment_backing(&shared.snapshot(), true);
    }
}

#[tokio::test]
async fn shared_file_index_serializes_refresh_all_compact_all_save_and_mutations() {
    let data = TestDir::new("shared-index");
    let other = TestDir::new("shared-other");
    let cache = TestDir::new("shared-cache");
    let a = collection(&data).await.snapshot();
    let b = collection(&other).await.snapshot();
    let shared = SharedFileIndex::default();
    shared.insert_collection("a", (*a).clone()).await;
    shared.insert_collection("b", (*b).clone()).await;
    data.write("third.txt", b"third");
    a.loader().discovery.arm();
    let writer = shared.clone();
    let refresh = tokio::spawn(async move { writer.refresh_all().await.unwrap() });
    a.loader().discovery.entered.notified().await;
    assert_eq!(
        shared
            .snapshot()
            .query_many(&["a", "b"], Query::default())
            .count()
            .await
            .unwrap(),
        4
    );
    let mut insert = Box::pin(shared.insert_collection("c", (*b).clone()));
    let mut compact = Box::pin(shared.compact_all(CompactPolicy::default()));
    let mut save = Box::pin(shared.save(&cache.0));
    pending(insert.as_mut()).await;
    pending(compact.as_mut()).await;
    pending(save.as_mut()).await;
    a.loader().discovery.release.notify_one();
    assert_eq!(refresh.await.unwrap()[0].1.files_added, 1);
    let (prev, summaries, saved) = tokio::join!(insert, compact, save);
    assert!(prev.is_none());
    assert_eq!(summaries.unwrap().len(), 3);
    saved.unwrap();
    for (_, col) in shared.snapshot().collections() {
        assert_segment_backing(col, true);
    }
    assert_eq!(
        ids(shared.snapshot().collection("a").unwrap()).await,
        ["first", "second", "third"]
    );
}

#[tokio::test]
async fn shared_file_index_refresh_all_rolls_back_atomically_on_error() {
    let data = TestDir::new("shared-rollback");
    let other = TestDir::new("shared-fail");
    let shared = SharedFileIndex::default();
    shared
        .insert_collection("a", (*collection(&data).await.snapshot()).clone())
        .await;
    let b = collection(&other).await.snapshot();
    shared.insert_collection("b", (*b).clone()).await;
    let before = shared.snapshot();
    data.write("third.txt", b"third");
    b.loader().fail.store(true, Ordering::SeqCst);
    assert!(shared.refresh_all().await.is_err());
    assert!(Arc::ptr_eq(&before, &shared.snapshot()));
    assert_eq!(
        ids(shared.snapshot().collection("a").unwrap()).await,
        ["first", "second"]
    );
    assert!(!shared.is_busy());
}

#[tokio::test]
async fn cancelled_index_guard_save_serializes_retry_and_survives_commit() {
    let data = TestDir::new("shared-index-guard");
    let cache = TestDir::new("shared-cache");
    let shared = SharedFileIndex::new(FileIndex::new());
    shared
        .insert_collection("docs", (*collection(&data).await.snapshot()).clone())
        .await;
    for retry in [true, false] {
        let mut guard = shared.write().await;
        let (entered, release) = guard.collection("docs").unwrap().loader().pause_save();
        let mut first = Box::pin(guard.save(&cache.0));
        pending(first.as_mut()).await;
        entered.await.unwrap();
        drop(first);
        if retry {
            let mut second = Box::pin(guard.save(&cache.0));
            pending(second.as_mut()).await;
            release.send(()).unwrap();
            second.await.unwrap();
            guard.commit();
        } else {
            guard.commit();
            assert!(shared.is_busy());
            let mut second = Box::pin(shared.save(&cache.0));
            pending(second.as_mut()).await;
            release.send(()).unwrap();
            second.await.unwrap();
        }
        assert!(!shared.is_busy());
        assert_segment_backing(shared.snapshot().collection("docs").unwrap(), true);
    }
}

#[tokio::test]
async fn saving_after_guard_rollback_preserves_the_next_writers_records() {
    let data = TestDir::new("shared-rollback-save");
    let cache = TestDir::new("shared-cache");
    let shared = collection(&data).await;
    shared.save(&cache.0).await.unwrap();
    let mut guard = shared.write().await;
    guard.add(b"prior".to_vec(), "prior").await.unwrap();
    guard.save(&cache.0).await.unwrap();
    drop(guard);
    let mut guard = shared.write().await;
    guard.add(b"later".to_vec(), "later").await.unwrap();
    guard.save(&cache.0).await.unwrap();
    guard.commit();
    let expected = ["first", "later", "second"];
    assert_eq!(ids(&shared.snapshot()).await, expected);
    let opened = SharedFileCollection::open(
        GatedLoader::new(data.0.clone()),
        base_settings(),
        opts(1, Some(64)),
        &cache.0,
        CacheOptions::default(),
    )
    .unwrap();
    assert_eq!(ids(&opened.snapshot()).await, expected);
}

#[tokio::test]
async fn shared_collection_wrappers_and_empty_save_error() {
    let data = TestDir::new("shared-col-wrappers");
    let cache = TestDir::new("shared-col-cache");
    data.write("first.txt", b"first");
    let second = data.write("second.txt", b"second");
    let shared = SharedFileCollection::build_to_cache(
        GatedLoader::new(data.0.clone()),
        base_settings(),
        opts(1, Some(64)),
        &cache.0,
        CacheOptions::default(),
        &crate::CancelToken::none(),
    )
    .await
    .unwrap();
    assert_segment_backing(&shared.snapshot(), true);
    assert!(matches!(shared.save("").await, Err(Error::Storage(_))));
    let mut guard = shared.write().await;
    assert!(matches!(guard.save("").await, Err(Error::Storage(_))));
    drop(guard);
    let writer = shared.clone();
    let handle = tokio::spawn(async move {
        let rec = serde_json::json!({"group": "inline"});
        writer
            .add_record("inline", b"inline".to_vec(), &[], &rec)
            .await
            .unwrap()
    })
    .await
    .unwrap();
    assert!(shared.delete_handle(handle).await);
    let before = shared.snapshot();
    assert!(!shared.delete_handle(handle).await);
    assert!(Arc::ptr_eq(&before, &shared.snapshot()));
    std::fs::write(&second, b"edited").unwrap();
    assert_eq!(shared.update_file(&second).await.unwrap().files_updated, 1);
    let added = data.write("extra.other", b"extra");
    shared
        .apply_changes(FileMutation {
            added: vec![added],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(shared.remove_file(&second).await, Some(1));
    let before = shared.snapshot();
    assert_eq!(shared.remove_file(&second).await, None);
    assert!(Arc::ptr_eq(&before, &shared.snapshot()));
    shared.set_path_root(&data.0).await;
    assert_eq!(
        shared.snapshot().path_root.as_deref(),
        Some(data.0.as_path())
    );
    assert_eq!(ids(&shared.snapshot()).await, ["extra", "first"]);
}

#[tokio::test]
async fn shared_index_wrappers_missing_collection_and_empty_save_error() {
    let data = TestDir::new("shared-idx-wrappers");
    let cache = TestDir::new("shared-idx-cache");
    data.write("first.txt", b"first");
    let shared = FileIndex::<GatedLoader>::new().into_shared();
    assert!(matches!(shared.save("").await, Err(Error::Storage(_))));
    let mut guard = shared.write().await;
    assert!(matches!(guard.save("").await, Err(Error::Storage(_))));
    drop(guard);
    shared
        .build_collection(
            "docs",
            GatedLoader::new(data.0.clone()),
            base_settings(),
            opts(1, Some(64)),
        )
        .await
        .unwrap();
    assert!(matches!(
        shared.refresh_collection("missing").await,
        Err(Error::InvalidPredicate(_))
    ));
    assert!(matches!(
        shared
            .compact_collection("missing", CompactPolicy::default())
            .await,
        Err(Error::InvalidPredicate(_))
    ));
    data.write("second.txt", b"second");
    assert_eq!(
        shared.refresh_collection("docs").await.unwrap().files_added,
        1
    );
    let _ = shared
        .compact_collection("docs", CompactPolicy::default())
        .await
        .unwrap();
    shared.set_path_root(&data.0).await;
    shared.save(&cache.0).await.unwrap();
    let reopened = SharedFileIndex::<GatedLoader>::open_with(
        &cache.0,
        opts(1, Some(64)),
        CacheOptions::default(),
        |_, loader, _| Ok(loader),
    )
    .unwrap();
    assert_eq!(
        ids(reopened.snapshot().collection("docs").unwrap()).await,
        ["first", "second"]
    );
    let before = reopened.snapshot();
    assert!(reopened.remove_collection("missing").await.is_none());
    assert!(Arc::ptr_eq(&before, &reopened.snapshot()));
    assert!(reopened.remove_collection("docs").await.is_some());
    assert!(reopened.snapshot().is_empty());
}
