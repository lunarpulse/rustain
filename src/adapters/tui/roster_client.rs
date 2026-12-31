//! Story 26.5 (U5) — the client's copy of the daemon's roster, and the exact-target actions on
//! it, for both writer fronts.
//!
//! The daemon owns the roster ([`RosterView`]: rows, the targets an operator can act on, and the
//! tally). This module only holds what the last frame said, replaces it whole on the next, and
//! turns a key into at most one [`RosterRequest`] naming an exact target and the generation the
//! operator saw. Nothing here decides who may act: a mirror is sent no rows, and the daemon
//! judges every request again at its effect. An answer opens the surface that already owns the
//! thing (the paired thread, the offered dialog's card, a child's page); nothing is retargeted
//! by position or label, and a refusal or an unknown outcome is said as such.
//!
//! State only: the host's tick takes [`RosterClient::take_outbox`] and puts the frames on its
//! connection, like the conversation front door.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::adapters::daemon::protocol::{
    ClientFrame, GuestDecisionRef, RosterDetail, RosterOutcome, RosterRequest,
};
use crate::adapters::tui::decision_queue::share;
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::room_door::inert;
use crate::adapters::tui::state::TuiState;
use crate::domain::models::roster::{
    RosterKey, RosterRow, RosterTarget, RosterView, TargetKey, TargetRef,
};

/// Cells of a peer-supplied label in a notice.
const LABEL_CHARS: usize = 40;
/// Longest page of a child the detail pane keeps.
const PAGE_BYTES: usize = 16 * 1024;
/// Targets already announced that are remembered across resets, so a repeat ask is not a
/// second toast.
const MAX_ANNOUNCED: usize = 512;

/// `peer:<peer>`: the stable row id of a paired peer; a local agent's is its agent id. A
/// selection follows this id, never a label or a position.
#[must_use]
pub fn row_id(key: &RosterKey) -> String {
    match key {
        RosterKey::Local { agent_id } => agent_id.as_str().to_owned(),
        RosterKey::Remote { peer, .. } => format!("peer:{peer}"),
        RosterKey::Room { room, entry, kind } => {
            format!("room:{}:{}:{}", kind.token(), room, entry)
        }
    }
}

/// Whether a row id names a paired peer's row.
#[must_use]
pub fn is_remote_id(id: &str) -> bool {
    id.starts_with("peer:")
}

/// What an `Open` request waits for.
#[derive(Debug)]
struct Pending {
    request: u32,
    row: String,
    key: Option<TargetKey>,
    label: String,
    target: TargetRef,
}

/// What a jump did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Jump {
    /// An open was asked for.
    Asked,
    /// Nothing could be asked, and the operator was told why.
    Told,
    /// No target waits.
    Nothing,
}

/// The roster front door of one TUI host.
#[derive(Debug, Default)]
pub struct RosterClient {
    /// A standalone host collects peers' status (the owner's switch is on), so it holds a
    /// connection for the roster.
    enabled: bool,
    /// The rows come from the daemon alone (the attached host), not merged with a local registry.
    attached: bool,
    held: Option<RosterView>,
    /// The connection is gone: what is held is the last report, not the daemon's current word.
    stale: bool,
    /// The next frame is taken whatever its position (a new connection counts from its own start).
    fresh: bool,
    outbox: VecDeque<ClientFrame>,
    next_request: u32,
    pending: Option<Pending>,
    /// Child pages by row id.
    pages: BTreeMap<String, String>,
    announced: BTreeSet<TargetKey>,
    last_jump: Option<TargetKey>,
    /// Instructions sent to local children and not yet answered (the attached agent page).
    #[cfg(feature = "local-engage")]
    pub(crate) in_flight: crate::adapters::tui::attached_agent::InFlight,
}

impl RosterClient {
    /// Queue one frame whose request number this client mints, and return the number.
    #[cfg(feature = "local-engage")]
    pub(crate) fn queue(&mut self, make: impl FnOnce(u32) -> ClientFrame) -> u32 {
        self.next_request = self.next_request.wrapping_add(1);
        let request = self.next_request;
        self.outbox.push_back(make(request));
        request
    }
    /// The standalone host's switch (the owner's collect opt-in is on).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// The attached host shows the daemon's rows alone.
    pub fn set_attached(&mut self) {
        self.attached = true;
    }

    #[must_use]
    pub fn attached(&self) -> bool {
        self.attached
    }

    /// Whether the host should hold a connection for the roster.
    #[must_use]
    pub fn wants_connection(&self) -> bool {
        self.enabled || self.pending.is_some() || !self.outbox.is_empty()
    }

    #[must_use]
    pub fn view(&self) -> Option<&RosterView> {
        self.held.as_ref()
    }

    #[must_use]
    pub fn stale(&self) -> bool {
        self.stale
    }

    #[must_use]
    pub fn page(&self, row: &str) -> Option<&str> {
        self.pages.get(row).map(String::as_str)
    }

    /// Frames to put on the connection now.
    pub fn take_outbox(&mut self) -> Vec<ClientFrame> {
        self.outbox.drain(..).collect()
    }

    /// The row with this id.
    #[must_use]
    pub fn row(&self, id: &str) -> Option<&RosterRow> {
        self.held
            .as_ref()?
            .rows
            .as_ref()?
            .iter()
            .find(|row| row_id(&row.key) == id)
    }

    fn target(&self, key: &TargetKey) -> Option<&RosterTarget> {
        self.held
            .as_ref()?
            .targets
            .as_ref()?
            .iter()
            .find(|target| &target.key == key)
    }

    /// What a jump may open: on the attached host every target of the daemon's roster; on the
    /// standalone host only those a paired peer owns (the daemon's own children are not rows
    /// there, so a jump must never open or settle one).
    pub(crate) fn targets(&self) -> Vec<&RosterTarget> {
        let Some(view) = self.held.as_ref() else {
            return Vec::new();
        };
        let all = view.targets.as_deref().unwrap_or(&[]);
        if self.attached {
            return all.iter().collect();
        }
        let rows = view.rows.as_deref().unwrap_or(&[]);
        all.iter()
            .filter(|target| rows.iter().any(|row| row.remote && row.key == target.owner))
            .collect()
    }

    /// Agents that need the operator, once each however many targets they own, in the
    /// daemon's order: only an agent with a routable target counts.
    #[must_use]
    pub fn asking(&self) -> Vec<&RosterRow> {
        let Some(rows) = self.held.as_ref().and_then(|view| view.rows.as_ref()) else {
            return Vec::new();
        };
        // A report the connection can no longer vouch for names nothing to open.
        if self.stale {
            return Vec::new();
        }
        rows.iter().filter(|row| !row.targets.is_empty()).collect()
    }
}

fn what_it_is(target: &TargetRef) -> &'static str {
    match target {
        TargetRef::Thread { .. } => "sent you a question",
        TargetRef::Held { .. } => "sent you a message to review",
        TargetRef::Decision { .. } => "asks for your decision",
        TargetRef::Child { .. } => "needs you",
        TargetRef::Conversation { .. } => "is paired",
        TargetRef::Room { .. } => "waits for you in a room",
    }
}

/// Replace what the client holds with the daemon's frame. Returns whether the roster changed
/// (a frame no newer than the one held is dropped).
pub fn apply_view(state: &mut TuiState, view: RosterView) -> bool {
    let client = &mut state.roster;
    if !client.fresh
        && let Some(old) = &client.held
        && (view.epoch < old.epoch || (view.epoch == old.epoch && view.seq <= old.seq))
    {
        return false;
    }
    client.fresh = false;
    client.stale = false;
    let mut toasts = Vec::new();
    if let (Some(rows), Some(targets)) = (&view.rows, &view.targets) {
        for target in targets {
            let remote_owner = rows
                .iter()
                .find(|row| row.key == target.owner)
                .is_some_and(|row| row.remote);
            if remote_owner && client.announced.insert(target.key.clone()) {
                toasts.push(format!(
                    "{} {}",
                    inert(&target.label, LABEL_CHARS),
                    what_it_is(&target.target)
                ));
            }
        }
        if client.announced.len() > MAX_ANNOUNCED {
            client
                .announced
                .retain(|key| targets.iter().any(|target| &target.key == key));
        }
    }
    let ids: BTreeSet<String> = view
        .rows
        .iter()
        .flatten()
        .map(|row| row_id(&row.key))
        .collect();
    client.pages.retain(|id, _| ids.contains(id));
    // A held message the operator has not been shown yet: the roster says so before the poll
    // would, and the cue must not outrun the card (`^X q` would find no decision).
    let is_held = |target: &RosterTarget| matches!(target.target, TargetRef::Held { .. });
    let new_held = view.targets.iter().flatten().any(|target| {
        is_held(target)
            && !client
                .held
                .as_ref()
                .and_then(|old| old.targets.as_ref())
                .is_some_and(|old| old.iter().any(|known| known.key == target.key))
    });
    client.held = Some(view);
    if new_held {
        crate::adapters::tui::conversation_ui::held_ask_arrived(state);
    }
    for toast in toasts {
        notifications::info(state, NoticeSource::Peer, toast);
    }
    crate::adapters::tui::mission_control::agents::sync(state);
    #[cfg(feature = "local-engage")]
    crate::adapters::tui::attached_agent::sync(state);
    true
}

/// The connection to the daemon ended or the lease changed hands: keep what was last said,
/// marked stale, and drop what was waiting to be asked. Drafts live elsewhere and stay.
pub fn lost(state: &mut TuiState) {
    let client = &mut state.roster;
    client.stale = client.held.is_some();
    client.fresh = true;
    client.pending = None;
    client.outbox.clear();
    crate::adapters::tui::mission_control::agents::sync(state);
    #[cfg(feature = "local-engage")]
    crate::adapters::tui::attached_agent::lost(state);
}

fn request_open(
    state: &mut TuiState,
    row: String,
    label: &str,
    key: Option<TargetKey>,
    target: TargetRef,
    generation: Option<u64>,
) -> bool {
    let client = &mut state.roster;
    if client.stale {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "The daemon connection is gone; this list is the last report. Nothing was opened.",
        );
        return false;
    }
    if client.pending.is_some() {
        notifications::info(
            state,
            NoticeSource::Peer,
            "Still opening the last one; try again in a moment.",
        );
        return false;
    }
    client.next_request = client.next_request.wrapping_add(1);
    let request = client.next_request;
    client.outbox.push_back(ClientFrame::Roster {
        request,
        action: RosterRequest::Open {
            target: target.clone(),
            generation,
        },
    });
    client.pending = Some(Pending {
        request,
        row,
        key,
        label: inert(label, LABEL_CHARS),
        target,
    });
    true
}

/// `Enter` on a row of the daemon's roster: its exact target (the oldest thing that needs the
/// operator), else what the row itself opens.
pub fn open_row(state: &mut TuiState, id: &str) {
    let Some(row) = state.roster.row(id) else {
        notifications::info(
            state,
            NoticeSource::Peer,
            "That agent is no longer listed. Nothing was opened.",
        );
        return;
    };
    let label = row.label.clone();
    let chosen = row
        .targets
        .first()
        .and_then(|key| state.roster.target(key))
        .map(|t| (Some(t.key.clone()), t.target.clone(), Some(t.generation)))
        .or_else(|| row.open.clone().map(|target| (None, target, None)));
    let Some((key, target, generation)) = chosen else {
        notifications::info(
            state,
            NoticeSource::Peer,
            format!(
                "Nothing to open for {} right now.",
                inert(&label, LABEL_CHARS)
            ),
        );
        return;
    };
    request_open(state, id.to_owned(), &label, key, target, generation);
}

/// The next target after the one `Ctrl+X j` / `n` opened last, in the daemon's order. `wrap`
/// returns to the first after the last.
fn next_target(client: &RosterClient, wrap: bool) -> Option<&RosterTarget> {
    let targets = client.targets();
    let after = client
        .last_jump
        .as_ref()
        .and_then(|key| targets.iter().position(|target| &target.key == key));
    match after {
        Some(index) => targets
            .get(index + 1)
            .or_else(|| wrap.then(|| &targets[0]))
            .copied(),
        None => targets.first().copied(),
    }
}

/// Open the target `key` names (the standalone host's merged `Ctrl+X j` picked it).
pub fn open_target(state: &mut TuiState, key: &TargetKey) -> bool {
    let Some(target) = state.roster.target(key).cloned() else {
        return false;
    };
    request_open(
        state,
        row_id(&target.owner),
        &target.label,
        Some(target.key.clone()),
        target.target,
        Some(target.generation),
    );
    true
}

/// Open the next thing that needs the operator.
pub fn jump(state: &mut TuiState, wrap: bool) -> Jump {
    let Some(target) = next_target(&state.roster, wrap).cloned() else {
        return Jump::Nothing;
    };
    let owner = row_id(&target.owner);
    if request_open(
        state,
        owner,
        &target.label,
        Some(target.key.clone()),
        target.target,
        Some(target.generation),
    ) {
        Jump::Asked
    } else {
        Jump::Told
    }
}

/// `n` on the Agents tab: the next ask, never wrapping.
pub fn next_ask(state: &mut TuiState) {
    if jump(state, false) == Jump::Nothing {
        notifications::info(state, NoticeSource::Peer, "Nothing else needs you.");
    }
}

/// `Ctrl+X j` over the daemon's roster: the next ask, wrapping. `false`: no target waits.
pub fn jump_wrapping(state: &mut TuiState) -> bool {
    jump(state, true) != Jump::Nothing
}

/// The daemon answered a request this client made.
pub fn on_result(state: &mut TuiState, request: u32, outcome: RosterOutcome) {
    let Some(pending) = state
        .roster
        .pending
        .take_if(|pending| pending.request == request)
    else {
        return;
    };
    match outcome {
        RosterOutcome::Opened { target, detail } => {
            if pending.key.as_ref().is_some_and(|asked| *asked != target) {
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    "That answer was for another item. Nothing was opened.",
                );
                return;
            }
            show(state, pending, detail);
        }
        RosterOutcome::Refused { reason } => notifications::warning(
            state,
            NoticeSource::Peer,
            format!(
                "The daemon refused: {}. Nothing changed.",
                inert(&reason, 160)
            ),
        ),
        RosterOutcome::Stale => notifications::info(
            state,
            NoticeSource::Peer,
            "That item changed before it opened. Pick it again from the list.",
        ),
    }
    state.needs_redraw = true;
}

fn show(state: &mut TuiState, pending: Pending, detail: RosterDetail) {
    if let Some(key) = pending.key {
        // One cursor for the jump across local and remote agents (standalone host).
        let since = state.roster.target(&key).and_then(|t| t.since);
        crate::adapters::tui::mission_control::attention::note_remote_jump(state, since, &key);
        state.roster.last_jump = Some(key);
    }
    match detail {
        RosterDetail::Child { page } => {
            #[cfg(feature = "local-engage")]
            let agent = match &pending.target {
                TargetRef::Child { agent_id, .. } if state.roster.attached() => {
                    Some(agent_id.clone())
                }
                _ => None,
            };
            let mut text = page;
            if text.len() > PAGE_BYTES {
                let mut end = PAGE_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            let text = text
                .lines()
                .map(|line| inert(line, 400))
                .collect::<Vec<_>>()
                .join("\n");
            state.roster.pages.insert(pending.row, text.clone());
            crate::adapters::tui::mission_control::agents::sync(state);
            // Attached, a local child opens its agent page with the instruction editor (the
            // standalone terminal's own); the detail pane keeps the same page beneath it.
            #[cfg(feature = "local-engage")]
            if let Some(agent) = agent {
                crate::adapters::tui::attached_agent::open(state, &agent, &text);
                return;
            }
            notifications::info(
                state,
                NoticeSource::Peer,
                format!("{}: its page is in the detail pane.", pending.label),
            );
        }
        RosterDetail::Thread { alias } => {
            if crate::adapters::tui::conversation_ui::needs_writer(state) {
                crate::adapters::tui::conversation_ui::set_writer(state, true);
            }
            match &pending.target {
                TargetRef::Thread { ask, .. } => {
                    crate::adapters::tui::conversation_ui::open_at_ask(state, &alias, ask);
                }
                _ => crate::adapters::tui::conversation_ui::open(state, &alias),
            }
        }
        RosterDetail::Room { .. } => {
            // The exact card of the item the daemon just confirmed still waits; it is brought
            // in front, and no other card is opened in its place.
            let opened = match &pending.target {
                TargetRef::Room { entry, kind, .. } => {
                    crate::adapters::tui::decision_queue::open_room_item(state, *kind, entry)
                }
                _ => false,
            };
            if !opened {
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    "That room item is no longer waiting. Nothing was opened.",
                );
            }
        }
        RosterDetail::Decision { .. } => {
            let opened = match &pending.target {
                TargetRef::Decision {
                    request_id,
                    offer_id,
                } => share::open_exact(
                    state,
                    &GuestDecisionRef {
                        request_id: request_id.clone(),
                        offer_id: offer_id.clone(),
                    },
                ),
                _ => false,
            };
            if !opened {
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    "That dialog is no longer waiting. Nothing was answered.",
                );
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use crate::domain::models::AgentId;
    use crate::domain::models::roster::{
        RosterGroup, RosterKey, RosterRow, RosterTally, RosterTarget, RosterView, TargetKey,
        TargetRef,
    };

    pub fn peer(name: &str) -> RosterKey {
        RosterKey::Remote {
            peer: name.to_owned(),
            incarnation: Some(1),
        }
    }

    pub fn row(key: RosterKey, label: &str, remote: bool, group: RosterGroup) -> RosterRow {
        RosterRow {
            key,
            label: label.to_owned(),
            remote,
            group,
            status: "working".to_owned(),
            reason: None,
            spend: None,
            waiting_since: None,
            in_room: None,
            stale: false,
            targets: Vec::new(),
            open: None,
        }
    }

    pub fn ask(owner: &RosterKey, key: &str, ask: &str, since: i64) -> RosterTarget {
        RosterTarget {
            key: TargetKey(key.to_owned()),
            target: TargetRef::Thread {
                peer: "srv".to_owned(),
                ask: ask.to_owned(),
            },
            owner: owner.clone(),
            label: "srv".to_owned(),
            since: Some(since),
            generation: 7,
        }
    }

    /// One paired peer `srv` that asks twice, one local child that works.
    pub fn view(epoch: u64, seq: u64, targets: Vec<RosterTarget>) -> RosterView {
        let srv = peer("srv");
        let mut remote = row(srv.clone(), "srv", true, RosterGroup::NeedsYou);
        remote.targets = targets.iter().map(|t| t.key.clone()).collect();
        let child = row(
            RosterKey::Local {
                agent_id: AgentId::new(),
            },
            "child",
            false,
            RosterGroup::Working,
        );
        RosterView {
            epoch,
            seq,
            rows: Some(vec![remote, child]),
            targets: Some(targets),
            tally: RosterTally {
                needs_you: 1,
                waiting: 0,
                working: 1,
                finished: 0,
                total: 2,
            },
            omitted: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{ask, peer, view};
    use super::*;
    use crate::adapters::tui::presentation::Surface;

    fn toasts(state: &TuiState, needle: &str) -> usize {
        state
            .notifications
            .records()
            .filter(|record| record.message.contains(needle))
            .count()
    }

    fn two_asks() -> Vec<RosterTarget> {
        let srv = peer("srv");
        vec![ask(&srv, "t1", "a1", 10), ask(&srv, "t2", "a2", 20)]
    }

    fn opened(state: &mut TuiState, key: &str) {
        let request = state.roster.next_request;
        on_result(
            state,
            request,
            RosterOutcome::Opened {
                target: TargetKey(key.to_owned()),
                detail: RosterDetail::Thread {
                    alias: "srv".to_owned(),
                },
            },
        );
    }

    fn asked_key(state: &mut TuiState) -> TargetKey {
        match state.roster.take_outbox().as_slice() {
            [
                ClientFrame::Roster {
                    action:
                        RosterRequest::Open {
                            target: TargetRef::Thread { ask, .. },
                            generation: Some(7),
                        },
                    ..
                },
            ] => TargetKey(format!("t{}", &ask[1..])),
            other => panic!("one exact open with the seen generation, got {other:?}"),
        }
    }

    #[test]
    fn story26_5_one_agent_asking_twice_counts_once_and_the_jump_visits_each_ask_then_wraps() {
        let mut state = TuiState::new(80, 24);
        assert!(apply_view(&mut state, view(1, 1, two_asks())));
        assert_eq!(state.roster.asking().len(), 1, "one agent, one count");
        let mut seen = Vec::new();
        for _ in 0..3 {
            assert!(jump_wrapping(&mut state));
            let key = asked_key(&mut state);
            opened(&mut state, &key.0);
            seen.push(key.0);
            assert_eq!(top(&state), Some(Surface::PeerThread));
        }
        assert_eq!(
            seen,
            ["t1", "t2", "t1"],
            "every ask in turn, then back to the first"
        );
    }

    fn top(state: &TuiState) -> Option<Surface> {
        state.modal_stack.top().map(|frame| frame.surface)
    }

    #[test]
    fn story26_5_a_new_held_message_asks_for_the_held_list_at_once_and_a_repeat_does_not() {
        use crate::adapters::tui::conversation_ui::take_held_read_wanted as taken;
        let held = |key: &str| RosterTarget {
            target: TargetRef::Held {
                peer: "srv".to_owned(),
                message: key.to_owned(),
            },
            ..ask(&peer("srv"), key, "a1", 10)
        };
        let mut state = TuiState::new(80, 24);
        apply_view(&mut state, view(1, 1, two_asks()));
        assert!(!taken(&mut state), "a question is not a held message");
        apply_view(&mut state, view(1, 2, vec![held("h1")]));
        assert!(taken(&mut state), "a new held message is read at once");
        apply_view(&mut state, view(1, 3, vec![held("h1")]));
        assert!(!taken(&mut state), "the same held message asks nothing");
        apply_view(&mut state, view(1, 4, vec![held("h1"), held("h2")]));
        assert!(taken(&mut state), "a second held message is read at once");
    }

    #[test]
    fn story26_5_n_stops_at_the_last_ask_and_says_nothing_else_needs_you() {
        let mut state = TuiState::new(80, 24);
        apply_view(&mut state, view(1, 1, two_asks()));
        for expected in ["t1", "t2"] {
            next_ask(&mut state);
            let key = asked_key(&mut state);
            assert_eq!(key.0, expected);
            opened(&mut state, expected);
        }
        next_ask(&mut state);
        assert!(
            state.roster.take_outbox().is_empty(),
            "nothing asked past the end"
        );
        assert_eq!(toasts(&state, "Nothing else needs you."), 1);
    }

    #[test]
    fn story26_5_a_repeated_ask_across_a_reset_is_one_toast_and_one_count() {
        let mut state = TuiState::new(80, 24);
        apply_view(&mut state, view(1, 1, two_asks()[..1].to_vec()));
        assert_eq!(toasts(&state, "srv sent you a question"), 1);
        lost(&mut state);
        apply_view(&mut state, view(1, 1, two_asks()[..1].to_vec()));
        assert_eq!(
            toasts(&state, "srv sent you a question"),
            1,
            "no second toast"
        );
        assert_eq!(state.roster.asking().len(), 1, "no second count");
        // The notice store folds identical words into one record, so the new ask carries
        // another label.
        let mut second = two_asks();
        second[1].label = "srv2".to_owned();
        apply_view(&mut state, view(1, 2, second));
        assert_eq!(
            toasts(&state, "srv2 sent you a question"),
            1,
            "a new ask is announced"
        );
    }

    #[test]
    fn story26_5_an_older_frame_never_replaces_a_newer_one_but_a_new_connection_starts_over() {
        let mut state = TuiState::new(80, 24);
        apply_view(&mut state, view(2, 5, two_asks()));
        assert!(
            !apply_view(&mut state, view(2, 5, Vec::new())),
            "same position"
        );
        assert!(
            !apply_view(&mut state, view(1, 9, Vec::new())),
            "older epoch"
        );
        assert_eq!(state.roster.asking().len(), 1);
        lost(&mut state);
        assert!(state.roster.stale());
        assert!(
            state.roster.asking().is_empty(),
            "a stale report names nothing to open"
        );
        assert!(
            apply_view(&mut state, view(1, 1, Vec::new())),
            "a new connection counts from its start"
        );
        assert!(!state.roster.stale());
        assert!(state.roster.asking().is_empty());
    }

    #[test]
    fn story26_5_an_answer_for_another_item_opens_nothing() {
        let mut state = TuiState::new(80, 24);
        apply_view(&mut state, view(1, 1, two_asks()));
        assert!(jump_wrapping(&mut state));
        let _ = asked_key(&mut state);
        opened(&mut state, "t2");
        assert_eq!(top(&state), None, "the thread of another ask is not opened");
        assert_eq!(toasts(&state, "another item"), 1);
    }

    #[test]
    fn story26_5_a_lost_connection_keeps_no_pending_request_and_asks_nothing_new() {
        let mut state = TuiState::new(80, 24);
        apply_view(&mut state, view(1, 1, two_asks()));
        assert!(jump_wrapping(&mut state));
        lost(&mut state);
        assert!(
            state.roster.take_outbox().is_empty(),
            "the queued open is dropped"
        );
        open_row(&mut state, "peer:srv");
        assert!(state.roster.take_outbox().is_empty());
        assert_eq!(toasts(&state, "Nothing was opened"), 1);
    }

    #[test]
    fn story26_5_a_mirror_view_holds_no_row_and_has_nothing_to_open() {
        let mut state = TuiState::new(80, 24);
        let mut mirror = view(1, 1, two_asks());
        mirror.rows = None;
        mirror.targets = None;
        apply_view(&mut state, mirror);
        assert!(state.roster.asking().is_empty());
        open_row(&mut state, "peer:srv");
        assert!(state.roster.take_outbox().is_empty());
        assert!(!jump_wrapping(&mut state));
    }

    #[test]
    fn story26_5_enter_on_a_quiet_row_asks_for_what_the_row_opens_not_for_an_ask() {
        let mut state = TuiState::new(80, 24);
        let mut held = view(1, 1, Vec::new());
        let child = held.rows.as_ref().unwrap()[1].key.clone();
        let RosterKey::Local { agent_id } = &child else {
            unreachable!()
        };
        held.rows.as_mut().unwrap()[1].open = Some(TargetRef::Child {
            agent_id: agent_id.clone(),
            attempt: None,
        });
        apply_view(&mut state, held);
        open_row(&mut state, &row_id(&child));
        assert!(matches!(
            state.roster.take_outbox().as_slice(),
            [ClientFrame::Roster {
                action: RosterRequest::Open {
                    target: TargetRef::Child { .. },
                    generation: None,
                },
                ..
            }]
        ));
        // The server row with nothing to open says so and sends nothing.
        open_row(&mut state, "peer:srv");
        assert!(state.roster.take_outbox().is_empty());
        assert_eq!(toasts(&state, "Nothing to open for srv"), 1);
    }

    #[test]
    fn story26_5_the_standalone_jump_never_opens_a_target_of_the_daemons_own_child() {
        use super::fixtures::row;
        use crate::domain::models::AgentId;
        use crate::domain::models::roster::{RosterGroup, RosterKey};
        let mut state = TuiState::new(80, 24);
        let srv = peer("srv");
        let mut local_row = row(
            RosterKey::Local {
                agent_id: AgentId::new(),
            },
            "child",
            false,
            RosterGroup::NeedsYou,
        );
        let failed = RosterTarget {
            key: TargetKey("child|failed".to_owned()),
            target: TargetRef::Child {
                agent_id: AgentId::new(),
                attempt: Some("1".to_owned()),
            },
            owner: local_row.key.clone(),
            label: "child".to_owned(),
            since: Some(1),
            generation: 1,
        };
        local_row.targets = vec![failed.key.clone()];
        let mut roster = view(1, 1, vec![ask(&srv, "t1", "a1", 20)]);
        roster.rows.as_mut().unwrap().push(local_row);
        roster.targets.as_mut().unwrap().insert(0, failed);
        assert!(apply_view(&mut state, roster));
        // Standalone: the daemon's child is no row of the tab, so no jump and no `n` opens it.
        let keys: Vec<_> = state
            .roster
            .targets()
            .iter()
            .map(|t| t.key.0.clone())
            .collect();
        assert_eq!(keys, ["t1"]);
        next_ask(&mut state);
        assert!(matches!(
            state.roster.take_outbox().as_slice(),
            [ClientFrame::Roster {
                action: RosterRequest::Open {
                    target: TargetRef::Thread { .. },
                    ..
                },
                ..
            }]
        ));
        // Attached, the daemon's roster is the whole list.
        let mut attached = TuiState::new(80, 24);
        attached.roster.set_attached();
        let mut roster = view(1, 1, vec![ask(&srv, "t1", "a1", 20)]);
        roster.targets.as_mut().unwrap().insert(
            0,
            RosterTarget {
                key: TargetKey("child|failed".to_owned()),
                target: TargetRef::Child {
                    agent_id: AgentId::new(),
                    attempt: None,
                },
                owner: peer("srv"),
                label: "child".to_owned(),
                since: Some(1),
                generation: 1,
            },
        );
        assert!(apply_view(&mut attached, roster));
        assert_eq!(attached.roster.targets().len(), 2);
    }

    /// Story 28.6 unit 7: a room item opens its own card, exactly, and a card of another entry is
    /// never opened in its place.
    #[test]
    fn story28_6_a_room_item_brings_its_exact_card_in_front_and_never_a_replacement() {
        use crate::adapters::shared_room::EntryHash;
        use crate::adapters::tui::decision_queue::room_proposal::{
            RoomProposalPayload, proposal_key,
        };
        use crate::adapters::tui::decision_queue::{
            Arrival, DecisionDraft, DecisionKind, DecisionSubject, focused_key, raise,
        };
        use crate::adapters::tui::room_door::ProposalFacts;
        use crate::domain::models::roster::{
            RoomItemFact, RoomRosterFacts, RoomTargetKind, RosterProjection, ScopedRosterEvent,
            SourceFacts,
        };
        let hash = |n: u8| EntryHash::parse(&format!("{n:02x}").repeat(32)).unwrap();
        let card = |state: &mut TuiState, n: u8| {
            let facts = ProposalFacts {
                entry: hash(n),
                mediator: "m".to_owned(),
                text: "close".to_owned(),
                opened: "now".to_owned(),
                item: Some(hash(9)),
            };
            let draft = DecisionDraft::new(DecisionKind::RoomProposal, "")
                .source(proposal_key(&hash(n)).source)
                .subject(DecisionSubject::RoomProposal(Box::new(
                    RoomProposalPayload { facts },
                )));
            let _ = raise(state, draft, Arrival::Accumulate);
        };
        let mut projection = RosterProjection::new();
        projection.apply(ScopedRosterEvent {
            watermark: 1,
            facts: SourceFacts::Rooms(RoomRosterFacts {
                items: vec![RoomItemFact {
                    room: "r".to_owned(),
                    room_name: "docs".to_owned(),
                    kind: RoomTargetKind::CloseProposal,
                    entry: hash(2).to_hex(),
                    label: "close a discussion".to_owned(),
                    since: Some(5),
                    generation: 1,
                }],
                mates: Vec::new(),
            }),
        });
        let mut state = TuiState::new(80, 24);
        state.roster.set_attached();
        assert!(apply_view(&mut state, projection.view(1, 1)));
        assert_eq!(
            crate::adapters::tui::mission_control::attention::count(&state),
            1,
            "the room item is one thing that needs the operator"
        );
        let answer = |state: &mut TuiState| {
            let request = state.roster.next_request;
            on_result(
                state,
                request,
                RosterOutcome::Opened {
                    target: TargetRef::Room {
                        room: "r".to_owned(),
                        entry: hash(2).to_hex(),
                        kind: RoomTargetKind::CloseProposal,
                    }
                    .key(),
                    detail: RosterDetail::Room {
                        room_name: "docs".to_owned(),
                    },
                },
            );
        };
        // Only a replacement's card is queued: the item opens nothing, and says so.
        card(&mut state, 3);
        assert!(jump_wrapping(&mut state));
        assert!(matches!(
            state.roster.take_outbox().as_slice(),
            [ClientFrame::Roster {
                action: RosterRequest::Open {
                    target: TargetRef::Room { .. },
                    generation: Some(1)
                },
                ..
            }]
        ));
        answer(&mut state);
        assert_eq!(focused_key(&state), None);
        assert_eq!(toasts(&state, "no longer waiting"), 1);
        // Its own card is queued: Enter on the row brings exactly that one in front.
        card(&mut state, 2);
        let row = state.roster.view().unwrap().rows.as_ref().unwrap()[0]
            .key
            .clone();
        open_row(&mut state, &row_id(&row));
        assert_eq!(state.roster.take_outbox().len(), 1);
        answer(&mut state);
        assert_eq!(focused_key(&state), Some(proposal_key(&hash(2))));
    }
}
