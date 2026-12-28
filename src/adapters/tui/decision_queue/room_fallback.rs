//! The room's approval fallback in the Needs-you queue (Story 28.5, F6): the creator's writer
//! reads the exact call a member's host waits on and allows it once or denies it.
//!
//! A card is the Server permission frame of Story 26.4 over another origin
//! ([`DecisionOrigin::RoomFallback`]): the same paint and the same keys, and an answer that
//! goes to the host as an `AnswerFallback` frame instead of through a control link's reader.
//! The card is raised for an ordinary wait the room view lists for this creator, asks the host
//! for the exact call as soon as it exists, and shows the words of the host's own answer.
//!
//! Nothing here decides. The call text arrives for this client alone and is drawn made safe; no
//! partial preview is ever treated as the call: until the whole call is shown (`Exact`) no
//! allow is offered, and an allow waits 500 ms after the call's text arrived. A deny needs
//! no text. An answer on the wire is not an outcome: the card says `sent`, and what the waiting
//! host confirmed is what it then says. A card for a wait the room no longer lists is retired.

use super::share::{Sent, ServerOfferPayload};
use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, INERT_AFTER_PAINT,
    NO_LONGER_PENDING, Raised, StaleCopy, raise, withdraw_key,
};
use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, FallbackAnswerOutcome, FallbackChoice, FallbackReviewOutcome,
    GuestDecisionRef,
};
use crate::adapters::share::OfferKind;
use crate::adapters::shared_room::{EntryHash, FallbackOutcome, FallbackRefusal, RoomId};
use crate::adapters::tui::room_door::{FallbackWait, inert};
use crate::adapters::tui::state::TuiState;
use crate::domain::services::peer_text::sanitize_tool_text_block;

/// What the card shows of the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    /// Asked of the waiting host; nothing is shown yet.
    Reading,
    /// The whole call, shown. `arrived` is when its text came: an allow waits for it.
    Exact { arrived: std::time::Instant },
    /// The call exists and cannot be shown whole here: it cannot be allowed from here.
    Unavailable,
    /// The host would not show it, and why.
    Refused(&'static str),
}

/// Where a decision card's answer goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionOrigin {
    /// A control link's reader (Story 26.4).
    ControlLink,
    /// The room's fallback: the creator's answer for a member's waiting call.
    RoomFallback(Box<RoomCard>),
}

/// What a room fallback card remembers beside the shared payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomCard {
    pub room: RoomId,
    pub wait: EntryHash,
    /// The member's agent and operator, as the room view words them.
    pub machine: String,
    pub room_name: String,
    pub detail: Detail,
    /// What the host last refused, when the card is open still.
    pub refused: Option<&'static str>,
    /// When the call is asked for again: a read ages, and a refusal that can pass is tried again.
    pub reread_at: Option<std::time::Instant>,
}

/// How long the read of a call is trusted for an allow: the host keeps a review for ten minutes,
/// and a card opened later reads the call again before it allows it.
const READ_LIFE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

const SENT_WORDS: &str =
    "Answer sent. This is not the outcome: the card closes when the waiting host confirms it.";
/// Shown whenever the call cannot be read whole.
pub const UNSHOWABLE: &str =
    "The command could not be shown here, so it cannot be allowed from here.";

fn source_of(wait: &EntryHash) -> String {
    format!("room-fallback:{wait}")
}

pub(super) fn wait_key(wait: &EntryHash) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::ServerPermission,
        source: source_of(wait),
        conversation_id: None,
    }
}

fn why(reason: FallbackRefusal) -> &'static str {
    match reason {
        FallbackRefusal::NotCreator => "This client is not the room creator's writer.",
        FallbackRefusal::NotMember => "That agent is not in this room any more.",
        FallbackRefusal::PermissionOff => "That member has not turned the fallback on.",
        FallbackRefusal::TooSoon => {
            "That host has not yet seen every holder waiting for the full time."
        }
        FallbackRefusal::UnknownWait => "The call is no longer waiting.",
        FallbackRefusal::Stale => {
            "The call was read too long ago or it changed. Nothing was allowed. Read it again."
        }
        FallbackRefusal::NotPermitted => "That call cannot be answered from the room.",
        FallbackRefusal::Fenced => "The room changed while the answer was judged.",
        FallbackRefusal::Unavailable => "That host cannot be reached.",
        FallbackRefusal::Busy => "Another review of this call is open.",
        FallbackRefusal::NotConfirmed => {
            "No answer came back, so nothing is known to have happened."
        }
    }
}

fn payload_of<'a>(state: &'a TuiState, key: &DecisionKey) -> Option<&'a ServerOfferPayload> {
    match &state.decisions.item(key)?.subject {
        DecisionSubject::ServerOffer(payload) => Some(payload),
        _ => None,
    }
}

fn payload_mut<'a>(
    state: &'a mut TuiState,
    key: &DecisionKey,
) -> Option<&'a mut ServerOfferPayload> {
    match &mut state.decisions.item_mut(key)?.subject {
        DecisionSubject::ServerOffer(payload) => Some(payload),
        _ => None,
    }
}

/// Every room fallback card that is queued, with its key.
fn queued(state: &TuiState) -> Vec<(DecisionKey, EntryHash)> {
    state
        .decisions
        .items()
        .filter(|item| !item.is_stale())
        .filter_map(|item| match &item.subject {
            DecisionSubject::ServerOffer(payload) => match &payload.origin {
                DecisionOrigin::RoomFallback(card) => Some((item.key(), card.wait)),
                DecisionOrigin::ControlLink => None,
            },
            _ => None,
        })
        .collect()
}

/// Queue the card of `wait`: counted, never focused.
fn raise_card(state: &mut TuiState, wait: &FallbackWait) {
    let card = RoomCard {
        room: wait.room,
        wait: wait.wait,
        machine: inert(&wait.machine, 80),
        room_name: inert(state.rooms.room_name().unwrap_or_default(), 40),
        detail: Detail::Reading,
        refused: None,
        reread_at: None,
    };
    let payload = ServerOfferPayload {
        decision: GuestDecisionRef {
            request_id: wait.wait.to_string(),
            offer_id: String::new(),
        },
        kind: OfferKind::Tool,
        call: String::new(),
        choices: Vec::new(),
        selected: 0,
        sent: None,
        unconfirmed: None,
        decided: None,
        origin: DecisionOrigin::RoomFallback(Box::new(card)),
    };
    let draft = DecisionDraft::new(DecisionKind::ServerPermission, String::new())
        .source(source_of(&wait.wait))
        .summary("A member's agent waits for a permission in your room")
        .subject(DecisionSubject::ServerOffer(Box::new(payload)));
    let _: Raised = raise(state, draft, Arrival::Accumulate);
}

/// Bring the queue in line with the waits the room lists for this creator: raise a card for each
/// new one (queued and counted, never focused), ask its host for the call, and retire a card
/// whose wait is gone. Returns the frames to send.
pub fn sync(state: &mut TuiState) -> Vec<ClientFrame> {
    let listed: Vec<FallbackWait> = state.rooms.fallback_waits();
    let mut frames = Vec::new();
    for wait in &listed {
        let key = wait_key(&wait.wait);
        if state.decisions.contains_key(&key) {
            continue;
        }
        raise_card(state, wait);
        frames.push(ClientFrame::ReviewFallback {
            room: wait.room,
            wait: wait.wait,
        });
    }
    frames.extend(reread_due(state, |wait| {
        listed.iter().any(|found| found.wait == *wait)
    }));
    for (key, wait) in queued(state) {
        if !listed.iter().any(|found| found.wait == wait) {
            let copy = match payload_of(state, &key).and_then(|payload| payload.decided) {
                Some(words) => StaleCopy(words),
                None => NO_LONGER_PENDING,
            };
            withdraw_key(state, &key, copy);
        }
    }
    frames
}

/// Ask again for the call of each card whose read has aged or whose refusal can pass, while the
/// room still lists its wait. Returns the frames to send.
fn reread_due(state: &mut TuiState, listed: impl Fn(&EntryHash) -> bool) -> Vec<ClientFrame> {
    let now = state.notifications.now();
    let mut frames = Vec::new();
    for (key, wait) in queued(state) {
        if !listed(&wait) {
            continue;
        }
        let Some(payload) = payload_mut(state, &key) else {
            continue;
        };
        if payload.sent.is_some() || payload.decided.is_some() {
            continue;
        }
        let DecisionOrigin::RoomFallback(card) = &mut payload.origin else {
            continue;
        };
        if card.reread_at.is_none_or(|at| at > now) {
            continue;
        }
        card.reread_at = None;
        card.detail = Detail::Reading;
        card.refused = None;
        frames.push(ClientFrame::ReviewFallback {
            room: card.room,
            wait,
        });
        payload.call = String::new();
    }
    if !frames.is_empty() {
        state.needs_redraw = true;
    }
    frames
}

/// The host answered a review.
pub fn on_review(state: &mut TuiState, wait: &EntryHash, outcome: &FallbackReviewOutcome) {
    let key = wait_key(wait);
    let now = state.notifications.now();
    let Some(payload) = payload_mut(state, &key) else {
        return;
    };
    let DecisionOrigin::RoomFallback(card) = &mut payload.origin else {
        return;
    };
    match outcome {
        FallbackReviewOutcome::Exact { text, .. }
            if sanitize_tool_text_block(text.expose()) != text.expose() =>
        {
            // Text that had to be made safe is not what the host would run: nothing whole is
            // shown, so nothing can be allowed on it.
            payload.call = String::new();
            card.detail = Detail::Unavailable;
        }
        FallbackReviewOutcome::Exact { text, decision } => {
            payload.call = sanitize_tool_text_block(text.expose()).into_owned();
            payload.decision = decision.clone();
            card.detail = Detail::Exact { arrived: now };
            card.reread_at = Some(now + READ_LIFE);
        }
        FallbackReviewOutcome::Unavailable => {
            payload.call = String::new();
            card.detail = Detail::Unavailable;
        }
        FallbackReviewOutcome::Refused { reason } => {
            payload.call = String::new();
            card.detail = Detail::Refused(why(*reason));
            card.reread_at = retry_after(*reason, now);
        }
    }
    state.needs_redraw = true;
}

/// When a refusal that can pass is tried again: an expired read at once, a clock or a busy host
/// in a few seconds. Nothing else is asked for again.
fn retry_after(reason: FallbackRefusal, now: std::time::Instant) -> Option<std::time::Instant> {
    match reason {
        FallbackRefusal::Stale => Some(now),
        FallbackRefusal::TooSoon
        | FallbackRefusal::Busy
        | FallbackRefusal::Fenced
        | FallbackRefusal::Unavailable => Some(now + std::time::Duration::from_secs(5)),
        _ => None,
    }
}

/// The host said what became of an answer.
pub fn on_answered(state: &mut TuiState, wait: &EntryHash, outcome: &FallbackAnswerOutcome) {
    let key = wait_key(wait);
    let now = state.notifications.now();
    let Some(payload) = payload_mut(state, &key) else {
        return;
    };
    let DecisionOrigin::RoomFallback(card) = &mut payload.origin else {
        return;
    };
    match outcome {
        FallbackAnswerOutcome::Applied { outcome } => {
            payload.decided = Some(match outcome {
                FallbackOutcome::AllowOnce => "You allowed it once from the room.",
                FallbackOutcome::Deny => "You denied it from the room.",
            });
            payload.unconfirmed = None;
            card.refused = None;
        }
        FallbackAnswerOutcome::Refused {
            reason: FallbackRefusal::NotConfirmed,
        } => {
            // Nothing came back: the answer may have been taken. The card stays as sent.
            payload.unconfirmed = Some(why(FallbackRefusal::NotConfirmed).to_owned());
        }
        FallbackAnswerOutcome::Refused { reason } => {
            // The host did not take it: nothing was decided, and nothing is offered again until
            // the call is read again.
            payload.sent = None;
            payload.unconfirmed = None;
            card.refused = Some(why(*reason));
            card.detail = Detail::Refused(why(*reason));
            card.reread_at = retry_after(*reason, now);
        }
    }
    state.needs_redraw = true;
}

/// Apply the fallback frames of the host. `true` when `frame` was one of them.
pub fn apply_frame(state: &mut TuiState, frame: &DaemonFrame) -> bool {
    match frame {
        DaemonFrame::FallbackReview { wait, outcome, .. } => {
            on_review(state, wait, outcome);
            true
        }
        DaemonFrame::FallbackAnswered { wait, outcome, .. } => {
            on_answered(state, wait, outcome);
            true
        }
        _ => false,
    }
}

/// One key on a room fallback card. An allow needs the whole call shown for 500 ms; a deny needs
/// nothing but the card; every key changes nothing once an answer is on the wire.
pub(super) fn on_input(
    state: &mut TuiState,
    key: &DecisionKey,
    payload: &ServerOfferPayload,
    allow: bool,
) {
    let DecisionOrigin::RoomFallback(card) = &payload.origin else {
        return;
    };
    if payload.sent.is_some() || payload.decided.is_some() {
        return;
    }
    let now = state.notifications.now();
    let (choice, sent) = if allow {
        let Detail::Exact { arrived } = card.detail else {
            return;
        };
        // An old read is read again by the next pass (`sync`); it is not allowed on.
        if now.saturating_duration_since(arrived) > READ_LIFE {
            return;
        }
        if now.saturating_duration_since(arrived) < INERT_AFTER_PAINT {
            return;
        }
        (
            FallbackChoice::AllowOnce {
                decision: payload.decision.clone(),
            },
            Sent::AllowOnce,
        )
    } else {
        (FallbackChoice::Deny, Sent::Deny)
    };
    state.rooms.queue_frame(ClientFrame::AnswerFallback {
        room: card.room,
        wait: card.wait,
        choice,
    });
    if let Some(held) = payload_mut(state, key) {
        held.sent = Some(sent);
        held.unconfirmed = None;
    }
    state.needs_redraw = true;
}

/// The rail of a room fallback card: allow only where it can be given.
pub(super) fn rail(
    payload: &ServerOfferPayload,
    card: &RoomCard,
    esc: String,
    yes: String,
    no: String,
) -> Vec<(String, &'static str)> {
    if payload.sent.is_some() || payload.decided.is_some() {
        return vec![(esc, "Later")];
    }
    let mut rail = Vec::new();
    if matches!(card.detail, Detail::Exact { .. }) {
        rail.push((yes, "Allow once"));
    }
    rail.push((no, "Deny"));
    rail.push((esc, "Later"));
    rail
}

/// The card's body: whose machine, where the request came from, the exact call or the reason
/// there is none.
pub(super) fn lines(
    payload: &ServerOfferPayload,
    card: &RoomCard,
    width: usize,
) -> Vec<ratatui::text::Line<'static>> {
    use super::share::{exact, plain, rows};
    let mut out = Vec::new();
    if let Some(words) = payload.decided {
        out.extend(rows(words, width));
        out.push(plain(String::new()));
    } else if payload.sent.is_some() {
        out.extend(rows(SENT_WORDS, width));
        if let Some(reason) = &payload.unconfirmed {
            out.extend(rows(
                &format!("Not confirmed: {reason} The decision may not have been made."),
                width,
            ));
        }
        out.push(plain(String::new()));
    } else if let Some(reason) = card.refused {
        out.extend(rows(reason, width));
        out.push(plain(String::new()));
    }
    out.extend(rows(
        &format!(
            "{}'s agent waits to run this call on that computer. It came from the room {}. You are the room's creator: this is a fallback for a room where nobody else can answer.",
            card.machine, card.room_name
        ),
        width,
    ));
    out.push(plain(String::new()));
    match &card.detail {
        Detail::Reading => out.extend(rows("Reading the call from that computer...", width)),
        Detail::Exact { .. } => {
            out.extend(exact(&payload.call, width));
            out.push(plain(String::new()));
            out.extend(rows(
                "Allow once lets it run this one call there. Deny refuses it. Nothing is remembered: the next call asks again.",
                width,
            ));
        }
        Detail::Unavailable => {
            out.extend(rows(UNSHOWABLE, width));
            out.extend(rows("You can still deny it.", width));
        }
        Detail::Refused(reason) => {
            out.extend(rows(reason, width));
            out.extend(rows(
                "You can still try to deny it. Nothing can be allowed from here now.",
                width,
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;
    use crate::adapters::daemon::protocol::DaemonFrame;
    use crate::adapters::share::PrivateText;
    use crate::adapters::shared_room::Hash32;
    use crate::adapters::tui::notifications::NotificationStore;
    use crate::domain::clock::MockClock;
    use crate::domain::models::NotificationsConfig;

    fn clocked() -> (TuiState, Arc<MockClock>) {
        let clock = Arc::new(MockClock::new(Instant::now()));
        let mut state = TuiState::new(80, 24);
        state.notifications =
            NotificationStore::from_config(&NotificationsConfig::default(), clock.clone());
        // The card's own inert window is the frame's; this test is about the call's.
        (state, clock)
    }

    fn wait() -> FallbackWait {
        FallbackWait {
            room: RoomId::from_hash(Hash32::of(b"room")),
            wait: EntryHash::from_hash(Hash32::of(b"wait")),
            machine: "test (Mina)".into(),
            id: "r1".into(),
        }
    }

    fn press(state: &mut TuiState, allow: bool) -> Vec<ClientFrame> {
        let key = wait_key(&wait().wait);
        let payload = payload_of(state, &key).unwrap().clone();
        on_input(state, &key, &payload, allow);
        state.rooms.take_outbox()
    }

    fn exact(state: &mut TuiState) {
        on_review(
            state,
            &wait().wait,
            &FallbackReviewOutcome::Exact {
                text: PrivateText::new("Write\n{\"path\":\"/w/a\"}"),
                decision: GuestDecisionRef {
                    request_id: wait().wait.to_string(),
                    offer_id: "ab12".into(),
                },
            },
        );
    }

    #[test]
    fn an_allow_needs_the_whole_call_shown_for_500_ms_and_a_deny_needs_nothing() {
        let (mut state, clock) = clocked();
        state.rooms.set_writer(true);
        raise_card(&mut state, &wait());

        // Reading: nothing to allow yet, and nothing is sent.
        assert!(press(&mut state, true).is_empty());
        exact(&mut state);
        assert!(press(&mut state, true).is_empty(), "499 ms is inert");
        clock.advance(INERT_AFTER_PAINT);
        let sent = press(&mut state, true);
        assert!(matches!(
            sent.as_slice(),
            [ClientFrame::AnswerFallback {
                choice: FallbackChoice::AllowOnce { decision },
                ..
            }] if decision.offer_id == "ab12"
        ));
        // On the wire: no second answer.
        assert!(press(&mut state, false).is_empty());
    }

    #[test]
    fn an_old_read_and_an_expired_review_are_read_again_before_an_allow() {
        let (mut state, clock) = clocked();
        state.rooms.set_writer(true);
        raise_card(&mut state, &wait());
        exact(&mut state);
        clock.advance(READ_LIFE + std::time::Duration::from_secs(1));
        assert!(
            press(&mut state, true).is_empty(),
            "an old read is not allowed on"
        );
        let asked = reread_due(&mut state, |_| true);
        assert!(matches!(
            asked.as_slice(),
            [ClientFrame::ReviewFallback { .. }]
        ));
        assert!(reread_due(&mut state, |_| true).is_empty(), "asked once");
        exact(&mut state);
        clock.advance(INERT_AFTER_PAINT);
        assert_eq!(press(&mut state, true).len(), 1, "allowed on the new read");

        // A review the host let expire is refused as stale, and read again at once.
        let (mut state, _clock) = clocked();
        raise_card(&mut state, &wait());
        exact(&mut state);
        on_answered(
            &mut state,
            &wait().wait,
            &FallbackAnswerOutcome::Refused {
                reason: FallbackRefusal::Stale,
            },
        );
        assert_eq!(reread_due(&mut state, |_| true).len(), 1);
        assert!(
            reread_due(&mut state, |_| false).is_empty(),
            "not for a wait gone"
        );
    }

    #[test]
    fn text_that_had_to_be_made_safe_is_not_shown_as_the_call_and_cannot_be_allowed() {
        let (mut state, clock) = clocked();
        state.rooms.set_writer(true);
        raise_card(&mut state, &wait());
        on_review(
            &mut state,
            &wait().wait,
            &FallbackReviewOutcome::Exact {
                text: PrivateText::new("Bash\n{\"cmd\":\"echo \u{1b}[2Jhi\"}"),
                decision: GuestDecisionRef {
                    request_id: String::new(),
                    offer_id: "ab12".into(),
                },
            },
        );
        clock.advance(INERT_AFTER_PAINT);
        assert!(press(&mut state, true).is_empty());
        let key = wait_key(&wait().wait);
        let payload = payload_of(&state, &key).unwrap();
        let DecisionOrigin::RoomFallback(card) = &payload.origin else {
            panic!("a room card");
        };
        assert_eq!(card.detail, Detail::Unavailable);
        assert!(payload.call.is_empty());
        assert!(matches!(
            press(&mut state, false).as_slice(),
            [ClientFrame::AnswerFallback {
                choice: FallbackChoice::Deny,
                ..
            }]
        ));
    }

    #[test]
    fn a_call_that_cannot_be_shown_offers_no_allow_but_a_deny_still_goes() {
        let (mut state, clock) = clocked();
        state.rooms.set_writer(true);
        raise_card(&mut state, &wait());
        on_review(
            &mut state,
            &wait().wait,
            &FallbackReviewOutcome::Unavailable,
        );
        clock.advance(INERT_AFTER_PAINT);
        assert!(press(&mut state, true).is_empty());
        let key = wait_key(&wait().wait);
        let payload = payload_of(&state, &key).unwrap();
        let rail: Vec<&str> = super::super::share::rail(payload)
            .into_iter()
            .map(|(_, word)| word)
            .collect();
        assert_eq!(rail, ["Deny", "Later"]);
        assert!(matches!(
            press(&mut state, false).as_slice(),
            [ClientFrame::AnswerFallback {
                choice: FallbackChoice::Deny,
                ..
            }]
        ));
    }

    #[test]
    fn a_refused_answer_leaves_nothing_decided_and_offers_no_allow_again() {
        let (mut state, clock) = clocked();
        state.rooms.set_writer(true);
        raise_card(&mut state, &wait());
        exact(&mut state);
        clock.advance(INERT_AFTER_PAINT);
        assert_eq!(press(&mut state, true).len(), 1);
        on_answered(
            &mut state,
            &wait().wait,
            &FallbackAnswerOutcome::Refused {
                reason: FallbackRefusal::Stale,
            },
        );
        let key = wait_key(&wait().wait);
        let payload = payload_of(&state, &key).unwrap();
        assert!(payload.sent.is_none() && payload.decided.is_none());
        assert!(
            press(&mut state, true).is_empty(),
            "the call must be read again"
        );
        assert!(apply_frame(
            &mut state,
            &DaemonFrame::FallbackAnswered {
                room: wait().room,
                wait: wait().wait,
                outcome: FallbackAnswerOutcome::Applied {
                    outcome: FallbackOutcome::Deny
                },
            }
        ));
    }

    #[test]
    fn the_call_text_is_drawn_made_safe_and_the_card_names_the_machine() {
        let (mut state, _clock) = clocked();
        raise_card(&mut state, &wait());
        on_review(
            &mut state,
            &wait().wait,
            &FallbackReviewOutcome::Exact {
                text: PrivateText::new("Bash\n{\"cmd\":\"echo \u{1b}[2Jhi\"}"),
                decision: GuestDecisionRef {
                    request_id: String::new(),
                    offer_id: "ab12".into(),
                },
            },
        );
        let key = wait_key(&wait().wait);
        let payload = payload_of(&state, &key).unwrap();
        assert!(!payload.call.contains('\u{1b}'));
        let DecisionOrigin::RoomFallback(card) = &payload.origin else {
            panic!("a room card");
        };
        let text: String = lines(payload, card, 60)
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("test (Mina)"));
    }
}
