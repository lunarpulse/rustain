//! The writer's checked acts on the roster (Story 26.5, U4).
//!
//! An act names one target exactly and the version it was seen at. It is refused unless, at the
//! moment it takes effect, all of these still hold: the connection is trusted-local, read-write
//! and holds the writer lease *now*; the roster still shows that very target at that version
//! (a revoked pairing, a settled ask, a closed offer or a replaced reader are all gone from it);
//! and the owning dispatcher agrees (the pairing is decided afresh, the offer belongs to this
//! writer's own reader). Answers go through the dispatchers that already own them: the guest
//! link control for an offered dialog, the held-message surface for a held message, the node
//! tree for stopping a child. Nothing here sends a key press, and nothing is sent to a
//! connection that did not ask.

use super::roster_projection::attempt_key;
use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::{
    DaemonFrame, GuestDecisionRef, HeldPeerAction, HeldPeerOutcome, ShareOutcome,
};
use crate::adapters::daemon::roster_wire::{
    NOT_WRITER_WORDS, PEER_WORDS, RosterAnswer, RosterDetail, RosterOutcome, RosterRequest,
};
use crate::adapters::share::{Decision, OfferKind};
use crate::domain::models::roster::{TargetKey, TargetRef};
use crate::domain::models::{AgentId, PeerId};

const NO_SEND: &str = "This host cannot instruct a child or answer for you from an attached view; open the thread to reply.";
const WRONG_ANSWER: &str = "That answer does not fit what was asked.";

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
    async fn conn_standing(&self, conn_id: u64) -> Option<(AttachMode, ConnectionTier)> {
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
        // what the last frame said.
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
            RosterRequest::Send { .. } => refused(NO_SEND),
            RosterRequest::Revoke { target, generation } => {
                self.roster_revoke(conn_id, target, generation).await
            }
            RosterRequest::Decide {
                target,
                generation,
                answer,
            } => {
                self.roster_decide(conn_id, target, generation, answer)
                    .await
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
        let detail = match &target {
            TargetRef::Child { agent_id, .. } => match self.child_page(agent_id).await {
                Some(page) => RosterDetail::Child { page },
                None => return RosterOutcome::Stale,
            },
            TargetRef::Thread { peer, .. } | TargetRef::Held { peer, .. } => {
                match self.paired_alias(peer).await {
                    Some(alias) => RosterDetail::Thread { alias },
                    None => return RosterOutcome::Stale,
                }
            }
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
        };
        RosterOutcome::Opened {
            target: key,
            detail,
        }
    }

    /// Stop a local child. The target must be that child's own (not an attempt of it).
    async fn roster_revoke(&self, conn_id: u64, key: TargetKey, generation: u64) -> RosterOutcome {
        let Some(TargetRef::Child {
            agent_id,
            attempt: None,
        }) = self.roster.resolve(&key, generation)
        else {
            return RosterOutcome::Stale;
        };
        // The final check, immediately before the effect.
        if !self.writer_lease_live(conn_id) {
            return refused(NOT_WRITER_WORDS);
        }
        match self
            .node_tree
            .cascade_kill(&agent_id, std::time::Duration::from_secs(2))
            .await
        {
            Ok(_) => {
                self.refresh_roster().await;
                RosterOutcome::Done { target: key }
            }
            Err(_) => refused("That child could not be stopped."),
        }
    }

    async fn roster_decide(
        &self,
        conn_id: u64,
        key: TargetKey,
        generation: u64,
        answer: RosterAnswer,
    ) -> RosterOutcome {
        match self.roster.resolve(&key, generation) {
            Some(TargetRef::Decision {
                request_id,
                offer_id,
            }) => {
                let Some(offer) = self.roster.offer(&request_id, &offer_id, conn_id) else {
                    return RosterOutcome::Stale;
                };
                let decision = match answer {
                    RosterAnswer::Allow if offer.kind == OfferKind::Tool => Decision::AllowOnce,
                    RosterAnswer::Deny => Decision::Deny,
                    RosterAnswer::Choose(id)
                        if offer.kind == OfferKind::Question
                            && offer.choices.iter().any(|choice| choice.id == id) =>
                    {
                        Decision::Choose(id)
                    }
                    _ => return refused(WRONG_ANSWER),
                };
                let Some(control) = self.share.get() else {
                    return refused(crate::adapters::share::SHARING_OFF);
                };
                // The final check, immediately before the answer leaves.
                if !self.writer_lease_live(conn_id) {
                    return refused(NOT_WRITER_WORDS);
                }
                let outcome = control
                    .decide(
                        GuestDecisionRef {
                            request_id,
                            offer_id,
                        },
                        decision,
                        conn_id,
                    )
                    .await;
                match outcome {
                    ShareOutcome::Refused { reason } => RosterOutcome::Refused { reason },
                    _ => RosterOutcome::Done { target: key },
                }
            }
            Some(TargetRef::Held { peer, message }) => {
                let release = match answer {
                    RosterAnswer::Release => true,
                    RosterAnswer::Discard => false,
                    _ => return refused(WRONG_ANSWER),
                };
                let Some(surface) = self.held_surface.get() else {
                    return RosterOutcome::Stale;
                };
                // The held-message surface asks the lease again at the moment of the effect.
                let outcome = self
                    .held_peer_messages(
                        conn_id,
                        AttachMode::ReadWrite,
                        ConnectionTier::TrustedLocal,
                        HeldPeerAction::Decide {
                            peer,
                            message,
                            incarnation: surface.incarnation(),
                            generation,
                            release,
                        },
                    )
                    .await;
                match outcome {
                    HeldPeerOutcome::Released | HeldPeerOutcome::Discarded => {
                        self.refresh_roster().await;
                        RosterOutcome::Done { target: key }
                    }
                    HeldPeerOutcome::Refused { reason } => RosterOutcome::Refused { reason },
                    _ => refused("That message could not be decided."),
                }
            }
            Some(_) => refused(WRONG_ANSWER),
            None => RosterOutcome::Stale,
        }
    }

    /// What a child is, in one short page: its name, state, model, turns and spend. Never its
    /// output or its tools' arguments.
    async fn child_page(&self, agent_id: &AgentId) -> Option<String> {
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
