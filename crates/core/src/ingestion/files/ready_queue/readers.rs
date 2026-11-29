//! Fixed I/O threads receive blocking reads only after the async feeder obtains a window.
use super::super::{catalog::Sources, input::Input};
use crate::Error;
use std::{
    ops::Range,
    sync::{Arc, Mutex, mpsc},
    thread,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

/// Keep the window permit with its bytes until the ordered indexer returns the buffer.
pub(super) struct Window {
    pub input: Input,
    pub oversized: bool,
    _memory: OwnedSemaphorePermit,
}

type Work = Box<dyn FnOnce() + Send>;

/// A collection owns at most four readers and two ordinary payload windows per indexing worker.
#[derive(Clone)]
pub(super) struct Readers {
    sender: mpsc::Sender<Work>,
    memory: Arc<Semaphore>,
    capacity: u32,
}

impl Readers {
    pub fn new(workers: usize) -> Result<Self, Error> {
        let (sender, receiver) = mpsc::channel::<Work>();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..workers.min(4) {
            let receiver = receiver.clone();
            thread::Builder::new()
                .name("obj-file-reader".into())
                .spawn(move || {
                    loop {
                        // Release the receiver lock before opening files so readers can overlap.
                        let job = receiver.lock().unwrap().recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    }
                })?;
        }
        let capacity = u32::try_from(2 * workers).expect("worker count limited to available CPUs");
        Ok(Self {
            sender,
            memory: Arc::new(Semaphore::new(capacity as usize)),
            capacity,
        })
    }

    pub async fn read<T: Send + 'static>(
        &self,
        mut input: Input,
        sources: Arc<Sources>,
        range: Range<usize>,
        complete: impl FnOnce(Window) -> T + Send + 'static,
    ) -> Result<T, Error> {
        let oversized = input.oversized();
        let slots = if oversized { self.capacity } else { 1 };
        let memory = self
            .memory
            .clone()
            .acquire_many_owned(slots)
            .await
            .expect("open budget");
        let (send, receive) = oneshot::channel();
        self.sender
            .send(Box::new(move || {
                if send.is_closed() {
                    return;
                }
                let result = input.fill(&sources, range, oversized);
                drop(sources);
                let _ = send.send(result.map(|()| {
                    complete(Window {
                        input,
                        oversized,
                        _memory: memory,
                    })
                }));
            }))
            .map_err(|_| Error::Reader("reader pool stopped".into()))?;
        receive
            .await
            .map_err(|_| Error::Reader("batch read interrupted".into()))?
    }
}
