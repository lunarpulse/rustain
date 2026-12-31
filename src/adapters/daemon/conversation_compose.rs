//! The daemon's composition of the paired conversation (Story 26.3, slice 6).
//!
//! Default off. Nothing here runs unless the operator's own profile enables
//! `[tools.config.conversation]`: with it off (or invalid, or only a workspace file saying
//! so) no receiver, wire, scheduler, link or tool exists, the ingress binds no front door and
//! every conversation frame is refused exactly as before. With it on, and only then, the
//! composition binds, once per daemon:
//!
//! * the session's **receiver** (operator policy, the workspace's fresh pairing authority as
//!   its [`GrantAuthority`], a new CSPRNG session incarnation) and the daemon's
//!   **scheduler**, whose request hook scopes every later turn: composed here when this is
//!   the first front door, and the very one local sessions composed at start-up when they
//!   are on (Story 27.5, `conversation_receiver`);
//! * the **wire** on the ingress, answering hello/content/receipt frames of confirmed
//!   pairings, with the writer's consent card as the enforced sender consent;
//! * the **sender link** (private attempt store, one per workspace, under the user data
//!   dir's conversation namespace) on the transport owner, so `rustain peer send` and the
//!   tool use the same link;
//! * the **conversation tool**, advertised to this daemon's agent;
//! * the **receipt publisher**, which tells a sender what happened to its message after the
//!   immediate verdict (held, released, admitted, refused), body-free.
//!
//! The bilateral opt-in is the pair of operators' policies: each side's profile must enable
//! conversation, and each side must list the other (a peer with no rule holds with no
//! interrupt, and a side that does not enable it refuses every frame).

use std::path::Path;
use std::sync::Arc;

use super::conversation_receiver::{build, conversation_root, open_store, startup};
use super::receipt_publisher::{ReceiptNote, ReceiptSender, Recipient};
use super::server::{AttachServer, DaemonConversationHost};
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::fresh_incarnation;
use crate::adapters::conversation::scope::{SessionScope, sync_dir};
use crate::adapters::rap::{
    AgentSigner, ConversationHost, ConversationLink, ConversationTool, ConversationWire,
    ReceiptBody, WIRE_VERSION, WorkspacePeerDirectory,
};
use crate::domain::ports::PeerTransport;

#[cfg(test)]
mod tests;

/// What the daemon has to hand the composition.
pub(super) struct ConversationDeps {
    pub server: Arc<AttachServer>,
    pub selection: crate::domain::models::profile::ProfileSelection,
    /// The conversation root: the first-start marker lives here, the workspace's scope
    /// record under `scopes/` and its sender record under `<scope>/`. `None` (every real
    /// daemon) is the user data dir's private conversation directory, created only once
    /// conversation is enabled.
    pub attempts_dir: Option<std::path::PathBuf>,
}

/// What a composed conversation gives back to the listener that carries it.
pub(super) struct Composed {
    /// Bound on the ingress before it runs.
    pub wire: Arc<ConversationWire>,
    /// Bound on the transport owner (`peer send`, the tool).
    pub link: Arc<ConversationLink>,
}

/// The paired route of the receipt publisher: the signed conversation wire, body-free.
#[async_trait::async_trait]
impl ReceiptSender for ConversationLink {
    async fn send(&self, to: &Recipient, note: ReceiptNote) -> bool {
        let Recipient::Paired { peer, grant } = to else {
            return false;
        };
        let body = ReceiptBody {
            v: WIRE_VERSION,
            to: peer.as_str().to_owned(),
            thread: note.thread,
            message: note.message,
            from_incarnation: note.from_incarnation,
            to_incarnation: note.to_incarnation,
            grant: grant.clone(),
            receipt: note.receipt,
        };
        self.send_receipt(peer, body).await
    }
}

fn wall_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Compose the conversation if, and only if, the operator's profile enables it.
///
/// Returns `None` (and binds nothing) when conversation is off or cannot be composed
/// safely: a conversation directory that this session's tools could write, a workspace
/// scope that cannot be opened, a first-start marker that is not durable, or an attempt
/// store that cannot be opened (another daemon owns it, an unreadable file) leaves
/// conversation off and says why, instead of sending without a durable record. Every one
/// of those is settled before a receiver of its own is composed, so a refusal leaves no
/// receiver, hook or surface behind.
pub(super) fn compose(
    deps: &ConversationDeps,
    workspace: &Path,
    transport: Arc<dyn PeerTransport>,
    secret_key: [u8; 32],
    lanes: Arc<crate::adapters::rap::FeedLanes>,
) -> Option<Composed> {
    let loaded = ConversationPolicy::load_selection(&deps.selection, workspace);
    for notice in &loaded.notices {
        tracing::warn!("{notice}");
        // A permission written while the key was inert must reach the person at the keyboard,
        // not only the log (the count of peers, never a peer's name).
        if notice == crate::adapters::conversation::policy::INTERRUPT_PERMITTED {
            deps.server.queue_writer_notice(notice);
        }
    }
    if !loaded.policy.composes() {
        return None;
    }
    let root = match conversation_root(&deps.server, workspace, deps.attempts_dir.clone()) {
        Ok(root) => root,
        Err(error) => {
            tracing::warn!("conversation is off: {error:#}");
            return None;
        }
    };
    let scope = match SessionScope::open(&root, workspace) {
        Ok(scope) => scope,
        Err(error) => {
            tracing::warn!(%error, "conversation is off: the workspace scope cannot be opened");
            return None;
        }
    };
    let record_dir = match scope.record_dir(&root) {
        Ok(dir) => dir,
        Err(error) => {
            tracing::warn!(%error, "conversation is off: its send record directory is unusable");
            return None;
        }
    };
    // The first-start marker is created here, and its name, like the scope's directory
    // names, must be durable before any send. A receiver composed earlier keeps the
    // freshness it started with; this only makes sure the marker exists.
    let first_start = startup(&root);
    if let Err(error) = sync_dir(&root) {
        tracing::warn!(%error, "conversation is off: its first-start marker is not durable");
        return None;
    }
    // The sender record is opened before any receiver of ours is published. When local
    // sessions already opened it, this front door joins their tracker instead.
    let store = if deps.server.has_attempt_tracker() {
        None
    } else {
        match open_store(&record_dir) {
            Ok(store) => Some(store),
            Err(error) => {
                tracing::warn!(%error, "conversation is off: its send record cannot be opened");
                return None;
            }
        }
    };
    // The session's one receiver: composed here when this is the first front door, the
    // existing one when local sessions composed it at startup (or the other paired
    // listener got here first).
    let (receiver, scheduler) = deps.server.conversation_session(|| {
        build(
            workspace,
            loaded.policy.clone(),
            first_start,
            fresh_incarnation(),
        )
    });
    let wall: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(wall_ms);
    let opened = || store.ok_or("the sender record was not opened");
    let attempts = match deps
        .server
        .shared_attempt_tracker(Arc::clone(&wall), opened)
    {
        Some(Ok(attempts)) => attempts,
        Some(Err(reason)) => {
            tracing::warn!("conversation is off: {reason}");
            return None;
        }
        None => return None,
    };
    if !deps.server.claim_paired_conversation() {
        tracing::warn!("conversation is off: this daemon already has a paired conversation");
        return None;
    }
    let host = Arc::new(DaemonConversationHost::new(
        Arc::clone(&receiver),
        // The writer's card, except for a peer this operator said `t` to at its pairing.
        Arc::new(crate::adapters::conversation::consent::TalkConsent::new(
            deps.server.conversation_consent(),
            loaded.policy.clone(),
        )),
    ));
    host.bind_scheduler(scheduler);

    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&secret_key));
    let link = ConversationLink::with_tracker(
        transport,
        signer,
        host.clone() as Arc<dyn ConversationHost>,
        wall,
        attempts,
        lanes,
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
    let sends_link = Arc::downgrade(&link);
    deps.server.bind_agent_sends(Arc::new(move || {
        sends_link
            .upgrade()
            .map(|link| link.recent_agent_sends(crate::adapters::rap::MAX_AGENT_SENDS))
            .unwrap_or_default()
    }));
    // A released reply tells the asking side's own record `answered`.
    let answered_link = Arc::downgrade(&link);
    deps.server
        .bind_paired_answers(Arc::new(move |peer, thread, ask, reply| {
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
        }));
    // The retired items of a replacement are told by the session itself, or by the local
    // sessions' listener when they are on (it tells both kinds before it withdraws).
    if let Some(publisher) = deps.server.receipt_publisher() {
        let sender: Arc<dyn ReceiptSender> = link.clone();
        publisher.serve_paired(&sender);
    }
    tracing::info!("paired conversation is on for this daemon (operator policy)");
    Some(Composed { wire, link })
}
