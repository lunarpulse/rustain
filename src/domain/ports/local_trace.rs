//! Story 23.8 — port through which the turn runtime hands one measured
//! provider span to a local recorder (consent is decided by whoever supplies
//! the recorder; the runtime only sees `Some`/`None`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::domain::models::local_trace::ProviderSpan;

/// Receives finished spans. Called synchronously from the turn task after the
/// operation is measured and its accounting settled, so implementations must
/// not block for long, must never panic into the caller, and must report their
/// own failures through [`warn_recording_failed_once`] instead of returning
/// them: recording never changes a turn's result.
pub trait LocalTraceRecorder: Send + Sync {
    /// `session_id` is the usage-ledger key of the turn (never exposed in the
    /// stored record); the adapter derives its own file key from it.
    fn record(&self, session_id: &str, span: ProviderSpan);
}

/// Shared handle passed to the runtime; `None` there means recording is off.
pub type TraceRecorder = Arc<dyn LocalTraceRecorder>;

static WARNED: AtomicBool = AtomicBool::new(false);

/// The single static local warning for a failed recording step. At most one is
/// emitted per process lifetime, which is one run of the enabled instance.
/// The text names no path, session, provider or error detail.
pub fn warn_recording_failed_once() {
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("local trace recording is incomplete; some provider spans were not saved");
    }
}
