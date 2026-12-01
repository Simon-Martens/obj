use crate::Error;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Check stride for tight synchronous loops to amortize atomic loads.
pub(crate) const CHECK_STRIDE: usize = 64;

const _: () = {
    assert!(CHECK_STRIDE > 0);
    assert!(CHECK_STRIDE.is_power_of_two());
};

/// Shared cancellation flag and optional async wakeup notifier.
struct CancelState {
    cancelled: AtomicBool,
    #[cfg(feature = "file-ingestion")]
    notify: tokio::sync::Notify,
}

/// Owner that can trigger cooperative cancellation for all tokens minted from it.
/// Dropping the source leaves its tokens active until another source clone cancels them.
#[derive(Clone)]
pub struct CancelSource(Arc<CancelState>);

impl Default for CancelSource {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelSource {
    /// Create a fresh, active (non-cancelled) cancellation source.
    pub fn new() -> Self {
        Self(Arc::new(CancelState {
            cancelled: AtomicBool::new(false),
            #[cfg(feature = "file-ingestion")]
            notify: tokio::sync::Notify::new(),
        }))
    }

    /// Mint a cloneable read-only token linked to this source.
    pub fn token(&self) -> CancelToken {
        CancelToken(Some(Arc::clone(&self.0)))
    }

    /// Signal cancellation to all linked tokens. Idempotent and thread-safe.
    pub fn cancel(&self) {
        if !self.0.cancelled.swap(true, Ordering::Release) {
            #[cfg(feature = "file-ingestion")]
            self.0.notify.notify_waiters();
        }
    }

    /// Report whether cancellation has been triggered.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }
}

/// Read-only handle checked cooperatively during query planning, scanning, sorting, and delivery.
#[derive(Clone, Default)]
pub struct CancelToken(Option<Arc<CancelState>>);

impl CancelToken {
    /// A zero-allocation token that is never cancelled.
    pub const fn none() -> Self {
        Self(None)
    }

    /// Report whether this token has been cancelled.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        match &self.0 {
            Some(state) => state.cancelled.load(Ordering::Acquire),
            None => false,
        }
    }

    /// Return `Err(Error::Cancelled)` if cancellation was triggered.
    #[inline]
    pub fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Poll once per stride in loops whose iteration count starts at zero.
    #[inline]
    pub(crate) fn check_stride(&self, index: usize) -> Result<(), Error> {
        if index.is_multiple_of(CHECK_STRIDE) {
            self.check()?;
        }
        Ok(())
    }

    /// Wait until cancellation is triggered. Never resolves for `CancelToken::none()`.
    #[cfg(feature = "file-ingestion")]
    pub async fn cancelled(&self) {
        let Some(state) = &self.0 else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            let notified = state.notify.notified();
            if state.cancelled.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
#[path = "cancel.test.rs"]
mod tests;
