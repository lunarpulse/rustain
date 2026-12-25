//! The daemon session's conversation receiver, composed once for whatever front door is on
//! (Story 27.5, ADR-27-1-02 §1). The paired composition (`conversation_compose`) and local
//! sessions both reach the receiver through `AttachServer::conversation_session`, so there
//! is one receiver, one pair of wake meters and one scheduler however many are on.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;

use super::server::{AttachServer, WorkspaceGrantAuthority};
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::{ConversationReceiver, monotonic_ms};
#[cfg(target_os = "linux")]
use crate::adapters::conversation::scope::sync_dir;
use crate::adapters::conversation_attempt_store::FileAttemptStore;
use crate::domain::models::conversation_delivery::{LocalPrincipal, SessionIncarnation};
use crate::domain::ports::conversation_delivery::{AttemptStore, AttemptStoreError};
use crate::domain::services::conversation_mailbox::Startup;

/// A label for this host in `<host> agent` turns: the machine's own name, reduced to the
/// identifier alphabet.
pub(super) fn host_label() -> LocalPrincipal {
    let raw = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let cleaned: String = raw
        .trim()
        .chars()
        .take(32)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    LocalPrincipal::parse(if cleaned.is_empty() { "host" } else { &cleaned })
        .unwrap_or_else(|_| LocalPrincipal::parse("host").expect("a valid fallback"))
}

/// Whether this daemon can prove its conversation session is the first one it ever ran:
/// the meters of an earlier process are gone, so anything but a first start holds for a
/// full monotonic window before any wake (cold start). The marker is created exclusively
/// (owner-only), so of any number of daemons starting at once on one directory exactly one
/// creates it and is proven fresh; one that finds it, or cannot create it, is not.
pub(super) fn startup(root: &Path) -> Startup {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("started"))
    {
        Ok(mut marker) => {
            // Creating it is the claim; its content is not read.
            let _ = std::io::Write::write_all(&mut marker, b"1");
            Startup::ProvenFresh
        }
        // Another start created it first, or it cannot be recorded: not provably fresh.
        Err(_) => Startup::Continuation,
    }
}

/// The conversation root every front door of this daemon uses: `supplied` (tests), or the
/// user data directory's private conversation directory. The path is resolved without
/// touching the filesystem, judged against what this session's tool commands could write,
/// and only then created owner-only: a refusal leaves nothing behind.
pub(super) fn conversation_root(
    server: &AttachServer,
    workspace: &Path,
    supplied: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
    let root = match supplied {
        Some(root) => root,
        None => crate::infrastructure::paths::conversation_root()
            .context("its private directory is unavailable")?,
    };
    refuse_tool_writable(
        server,
        workspace,
        &root,
        "conversation directory",
        "RUSTAIN_DATA_DIR",
    )?;
    // Judged on a descriptor opened without following a link, and the whole chain of names
    // made durable: a link in place of the directory is refused, never given a mode.
    crate::infrastructure::paths::create_private_chain(&root)
        .context("its private directory cannot be created safely")?;
    Ok(root)
}

/// Refuse `path` (named `what`) when a tool command of this session could write it, or a
/// directory on the way to it, or put something inside it: one sentence, naming the variable
/// that moves it (`remedy`) and the sandbox setting that narrows the writable roots.
pub(super) fn refuse_tool_writable(
    server: &AttachServer,
    workspace: &Path,
    path: &Path,
    what: &str,
    remedy: &str,
) -> anyhow::Result<()> {
    if crate::infrastructure::sandbox::tool_writable(
        &server.app_config().sandbox,
        workspace,
        &crate::infrastructure::sandbox::HostPaths::detect(),
        path,
    ) {
        anyhow::bail!(
            "a tool command of this session could write the {what} {}. Point {remedy} at a \
             directory outside the workspace and the sandbox's writable roots, or narrow \
             [sandbox].writable_roots",
            path.display()
        );
    }
    Ok(())
}

/// The workspace's sender record in `record_dir`, owned exclusively by this process.
pub(super) fn open_store(record_dir: &Path) -> Result<Arc<dyn AttemptStore>, AttemptStoreError> {
    FileAttemptStore::open(record_dir).map(|store| Arc::new(store) as Arc<dyn AttemptStore>)
}

/// A new incarnation from the system CSPRNG: the identity of one session until it is
/// replaced.
pub(super) fn fresh_incarnation() -> SessionIncarnation {
    let mut incarnation = [0_u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut incarnation);
    SessionIncarnation::from_bytes(incarnation)
}

/// The session's receiver: the operator's `policy` (its wake limits apply to every kind of
/// principal), the workspace's fresh pairing authority for paired items, and the first
/// `incarnation`, chosen by the caller because the local mesh publishes the same value.
pub(super) fn build(
    workspace: &Path,
    policy: ConversationPolicy,
    startup: Startup,
    incarnation: SessionIncarnation,
) -> ConversationReceiver {
    ConversationReceiver::new(
        host_label(),
        incarnation,
        policy,
        startup,
        monotonic_ms(),
        Arc::new(WorkspaceGrantAuthority::new(workspace.to_path_buf())),
    )
}

/// Compose the session's receiver for local sessions (`RUSTAIN_LOCAL_SESSIONS=1`) and
/// nothing else: no peer transport, relay connection, attempt store, sender record,
/// receipt publisher or conversation tool. The writer's held-message surface exists, the
/// profile's wake limits apply, and the session receives as `session`, its workspace's
/// scope. An invalid policy table composes nothing, for any kind of principal. Returns
/// whether a receiver is composed.
///
/// `root` is the conversation root, whose first-start marker is the paired one. The
/// marker's name is made durable before the receiver exists, so a failure there leaves no
/// receiver behind.
///
/// `incarnation` is the session's first, drawn by the caller, which publishes the same
/// value as its mesh selector.
///
/// # Errors
/// The marker cannot be made durable.
#[cfg(target_os = "linux")]
pub(super) fn compose_for_local_sessions(
    server: &Arc<AttachServer>,
    selection: &crate::domain::models::profile::ProfileSelection,
    workspace: &Path,
    root: &Path,
    session: &LocalPrincipal,
    incarnation: SessionIncarnation,
) -> anyhow::Result<bool> {
    let loaded = ConversationPolicy::load_selection(selection, workspace);
    for notice in &loaded.notices {
        tracing::warn!("{notice}");
    }
    if !loaded.valid {
        tracing::warn!("conversation is off for every kind: the profile's policy is invalid");
        return Ok(false);
    }
    let first_start = startup(root);
    sync_dir(root)
        .context("the first-start marker of the conversation directory is not durable")?;
    let (receiver, _) =
        server.conversation_session(|| build(workspace, loaded.policy, first_start, incarnation));
    // The first binding wins; a receiver composed earlier keeps its own.
    receiver.bind_session(session.clone());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Daemons that start at once on one directory: exactly one creates the marker and is
    /// proven fresh, whatever the interleaving; the marker is owner-only.
    #[test]
    fn concurrent_first_starts_on_one_directory_give_exactly_one_proven_fresh() {
        use std::os::unix::fs::PermissionsExt;
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(16));
            let starts: Vec<_> = (0..16)
                .map(|_| {
                    let (root, barrier) = (dir.path().to_path_buf(), Arc::clone(&barrier));
                    std::thread::spawn(move || {
                        barrier.wait();
                        startup(&root)
                    })
                })
                .collect();
            let fresh = starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .filter(|start| matches!(start, Startup::ProvenFresh))
                .count();
            assert_eq!(fresh, 1);
            let mode = std::fs::metadata(dir.path().join("started"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(matches!(startup(dir.path()), Startup::Continuation));
        }
        // An unusable directory is never fresh.
        assert!(matches!(
            startup(Path::new("/nonexistent-s275/none")),
            Startup::Continuation
        ));
    }
}
