//! The daemon session's conversation receiver, composed once for whatever front door is on
//! (Story 27.5, ADR-27-1-02 §1). The paired composition (`conversation_compose`) and local
//! sessions both reach the receiver through `AttachServer::conversation_session`, so there
//! is one receiver, one pair of wake meters and one scheduler however many are on.

use std::path::Path;
use std::sync::Arc;

use super::server::{AttachServer, WorkspaceGrantAuthority};
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::{ConversationReceiver, monotonic_ms};
use crate::domain::models::conversation_delivery::{LocalPrincipal, SessionIncarnation};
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
/// full monotonic window before any wake (cold start). The marker is created on the first
/// start, owner-only.
pub(super) fn startup(root: &Path) -> Startup {
    let marker = root.join("started");
    if marker.exists() {
        return Startup::Continuation;
    }
    match std::fs::write(&marker, b"1") {
        Ok(()) => Startup::ProvenFresh,
        // Cannot record it: not provably fresh.
        Err(_) => Startup::Continuation,
    }
}

/// The session's receiver: the operator's `policy` (its wake limits apply to every kind of
/// principal), the workspace's fresh pairing authority for paired items, and a new CSPRNG
/// incarnation.
pub(super) fn build(
    workspace: &Path,
    policy: ConversationPolicy,
    startup: Startup,
) -> ConversationReceiver {
    let mut incarnation = [0_u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut incarnation);
    ConversationReceiver::new(
        host_label(),
        SessionIncarnation::from_bytes(incarnation),
        policy,
        startup,
        monotonic_ms(),
        Arc::new(WorkspaceGrantAuthority::new(workspace.to_path_buf())),
    )
}

/// Compose the session's receiver for local sessions (`RUSTAIN_LOCAL_SESSIONS=1`) and
/// nothing else: no peer transport, relay connection, attempt store, sender record,
/// receipt publisher or conversation tool. The writer's held-message surface exists, and
/// the profile's wake limits apply. An invalid policy table composes nothing, for any
/// kind of principal. Returns whether a receiver is composed.
///
/// The first-start marker is the paired one. When it or its directory is unavailable the
/// receiver starts as a continuation (it holds automatic wakes for one window); no sender
/// record is created.
#[cfg(target_os = "linux")]
pub(super) fn compose_for_local_sessions(
    server: &Arc<AttachServer>,
    selection: &crate::domain::models::profile::ProfileSelection,
    workspace: &Path,
    marker_dir: Option<std::path::PathBuf>,
) -> bool {
    let loaded = ConversationPolicy::load_selection(selection, workspace);
    for notice in &loaded.notices {
        tracing::warn!("{notice}");
    }
    if !loaded.valid {
        tracing::warn!("conversation is off for every kind: the profile's policy is invalid");
        return false;
    }
    server.conversation_session(|| {
        let startup = marker_dir
            .map_or_else(crate::infrastructure::paths::conversation_attempts_dir, Ok)
            .map_or(Startup::Continuation, |dir| startup(&dir));
        build(workspace, loaded.policy, startup)
    });
    true
}
