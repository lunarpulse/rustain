//! The writer's door to guest links (Story 26.4, slice S1): see the links, turn sharing on or
//! off, make a link, end one.
//!
//! Present only in a daemon that composed [`ShareControl`] (paired conversation on, beside a
//! peer transport). Every act of this surface needs the current writer: a trusted-local
//! attachment, read-write, whose connection holds the live writer lease. A read-only
//! attachment, a peer-tier connection and a connection that lost the lease are refused before
//! the issuer is touched, even to read, and the lease is asked again immediately before each
//! effect inside the control. The actions that belong to the other end of a link (open a
//! pasted link, say something, stop, decide) are not served by an issuer: they are refused
//! with [`SHARING_OFF`], whoever asks.

use std::sync::Arc;

use async_trait::async_trait;

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::{ShareAction, ShareOutcome};
use crate::adapters::share::{Role, SHARING_OFF};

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
    /// The state: the switch, the roles served and the grants.
    async fn status(&self) -> ShareOutcome;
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
                Some(control) => control.status().await,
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
            ShareAction::Open { .. }
            | ShareAction::Resume
            | ShareAction::Retry
            | ShareAction::Close
            | ShareAction::Send { .. }
            | ShareAction::Stop { .. }
            | ShareAction::Decide { .. } => refused(SHARING_OFF),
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

    /// The writer `conn_id` leaves: its lease is gone for good.
    pub(in crate::adapters::daemon) fn lose_writer_lease_for_test(&self, conn_id: u64) {
        self.writers_gone
            .fetch_max(conn_id, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
#[path = "share_surface_tests.rs"]
mod tests;
