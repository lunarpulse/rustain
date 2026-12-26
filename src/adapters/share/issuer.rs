//! The issuing host's table of guest links (Story 26.4, ADR-26-4-01 §3).
//!
//! One [`Issuer`] holds every grant of one daemon, in memory only. A grant is minted by the
//! local writer for one paired audience, one role and one session; it is claimed once, by
//! that audience, within [`CLAIM_WINDOW`] of the issuer's own clock; and it ends at the first
//! of: a revoke, the end of its session, the loss of its pairing, sharing turned off, or the
//! end of the process. The writer connection that minted it is checked at the mint only:
//! closing that terminal does not end a link.
//!
//! The table is a plain value behind `&mut self`: a daemon keeps it behind one lock, so a
//! claim and an invalidation are never concurrent. Every operation re-reads the three things a
//! grant lives inside (the session and the pairing) through [`IssuerWorld`] and
//! ends a grant whose fence no longer holds, so a claim that follows an invalidation can only
//! be refused.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::clock::Tick;
use super::grant::{GrantFence, GrantOptions, Role, RoleSet};
use super::link::{HolderProof, LinkId, LinkSecret, ShareLink};
use super::wire::{ClaimBody, EndReason, ResumeBody, RevokeBody, ShareRefusal};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{GrantId, SessionIncarnation};

/// Grants one issuer holds at once; a mint beyond this is refused.
pub const MAX_GRANTS: usize = 32;

/// How long an unclaimed link can be claimed, on the issuer's clock.
pub const CLAIM_WINDOW: Duration = Duration::from_secs(600);

/// Why a grant is over; the same words the holder is told ([`EndReason`]).
pub type FenceReason = EndReason;

/// What a grant lives inside, read fresh on every operation.
pub trait IssuerWorld: Send + Sync {
    /// Whether the attached writer connection `generation` is the writer now.
    fn lease_live(&self, generation: u64) -> bool;
    /// The session this daemon is in now.
    fn session(&self) -> SessionIncarnation;
    /// The identifier of the exact pairing with `peer` if it is a qualified one now.
    fn pairing(&self, peer: &PeerId) -> Option<GrantId>;
}

/// What the writer asks for when minting.
#[derive(Clone, Debug)]
pub struct MintRequest {
    pub role: Role,
    pub options: GrantOptions,
    /// The one paired host that may claim the link.
    pub audience: PeerId,
    /// The writer connection minting it (`writer_lease_live` reads it).
    pub lease_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MintRefusal {
    /// The role is not switched on in this build.
    RoleOff,
    /// Deciding a dialog needs the control role.
    DialogsNeedControl,
    /// The writer connection is not the writer now.
    NotWriter,
    /// The audience is not a qualified pairing now.
    NotPaired,
    /// [`MAX_GRANTS`] are held.
    TooMany,
    /// The clock could not be read, so no deadline can be kept.
    ClockUnavailable,
}

impl MintRefusal {
    /// The sentence a person reads.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::RoleOff => "That kind of link is not available yet.",
            Self::DialogsNeedControl => "Deciding a dialog needs a control link.",
            Self::NotWriter => "Only the current writer can make a link.",
            Self::NotPaired => "That host is not paired with this one.",
            Self::TooMany => "There are 32 links already. Revoke one first.",
            Self::ClockUnavailable => "This host's clock cannot be read, so no link can be made.",
        }
    }
}

/// A fresh link: its text goes to the writer once and is not kept.
#[derive(Clone, Debug)]
pub struct Minted {
    pub link: ShareLink,
    pub id: LinkId,
}

/// Where a listed grant stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowState {
    /// Minted, not claimed; `left` is what remains of the claim window.
    Waiting { left: Duration },
    /// Claimed: a holder is bound.
    Held,
}

/// One grant as the writer's list shows it. Never carries a secret or a proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantRow {
    pub link: LinkId,
    pub role: Role,
    pub options: GrantOptions,
    pub audience: PeerId,
    /// Time since it was made, on the issuer's clock.
    pub age: Duration,
    pub state: RowState,
}

/// What a grant's end tells the caller: whom to tell, if anyone was bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub link: LinkId,
    pub audience: PeerId,
    pub why: EndReason,
    /// Whether a holder had claimed it (an unclaimed link has nobody to tell).
    pub claimed: bool,
}

/// What an accepted claim or resume grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admitted {
    pub link: LinkId,
    pub role: Role,
    pub options: GrantOptions,
    /// The holder connection generation now current.
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimDecision {
    Accepted(Admitted),
    Refused(ShareRefusal),
}

/// What a resume or a check of a bound holder decides.
pub type HolderDecision = ClaimDecision;

enum Binding {
    Unclaimed,
    Claimed { proof: HolderProof, generation: u64 },
}

struct Grant {
    role: Role,
    options: GrantOptions,
    audience: PeerId,
    fence: GrantFence,
    secret: LinkSecret,
    /// When the link was made, on the issuer's clock.
    minted: Tick,
    /// The first tick at which the link can no longer be claimed.
    deadline: Tick,
    binding: Binding,
}

pub struct Issuer {
    origin: PeerId,
    roles: RoleSet,
    world: Arc<dyn IssuerWorld>,
    grants: HashMap<LinkId, Grant>,
    /// Grants that ended inside an operation, not yet handed to the caller.
    ended: Vec<Ended>,
}

impl Issuer {
    /// `origin` is this host's peer id (what a link names), `roles` the roles switched on
    /// ([`super::grant::ACTIVE_ROLES`] in production).
    #[must_use]
    pub fn new(origin: PeerId, roles: RoleSet, world: Arc<dyn IssuerWorld>) -> Self {
        Self {
            origin,
            roles,
            world,
            grants: HashMap::new(),
            ended: Vec::new(),
        }
    }

    /// Whether `grant`'s anchors (its session and its pairing) still hold.
    fn fence_holds(&self, grant: &Grant) -> bool {
        self.fence_loss(grant).is_none()
    }

    fn end(&mut self, link: &LinkId, why: EndReason) -> Option<Ended> {
        let grant = self.grants.remove(link)?;
        Some(Ended {
            link: *link,
            audience: grant.audience,
            why,
            claimed: matches!(grant.binding, Binding::Claimed { .. }),
        })
    }

    /// Drop the unclaimed grants whose window is over (they are final and nobody is bound).
    fn purge_expired(&mut self, now: Tick) {
        self.grants.retain(|_, grant| {
            !matches!(grant.binding, Binding::Unclaimed) || now.is_before(grant.deadline)
        });
    }

    /// End every grant whose fence no longer holds. The reason is the first anchor found
    /// gone, in the order: session, pairing.
    pub fn sweep(&mut self) -> Vec<Ended> {
        self.sweep_buffered();
        self.take_ended()
    }

    /// The grants that ended inside another operation (a claim, a mint, a list, a check
    /// swept them first), until now: the caller tells their holders. Every operation of this
    /// issuer can end grants, so the caller drains this after each one.
    pub fn take_ended(&mut self) -> Vec<Ended> {
        std::mem::take(&mut self.ended)
    }

    fn sweep_buffered(&mut self) {
        let gone: Vec<(LinkId, EndReason)> = self
            .grants
            .iter()
            .filter_map(|(link, grant)| self.fence_loss(grant).map(|why| (*link, why)))
            .collect();
        for (link, why) in gone {
            self.end_buffered(&link, why);
        }
    }

    fn end_buffered(&mut self, link: &LinkId, why: EndReason) {
        if let Some(ended) = self.end(link, why) {
            self.ended.push(ended);
        }
    }

    fn fence_loss(&self, grant: &Grant) -> Option<EndReason> {
        if self.world.session() != grant.fence.session {
            Some(EndReason::SessionEnded)
        } else if self.world.pairing(&grant.audience).as_ref() != Some(&grant.fence.pairing) {
            Some(EndReason::PeerRevoked)
        } else {
            None
        }
    }

    /// Make a link. The link text is the caller's to show once.
    ///
    /// # Errors
    /// [`MintRefusal`]: nothing was minted.
    pub fn mint(&mut self, request: MintRequest, now: Tick) -> Result<Minted, MintRefusal> {
        if !self.roles.contains(request.role) {
            return Err(MintRefusal::RoleOff);
        }
        let options = GrantOptions::for_role(request.role, request.options.dialogs)
            .map_err(|_| MintRefusal::DialogsNeedControl)?;
        let deadline = now
            .plus(CLAIM_WINDOW)
            .ok_or(MintRefusal::ClockUnavailable)?;
        if !self.world.lease_live(request.lease_generation) {
            return Err(MintRefusal::NotWriter);
        }
        let pairing = self
            .world
            .pairing(&request.audience)
            .ok_or(MintRefusal::NotPaired)?;
        self.sweep_buffered();
        self.purge_expired(now);
        if self.grants.len() >= MAX_GRANTS {
            return Err(MintRefusal::TooMany);
        }
        let id = LinkId::random();
        let secret = LinkSecret::random();
        let link = ShareLink::new(self.origin.clone(), id, secret.clone());
        self.grants.insert(
            id,
            Grant {
                role: request.role,
                options,
                audience: request.audience,
                fence: GrantFence {
                    lease_generation: request.lease_generation,
                    session: self.world.session(),
                    pairing,
                },
                secret,
                minted: now,
                deadline,
                binding: Binding::Unclaimed,
            },
        );
        Ok(Minted { link, id })
    }

    /// The writer's list, in link order (stable between two reads).
    pub fn list(&mut self, now: Tick) -> Vec<GrantRow> {
        self.sweep_buffered();
        self.purge_expired(now);
        let mut rows: Vec<GrantRow> = self
            .grants
            .iter()
            .map(|(link, grant)| GrantRow {
                link: *link,
                role: grant.role,
                options: grant.options,
                audience: grant.audience.clone(),
                age: grant.minted.until(now).unwrap_or_default(),
                state: match grant.binding {
                    Binding::Unclaimed => RowState::Waiting {
                        left: now.until(grant.deadline).unwrap_or_default(),
                    },
                    Binding::Claimed { .. } => RowState::Held,
                },
            })
            .collect();
        rows.sort_by_key(|row| row.link);
        rows
    }

    /// The writer ends one link. Others are untouched.
    pub fn revoke(&mut self, link: &LinkId) -> Option<Ended> {
        self.end(link, EndReason::LinkRevoked)
    }

    /// The holder ends its own link (`Revoke`): by its proof and current connection only.
    ///
    /// # Errors
    /// The refusal; the grant is untouched.
    pub fn revoke_as_holder(
        &mut self,
        peer: &PeerId,
        body: &RevokeBody,
    ) -> Result<Ended, ShareRefusal> {
        self.check(peer, &body.link, &body.proof, body.generation)?;
        self.end(&body.link, EndReason::LinkRevoked)
            .ok_or(ShareRefusal::Expired)
    }

    /// Everything ends at once: the session ended, sharing went off, the daemon restarts,
    /// the writer left.
    pub fn fence_all(&mut self, why: FenceReason) -> Vec<Ended> {
        let links: Vec<LinkId> = self.grants.keys().copied().collect();
        links
            .into_iter()
            .filter_map(|link| self.end(&link, why))
            .collect()
    }

    /// Every grant of `peer` ends: its pairing was revoked.
    pub fn fence_peer(&mut self, peer: &PeerId) -> Vec<Ended> {
        let links: Vec<LinkId> = self
            .grants
            .iter()
            .filter(|(_, grant)| &grant.audience == peer)
            .map(|(link, _)| *link)
            .collect();
        links
            .into_iter()
            .filter_map(|link| self.end(&link, EndReason::PeerRevoked))
            .collect()
    }

    /// The first valid claim of a link binds its holder; there is never a second.
    ///
    /// The order is fixed: the link is known and still unclaimed, inside its window, sent by
    /// its audience with its secret, and its fence holds. Only then is it consumed. A refusal
    /// before the last step leaves the link claimable (a stranger cannot burn it).
    pub fn claim(&mut self, peer: &PeerId, body: &ClaimBody, now: Tick) -> ClaimDecision {
        self.sweep_buffered();
        let Some(grant) = self.grants.get(&body.link) else {
            return ClaimDecision::Refused(ShareRefusal::Expired);
        };
        if !matches!(grant.binding, Binding::Unclaimed) {
            return ClaimDecision::Refused(ShareRefusal::Expired);
        }
        if !now.is_before(grant.deadline) {
            self.grants.remove(&body.link);
            return ClaimDecision::Refused(ShareRefusal::Expired);
        }
        if &grant.audience != peer || !grant.secret.matches(&body.secret) {
            return ClaimDecision::Refused(ShareRefusal::NotAudience);
        }
        if !self.fence_holds(grant) {
            let why = self.fence_loss(grant).unwrap_or(EndReason::SessionEnded);
            self.end_buffered(&body.link, why);
            return ClaimDecision::Refused(ShareRefusal::Fenced);
        }
        let Some(grant) = self.grants.get_mut(&body.link) else {
            return ClaimDecision::Refused(ShareRefusal::Expired);
        };
        grant.binding = Binding::Claimed {
            proof: body.proof.clone(),
            generation: 0,
        };
        ClaimDecision::Accepted(Admitted {
            link: body.link,
            role: grant.role,
            options: grant.options,
            generation: 0,
        })
    }

    /// The bound holder returns over a fresh connection, by proof, never by the link. A
    /// connection generation not above the current one is superseded.
    pub fn resume(&mut self, peer: &PeerId, body: &ResumeBody) -> HolderDecision {
        if let Err(refusal) = self.check_proof(peer, &body.link, &body.proof) {
            return ClaimDecision::Refused(refusal);
        }
        let Some(grant) = self.grants.get_mut(&body.link) else {
            return ClaimDecision::Refused(ShareRefusal::Expired);
        };
        let Binding::Claimed { generation, .. } = &mut grant.binding else {
            return ClaimDecision::Refused(ShareRefusal::Expired);
        };
        if body.generation <= *generation {
            return ClaimDecision::Refused(ShareRefusal::Superseded);
        }
        *generation = body.generation;
        ClaimDecision::Accepted(Admitted {
            link: body.link,
            role: grant.role,
            options: grant.options,
            generation: body.generation,
        })
    }

    /// Whether `peer` is the bound holder of `link` on its current connection `generation`
    /// now: for every later operation (a pull, a stop, a decision) before its effect.
    ///
    /// # Errors
    /// The refusal; a grant whose fence is gone has ended.
    pub fn check(
        &mut self,
        peer: &PeerId,
        link: &LinkId,
        proof: &HolderProof,
        generation: u64,
    ) -> Result<Admitted, ShareRefusal> {
        self.check_proof(peer, link, proof)?;
        let grant = self.grants.get(link).ok_or(ShareRefusal::Expired)?;
        let Binding::Claimed {
            generation: current,
            ..
        } = &grant.binding
        else {
            return Err(ShareRefusal::Expired);
        };
        if generation != *current {
            return Err(ShareRefusal::Superseded);
        }
        Ok(Admitted {
            link: *link,
            role: grant.role,
            options: grant.options,
            generation,
        })
    }

    /// The audience, the proof and the fence of a claimed grant, in that order; a fence that
    /// no longer holds ends the grant.
    fn check_proof(
        &mut self,
        peer: &PeerId,
        link: &LinkId,
        proof: &HolderProof,
    ) -> Result<(), ShareRefusal> {
        // No sweep first: a grant whose fence is gone is judged here, so its holder is told
        // `Fenced`, not that the link is unknown.
        let grant = self.grants.get(link).ok_or(ShareRefusal::Expired)?;
        let Binding::Claimed { proof: bound, .. } = &grant.binding else {
            return Err(ShareRefusal::Expired);
        };
        if &grant.audience != peer || !bound.matches(proof) {
            return Err(ShareRefusal::NotAudience);
        }
        if !self.fence_holds(grant) {
            let why = self.fence_loss(grant).unwrap_or(EndReason::SessionEnded);
            self.end_buffered(link, why);
            return Err(ShareRefusal::Fenced);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "issuer_tests.rs"]
mod tests;
