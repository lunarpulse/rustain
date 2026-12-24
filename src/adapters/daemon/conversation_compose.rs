//! The daemon's composition of the paired conversation (Story 26.3, slice 6).
//!
//! Default off. Nothing here runs unless the operator's own profile enables
//! `[tools.config.conversation]`: with it off (or invalid, or only a workspace file saying
//! so) no receiver, wire, scheduler, link or tool exists, the ingress binds no front door and
//! every conversation frame is refused exactly as before. With it on, and only then, the
//! composition binds, once per daemon:
//!
//! * the **receiver** (operator policy, the workspace's fresh pairing authority as its
//!   [`GrantAuthority`], a new CSPRNG session incarnation) and the daemon's **scheduler**,
//!   whose request hook scopes every later turn;
//! * the **wire** on the ingress, answering hello/content/receipt frames of confirmed
//!   pairings, with the writer's consent card as the enforced sender consent;
//! * the **sender link** (private attempt store under the user data dir) on the transport
//!   owner, so `rustain peer send` and the tool use the same link;
//! * the **conversation tool**, advertised to this daemon's agent;
//! * the **receipt publisher**, which tells a sender what happened to its message after the
//!   immediate verdict (held, released, admitted, refused), body-free.
//!
//! The bilateral opt-in is the pair of operators' policies: each side's profile must enable
//! conversation, and each side must list the other (a peer with no rule holds with no
//! interrupt, and a side that does not enable it refuses every frame).

use std::path::Path;
use std::sync::Arc;

use super::server::{AttachServer, DaemonConversationHost, WorkspaceGrantAuthority};
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::{ConversationReceiver, monotonic_ms};
use crate::adapters::conversation_attempt_store::FileAttemptStore;
use crate::adapters::rap::{
    AgentSigner, ConversationHost, ConversationLink, ConversationTool, ConversationWire,
    WorkspacePeerDirectory,
};
use crate::domain::models::conversation_delivery::{LocalPrincipal, SessionIncarnation};
use crate::domain::ports::PeerTransport;
use crate::domain::ports::conversation_delivery::AttemptStore;
use crate::domain::services::conversation_mailbox::Startup;

mod publisher;

#[cfg(test)]
mod tests;

/// What the daemon has to hand the composition.
pub(super) struct ConversationDeps {
    pub server: Arc<AttachServer>,
    pub selection: crate::domain::models::profile::ProfileSelection,
    /// Where the private sender record lives. `None` (every real daemon) is the user data
    /// dir's private conversation directory, created only once conversation is enabled.
    pub attempts_dir: Option<std::path::PathBuf>,
}

/// What a composed conversation gives back to the listener that carries it.
pub(super) struct Composed {
    /// Bound on the ingress before it runs.
    pub wire: Arc<ConversationWire>,
    /// Bound on the transport owner (`peer send`, the tool).
    pub link: Arc<ConversationLink>,
}

fn wall_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A label for this host in `<host> agent` turns: the machine's own name, reduced to the
/// identifier alphabet.
fn host_label() -> LocalPrincipal {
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
fn startup(root: &Path) -> Startup {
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

/// Compose the conversation if, and only if, the operator's profile enables it.
///
/// Returns `None` (and binds nothing) when conversation is off or cannot be composed
/// safely: an attempt store that cannot be opened (another daemon owns it, an unreadable
/// file) leaves conversation off and says why, instead of sending without a durable
/// record.
pub(super) fn compose(
    deps: &ConversationDeps,
    workspace: &Path,
    transport: Arc<dyn PeerTransport>,
    secret_key: [u8; 32],
) -> Option<Composed> {
    let loaded = ConversationPolicy::load_selection(&deps.selection, workspace);
    for notice in &loaded.notices {
        tracing::warn!("{notice}");
    }
    if !loaded.policy.enabled() {
        return None;
    }
    let attempts_dir = match deps
        .attempts_dir
        .clone()
        .map_or_else(crate::infrastructure::paths::conversation_attempts_dir, Ok)
    {
        Ok(dir) => dir,
        Err(error) => {
            tracing::warn!(%error, "conversation is off: its private directory is unavailable");
            return None;
        }
    };
    let store: Arc<dyn AttemptStore> = match FileAttemptStore::open(&attempts_dir) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            tracing::warn!(%error, "conversation is off: its send record cannot be opened");
            return None;
        }
    };
    let startup = startup(&attempts_dir);

    let mut incarnation = [0_u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut incarnation);
    let receiver = Arc::new(ConversationReceiver::new(
        host_label(),
        SessionIncarnation::from_bytes(incarnation),
        loaded.policy,
        startup,
        monotonic_ms(),
        Arc::new(WorkspaceGrantAuthority::new(workspace.to_path_buf())),
    ));
    let host = Arc::new(DaemonConversationHost::new(
        Arc::clone(&receiver),
        deps.server.conversation_consent(),
    ));
    let Some(scheduler) = deps.server.bind_conversation(Arc::clone(&receiver)) else {
        tracing::warn!("conversation is off: this daemon already has a conversation session");
        return None;
    };
    host.bind_scheduler(Arc::clone(&scheduler));

    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&secret_key));
    let link = ConversationLink::new(
        transport,
        signer,
        host.clone() as Arc<dyn ConversationHost>,
        store,
        wall_ms,
    );
    let wire = Arc::new(ConversationWire::new(
        host.clone() as Arc<dyn ConversationHost>,
        Arc::clone(&link),
    ));
    let tool = Arc::new(ConversationTool::new(
        Arc::clone(&link),
        Arc::new(WorkspacePeerDirectory::new(workspace)),
    ));
    deps.server.bind_conversation_tool(tool);
    // The writer's held-message surface: a release re-decides the pairing, tells the
    // asking side's own record `answered` for a released reply, and nudges the scheduler.
    let answered_link = Arc::downgrade(&link);
    let lease_server = Arc::downgrade(&deps.server);
    let surface = Arc::new(
        super::server::conversation_surface::ConversationSurface::new(
            Arc::clone(&receiver),
            Arc::new(move |peer, thread, ask, reply| {
                if let Some(link) = answered_link.upgrade() {
                    link.note_local(
                        peer,
                        thread,
                        ask,
                        crate::domain::models::conversation_delivery::DeliveryReceipt::Answered(
                            reply.clone(),
                        ),
                    );
                }
            }),
            Arc::new(move || {
                let scheduler = Arc::clone(&scheduler);
                tokio::spawn(async move {
                    scheduler
                        .run(crate::domain::services::conversation_mailbox::Boundary::Idle)
                        .await;
                });
            }),
            Arc::new(move |epoch| {
                lease_server
                    .upgrade()
                    .is_some_and(|server| server.writer_lease_live(epoch))
            }),
        ),
    );
    deps.server.bind_held_surface(surface);
    publisher::spawn(&receiver, &host, &link);
    tracing::info!("paired conversation is on for this daemon (operator policy)");
    Some(Composed { wire, link })
}
