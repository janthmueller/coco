//! A hard mount may block a filesystem syscall past any caller deadline.
//! Keep it off async threads and never release its permits on waiter loss.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{Mutex, Semaphore, oneshot};
use tokio::time::timeout;

const MAX_CONCURRENT: usize = 4;
const DEADLINE: Duration = Duration::from_secs(3);

pub(super) struct Filesystem {
    checks: Arc<Semaphore>,
    cleanup: Arc<Semaphore>,
}

impl Default for Filesystem {
    fn default() -> Self {
        Self {
            checks: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            cleanup: Arc::new(Semaphore::new(1)),
        }
    }
}

impl Filesystem {
    pub(super) async fn check<T: Send + 'static>(
        &self,
        slot: &Arc<Mutex<()>>,
        operation: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.check_with_deadline(slot, DEADLINE, operation).await
    }

    async fn check_with_deadline<T: Send + 'static>(
        &self,
        slot: &Arc<Mutex<()>>,
        deadline: Duration,
        operation: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        timeout(deadline, self.start(slot, operation)?)
            .await
            .context("worker filesystem check timed out")?
            .context("worker filesystem check did not complete")?
    }

    pub(super) fn cleanup(&self, operation: impl FnOnce() + Send + 'static) {
        // Empty evidence directories can be left behind if the mount is down
        // or no permit is free. Never wait for cleanup to acknowledge stop.
        if let Ok(permit) = Arc::clone(&self.cleanup).try_acquire_owned() {
            let _ = std::thread::Builder::new()
                .name("coco-worker-cleanup".into())
                .spawn(move || {
                    operation();
                    drop(permit);
                });
        }
    }

    fn start<T: Send + 'static>(
        &self,
        slot: &Arc<Mutex<()>>,
        operation: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let per_workspace = Arc::clone(slot)
            .try_lock_owned()
            .context("previous worker filesystem operation is still running")?;
        let budget = Arc::clone(&self.checks)
            .try_acquire_owned()
            .context("worker filesystem operations are busy")?;
        let (tx, rx) = oneshot::channel();
        // A stuck operation cannot hold Tokio's blocking pool open at shutdown.
        let _ = std::thread::Builder::new()
            .name("coco-worker-fs".into())
            .spawn(move || {
                let result = operation();
                drop((per_workspace, budget));
                let _ = tx.send(result);
            })?;
        Ok(rx)
    }
}

#[cfg(test)]
mod tests;
