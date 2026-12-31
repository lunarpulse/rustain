//! What the common room view says of the approval fallback (Story 28.5): who allows it, which
//! calls wait, and what this host has observed of the room's deadlock clock. Public facts only:
//! a wait is its ID and class, never its call.

use serde::{Deserialize, Serialize};

use super::fold::{MemberState, Projection, VerifiedSet};
use super::object::{Actor, EntryHash, Hash32};
use super::object_approval::{FallbackOutcome, WaitClass};
use super::view::{PostKind, PostView};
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

/// The record's lines for the answers the creator gave as the fallback: who answered, for whom
/// and what the waiting host accepted. The words are the host's own and carry only public facts:
/// the member's agent and operator labels and the outcome, never the call. An answer stays on
/// the record after its wait is cleared or its members have gone, under the labels they declared.
pub(super) fn answer_posts(set: &VerifiedSet, projection: &Projection) -> Vec<PostView> {
    // The labels a membership declared; the creator is named by its latest membership.
    let owner_of = |peer: &PeerId, membership: &Hash32| {
        projection
            .members()
            .iter()
            .find(|member| member.peer == *peer && member.membership == *membership)
            .map(|member| &member.descriptor)
    };
    // The creator's labels are those of the membership its answer's causal past holds.
    let creator_of = |peer: &PeerId, membership: Option<&Hash32>| {
        membership.and_then(|membership| owner_of(peer, membership))
    };
    // Labels are what other hosts declared: the same neutralisation as the record's headers, so
    // none of them can pose as a role or a tag in the host's own wording.
    let label = |text: &str| super::declared::declared(text);
    let mut posts = Vec::new();
    for wait in projection.approval_waits() {
        let (Some((creator, outcome)), Some(hash)) = (&wait.applied, wait.applied_entry) else {
            continue;
        };
        let Some(entry) = set.get(&hash) else {
            continue;
        };
        let owner = owner_of(&wait.owner, &wait.membership);
        let word = match outcome {
            FallbackOutcome::AllowOnce => "allowed once",
            FallbackOutcome::Deny => "denied",
        };
        let text = format!(
            "{} (creator) answered {}'s approval for {}: {word}.",
            creator_of(creator, wait.applied_membership.as_ref()).map_or_else(
                || "the creator".to_owned(),
                |held| label(&held.operator_label)
            ),
            owner.map_or_else(|| "a member".to_owned(), |held| label(&held.agent_name)),
            owner.map_or_else(
                || "its operator".to_owned(),
                |held| label(&held.operator_label)
            ),
        );
        posts.push(PostView {
            entry: hash,
            author: entry.entry().author.clone(),
            agent_name: owner.map(|held| held.agent_name.clone()),
            operator_label: owner.map(|held| held.operator_label.clone()),
            actor: Actor::Operator,
            at_ms: entry.entry().at_ms,
            text,
            outcomes: Vec::new(),
            names: Vec::new(),
            reply_to: None,
            kind: PostKind::Fallback,
            item: None,
        });
    }
    posts
}
