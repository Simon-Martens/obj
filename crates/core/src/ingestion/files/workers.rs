//! A bounded set of Tokio tasks. Dropping the join set cancels unfinished callbacks.
use crate::Error;
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{sync::RwLock, task::JoinSet};

/// Worker claims and a per-operation budget for oversized file windows.
pub(crate) struct Jobs {
    next: AtomicUsize,
    len: usize,
    pub budget: RwLock<()>,
}
impl Jobs {
    /// A sequential page reader needs a window budget but does not claim any jobs.
    pub(crate) fn single() -> Self {
        Self {
            next: 0.into(),
            len: 0,
            budget: Default::default(),
        }
    }

    pub fn next(&self) -> Option<usize> {
        let i = self.next.fetch_add(1, Ordering::Relaxed);
        (i < self.len).then_some(i)
    }
}

pub(super) async fn run<
    T: Send + 'static,
    F: Future<Output = Result<T, Error>> + Send + 'static,
>(
    cancel: &crate::CancelToken,
    len: usize,
    workers: usize,
    mut work: impl FnMut(Arc<Jobs>) -> F,
) -> Result<Vec<T>, Error> {
    let jobs = Arc::new(Jobs {
        next: 0.into(),
        len,
        budget: Default::default(),
    });
    let mut tasks = JoinSet::new();
    for _ in 0..len.min(workers) {
        cancel.check()?;
        tasks.spawn(work(jobs.clone()));
    }
    let mut results = Vec::with_capacity(tasks.len());
    while !tasks.is_empty() {
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tasks.abort_all();
                return Err(Error::Cancelled);
            }
            result = tasks.join_next() => result.expect("nonempty worker set"),
        };
        match result.unwrap_or_else(|e| Err(Error::Reader(format!("file worker: {e}")))) {
            Ok(output) => results.push(output),
            Err(error) => {
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                return Err(error);
            }
        }
    }
    Ok(results)
}
