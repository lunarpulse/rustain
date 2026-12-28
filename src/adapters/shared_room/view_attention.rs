//! What waits for the viewer in a room view, asked of the record alone (Story 28.6, unit 7).
//!
//! The room door raises cards from these and the operator roster counts them, so the two can
//! never disagree about what needs this operator: a proposal for the opener of a discussion, a
//! call the creator may answer for a member. Nothing here reads a clock or the screen.

use super::object_approval::WaitClass;
use super::view::MemberStateView;
use super::view::{PostKind, PostView, RoomView};
use super::view_approval::WaitView;

/// The call-fallback profile: a room older than this has none.
pub const FALLBACK_VERSION: u16 = 7;

impl RoomView {
    /// The first post of the discussion `proposal` is about: the root of its reply chain,
    /// walked at most as long as the record.
    #[must_use]
    pub fn discussion_root(&self, proposal: &PostView) -> Option<&PostView> {
        let mut root = None;
        let mut at = proposal.reply_to;
        for _ in 0..=self.posts.len() {
            let Some(entry) = at else { break };
            let Some(held) = self.posts.iter().find(|held| held.entry == entry) else {
                break;
            };
            root = Some(held);
            at = held.reply_to;
        }
        root
    }

    /// The proposals whose discussion this viewer opened and has not answered: the ones that
    /// become a Needs-you card on this host and on no other.
    #[must_use]
    pub fn proposals_for_viewer(&self) -> Vec<&PostView> {
        self.posts
            .iter()
            .filter(|post| post.kind == PostKind::Proposal)
            .filter(|post| self.opened_by_viewer(post))
            .filter(|post| !self.answered(post))
            .collect()
    }

    /// Whether the viewer opened the discussion a proposal is about: the item's opener, or the
    /// author of the root of the reply chain.
    fn opened_by_viewer(&self, proposal: &PostView) -> bool {
        if let Some(held) = proposal
            .item
            .and_then(|entry| self.items.iter().find(|held| held.entry == entry))
        {
            return held.opener == self.you;
        }
        self.discussion_root(proposal)
            .is_some_and(|root| root.author == self.you)
    }

    /// Whether the opener answered the proposal, closing the discussion or keeping it open.
    fn answered(&self, proposal: &PostView) -> bool {
        self.posts
            .iter()
            .any(|post| post.kind == PostKind::Answer && post.reply_to == Some(proposal.entry))
    }

    /// The calls of this viewer's own agent that wait for approval and have not been answered.
    #[must_use]
    pub fn own_waits(&self) -> Vec<&WaitView> {
        self.approvals
            .waits
            .iter()
            .filter(|wait| wait.owner == self.you && !wait.applied)
            .collect()
    }

    /// The ordinary waits of other members that the creator may answer now: this viewer holds
    /// the creator's authority, the room has the fallback, this host has itself seen the
    /// deadlock for the whole threshold, and the waiting member's operator turned it on.
    /// Nothing here is the call.
    #[must_use]
    pub fn fallback_review(&self) -> Vec<&WaitView> {
        let creates = self.members.iter().any(|member| {
            member.state == MemberStateView::Current && member.creator && member.peer == self.you
        });
        if !creates || self.version < FALLBACK_VERSION || !self.approvals.deadlock_eligible {
            return Vec::new();
        }
        self.approvals
            .waits
            .iter()
            .filter(|wait| {
                wait.class == WaitClass::Ordinary && !wait.applied && wait.owner != self.you
            })
            .filter(|wait| {
                self.approvals
                    .members
                    .iter()
                    .any(|setting| setting.peer == wait.owner && setting.on)
            })
            .filter(|wait| {
                self.members.iter().any(|member| {
                    member.state == MemberStateView::Current && member.peer == wait.owner
                })
            })
            .collect()
    }
}
