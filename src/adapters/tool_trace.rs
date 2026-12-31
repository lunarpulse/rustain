//! Test-only trace of the tool scheduler's order of events: a line
//! `<step> <call id> <detail>` appended to the file named by `RUSTAIN_TEST_TOOL_TRACE`.
//! Absent the variable nothing happens. The write is synchronous, so the order of lines
//! is the order of the scheduler's steps.

use std::io::Write as _;
use std::sync::Arc;

use crate::domain::services::tool_scheduler::{ToolScheduler, ToolStepObserver};

struct FileTrace;

impl ToolStepObserver for FileTrace {
    fn step(&self, step: &str, call_id: &str, detail: &str) {
        let Some(path) = std::env::var_os("RUSTAIN_TEST_TOOL_TRACE") else {
            return;
        };
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{step} {call_id} {detail}");
        }
    }
}

/// Make `scheduler` write the trace. Called wherever production code builds a scheduler.
pub fn install(scheduler: &ToolScheduler) {
    scheduler.set_step_observer(Arc::new(FileTrace));
}
