//! One ordered batch in flight per index worker. Reuse its preceding buffer for the next read.
use super::{catalog::Sources, input::Input};
use crate::Error;
use std::{ops::Range, sync::Arc};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

/// The read slot covers I/O only. The window permit lasts until record callbacks consume the bytes.
pub(super) struct ReadBudget {
    readers: Arc<Semaphore>,
    windows: Arc<Semaphore>,
    capacity: u32,
}

impl ReadBudget {
    pub fn new(workers: usize) -> Self {
        // Each worker can consume a window and prefetch one more. An oversized file takes all.
        let capacity = u32::try_from(2 * workers).expect("worker count bounded by available CPUs");
        let readers = if cfg!(feature = "four-batch-readers") {
            workers.min(4)
        } else {
            workers
        };
        Self {
            readers: Arc::new(Semaphore::new(readers)),
            windows: Arc::new(Semaphore::new(capacity as usize)),
            capacity,
        }
    }

    fn try_admit(&self, windows: u32) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let memory = self.windows.clone().try_acquire_many_owned(windows).ok()?;
        Some((memory, self.readers.clone().try_acquire_owned().ok()?))
    }

    async fn admit(&self, windows: u32) -> (OwnedSemaphorePermit, OwnedSemaphorePermit) {
        let memory = self
            .windows
            .clone()
            .acquire_many_owned(windows)
            .await
            .expect("open budget");
        let reader = self
            .readers
            .clone()
            .acquire_owned()
            .await
            .expect("open reader pool");
        (memory, reader)
    }
}

/// Bytes and their shared memory permit travel together through I/O and all record callbacks.
pub(super) struct Loaded {
    pub input: Input,
    _memory: OwnedSemaphorePermit,
    oversized: bool,
}

/// Cancel queued admission on drop. A running blocking read owns its permits until it ends.
pub(super) struct ReadAhead {
    budget: Arc<ReadBudget>,
    sources: Arc<Sources>,
    spare: Input,
    pending: JoinSet<Result<Loaded, Error>>,
}

impl ReadAhead {
    pub fn new(budget: Arc<ReadBudget>, sources: Arc<Sources>) -> Self {
        Self {
            budget,
            sources,
            spare: Input::default(),
            pending: JoinSet::new(),
        }
    }

    pub fn start(&mut self, range: Range<usize>) {
        debug_assert!(self.pending.is_empty());
        debug_assert!(!range.is_empty());
        let sources = self.sources.clone();
        let mut input = std::mem::take(&mut self.spare);
        let oversized = input.oversized();
        let windows = if oversized { self.budget.capacity } else { 1 };
        let read = move |(memory, _reader): (OwnedSemaphorePermit, OwnedSemaphorePermit)| {
            input.read(&sources, range, oversized)?;
            Ok(Loaded {
                input,
                _memory: memory,
                oversized,
            })
        };
        // Dispatch immediately while the indexing worker is still running. If admission must
        // wait, a separate task queues without stalling callbacks or occupying a blocking thread.
        if let Some(permits) = self.budget.try_admit(windows) {
            self.pending.spawn_blocking(move || read(permits));
        } else {
            let budget = self.budget.clone();
            self.pending.spawn(async move {
                let permits = budget.admit(windows).await;
                tokio::task::spawn_blocking(move || read(permits))
                    .await
                    .map_err(|e| Error::Reader(e.to_string()))?
            });
        }
    }

    pub fn prefetch(&mut self, current: &mut Input, range: Range<usize>) {
        // A file crossing the previous byte limit was already opened and versioned.
        current.transfer_pending(&mut self.spare);
        self.start(range);
    }

    pub async fn receive(&mut self) -> Result<Loaded, Error> {
        self.pending
            .join_next()
            .await
            .expect("one scheduled read")
            .map_err(|e| Error::Reader(e.to_string()))?
    }

    pub fn recycle(&mut self, mut loaded: Loaded) {
        loaded.input.clear(loaded.oversized);
        self.spare = loaded.input;
    }
}
