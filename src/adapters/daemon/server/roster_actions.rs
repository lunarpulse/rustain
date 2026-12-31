//! The writer's checked open on the roster (Story 26.5, U4).
//!
//! An open names one target exactly and the version it was seen at. It is refused unless, at the
//! moment it takes effect, all of these still hold: the connection is trusted-local, read-write
//! and holds the writer lease *now*; the roster still shows that very target at that version
//! (a revoked pairing, a settled ask, a closed offer or a replaced reader are all gone from it);
//! and the owner agrees (the pairing is decided afresh, the offer belongs to this writer's own
//! reader). Opening only shows; answering goes through the surfaces that already own it (the
//! guest-link control for an offered dialog, the held-message surface for a held message, the
//! thread for a reply), each of which judges the lease again. Nothing here sends a key press,
//! and nothing is sent to a connection that did not ask.

use super::roster_projection::attempt_key;
use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::DaemonFrame;
use crate::adapters::daemon::roster_wire::{
    NOT_WRITER_WORDS, PEER_WORDS, RosterDetail, RosterOutcome, RosterRequest,
};
use crate::domain::models::roster::TargetRef;
use crate::domain::models::{AgentId, PeerId};

fn refused(reason: &str) -> RosterOutcome {
    RosterOutcome::Refused {
        reason: reason.to_owned(),
    }
}

impl AttachServer {
    /// Serve one `ClientFrame::Roster` and answer it to its own connection. A failed attempt is
    /// settled only once its page was queued to the connection that asked to open it.
    pub(super) async fn roster_frame(&self, conn_id: u64, request: u32, action: RosterRequest) {
        let settle = match &action {
            RosterRequest::Open {
                target:
                    TargetRef::Child {
                        agent_id,
                        attempt: Some(attempt),
                    },
                ..
            } => attempt_key(agent_id, attempt),
            _ => None,
        };
        let outcome = self.roster_action(conn_id, action).await;
        let opened = matches!(outcome, RosterOutcome::Opened { .. });
        let queued = self
            .send_to(conn_id, DaemonFrame::RosterResult { request, outcome })
            .await;
        if let (true, true, Some(key)) = (opened, queued, settle) {
            let _ = self
                .node_tree
                .settle_attempt(&self.roster.scope(), &key)
                .await;
            self.refresh_roster().await;
        }
    }

    /// The mode and tier connection `conn_id` was registered with, if it still is.
    pub(super) async fn conn_standing(&self, conn_id: u64) -> Option<(AttachMode, ConnectionTier)> {
        let reg = self.registry.lock().await;
        reg.conns
            .iter()
            .find(|conn| conn.id == conn_id)
            .map(|conn| (conn.mode, conn.tier))
    }

    /// One act of the roster from connection `conn_id`.
    pub async fn roster_action(&self, conn_id: u64, request: RosterRequest) -> RosterOutcome {
        let Some((mode, tier)) = self.conn_standing(conn_id).await else {
            return refused(NOT_WRITER_WORDS);
        };
        if tier != ConnectionTier::TrustedLocal {
            return refused(PEER_WORDS);
        }
        if mode != AttachMode::ReadWrite || !self.writer_lease_live(conn_id) {
            return refused(NOT_WRITER_WORDS);
        }
        // The roster is read again now, so the act is judged against what is true, not against
        // what the last frame said. A room is read from its record, not from the last gather.
        self.roster.forget_rooms();
        self.refresh_roster().await;
        #[cfg(test)]
        {
            let gate = self.roster.gate.lock().clone();
            if let Some(gate) = gate {
                gate.wait().await;
                gate.wait().await;
            }
        }
        match request {
            RosterRequest::Open { target, generation } => {
                self.roster_open(conn_id, target, generation).await
            }
        }
    }

    async fn roster_open(
        &self,
        conn_id: u64,
        target: TargetRef,
        generation: Option<u64>,
    ) -> RosterOutcome {
        if !self.roster.knows(&target, generation) {
            return RosterOutcome::Stale;
        }
        let key = target.key();
        let detail =
            match &target {
                TargetRef::Child { agent_id, attempt } => {
                    match self.child_page(agent_id, attempt.as_deref()).await {
                        Some(page) => RosterDetail::Child { page },
                        None => return RosterOutcome::Stale,
                    }
                }
                TargetRef::Thread { peer, .. }
                | TargetRef::Held { peer, .. }
                | TargetRef::Conversation { peer } => match self.paired_alias(peer).await {
                    Some(alias) => RosterDetail::Thread { alias },
                    None => return RosterOutcome::Stale,
                },
                TargetRef::Decision {
                    request_id,
                    offer_id,
                } => match self.roster.offer(request_id, offer_id, conn_id) {
                    Some(offer) => RosterDetail::Decision {
                        text: offer.text.expose().to_owned(),
                        choices: offer
                            .choices
                            .iter()
                            .map(|choice| (choice.id.clone(), choice.label.clone()))
                            .collect(),
                    },
                    None => return RosterOutcome::Stale,
                },
                // The room's own record is asked once more, after the roster agreed: the item must
                // still wait for this operator in this role, or nothing opens (a replacement is
                // another item and is never opened in its place).
                TargetRef::Room { room, entry, kind } => {
                    let facts = self.roster_rooms(true).await;
                    match facts.items.iter().find(|item| {
                        item.room == *room && item.entry == *entry && item.kind == *kind
                    }) {
                        Some(item) => RosterDetail::Room {
                            room_name: item.room_name.clone(),
                        },
                        None => return RosterOutcome::Stale,
                    }
                }
            };
        // The final check, immediately before the detail leaves.
        if !self.writer_lease_live(conn_id) {
            return refused(NOT_WRITER_WORDS);
        }
        RosterOutcome::Opened {
            target: key,
            detail,
        }
    }

    /// What a child is, in one short page: its name, state, model, turns and spend. Never its
    /// output or its tools' arguments. A failed attempt's page is that attempt's own (its row
    /// and the usage retained with it), never the live node that later took the same agent id;
    /// an attempt the tree no longer keeps has no page.
    async fn child_page(&self, agent_id: &AgentId, attempt: Option<&str>) -> Option<String> {
        let (view, spend) = match attempt {
            Some(text) => {
                let key = attempt_key(agent_id, text)?;
                let kept = self
                    .node_tree
                    .terminal_attempts()
                    .await
                    .into_iter()
                    .find(|kept| kept.key == key)?;
                let spend = kept
                    .usage
                    .as_ref()
                    .and_then(super::roster_projection::spend_text);
                (kept.row, spend)
            }
            None => {
                let view = self
                    .node_tree
                    .roster_views()
                    .await
                    .into_iter()
                    .find(|view| view.agent_id == *agent_id)?;
                let spend = self
                    .node_tree
                    .roster_usage()
                    .await
                    .get(agent_id)
                    .and_then(super::roster_projection::spend_text);
                (view, spend)
            }
        };
        let mut page = format!(
            "{}\nstate: {:?}\nmodel: {}\nturns: {}\ntokens: {} in, {} out",
            crate::domain::services::peer_text::sanitize_display_line(&view.subagent_type),
            view.current_status,
            crate::domain::services::peer_text::sanitize_display_line(&view.effective_model),
            view.turns,
            view.tokens_in,
            view.tokens_out,
        );
        if let Some(spend) = spend {
            page.push_str(&format!("\nspend: {spend}"));
        }
        Some(page)
    }

    /// The alias of `peer` if it is a pairing right now (read from disk, afresh).
    async fn paired_alias(&self, peer: &str) -> Option<String> {
        let workspace = self.roster.world()?.workspace.clone();
        let peer = PeerId::parse(peer).ok()?;
        tokio::task::spawn_blocking(move || {
            match crate::adapters::peer_authority::standing(&workspace, &peer) {
                crate::adapters::peer_authority::Standing::Pairing { alias, .. } => Some(alias),
                _ => None,
            }
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
#[path = "roster_actions_tests.rs"]
mod tests;
