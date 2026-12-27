//! The writer's door to guest links (Story 26.4, slice S1): see the links, turn sharing on or
//! off, make a link, end one.
//!
//! Present only in a daemon that composed [`ShareControl`] (paired conversation on, beside a
//! peer transport). Every act of this surface needs the current writer: a trusted-local
//! attachment, read-write, whose connection holds the live writer lease. A read-only
//! attachment, a peer-tier connection and a connection that lost the lease are refused before
//! the issuer is touched, even to read, and the lease is asked again immediately before each
//! effect inside the control.
//!
//! Both ends of a link are here. The issuer's acts are `Status`, `Enable`, `Mint` and
//! `Revoke`. The holder's are `Open` (a pasted link), `Resume`, `Retry` and `Close` of the one
//! reader this writer has, whose events come back as `ShareReader` frames to the connection
//! that opened it, and `Send` and `Stop` on that reader's link (the issuer decides what its role
//! may do). Deciding belongs to a later slice and is refused with [`SHARING_OFF`], whoever
//! asks.

use std::sync::Arc;

use async_trait::async_trait;

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::{
    AttachSnapshot, DaemonFrame, GuestDecisionRef, ReaderEvent, ShareAction, ShareOutcome,
};
use crate::adapters::share::projection::PeerRow;
use crate::adapters::share::{Decision, LinkText, PrivateText, Role, SHARING_OFF};
use crate::domain::models::conversation_delivery::DeliveryMode;
use crate::infrastructure::runtime::event_bus::RawEvent;

const PEER_TIER: &str = "Links are managed from this host's own attachment only.";
/// Said to a connection that is not the current writer.
pub const NOT_WRITER: &str = "Read-only: writer permission lost.";
const NOT_COMPOSED: &str =
    "Sharing needs paired conversation on this host, and this daemon has none.";

/// What the daemon does for the writer's link acts. The control owns the issuer, the switch
/// and the pairings; the surface only decides who may ask. Every method takes the writer
/// connection that asked and asks the lease again at the moment of its effect.
#[async_trait]
pub trait ShareControl: Send + Sync {
    /// The state: the switch, the roles served, the grants and the reader `lease_generation`
    /// opened, if it has one.
    async fn status(&self, lease_generation: u64) -> ShareOutcome;
    /// Turn sharing on or off in the operator's own settings.
    async fn enable(&self, on: bool, lease_generation: u64) -> ShareOutcome;
    /// Make a link for `role`; `audience` names one paired host by alias.
    async fn mint(
        &self,
        role: Role,
        dialogs: bool,
        audience: Option<String>,
        lease_generation: u64,
    ) -> ShareOutcome;
    /// End the link whose id the list shows.
    async fn revoke(&self, link_id: &str, lease_generation: u64) -> ShareOutcome;
    /// Open the one reader on a pasted link, for the writer connection `lease_generation`.
    async fn open(&self, link: &LinkText, lease_generation: u64) -> ShareOutcome;
    /// Ask the open reader's stream again over a new connection.
    async fn resume(&self, lease_generation: u64) -> ShareOutcome;
    /// Start the open reader's first load again after it failed.
    async fn retry(&self, lease_generation: u64) -> ShareOutcome;
    /// Close the open reader.
    async fn close(&self, lease_generation: u64) -> ShareOutcome;
    /// Say `text` to the watched agent over the open reader's link, if it grants control.
    async fn say(
        &self,
        text: &PrivateText,
        mode: DeliveryMode,
        say: u32,
        lease_generation: u64,
    ) -> ShareOutcome;
    /// Stop the turn `turn` of the watched agent, if the open reader's link grants control.
    async fn stop(&self, turn: u64, lease_generation: u64) -> ShareOutcome;
    /// Answer one dialog the open reader's link was offered. What became of it comes back as
    /// the reader's events, never as this answer.
    async fn decide(
        &self,
        decision: GuestDecisionRef,
        outcome: Decision,
        lease_generation: u64,
    ) -> ShareOutcome;
    /// The host that issued the link the open reader of writer connection `lease_generation`
    /// watches (Story 26.5: it names the row an offer belongs to). `None` when no reader is
    /// open for that connection.
    async fn reader_host(&self, _lease_generation: u64) -> Option<String> {
        None
    }
    /// One event of the session, for the holders this daemon serves.
    async fn on_event(&self, event: &RawEvent);
    /// The turn a stop can name changed: `Some` when it began, `None` when it ended.
    async fn on_turn(&self, generation: Option<u64>);
}

fn refused(reason: &str) -> ShareOutcome {
    ShareOutcome::Refused {
        reason: reason.to_owned(),
    }
}

impl AttachServer {
    /// Give the writer's link acts a control (once). Without one every act answers that
    /// sharing is off, or cannot be turned on.
    pub fn bind_share(&self, control: Arc<dyn ShareControl>) -> bool {
        self.share.set(control).is_ok()
    }

    /// One act of the link surface, from connection `conn_id`.
    pub(super) async fn share_act(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: ShareAction,
    ) -> ShareOutcome {
        if tier != ConnectionTier::TrustedLocal {
            return refused(PEER_TIER);
        }
        if mode != AttachMode::ReadWrite || !self.writer_lease_live(conn_id) {
            return refused(NOT_WRITER);
        }
        let control = self.share.get();
        match action {
            ShareAction::Status => match control {
                Some(control) => control.status(conn_id).await,
                None => ShareOutcome::Status {
                    enabled: false,
                    roles: Vec::new(),
                    grants: Vec::new(),
                    reader: None,
                },
            },
            ShareAction::Enable(on) => match control {
                Some(control) => control.enable(on, conn_id).await,
                None if on => refused(NOT_COMPOSED),
                None => ShareOutcome::Done,
            },
            ShareAction::Mint {
                role,
                dialogs,
                audience,
            } => match control {
                Some(control) => control.mint(role, dialogs, audience, conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Revoke { link_id } => match control {
                Some(control) => control.revoke(&link_id, conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Open { link } => match control {
                Some(control) => control.open(&link, conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Resume => match control {
                Some(control) => control.resume(conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Retry => match control {
                Some(control) => control.retry(conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Close => match control {
                Some(control) => {
                    let outcome = control.close(conn_id).await;
                    // The grant is ended: the roster stops offering what it could have answered.
                    self.roster_reader_closed(conn_id).await;
                    outcome
                }
                None => ShareOutcome::Done,
            },
            ShareAction::Send { text, mode, say } => match control {
                Some(control) => control.say(&text, mode, say, conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Stop { turn } => match control {
                Some(control) => control.stop(turn, conn_id).await,
                None => refused(SHARING_OFF),
            },
            ShareAction::Decide { decision, outcome } => match control {
                Some(control) => control.decide(decision, outcome, conn_id).await,
                None => refused(SHARING_OFF),
            },
        }
    }
}

impl AttachServer {
    /// The rows of this session as a guest may read them, and whether the bound left older
    /// ones out: the Peer projection of the transcript as it is now, never the transcript
    /// itself. `None` when the session cannot be projected.
    pub(in crate::adapters::daemon) async fn share_rows(&self) -> Option<(Vec<PeerRow>, bool)> {
        let snapshot = {
            let conv = self.conversation.lock().await;
            AttachSnapshot {
                conversation_id: conv.id.clone(),
                transcript: conv.messages.clone(),
                permission_mode: self.core.security.current_mode(),
                channels: Vec::new(),
                blocked_actions_waiting: 0,
                pending_consent_cards: 0,
                retained_approvals: 0,
                peer_row_controls: std::collections::BTreeMap::new(),
                peer_row_revision: 0,
                recipient_context_ids: Vec::new(),
                withheld_tool_inputs: Vec::new(),
                effort: None,
            }
        };
        let (rows, omitted, _counts) =
            crate::adapters::daemon::peer_session_projection::project_rows(&snapshot, &[]).ok()?;
        Some((rows, omitted))
    }

    /// One event of a reader to the writer connection `conn` that opened it. `false` when that
    /// connection is not the writer now: the reader has no one to show it to.
    pub(in crate::adapters::daemon) async fn send_share_event(
        &self,
        conn: u64,
        event: ReaderEvent,
    ) -> bool {
        if !self.writer_lease_live(conn) {
            return false;
        }
        self.roster_share_event(conn, &event).await;
        self.send_to(conn, DaemonFrame::ShareReader { event }).await;
        true
    }

    /// Tell the guest links which turn can be stopped now: `Some` when a stoppable turn began,
    /// `None` when the turn ended.
    pub(super) async fn share_turn(&self, generation: Option<u64>) {
        if let Some(control) = self.share.get() {
            control.on_turn(generation).await;
        }
    }

    /// Offer one event of the session to the guest links, if any are bound.
    pub(super) async fn share_publish(&self, event: &RawEvent) {
        if let Some(control) = self.share.get() {
            control.on_event(event).await;
        }
    }
}

#[cfg(test)]
impl AttachServer {
    /// Make connection `conn_id` the writer holding the lease, for composition tests outside
    /// this module.
    pub(in crate::adapters::daemon) fn hold_writer_lease_for_test(&self, conn_id: u64) {
        self.last_writer_conn_id
            .store(conn_id, std::sync::atomic::Ordering::SeqCst);
    }

    /// Register a connection and return what is sent to it, for composition tests outside this
    /// module.
    pub(in crate::adapters::daemon) async fn attach_for_test(
        &self,
        id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
    ) -> tokio::sync::mpsc::Receiver<DaemonFrame> {
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        self.registry.lock().await.conns.push(super::Conn {
            id,
            tx,
            terminal_tx: tokio::sync::watch::channel(None).0,
            mode,
            tier,
            approval_ready: true,
        });
        rx
    }

    /// Put `messages` in the conversation this session shows.
    pub(in crate::adapters::daemon) async fn set_transcript_for_test(
        &self,
        messages: Vec<crate::domain::models::ChatMessage>,
    ) {
        self.conversation.lock().await.messages = messages;
    }

    /// The conversation's own id, so that a transcript can be made too large to project.
    pub(in crate::adapters::daemon) async fn set_conversation_id_for_test(&self, id: String) {
        self.conversation.lock().await.id = id;
    }

    /// The writer `conn_id` leaves: its lease is gone for good.
    pub(in crate::adapters::daemon) fn lose_writer_lease_for_test(&self, conn_id: u64) {
        self.writers_gone
            .fetch_max(conn_id, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
#[path = "share_surface_tests.rs"]
mod tests;
