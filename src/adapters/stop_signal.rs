//! Terminal interrupt (SIGINT) and stop request (SIGTERM) for the headless
//! front doors, `rustain ask` and `rustain acp` (Story 23.1 review CR231-03,
//! R2-03, R2-04, R2-08).
//!
//! Children run in their own session (`child_env::new_session`), so a
//! terminal Ctrl+C reaches rustain only. Each front door therefore turns the
//! signal into its own cleanup — cancel the turn, stop MCP process groups —
//! and exits with `128 + signo`; a second signal while that cleanup runs exits
//! at once.

use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// A per-turn barrier for direct children, independent of the turn's writer.
#[derive(Clone, Default)]
pub(crate) struct ChildCleanupBarrier {
    inner: Arc<ChildCleanupState>,
}

#[derive(Default)]
struct ChildCleanupState {
    admission: Mutex<ChildAdmission>,
    stopped: CancellationToken,
    changed: Notify,
}

#[derive(Default)]
struct ChildAdmission {
    closed: bool,
    owners: usize,
}

/// Held by the independently scheduled child owner until wait/reap completes.
pub(crate) struct ChildCleanupPermit {
    inner: Arc<ChildCleanupState>,
}

impl ChildCleanupBarrier {
    /// Register before spawning the OS child. Once closed, no child may start.
    pub(crate) fn register(&self) -> Option<ChildCleanupPermit> {
        let mut admission = self.inner.admission.lock().unwrap();
        if admission.closed {
            return None;
        }
        admission.owners += 1;
        Some(ChildCleanupPermit {
            inner: self.inner.clone(),
        })
    }

    pub(crate) fn stop_token(&self) -> CancellationToken {
        self.inner.stopped.clone()
    }

    /// Owners that have registered and not yet released their permit.
    pub(crate) fn outstanding(&self) -> usize {
        self.inner.admission.lock().unwrap().owners
    }

    /// Close admission before cancellation, then wait only for registered owners.
    pub(crate) async fn close_and_wait(&self) {
        {
            let mut admission = self.inner.admission.lock().unwrap();
            admission.closed = true;
        }
        self.inner.stopped.cancel();
        loop {
            let notified = self.inner.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.admission.lock().unwrap().owners == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for ChildCleanupPermit {
    fn drop(&mut self) {
        let mut admission = self.inner.admission.lock().unwrap();
        admission.owners -= 1;
        if admission.owners == 0 {
            self.inner.changed.notify_waiters();
        }
    }
}

tokio::task_local! {
    /// Explicitly scoped around each headless turn; never process-global.
    pub(crate) static CHILD_CLEANUP: ChildCleanupBarrier;
}

/// The next SIGINT or SIGTERM, as its signal number.
pub async fn next_stop_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => libc::SIGINT,
            _ = async {
                match terminate.as_mut() {
                    Some(stream) => { stream.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => libc::SIGTERM,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        2
    }
}

/// After the first stop signal: a second one exits at once with `128 + signo`.
pub fn exit_on_second_signal() {
    tokio::spawn(async {
        let again = next_stop_signal().await;
        std::process::exit(128 + again);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn child_barrier_closes_admission_and_waits_for_owner() {
        let barrier = ChildCleanupBarrier::default();
        let permit = barrier.register().unwrap();
        let other = barrier.clone();
        let closing = tokio::spawn(async move { other.close_and_wait().await });
        barrier.stop_token().cancelled().await;
        assert!(barrier.register().is_none());
        assert!(!closing.is_finished());
        drop(permit);
        closing.await.unwrap();
    }
}
