//! FIFO for completed reads. The collection's payload permits bound the number of entries.
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::Semaphore;

/// Parsers wait independently for unclaimed work. A stop entry follows the final batch.
pub(super) struct Ready<T> {
    entries: Mutex<VecDeque<Option<T>>>,
    count: Semaphore,
}

impl<T> Ready<T> {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            count: Semaphore::new(0),
        }
    }

    pub fn push(&self, entry: Option<T>) {
        self.entries.lock().unwrap().push_back(entry);
        self.count.add_permits(1);
    }

    pub async fn pop(&self) -> Option<T> {
        self.count.acquire().await.expect("open queue").forget();
        self.entries
            .lock()
            .unwrap()
            .pop_front()
            .expect("one entry per permit")
    }
}
