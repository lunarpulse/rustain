//! What the common room view says of the approval fallback (Story 28.5): who allows it, which
//! calls wait, and what this host has observed of the room's deadlock clock. Public facts only:
//! a wait is its ID and class, never its call.

use serde::{Deserialize, Serialize};

use super::fold::{MemberState, Projection};
use super::object::EntryHash;
use super::object_approval::WaitClass;
use crate::domain::models::PeerId;

/// One current member's setting, as the record folds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FallbackMemberView {
    pub peer: PeerId,
    /// The folded setting of its current membership: off until a permission says on.
    pub on: bool,
}

/// One call that waited and has not been cleared, of a current member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitView {
    /// The wait entry: names this occurrence.
    pub entry: EntryHash,
    pub owner: PeerId,
    pub id: String,
    pub class: WaitClass,
    /// The owner's host recorded that it accepted an answer.
    pub applied: bool,
}

/// The waits of one member a view lists: the room's pages and a creator's cards stay readable
/// whatever a member's host writes.
pub const MAX_WAITS_PER_MEMBER: usize = 8;

/// The approval part of a room view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalsView {
    pub members: Vec<FallbackMemberView>,
    pub waits: Vec<WaitView>,
    /// This host's own local setting, kept beside its binding. The fallback is in force for this
    /// host only when this and the folded setting of `you` are both on. Filled by the host.
    #[serde(default)]
    pub local: bool,
    /// Whole seconds this host has observed the deadlock condition without a break; `None` while
    /// it does not hold. Local observation only, never a record fact. Filled by the host.
    #[serde(default)]
    pub deadlock_secs: Option<u64>,
    /// The deadlock condition has held here long enough for the creator to take over.
    #[serde(default)]
    pub deadlock_eligible: bool,
}

impl ApprovalsView {
    /// The record's part: the settings of current members and their uncleared waits.
    #[must_use]
    pub fn of(projection: &Projection) -> Self {
        let current = |peer: &PeerId| projection.current_member(peer).is_some();
        let mut per_owner: std::collections::BTreeMap<PeerId, usize> = Default::default();
        Self {
            members: projection
                .members()
                .iter()
                .filter(|member| member.state == MemberState::Current)
                .map(|member| FallbackMemberView {
                    peer: member.peer.clone(),
                    on: projection.fallback_allowed(&member.peer),
                })
                .collect(),
            waits: projection
                .approval_waits()
                .iter()
                .filter(|wait| !wait.cleared && current(&wait.owner))
                .filter(|wait| {
                    // A member that keeps opening waits fills no one's screen but its own.
                    let held = per_owner.entry(wait.owner.clone()).or_insert(0_usize);
                    *held += 1;
                    *held <= MAX_WAITS_PER_MEMBER
                })
                .map(|wait| WaitView {
                    entry: wait.entry,
                    owner: wait.owner.clone(),
                    id: wait.id.clone(),
                    class: wait.class,
                    applied: wait.applied.is_some(),
                })
                .collect(),
            local: false,
            deadlock_secs: None,
            deadlock_eligible: false,
        }
    }
}
