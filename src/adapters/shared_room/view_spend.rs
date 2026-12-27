//! What the common room view says of money and stops (Story 28.6, unit 6): the spend by
//! dimension with the room's band, each member's own account and state, the cost of what the
//! room accepted, the discussions a stop closed and the wake holds that stand.
//!
//! Every figure is a lower bound read from the signed reports ([`RoomSpend`]): a member with no
//! report is unknown, never zero, and a cost one report left unknown stays unknown. Nothing
//! here reads a clock or this host's private journal, so the local door and an attached
//! client show the same numbers from the same function. The notices are pure transitions
//! between two projections; the host issues each once ([`stop_notices`]).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::fold::{
    BundleState, CloseReason, DiscussionState, ItemState, MemberState, Projection, RoomSpend,
    Totals,
};
use super::object::{Budget, EntryHash, FeedKey, WakeClass};
use super::object_spend::Dimension;
use crate::domain::models::PeerId;

/// How far a dimension is toward its limit, by the known spend alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Band {
    #[default]
    Below,
    /// At four fifths of the limit or more: `5 × known >= 4 × limit`.
    Warning,
    /// At the limit: `known >= limit`.
    Reached,
}

impl Band {
    fn of(known: u128, limit: Option<u64>) -> Self {
        match limit {
            Some(limit) if known >= u128::from(limit) => Self::Reached,
            Some(limit) if 5 * known >= 4 * u128::from(limit) => Self::Warning,
            _ => Self::Below,
        }
    }
}

/// One dimension of the room's spend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DimensionView {
    /// The room's limit in this dimension, if it sets one.
    pub limit: Option<u64>,
    /// What the signed reports say was spent: at least this much.
    pub known: u64,
    /// Something is unknown: a member has no report, or a report has no known cost.
    pub unknown: bool,
    pub band: Band,
}

impl DimensionView {
    fn of(spend: &RoomSpend, budget: &Budget, dimension: Dimension) -> Self {
        let totals = spend.totals();
        let known = totals.known(dimension);
        let limit = dimension.limit_of(budget);
        Self {
            limit,
            known: u64::try_from(known).unwrap_or(u64::MAX),
            unknown: totals.unknown(dimension),
            band: Band::of(known, limit),
        }
    }
}

/// What is true of a member now. The order is the order a screen shows them in: the strongest
/// first, and Details keeps the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Attention {
    /// Its own limit is reached: its agent starts no model request.
    AtLimit,
    /// A call of its agent waits for the operator, who has not answered.
    WaitingOnApproval,
    /// Its wakes of a member are held: it named that member too often.
    HeldWakeLimit,
    /// A message that names it is queued or admitted.
    Named,
    /// Its agent holds an item and has not contributed.
    Working,
    /// None of the above.
    Quiet,
}

/// One current member's account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberSpendView {
    pub peer: PeerId,
    /// The tokens its latest report says; `None` when it made none: unknown, never zero.
    pub tokens: Option<u64>,
    /// The cost in USD micros its latest report says; `None` when unknown.
    pub cost_micros: Option<u64>,
    /// Its own limit now. Everyone in the room sees it.
    pub limit: Budget,
    /// Every state that holds, strongest first; `[Quiet]` when none does.
    pub attention: Vec<Attention>,
}

/// What the accepted work cost, as a floor per contribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptedView {
    /// The distinct contributions of the accepted bundles.
    pub contributions: u32,
    /// Known tokens over the contributions, rounded down.
    pub tokens_each: u64,
    /// Known cost over the contributions, rounded down; some of the cost is unknown.
    pub cost_each_micros: u64,
    pub cost_unknown: bool,
    /// A member has no report: more tokens were spent than the figure says.
    #[serde(default)]
    pub tokens_unknown: bool,
}

/// What the members who left spent: their reports stay in the room's total, so the rows of the
/// current members and this one add up to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeftView {
    /// Memberships that ended: left, removed or succeeded.
    pub members: u32,
    pub tokens: u64,
    pub cost_micros: u64,
    /// Some of them never reported, so more tokens were spent than `tokens` says.
    pub tokens_unknown: bool,
    /// Some of them never reported, or reported an unknown cost.
    pub cost_unknown: bool,
}

/// Why a discussion stands closed, for the screen that offers to reopen it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopKind {
    /// Its opener closed it.
    Opener,
    /// It took thirty chats.
    Length,
    /// The room's budget was reached.
    Budget,
    /// Its holder contributed.
    Contribution,
}

impl From<CloseReason> for StopKind {
    fn from(reason: CloseReason) -> Self {
        match reason {
            CloseReason::Opener => Self::Opener,
            CloseReason::Length => Self::Length,
            CloseReason::Budget => Self::Budget,
            CloseReason::Contribution => Self::Contribution,
        }
    }
}

/// One item's discussion: how long it is and why it is closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscussionStopView {
    pub item: EntryHash,
    /// How many times it was reopened.
    pub epoch: u32,
    /// The valid chats since it last opened, whoever they named.
    pub chats: u32,
    /// Why it is closed now; `None` while it is open.
    pub closed: Option<StopKind>,
    /// The close in force: what a reopen names.
    pub close: Option<EntryHash>,
    /// The viewer opened the item and the close can be undone.
    pub reopenable: bool,
}

/// A standing wake hold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HoldView {
    pub entry: EntryHash,
    /// The member whose naming is held.
    pub waker: PeerId,
    /// The member whose agent was named too often.
    pub target: PeerId,
    /// The viewer is the target: it may release the hold.
    pub releasable: bool,
}

/// The spend part of a room view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendView {
    pub tokens: DimensionView,
    pub cost: DimensionView,
    /// The worst band of the two dimensions: the room stops at `Reached`.
    pub band: Band,
    /// The current members, in the order the room admitted them.
    pub members: Vec<MemberSpendView>,
    /// Everyone who left; `None` while nobody has.
    #[serde(default)]
    pub left: Option<LeftView>,
    /// The cost per accepted contribution; `None` before something was accepted.
    pub accepted: Option<AcceptedView>,
    /// The discussions that are closed or have been reopened, one row per item.
    pub discussions: Vec<DiscussionStopView>,
    pub holds: Vec<HoldView>,
    /// The viewer's own band, against its own limit.
    pub own_band: Band,
}

/// How many holds and discussions a view lists: the room's bounds on members and items keep
/// a screen readable whatever a member writes.
const MAX_ROWS: usize = 64;

/// The attention list of `peer`, strongest first.
fn attention_of(
    projection: &Projection,
    peer: &PeerId,
    membership: &super::object::Hash32,
) -> Vec<Attention> {
    let spend = projection.room_spend();
    let mut found = Vec::new();
    let limit = spend.limit_of(peer, membership).map(|held| held.limit);
    let at_limit = spend.reaches().iter().any(|reach| {
        reach.peer == *peer
            && reach.membership == *membership
            && limit
                .and_then(|limit| reach.dimension.limit_of(&limit))
                .is_some_and(|limit| limit == reach.limit)
    });
    if at_limit {
        found.push(Attention::AtLimit);
    }
    let waiting = projection
        .approval_waits()
        .iter()
        .any(|wait| wait.owner == *peer && !wait.cleared && wait.applied.is_none());
    if waiting {
        found.push(Attention::WaitingOnApproval);
    }
    if projection
        .holds()
        .iter()
        .any(|hold| hold.waker == *peer && hold.released_by.is_none())
    {
        found.push(Attention::HeldWakeLimit);
    }
    let posts = projection.posts();
    let named = posts.iter().enumerate().any(|(index, post)| {
        post.status == super::fold::EntryStatus::Valid
            && post.author != *peer
            && post.names.binary_search(peer).is_ok()
            && projection
                .wakes_for(&post.entry)
                .filter(|wake| wake.author == *peer)
                .last()
                .is_some_and(|wake| match wake.class {
                    WakeClass::Queued => true,
                    // A naming that was served stands only until the member answers.
                    WakeClass::Admitted => !posts[index + 1..].iter().any(|later| {
                        later.status == super::fold::EntryStatus::Valid && later.author == *peer
                    }),
                    _ => false,
                })
    });
    if named {
        found.push(Attention::Named);
    }
    let working = projection
        .items()
        .iter()
        .any(|item| matches!(&item.state, ItemState::Taken { holder, .. } if holder == peer));
    if working {
        found.push(Attention::Working);
    }
    if found.is_empty() {
        found.push(Attention::Quiet);
    }
    found
}

/// The accepted work's cost: a floor per distinct contribution of the accepted bundles.
fn accepted_of(projection: &Projection) -> Option<AcceptedView> {
    let refs: BTreeSet<EntryHash> = projection
        .bundles()
        .iter()
        .filter(|bundle| matches!(bundle.state, BundleState::Accepted { .. }))
        .flat_map(|bundle| bundle.refs.iter().map(|line| line.contribution))
        .collect();
    let count = u128::try_from(refs.len()).ok().filter(|&count| count > 0)?;
    Some(accepted_from(projection.room_spend().totals(), count))
}

/// The floor per contribution of `count` contributions (more than none) over `totals`.
fn accepted_from(totals: Totals, count: u128) -> AcceptedView {
    AcceptedView {
        contributions: u32::try_from(count).unwrap_or(u32::MAX),
        tokens_each: u64::try_from(totals.tokens / count).unwrap_or(u64::MAX),
        cost_each_micros: u64::try_from(totals.cost_micros / count).unwrap_or(u64::MAX),
        cost_unknown: totals.cost_unknown,
        tokens_unknown: totals.tokens_unknown,
    }
}

/// What the memberships that ended spent: the reports of their feeds, and unknown for one that
/// never reported.
fn left_of(projection: &Projection) -> Option<LeftView> {
    let spend = projection.room_spend();
    let mut left = LeftView::default();
    for member in projection
        .members()
        .iter()
        .filter(|member| member.state != MemberState::Current)
    {
        left.members = left.members.saturating_add(1);
        match spend.report_of(&member.peer, &member.membership) {
            Some(report) => {
                left.tokens = left.tokens.saturating_add(report.tokens);
                match report.cost_micros {
                    Some(cost) => left.cost_micros = left.cost_micros.saturating_add(cost),
                    None => left.cost_unknown = true,
                }
            }
            None => {
                left.tokens_unknown = true;
                left.cost_unknown = true;
            }
        }
    }
    (left.members > 0).then_some(left)
}

/// What a member's own band and notices read in `dimension`: its report's figure. A cost its
/// report says is unknown cannot be shown to stay under a money limit, and its account refuses
/// the work for that reason, so it reads as past the limit.
fn own_figure(report: Option<&super::fold::FeedReport>, dimension: Dimension) -> u64 {
    match (dimension, report) {
        (Dimension::Tokens, report) => report.map_or(0, |report| report.tokens),
        (Dimension::Cost, None) => 0,
        (Dimension::Cost, Some(report)) => report.cost_micros.unwrap_or(u64::MAX),
    }
}

/// The spend part of `projection` as `viewer` reads it. A room of a profile without spend
/// shows nothing but the budget and a band of `Below`.
#[must_use]
pub fn spend_view(projection: &Projection, viewer: &PeerId) -> SpendView {
    let budget = projection.terms().0.budget;
    let spend = projection.room_spend();
    let tokens = DimensionView::of(spend, &budget, Dimension::Tokens);
    let cost = DimensionView::of(spend, &budget, Dimension::Cost);
    let members = projection
        .members()
        .iter()
        .filter(|member| member.state == MemberState::Current)
        .take(MAX_ROWS)
        .map(|member| {
            let report = spend.report_of(&member.peer, &member.membership);
            MemberSpendView {
                peer: member.peer.clone(),
                tokens: report.map(|report| report.tokens),
                cost_micros: report.and_then(|report| report.cost_micros),
                limit: spend
                    .limit_of(&member.peer, &member.membership)
                    .map_or(member.descriptor.own_limit, |held| held.limit),
                attention: attention_of(projection, &member.peer, &member.membership),
            }
        })
        .collect();
    let discussions = projection
        .items()
        .iter()
        .filter(|item| item.epoch > 0 || !matches!(item.discussion, DiscussionState::Open))
        .take(MAX_ROWS)
        .map(|item| {
            let (closed, close) = match item.discussion {
                DiscussionState::Open => (None, None),
                DiscussionState::Closed { by, reason } => (Some(StopKind::from(reason)), Some(by)),
            };
            DiscussionStopView {
                item: item.entry,
                epoch: item.epoch,
                chats: item.chats,
                closed,
                close,
                reopenable: item.opener == *viewer
                    && matches!(closed, Some(StopKind::Opener | StopKind::Length))
                    && !spend.reached(&budget),
            }
        })
        .collect();
    let holds = projection
        .holds()
        .iter()
        .filter(|hold| hold.released_by.is_none())
        .take(MAX_ROWS)
        .map(|hold| HoldView {
            entry: hold.entry,
            waker: hold.waker.clone(),
            target: hold.target.clone(),
            releasable: hold.target == *viewer,
        })
        .collect();
    let own_band = projection
        .members()
        .iter()
        .find(|member| member.peer == *viewer && member.state == MemberState::Current)
        .map_or(Band::Below, |member| {
            let limit = spend
                .limit_of(&member.peer, &member.membership)
                .map_or(member.descriptor.own_limit, |held| held.limit);
            let report = spend.report_of(&member.peer, &member.membership);
            let band = |dimension: Dimension| {
                Band::of(
                    u128::from(own_figure(report, dimension)),
                    dimension.limit_of(&limit),
                )
            };
            band(Dimension::Tokens).max(band(Dimension::Cost))
        });
    SpendView {
        band: tokens.band.max(cost.band),
        tokens,
        cost,
        members,
        left: left_of(projection),
        accepted: accepted_of(projection),
        discussions,
        holds,
        own_band,
    }
}

/// What one transition tells one operator. The host issues each once: a latch kept per room
/// and persisted beside it ([`StopNotice::key`]) keeps a restart, a reconnect or a replay from
/// telling it again. A new limit or a new hold is a new episode with a new key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopNotice {
    /// The room's known spend reached four fifths of a limit. Every operator is told.
    RoomNear { dimension: Dimension, limit: u64 },
    /// The room's known spend reached a limit: the room stopped. Every operator is told.
    RoomReached { dimension: Dimension, limit: u64 },
    /// The viewer's own spend reached four fifths of its own limit. Its operator only.
    OwnNear { dimension: Dimension, limit: u64 },
    /// The viewer's own spend reached its own limit. Its operator only.
    OwnReached { dimension: Dimension, limit: u64 },
    /// A wake hold began; the waker's and the target's operators are told.
    WakeHeld { hold: EntryHash, as_waker: bool },
    /// A discussion took its length and closed. Only the opener's operator is told.
    LengthClosed { item: EntryHash, epoch: u32 },
}

fn dimension_key(dimension: Dimension) -> &'static str {
    match dimension {
        Dimension::Tokens => "tokens",
        Dimension::Cost => "cost",
    }
}

fn dimension_word(dimension: Dimension) -> &'static str {
    match dimension {
        Dimension::Tokens => "token",
        Dimension::Cost => "money",
    }
}

impl StopNotice {
    /// The key the latch keeps: one per episode.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            Self::RoomNear { dimension, limit } => {
                format!("room-near:{}:{limit}", dimension_key(*dimension))
            }
            Self::RoomReached { dimension, limit } => {
                format!("room-reached:{}:{limit}", dimension_key(*dimension))
            }
            Self::OwnNear { dimension, limit } => {
                format!("own-near:{}:{limit}", dimension_key(*dimension))
            }
            Self::OwnReached { dimension, limit } => {
                format!("own-reached:{}:{limit}", dimension_key(*dimension))
            }
            Self::WakeHeld { hold, .. } => format!("hold:{}", hold.to_hex()),
            Self::LengthClosed { item, epoch } => format!("length:{}:{epoch}", item.to_hex()),
        }
    }

    /// The sentence the operator is told.
    #[must_use]
    pub fn words(&self) -> String {
        match self {
            Self::RoomNear { dimension, .. } => format!(
                "The room is at 80% of its {} budget. Work goes on until it is reached.",
                dimension_word(*dimension)
            ),
            Self::RoomReached { dimension, .. } => format!(
                "The room's {} budget is reached. Discussions are closed and no new work starts.",
                dimension_word(*dimension)
            ),
            Self::OwnNear { dimension, .. } => format!(
                "You are at 80% of your own {} limit.",
                dimension_word(*dimension)
            ),
            Self::OwnReached { dimension, .. } => format!(
                "You reached your own {} limit. Your agent sends no more model requests until it changes.",
                dimension_word(*dimension)
            ),
            Self::WakeHeld { as_waker: true, .. } => {
                "Your naming of one agent is held: it was named too often without progress. Nothing more is sent to it until the hold ends.".to_owned()
            }
            Self::WakeHeld { as_waker: false, .. } => {
                "A member named your agent too often without progress. Its next naming is held; you may release the hold.".to_owned()
            }
            Self::LengthClosed { .. } => {
                "A discussion you opened took 30 messages and closed. You may reopen it.".to_owned()
            }
        }
    }
}

/// What holds now for `viewer`'s operator, as notices: the room's band and the viewer's own,
/// per dimension, the standing wake holds the viewer is a party to, and the discussions the
/// viewer opened that closed at their length.
#[must_use]
pub fn standing_notices(projection: &Projection, viewer: &FeedKey) -> Vec<StopNotice> {
    let mut notices = Vec::new();
    let spend = projection.room_spend();
    let budget = projection.terms().0.budget;
    let own = spend
        .limit_of(&viewer.author, &viewer.membership)
        .map(|held| held.limit);
    let report = spend.report_of(&viewer.author, &viewer.membership);
    for dimension in Dimension::ALL {
        if let Some(limit) = dimension.limit_of(&budget) {
            match DimensionView::of(spend, &budget, dimension).band {
                Band::Reached => notices.push(StopNotice::RoomReached { dimension, limit }),
                Band::Warning => notices.push(StopNotice::RoomNear { dimension, limit }),
                Band::Below => {}
            }
        }
        if let Some(limit) = own.and_then(|own| dimension.limit_of(&own)) {
            match Band::of(u128::from(own_figure(report, dimension)), Some(limit)) {
                Band::Reached => notices.push(StopNotice::OwnReached { dimension, limit }),
                Band::Warning => notices.push(StopNotice::OwnNear { dimension, limit }),
                Band::Below => {}
            }
        }
    }
    for hold in projection
        .holds()
        .iter()
        .filter(|hold| hold.released_by.is_none())
    {
        let as_waker = hold.waker == viewer.author;
        if as_waker || hold.target == viewer.author {
            notices.push(StopNotice::WakeHeld {
                hold: hold.entry,
                as_waker,
            });
        }
    }
    for item in projection.items() {
        if item.opener == viewer.author
            && matches!(
                item.discussion,
                DiscussionState::Closed {
                    reason: CloseReason::Length,
                    ..
                }
            )
        {
            notices.push(StopNotice::LengthClosed {
                item: item.entry,
                epoch: item.epoch,
            });
        }
    }
    notices
}

/// The notices the change from `before` to `after` earns `viewer`'s operator: what holds in
/// `after` and did not in `before`. A condition that held in both says nothing.
#[must_use]
pub fn stop_notices(before: &Projection, after: &Projection, viewer: &FeedKey) -> Vec<StopNotice> {
    let was = standing_notices(before, viewer);
    standing_notices(after, viewer)
        .into_iter()
        .filter(|notice| !was.contains(notice))
        .collect()
}

#[cfg(test)]
#[path = "view_spend_tests.rs"]
mod tests;
