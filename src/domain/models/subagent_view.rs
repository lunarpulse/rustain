use serde::{Deserialize, Serialize};

use crate::domain::models::orchestration::WaitReason;
use crate::domain::models::{AgentId, NodeState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRowView {
    pub agent_id: AgentId,
    pub parent_id: AgentId,
    pub subagent_type: String,
    pub spawned_at: i64,
    pub depth: usize,
    pub current_status: NodeState,
    pub ownership: OwnershipKind,
    pub effective_model: String,
    pub tools_summary: String,
    pub tokens_in: u32,
    pub tokens_out: u32,
    /// Cache-write, cache-read and reasoning counts of the latest usage report, priced like a
    /// ledger row's (24.3).
    pub cache_creation_tokens: Option<u32>,
    pub cache_read_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub turns: u32,
    /// P9 (TUI): renders the ⊙ iso indicator when true.
    pub isolated: bool,
    /// 17.5b (AC8): the typed reason a `Waiting` node is parked, so the
    /// Agents panel renders `‖ awaiting your answer` instead of the static
    /// `"waiting"`. `None` for every non-`Waiting` or unstamped node.
    pub wait_reason: Option<WaitReason>,
    /// Unix millis at which the node last began waiting on `wait_reason` (stamped by the
    /// registry); `None` while not waiting or when the wait is unstamped. Orders the roster by
    /// how long an agent has waited.
    pub waiting_since: Option<i64>,
}

/// One agent of a daemon's roster as it crosses the attach wire (Story 26.5, AC6): what the
/// Agents rows, the strip and the attention cue read. It carries no tool summary and no output
/// tail, and its ownership is the wire-safe tier, so a forged frame can never mint `Self_`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAgentRow {
    pub agent_id: AgentId,
    pub parent_id: AgentId,
    pub subagent_type: String,
    pub spawned_at: i64,
    pub depth: usize,
    pub status: NodeState,
    pub ownership: WireOwnershipKind,
    pub effective_model: String,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub cache_creation_tokens: Option<u32>,
    pub cache_read_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub turns: u32,
    pub isolated: bool,
    pub wait_reason: Option<WaitReason>,
    #[serde(default)]
    pub waiting_since: Option<i64>,
}

impl WireAgentRow {
    /// The row a client renders from this frame.
    #[must_use]
    pub fn into_view(self) -> AgentRowView {
        AgentRowView {
            agent_id: self.agent_id,
            parent_id: self.parent_id,
            subagent_type: self.subagent_type,
            spawned_at: self.spawned_at,
            depth: self.depth,
            current_status: self.status,
            ownership: self.ownership.into(),
            effective_model: self.effective_model,
            tools_summary: String::new(),
            tokens_in: self.tokens_in,
            tokens_out: self.tokens_out,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens,
            reasoning_tokens: self.reasoning_tokens,
            turns: self.turns,
            isolated: self.isolated,
            wait_reason: self.wait_reason,
            waiting_since: self.waiting_since,
        }
    }
}

impl AgentRowView {
    /// The attach-wire form of this row.
    #[must_use]
    pub fn to_wire(&self) -> WireAgentRow {
        WireAgentRow {
            agent_id: self.agent_id.clone(),
            parent_id: self.parent_id.clone(),
            subagent_type: self.subagent_type.clone(),
            spawned_at: self.spawned_at,
            depth: self.depth,
            status: self.current_status,
            ownership: self.ownership.wire(),
            effective_model: self.effective_model.clone(),
            tokens_in: self.tokens_in,
            tokens_out: self.tokens_out,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens,
            reasoning_tokens: self.reasoning_tokens,
            turns: self.turns,
            isolated: self.isolated,
            wait_reason: self.wait_reason,
            waiting_since: self.waiting_since,
        }
    }
}

/// What one local child's own operations used (Story 26.5, AC2). Measured spend is what
/// settled operations established; a reservation held for work in flight is never in it. An
/// operation charged its whole reservation because its usage was unknown is reported apart, as
/// a charge against the allowance, never as a measurement. Descendants are not included, so a
/// roster's rows can be summed without counting a nested child twice. No field is a guess:
/// absent usage is `Default`, and a missing price is [`CostReading::Unpriced`], never zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildUsage {
    pub measured: MeasuredUsage,
    pub inconclusive: InconclusiveCharge,
    pub limits: EffectiveLimits,
}

/// Whole dollars and cents of `micros`; a measured amount under one cent is `<$0.01`, so only
/// a known zero reads `$0.00`.
#[must_use]
pub fn dollars(micros: u64) -> String {
    if micros > 0 && micros < 10_000 {
        return "<$0.01".to_owned();
    }
    format!(
        "${}.{:02}",
        micros / 1_000_000,
        (micros % 1_000_000) / 10_000
    )
}

impl ChildUsage {
    /// A child's spend in the words a row shows: dollars when its operations were priced (with
    /// the cost cap, when it has one), its tokens when they were not, then what the allowance
    /// was charged for operations whose usage was not established, said apart (`charged ... not
    /// measured`). `None` when nothing was measured or charged. Never a guessed zero, and
    /// never a reservation.
    #[must_use]
    pub fn words(&self) -> Option<String> {
        let of_cost = self
            .limits
            .cost_micros
            .map(|limit| format!(" of {}", dollars(limit)));
        let measured = match self.measured.cost {
            CostReading::Known { micros } => Some(format!(
                "{}{}",
                dollars(micros),
                of_cost.unwrap_or_default()
            )),
            CostReading::AtLeast { micros } => Some(format!(
                "at least {}{}",
                dollars(micros),
                of_cost.unwrap_or_default()
            )),
            CostReading::Unpriced | CostReading::None => (self.measured.tokens > 0).then(|| {
                let of = self
                    .limits
                    .tokens
                    .map(|limit| format!(" of {limit}"))
                    .unwrap_or_default();
                format!("{} tokens{of}", self.measured.tokens)
            }),
        };
        let charged = (self.inconclusive.operations > 0).then(|| {
            let what = if self.inconclusive.cost_micros > 0 {
                dollars(self.inconclusive.cost_micros)
            } else {
                format!("{} tokens", self.inconclusive.tokens)
            };
            format!("charged {what}, not measured")
        });
        match (measured, charged) {
            (Some(measured), Some(charged)) => Some(format!("{measured} \u{B7} {charged}")),
            (one, other) => one.or(other),
        }
    }
}

/// Settled operations whose usage was established.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasuredUsage {
    pub operations: u32,
    /// Input, output and cache tokens of those operations.
    pub tokens: u64,
    pub cost: CostReading,
}

/// What the measured operations cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CostReading {
    /// Nothing was measured, so there is no cost to state.
    #[default]
    None,
    /// Operations were measured but no usable price applied to any of them.
    Unpriced,
    /// Every measured operation was priced.
    Known { micros: u64 },
    /// Some measured operations had no price: the micro-dollars are a lower bound.
    AtLeast { micros: u64 },
}

/// Operations charged their whole reservation because their usage was not established (an
/// abandoned stream, a missing counter, a failed open, a dropped attempt), plus the reserved
/// cost of a measured operation whose price could not be applied. Not a measurement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InconclusiveCharge {
    pub operations: u32,
    pub tokens: u64,
    pub cost_micros: u64,
}

/// The allowance this child runs under, one field per unit; `None` is no cap in that unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveLimits {
    pub tokens: Option<u64>,
    pub cost_micros: Option<u64>,
}

/// One terminal attempt: its agent id and the order in which the tree saw it end. An id that
/// is reused by a later attempt that also fails is a different key, so settling one never
/// settles the other. Minted only by the node tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttemptKey {
    agent_id: AgentId,
    ordinal: u64,
}

impl AttemptKey {
    pub(crate) fn new(agent_id: AgentId, ordinal: u64) -> Self {
        Self { agent_id, ordinal }
    }

    #[must_use]
    pub fn agent_id(&self) -> &AgentId {
        &self.agent_id
    }

    pub(crate) fn ordinal(&self) -> u64 {
        self.ordinal
    }
}

/// Whose inspection settles an attempt's cue: one operator in one session. The same attempt
/// is still unsettled for another scope.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InspectionScope {
    pub session: String,
    pub operator: String,
}

/// A failed attempt as the roster keeps it after its parent may be gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalAttempt {
    pub key: AttemptKey,
    pub row: AgentRowView,
    /// The usage retained with the attempt, when its child had an allowance.
    pub usage: Option<ChildUsage>,
    /// Its parent is no longer running: it finished, or the node is gone.
    pub parent_finished: bool,
}

/// The permitted counts of a daemon's roster: all a read-only mirror is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterCounts {
    pub total: usize,
    pub running: usize,
}

/// The daemon's roster as one trusted-local attachment may see it: the rows for the writer,
/// counts alone (`rows: None`) for a read-only mirror, which waits for the writer and holds no
/// name, id or reason to act on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRosterView {
    pub counts: RosterCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<WireAgentRow>>,
    /// How many agents the writer's rows leave out (the projection is bounded before it is
    /// queued); the counts above are always the whole roster's.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Most rows one roster frame carries.
pub const ROSTER_ROWS_MAX: usize = 256;
/// Cells (chars) of a label or model name that cross the wire.
const WIRE_TEXT_MAX: usize = 120;

fn clip(text: &str) -> String {
    text.chars().take(WIRE_TEXT_MAX).collect()
}

impl AgentRosterView {
    fn counts_of(roster: &[AgentRowView]) -> RosterCounts {
        RosterCounts {
            total: roster.len(),
            running: roster
                .iter()
                .filter(|entry| entry.current_status == NodeState::Running)
                .count(),
        }
    }

    /// What the writer is sent: the rows, bounded to [`ROSTER_ROWS_MAX`] with long text clipped.
    /// Agents that wait or failed come first, so a cut leaves out the quiet ones; `omitted`
    /// says how many were left out.
    #[must_use]
    pub fn for_writer(roster: &[AgentRowView]) -> Self {
        let loud = |entry: &&AgentRowView| {
            matches!(entry.current_status, NodeState::Waiting | NodeState::Failed)
        };
        let mut chosen: Vec<&AgentRowView> = roster.iter().filter(loud).collect();
        chosen.extend(roster.iter().filter(|entry| !loud(entry)));
        let omitted = chosen.len().saturating_sub(ROSTER_ROWS_MAX);
        chosen.truncate(ROSTER_ROWS_MAX);
        let rows = chosen
            .into_iter()
            .map(|entry| {
                let mut wire = entry.to_wire();
                wire.subagent_type = clip(&wire.subagent_type);
                wire.effective_model = clip(&wire.effective_model);
                wire
            })
            .collect();
        Self {
            counts: Self::counts_of(roster),
            rows: Some(rows),
            omitted,
        }
    }

    /// What a read-only mirror is sent: the counts, no row.
    #[must_use]
    pub fn for_mirror(roster: &[AgentRowView]) -> Self {
        Self {
            counts: Self::counts_of(roster),
            rows: None,
            omitted: 0,
        }
    }
}

/// Wire/checkpoint serialization type — **structurally has no `Self_` variant**.
///
/// A forged `"self_"` cannot deserialize into this type (parse-don't-validate).
/// Inbound conversion `WireOwnershipKind → OwnershipKind` is total and **never
/// yields `Self_`**. Used by `NodeCheckpoint` for serialization so a checkpoint
/// cannot carry `Self_` (DD2, Winston — Story 14.6 AC4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireOwnershipKind {
    #[default]
    Owned,
    Peer,
}

/// In-process ownership tier. `Self_` is the privileged root tier.
///
/// `Self_` carries a [`SealedSelf`] proof token whose single field is
/// private to this module — so the variant's *payload* can only be produced
/// by [`OwnershipKind::self_root()`]. Unlike a bare unit variant (which any
/// code with `OwnershipKind` in scope could write directly — `enum` variants
/// always inherit the enum's own `pub` visibility in Rust, there is no way to
/// mark one variant private), a tuple variant's field keeps its own
/// visibility, so `OwnershipKind::Self_(SealedSelf(()))` fails to compile
/// everywhere outside this module: the `()` field of `SealedSelf` is
/// private, so external code cannot construct a `SealedSelf` to fill the
/// slot, and cannot pattern-bind one out of nothing either — only match on
/// `OwnershipKind::Self_(_)`.
///
/// `Serialize` / `Deserialize` are deliberately **not derived** so the domain
/// type never rides a wire boundary that could forge `Self_`.
///
/// For serialization across wire/checkpoint boundaries, use [`WireOwnershipKind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum OwnershipKind {
    /// Privileged root tier — only constructible via [`Self::self_root()`];
    /// the payload proves the variant was minted by the sealed ctor.
    Self_(SealedSelf),
    #[default]
    Owned,
    Peer,
}

/// Zero-sized proof token that an `OwnershipKind::Self_` was minted by the
/// sealed root constructor. The single field's visibility defaults to
/// private-to-this-module, so no code outside `subagent_view` — not even a
/// sibling module in this same crate — can construct one directly; the only
/// path is [`OwnershipKind::self_root()`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SealedSelf(());

impl OwnershipKind {
    /// Sealed root constructor — the **only** path to `Self_`.
    ///
    /// `pub(crate)` ensures external crates and wire payloads cannot forge
    /// the privileged tier; the private `SealedSelf` field additionally
    /// ensures no other in-crate module can construct the payload by hand
    /// (only literal `OwnershipKind::Self_` writes elsewhere fail to compile
    /// since the tuple field is unreachable outside this module). On R2
    /// durable resume the runtime re-establishes the root in-process and
    /// rehydrates only `Owned`/`Peer` children.
    pub(crate) fn self_root() -> Self {
        Self::Self_(SealedSelf(()))
    }

    /// Convert to the wire-safe representation.
    ///
    /// The root serializes as `Owned` — self-authority is an in-process runtime
    /// fact, never persisted, never transmitted. A `Self_` arriving from storage
    /// would itself be the vulnerability (DD2, Murat).
    pub fn wire(&self) -> WireOwnershipKind {
        match self {
            Self::Self_(_) | Self::Owned => WireOwnershipKind::Owned,
            Self::Peer => WireOwnershipKind::Peer,
        }
    }
}

impl From<WireOwnershipKind> for OwnershipKind {
    /// Total conversion — **never yields `Self_`**.
    fn from(w: WireOwnershipKind) -> Self {
        match w {
            WireOwnershipKind::Owned => Self::Owned,
            WireOwnershipKind::Peer => Self::Peer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_row_view_roundtrip() {
        let view = AgentRowView {
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: "code-reviewer".into(),
            spawned_at: 1000,
            depth: 1,
            current_status: NodeState::Created,
            ownership: OwnershipKind::Owned,
            effective_model: String::new(),
            tools_summary: String::new(),
            tokens_in: 0,
            tokens_out: 0,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
            turns: 0,
            isolated: false,
            wait_reason: None,
            waiting_since: None,
        };
        let debug_str = format!("{:?}", view);
        assert!(debug_str.contains("code-reviewer"));

        let view2 = view.clone();
        assert_eq!(view, view2);
    }

    fn row(name: &str, status: NodeState) -> AgentRowView {
        AgentRowView {
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: name.into(),
            spawned_at: 7,
            depth: 1,
            current_status: status,
            ownership: OwnershipKind::Owned,
            effective_model: "m".into(),
            tools_summary: String::new(),
            tokens_in: 3,
            tokens_out: 4,
            cache_creation_tokens: Some(1),
            cache_read_tokens: None,
            reasoning_tokens: Some(2),
            turns: 5,
            isolated: true,
            wait_reason: Some(WaitReason::AwaitingHumanInput),
            waiting_since: None,
        }
    }

    #[test]
    fn story26_5_a_writer_row_survives_the_wire_and_a_mirror_gets_counts_only() {
        let roster = vec![row("a", NodeState::Running), row("b", NodeState::Waiting)];
        let writer = AgentRosterView::for_writer(&roster);
        let json = serde_json::to_string(&writer).expect("encode");
        let back: AgentRosterView = serde_json::from_str(&json).expect("decode");
        assert_eq!(back, writer);
        let rows: Vec<AgentRowView> = back
            .rows
            .expect("the writer holds rows")
            .into_iter()
            .map(WireAgentRow::into_view)
            .collect();
        // The writer's rows lead with what waits or failed (the order a bounded cut keeps).
        assert_eq!(rows, [roster[1].clone(), roster[0].clone()]);
        let mirror = AgentRosterView::for_mirror(&roster);
        assert_eq!(
            mirror.counts,
            RosterCounts {
                total: 2,
                running: 1
            }
        );
        let json = serde_json::to_string(&mirror).expect("encode");
        assert!(!json.contains("rows"), "no row key on the wire: {json}");
        for name in ["\"a\"", "\"b\"", roster[0].agent_id.as_str()] {
            assert!(!json.contains(name), "{name} reached a mirror: {json}");
        }
    }

    #[test]
    fn story26_5_the_writer_projection_is_bounded_before_it_is_queued_and_says_so() {
        let mut roster: Vec<AgentRowView> = (0..ROSTER_ROWS_MAX + 40)
            .map(|n| row(&format!("quiet-{n}"), NodeState::Running))
            .collect();
        roster.push(row(&"w".repeat(500), NodeState::Waiting));
        let view = AgentRosterView::for_writer(&roster);
        let rows = view.rows.as_ref().expect("rows");
        assert_eq!(rows.len(), ROSTER_ROWS_MAX);
        assert_eq!(view.omitted, 41);
        assert_eq!(
            view.counts.total,
            roster.len(),
            "counts are the whole roster's"
        );
        assert_eq!(
            rows[0].status,
            NodeState::Waiting,
            "a waiting agent is never the one cut"
        );
        assert_eq!(
            rows[0].subagent_type.chars().count(),
            120,
            "long text is clipped"
        );
        assert_eq!(AgentRosterView::for_mirror(&roster).omitted, 0);
    }

    #[test]
    fn story26_5_a_forged_wire_row_cannot_carry_the_self_tier() {
        let mut wire = row("a", NodeState::Running).to_wire();
        assert_eq!(wire.ownership, WireOwnershipKind::Owned);
        let json = serde_json::to_string(&wire).expect("encode");
        assert!(
            serde_json::from_str::<WireAgentRow>(&json.replace("\"owned\"", "\"self_\"")).is_err()
        );
        wire.ownership = WireOwnershipKind::Peer;
        assert_eq!(wire.into_view().ownership, OwnershipKind::Peer);
    }

    #[test]
    fn ownership_kind_default_is_owned() {
        assert_eq!(OwnershipKind::default(), OwnershipKind::Owned);
    }

    #[test]
    fn ownership_kind_self_variant_exists() {
        let self_kind = OwnershipKind::self_root();
        assert_ne!(self_kind, OwnershipKind::Owned);
        assert_ne!(self_kind, OwnershipKind::Peer);
    }

    #[test]
    fn spend_words_say_what_was_measured_what_was_only_charged_and_never_a_false_zero() {
        let measured = |micros| MeasuredUsage {
            operations: 1,
            tokens: 10,
            cost: CostReading::Known { micros },
        };
        let priced = |micros| ChildUsage {
            measured: measured(micros),
            ..ChildUsage::default()
        };
        assert_eq!(priced(0).words().as_deref(), Some("$0.00"), "a known zero");
        assert_eq!(
            priced(4_000).words().as_deref(),
            Some("<$0.01"),
            "a measured sub-cent amount is not zero"
        );
        let capped = ChildUsage {
            limits: EffectiveLimits {
                tokens: None,
                cost_micros: Some(2_000_000),
            },
            ..priced(420_000)
        };
        assert_eq!(capped.words().as_deref(), Some("$0.42 of $2.00"));
        // An operation charged its reservation for want of usage is said apart.
        let both = ChildUsage {
            inconclusive: InconclusiveCharge {
                operations: 2,
                tokens: 0,
                cost_micros: 300_000,
            },
            ..capped
        };
        assert_eq!(
            both.words().as_deref(),
            Some("$0.42 of $2.00 \u{B7} charged $0.30, not measured")
        );
        let only_charged = ChildUsage {
            inconclusive: both.inconclusive,
            ..ChildUsage::default()
        };
        assert_eq!(
            only_charged.words().as_deref(),
            Some("charged $0.30, not measured")
        );
        assert_eq!(ChildUsage::default().words(), None, "nothing known");
    }
}
