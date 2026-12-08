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
use super::client::{self, ClientError, Document, Finding, Setup};
use super::registry::{Initialization, Registration, TrustedObject};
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

/// Everything built before the child exists.
struct Prepared {
    private: tempfile::TempDir,
    cwd: std::path::PathBuf,
    profile: DocumentOnlyProfile,
    setup: Setup,
    document_uri: String,
}

/// The blocking part of startup: the private directory, the document file, grant identities and
/// the executable pin. Run on the blocking pool under the call's deadline; the directory is owned
/// by the result, so a result dropped after expiry cleans itself up.
fn prepare(
    registration: &Registration,
    extension: &str,
    text: &str,
    deadline: Instant,
) -> Result<Prepared, DiagnosticsError> {
    let rust_project = registration.initialization == Some(Initialization::RustProject);
    let private_error = DiagnosticsError::Failed("a private working directory could not be made");
    let mut builder = tempfile::Builder::new();
    builder.prefix("rustain-lsp-");
    // A project server reads the document from its private directory, so that directory is
    // granted to it. It lives under the user's runtime directory (`XDG_RUNTIME_DIR`, which
    // the tools cannot write) when there is one; otherwise under the temp directory, which
    // the sandbox refuses to grant when it is a tool-writable root.
    let private = if rust_project {
        builder.tempdir_in(project_base())
    } else {
        builder.tempdir()
    }
    .map_err(|_| private_error)?;
    let cwd = std::fs::canonicalize(private.path()).map_err(|_| private_error)?;

    let grant = |object: &TrustedObject| DocumentGrant {
        path: object.path.clone(),
        dev: object.dev,
        ino: object.ino,
    };
    // The private directory is the child's working directory, entered before the restriction,
    // so a bare-protocol server needs no read grant for it.
    let mut read_paths = Vec::with_capacity(registration.read_paths.len() + 3);
    read_paths.push(grant(&registration.command));
    read_paths.extend(registration.read_paths.iter().map(grant));

    // The fixed project setup: the document is written into the private directory as the root
    // module of one linked crate, and the server's options are built from this template only.
    let mut setup = Setup::default();
    let mut document_uri = format!("{}/document.{extension}", file_uri(&cwd));
    if rust_project {
        let sysroot = registration
            .sysroot
            .as_ref()
            .ok_or(DiagnosticsError::ServerUnavailable)?;
        read_paths.push(grant(sysroot));
        let root_module = cwd.join("document.rs");
        write_private_file(&root_module, text).map_err(|_| private_error)?;
        let private_meta = std::fs::metadata(&cwd).map_err(|_| private_error)?;
        read_paths.push(DocumentGrant {
            path: cwd.clone(),
            dev: private_meta.dev(),
            ino: private_meta.ino(),
        });
        document_uri = file_uri(&root_module);
        setup.root_uri = Some(file_uri(&cwd));
        setup.options = Some(serde_json::json!({
            "linkedProjects": [{
                "sysroot": sysroot.path.to_string_lossy(),
                "crates": [{
                    "root_module": root_module.to_string_lossy(),
                    "edition": "2021",
                    "deps": []
                }]
            }],
            "cargo": { "buildScripts": { "enable": false } },
            "procMacro": { "enable": false },
            "checkOnSave": false
        }));
        // Readiness must be proven before the deadline, leaving the pull a second to run.
        setup.ready_by = Some(
            deadline
                .checked_sub(Duration::from_secs(1))
                .unwrap_or(deadline),
        );
    }
    let profile = DocumentOnlyProfile { read_paths };

    // The program is exec'd by path, so its identity and content are pinned instead: the
    // object at the path must still be the validated one, with the recorded SHA-256, now.
    let pinned = registration.command.digest;
    let verified = super::registry::executable_digest(&registration.command).ok();
    if pinned.is_none() || verified != pinned {
        return Err(DiagnosticsError::ServerUnavailable);
    }
    Ok(Prepared {
        private,
        cwd,
        profile,
        setup,
        document_uri,
    })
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
    let prepared = {
        let (registration, extension, text) =
            (registration.clone(), extension.to_owned(), text.to_owned());
        tokio::time::timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                prepare(&registration, &extension, &text, deadline)
            }),
        )
        .await
        .map_err(|_| DiagnosticsError::Timeout)?
        .map_err(|_| DiagnosticsError::Failed("startup preparation failed"))??
    };
    let Prepared {
        private,
        cwd,
        profile,
        setup,
        document_uri,
    } = prepared;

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

    let document = Document {
        uri: &document_uri,
        language_id: &registration.language_id,
        text,
    };
    let exchange = client::check_document(stdout, &mut stdin, &document, &setup);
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
        ClientError::NotReady => DiagnosticsError::Failed(
            "could not establish that the language server loaded the project",
        ),
    }
}

/// Where a project server's private directory lives: the user's runtime directory, else a
/// `lsp-runtime` directory (owner-only) in the application data directory — neither is a root
/// the tools can write — and only as a last resort the temp directory, which the sandbox
/// refuses to grant when tool commands can write it.
fn project_base() -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt as _;
    if let Some(dir) = crate::infrastructure::utils::env_var_trimmed("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
    {
        return dir;
    }
    if let Ok(data) = crate::infrastructure::paths::data_dir_path() {
        let dir = data.join("lsp-runtime");
        if std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .is_ok()
        {
            return dir;
        }
    }
    std::env::temp_dir()
}

/// Create `path` (owner-only, never overwriting) with `text`.
fn write_private_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.write_all(text.as_bytes())
}
