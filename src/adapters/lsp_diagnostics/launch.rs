//! One confined language-server child (Story 23.12, AC3-AC6).
//!
//! The registered executable runs with an empty environment, only stdin and stdout
//! (every other inherited descriptor is closed at exec), an empty private working
//! directory and no stderr, in its own process group, under the strict one-document profile. The
//! sandbox is applied before `spawn`: when it cannot confine the child nothing
//! runs. Whatever the outcome — result, error, timeout, cancellation or a
//! dropped future — the whole group is killed and the leader reaped, and nothing
//! the server says afterwards is read.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::DiagnosticsError;
use super::client::{self, ClientError, Document, Finding};
use super::registry::Registration;
use super::registry::TrustedObject;
use crate::domain::models::sandbox::{DocumentGrant, DocumentOnlyProfile};
use crate::domain::ports::SandboxManager;

/// How long the leader may take to be reaped after SIGKILL.
const REAP_GRACE: Duration = Duration::from_secs(2);

/// Kills the child's whole process group when dropped, so an abandoned check
/// (the turn was dropped, a panic) leaves nothing running.
struct Reaper {
    child: Child,
}

impl Reaper {
    fn kill_group(&mut self) {
        if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: `pid` is our own child, started as the leader of a new process group.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
    }

    /// Kill the group and wait, boundedly, for the leader.
    async fn finish(mut self) {
        self.kill_group();
        let _ = tokio::time::timeout(REAP_GRACE, self.child.wait()).await;
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// Percent-encode a path as a `file:` URI.
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut uri = String::from("file://");
    for byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(*byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// Run the one check. `deadline` bounds startup, the exchange and nothing else
/// is retried.
pub(super) async fn run_check(
    sandbox: &dyn SandboxManager,
    registration: &Registration,
    extension: &str,
    text: &str,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<Finding>, DiagnosticsError> {
    let private = tempfile::Builder::new()
        .prefix("rustain-lsp-")
        .tempdir()
        .map_err(|_| DiagnosticsError::Failed("a private working directory could not be made"))?;
    let cwd = std::fs::canonicalize(private.path())
        .map_err(|_| DiagnosticsError::Failed("a private working directory could not be made"))?;

    let grant = |object: &TrustedObject| DocumentGrant {
        path: object.path.clone(),
        dev: object.dev,
        ino: object.ino,
    };
    // The private directory is the child's working directory, entered before the
    // restriction, so it needs no read grant.
    let mut read_paths = Vec::with_capacity(registration.read_paths.len() + 1);
    read_paths.push(grant(&registration.command));
    read_paths.extend(registration.read_paths.iter().map(grant));
    let profile = DocumentOnlyProfile { read_paths };

    // The object that was validated must still be what the path names at the moment of exec.
    let still_validated = std::fs::metadata(&registration.command.path).is_ok_and(|meta| {
        meta.dev() == registration.command.dev && meta.ino() == registration.command.ino
    });
    if !still_validated {
        return Err(DiagnosticsError::ServerUnavailable);
    }

    let mut command = Command::new(&registration.command.path);
    command
        .args(&registration.args)
        .env_clear()
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    // SAFETY: runs after fork, before exec, and only issues one syscall. CLOSE_RANGE_CLOEXEC
    // marks every descriptor above stderr close-on-exec (leaving Rust's exec-error pipe usable
    // until exec), so no file or socket Rustain inherited from its launcher survives into the
    // server; the sandbox's own pre-exec hooks run after this one.
    unsafe {
        command.pre_exec(|| {
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 4u32) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Nothing has run yet: a sandbox that cannot give this profile ends the check here.
    // Grant resolution is under the same absolute deadline; the private directory and the
    // half-built command are owned here and drop on every early return.
    tokio::time::timeout_at(
        deadline,
        sandbox.apply_document_only(&mut command, &profile),
    )
    .await
    .map_err(|_| DiagnosticsError::Timeout)?
    .map_err(|_| DiagnosticsError::ConfinementUnavailable)?;
    let mut child = command.spawn().map_err(|error| {
        // The pre-exec hook reports a restriction that was not fully enforced as EPERM.
        if error.raw_os_error() == Some(libc::EPERM) {
            DiagnosticsError::ConfinementUnavailable
        } else {
            DiagnosticsError::ServerUnavailable
        }
    })?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        Reaper { child }.finish().await;
        return Err(DiagnosticsError::Failed(
            "the server's pipes were not available",
        ));
    };
    let reaper = Reaper { child };

    let uri = format!("{}/document.{extension}", file_uri(&cwd));
    let document = Document {
        uri: &uri,
        language_id: &registration.language_id,
        text,
    };
    let exchange = client::check_document(stdout, &mut stdin, &document);
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(DiagnosticsError::Cancelled),
        timed = tokio::time::timeout_at(deadline, exchange) => match timed {
            Err(_) => Err(DiagnosticsError::Timeout),
            Ok(Ok(findings)) => Ok(findings),
            Ok(Err(error)) => Err(client_failure(error)),
        },
    };
    // Stop and reap before returning: a late reply is never read.
    drop(stdin);
    reaper.finish().await;
    drop(private);
    outcome
}

fn client_failure(error: ClientError) -> DiagnosticsError {
    match error {
        ClientError::Closed => {
            DiagnosticsError::Failed("the language server ended before completing the check")
        }
        ClientError::Io => DiagnosticsError::Failed("the language server pipe failed"),
        ClientError::Unsupported => DiagnosticsError::Failed(
            "the language server does not offer pull diagnostics, so it cannot report a complete \
             check",
        ),
        ClientError::ServerError => {
            DiagnosticsError::Failed("the language server answered with an error")
        }
        ClientError::TooLarge => DiagnosticsError::InvalidResponse(
            "the language server sent more output than one check allows",
        ),
        ClientError::Invalid(reason) => DiagnosticsError::InvalidResponse(reason),
    }
}
