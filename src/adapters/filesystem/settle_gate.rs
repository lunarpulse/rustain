//! Test-only pause and failure injection for the terminal sync of a work record (24.4).

use crate::domain::ports::WorkRecordError;

/// A pause and failure injection point at the start of the terminal sync, only in a
/// `test-instrumentation` build and only when `RUSTAIN_TEST_WORK_RECORD_SYNC_GATE` names a
/// directory: the writer creates `reached` there, waits (bounded) for `release`, then fails the
/// sync if `fail` exists. It lets a witness hold a real writer between a visible `end` and its
/// settlement from another process, without a sleep.
pub(super) fn settle_gate() -> Result<(), WorkRecordError> {
    let Some(dir) =
        crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_WORK_RECORD_SYNC_GATE")
    else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(dir);
    mark(&dir, "reached");
    for _ in 0..3000 {
        if dir.join("release").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if dir.join("fail").exists() {
        return Err(WorkRecordError::Io("injected sync failure".into()));
    }
    Ok(())
}

/// Pause until `release` appears in the directory named by the environment variable `var`
/// (creating `reached` there first), bounded. Without the variable it does nothing.
fn pause_on(var: &str) {
    let Some(dir) = crate::infrastructure::utils::env_var_trimmed(var) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    mark(&dir, "reached");
    for _ in 0..3000 {
        if dir.join("release").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A pause in publication (24.4), after the receipt is written and synced and before the last
/// check and the link (`RUSTAIN_TEST_PUBLISH_GATE`).
pub(super) fn publish_gate() {
    pause_on("RUSTAIN_TEST_PUBLISH_GATE");
}

/// A pause at the end of the namespace scan of the last check (`RUSTAIN_TEST_SCAN_GATE`).
pub(super) fn scan_gate() {
    pause_on("RUSTAIN_TEST_SCAN_GATE");
}

/// A pause right after the link, before the identity check (`RUSTAIN_TEST_LINK_GATE`).
pub(super) fn link_gate() {
    pause_on("RUSTAIN_TEST_LINK_GATE");
}

/// Whether the directory sync after publication is to fail (a test seam).
pub(super) fn fail_directory_sync() -> bool {
    crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_PUBLISH_FAIL_DIR_SYNC").is_some()
}

/// Create the marker `name` in `dir` exclusively and without following a symlink, so a marker
/// that resolves to another file (a published receipt, say) is never truncated. An existing
/// regular file is left as it is; anything else at that name stops the process loudly.
fn mark(dir: &std::path::Path, name: &str) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = dir.join(name);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(_) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) => {}
        Err(_) => {
            eprintln!("test gate marker collision; stopping");
            std::process::exit(97);
        }
    }
}

/// Whether the namespace scan is to fail with a read error (a test seam).
pub(super) fn scan_fails() -> bool {
    crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_SCAN_FAIL").is_some()
}
