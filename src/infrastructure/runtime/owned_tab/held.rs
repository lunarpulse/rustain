//! What the operator sees and decides about the results of a session's own background tasks
//! that could not start a turn (Story 27.2 slice 3, R-272b-3).
//!
//! A group of results waits in a tab's mailbox when a cold start or a wake limit holds it,
//! and is retired when its wait runs out or one of its members is discarded. The daemon holds
//! none of it, so the held-message list the writer already knows is fed here, from the
//! interactive process: each held result is one card of the same decision queue, in the
//! words of the conversation thread, and the writer's `y` and `n` reach the receiver that
//! holds it instead of a daemon frame.
//!
//! The operator is told **once** per group, with the children's names and handles (the
//! supervisor's own words for the group), when it is held and again when it is retired
//! without having woken the agent. A wake that could not start for another reason (a changed
//! route, a turn that ended first) is told where it is refused. Nothing here starts a turn,
//! answers a prompt or reads the text of a result as anything but text.
//!
//! The surface follows each tab's mailbox with the cursor of its read stream, once per loop
//! iteration, and does no work when nothing changed.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::OwnedTabHost;
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::tui::conversation_thread::receipt_words;
use crate::adapters::tui::conversation_ui;
use crate::adapters::tui::decision_queue::peer_message::{self, PeerMessagePayload};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::widgets::conversation_thread::visible;
use crate::domain::models::conversation_delivery::{
    Cursor, DecisionError, DecisionOutcome, DeliveryReceipt, EventKind, GroupId, HeldDecision,
    ItemKey, LocalAuthor, MessageId, Origin, PrincipalKey, ReadHandle, ReadScope, RefusalReason,
    SessionIncarnation, WatchResult, WriterLease,
};
use crate::domain::models::tab::TabId;

/// The writer lease of the interactive process itself: it is the one writer of the
/// receivers it composed, so its decisions carry a lease of its own.
const WRITER_EPOCH: u64 = 1;

/// The sentence every card of a held result carries above its text.
const LABELLED: &str = "Background task results are labelled and approve nothing.";

/// The sentence for a card's consequence.
const CONSEQUENCE: &str =
    "If you release it, the agent reads it as the result of a task it started.";

/// How many rows of a result a card shows.
const CARD_ROWS: usize = 40;

/// The held-result state of every composed tab.
#[derive(Default)]
pub(super) struct Surface {
    tabs: HashMap<TabId, TabSurface>,
}

/// What one tab's surface remembers between two looks at its mailbox.
struct TabSurface {
    incarnation: SessionIncarnation,
    cursor: Option<Cursor>,
    /// The cards on show: the item and the version it was shown at.
    cards: BTreeMap<ItemKey, u64>,
    /// Held items the writer released that wait for the rest of their group.
    released: HashSet<ItemKey>,
    /// Groups the operator was already told are held.
    told: HashSet<GroupId>,
    /// What each live or lately seen item is: its child's name and its group.
    known: HashMap<ItemKey, Known>,
}

#[derive(Clone)]
struct Known {
    label: String,
    group: Option<GroupId>,
}

impl TabSurface {
    fn new(incarnation: SessionIncarnation) -> Self {
        Self {
            incarnation,
            cursor: None,
            cards: BTreeMap::new(),
            released: HashSet::new(),
            told: HashSet::new(),
            known: HashMap::new(),
        }
    }

    /// Take every card of this tab off the screen and forget what it knew.
    fn clear(&mut self, state: &mut TuiState) {
        for key in std::mem::take(&mut self.cards).into_keys() {
            remove_card(state, &key);
        }
        self.released.clear();
        self.told.clear();
        self.known.clear();
        self.cursor = None;
    }

    /// Follow the mailbox: show the cards that are held now, take down the ones that are
    /// not, and say once what the operator is owed.
    fn pump(
        &mut self,
        receiver: &ConversationReceiver,
        words: &dyn Fn(&GroupId) -> Option<String>,
        state: &mut TuiState,
    ) {
        let incarnation = receiver.incarnation();
        if self.incarnation != incarnation {
            self.clear(state);
            self.incarnation = incarnation;
        }
        let handle = ReadHandle::authorize(ReadScope::Session, incarnation);
        let cursor = self.cursor.take();
        let followed = receiver.with_mailbox(|mailbox| mailbox.watch(&handle, cursor.as_ref()));
        let (events, snapshot) = match followed {
            WatchResult::Refused(_) => {
                self.clear(state);
                return;
            }
            WatchResult::Reset { snapshot, next } => {
                self.cursor = Some(next);
                (Vec::new(), snapshot)
            }
            WatchResult::Events { events, next } => {
                self.cursor = Some(next);
                if events.is_empty() {
                    return;
                }
                match receiver.with_mailbox(|mailbox| mailbox.watch(&handle, None)) {
                    WatchResult::Reset { snapshot, .. } => (events, snapshot),
                    _ => return,
                }
            }
        };

        // Results that were retired without waking the agent, by group (its first reason).
        let mut retired: Vec<(Option<GroupId>, RefusalReason, Vec<ItemKey>)> = Vec::new();
        for event in &events {
            match &event.kind {
                EventKind::Arrived(item) => {
                    if let Some(label) = owned_label(item.origin()) {
                        let key = key_of(item);
                        let group = receiver.with_mailbox(|mailbox| mailbox.group_of(&key));
                        self.known.insert(key, Known { label, group });
                    }
                }
                EventKind::Item {
                    key,
                    receipt: DeliveryReceipt::Refused(reason),
                } if key.principal.is_owned() && operator_is_owed(*reason) => {
                    let group = self.known.get(key).and_then(|known| known.group.clone());
                    // One notice per group, in the words of the first member retired.
                    match retired
                        .iter_mut()
                        .find(|(g, _, _)| group.is_some() && *g == group)
                    {
                        Some((_, _, keys)) => keys.push(key.clone()),
                        None => retired.push((group, *reason, vec![key.clone()])),
                    }
                }
                _ => {}
            }
        }

        // What is held now.
        let mut held: BTreeMap<ItemKey, (u64, DeliveryReceipt)> = BTreeMap::new();
        for entry in &snapshot.items {
            let Some(label) = owned_label(entry.item.origin()) else {
                continue;
            };
            let key = key_of(&entry.item);
            let group = receiver.with_mailbox(|mailbox| mailbox.group_of(&key));
            self.known.insert(key.clone(), Known { label, group });
            if matches!(entry.receipt, DeliveryReceipt::Held(_)) {
                held.insert(key, (entry.generation, entry.receipt.clone()));
            }
        }
        self.released.retain(|key| held.contains_key(key));
        for (key, shown) in std::mem::take(&mut self.cards) {
            if held.contains_key(&key) && !self.released.contains(&key) {
                self.cards.insert(key, shown);
            } else {
                remove_card(state, &key);
            }
        }

        // Show a card for every held result that has none at its current version, and tell
        // the operator once about each group that became held.
        let mut news: Vec<(Option<GroupId>, ItemKey, DeliveryReceipt)> = Vec::new();
        for (key, (generation, receipt)) in &held {
            if self.released.contains(key) {
                continue;
            }
            let shown = self.cards.get(key).copied();
            if shown != Some(*generation) {
                if let Some(entry) = snapshot
                    .items
                    .iter()
                    .find(|entry| key_of(&entry.item) == *key)
                {
                    let label = self
                        .known
                        .get(key)
                        .map_or("a background task", |known| known.label.as_str());
                    show_card(
                        state,
                        &CardText {
                            key,
                            generation: *generation,
                            receipt,
                            label,
                            siblings: self.siblings(key),
                            body: entry.item.body(),
                            incarnation,
                        },
                    );
                }
                self.cards.insert(key.clone(), *generation);
            }
            let group = self.known.get(key).and_then(|known| known.group.clone());
            let fresh = match &group {
                Some(group) => self.told.insert(group.clone()),
                None => shown.is_none(),
            };
            if fresh {
                news.push((group, key.clone(), receipt.clone()));
            }
        }
        for (group, key, receipt) in news {
            let many = group.as_ref().map_or(1, |group| self.members(group)) > 1;
            let who = self.who(&key, group.as_ref(), words);
            let (them, verb, they) = if many {
                ("their results", "are held:", "them")
            } else {
                ("its result", "is held:", "it")
            };
            notifications::warning(
                state,
                NoticeSource::Task,
                format!(
                    "{who} {them} {verb} {}. It is in your held messages: release {they} for the agent to read in its next turn, or discard {they}.",
                    receipt_words(&receipt).trim_start_matches("held: ")
                ),
            );
        }
        for (group, reason, keys) in retired {
            let Some(first) = keys.first() else {
                continue;
            };
            let who = self.who(first, group.as_ref(), words);
            let them = if keys.len() > 1 {
                "their results"
            } else {
                "its result"
            };
            notifications::warning(
                state,
                NoticeSource::Task,
                format!(
                    "{who} {them} did not wake the agent ({}). The output stays readable with read_task_output on its handle.",
                    receipt_words(&DeliveryReceipt::Refused(reason))
                        .trim_start_matches("refused: ")
                ),
            );
        }
        self.known.retain(|key, _| {
            snapshot
                .items
                .iter()
                .any(|entry| key_of(&entry.item) == *key)
        });
    }

    /// How many items of `group` the mailbox held at the last look.
    fn members(&self, group: &GroupId) -> usize {
        self.known
            .values()
            .filter(|known| known.group.as_ref() == Some(group))
            .count()
    }

    /// How many results share this item's group (itself included).
    fn siblings(&self, key: &ItemKey) -> usize {
        self.known
            .get(key)
            .and_then(|known| known.group.as_ref())
            .map_or(1, |group| self.members(group))
    }

    /// The supervisor's words for the group, or the child's own label when it has none.
    fn who(
        &self,
        key: &ItemKey,
        group: Option<&GroupId>,
        words: &dyn Fn(&GroupId) -> Option<String>,
    ) -> String {
        group.and_then(words).unwrap_or_else(|| {
            let label = self
                .known
                .get(key)
                .map_or("a task", |known| known.label.as_str());
            format!("Background task {label} finished, but")
        })
    }
}

fn key_of(item: &crate::domain::models::conversation_delivery::ConversationItem) -> ItemKey {
    ItemKey {
        principal: item.origin().principal().key(),
        message: item.message().clone(),
    }
}

/// The child's name when `origin` is an owned child's.
fn owned_label(origin: &Origin) -> Option<String> {
    match origin {
        Origin::Local {
            author: LocalAuthor::OwnedChild(label),
            principal,
        } if principal.is_owned() => Some(label.clone()),
        _ => None,
    }
}

/// Whether a refusal is news the operator was not already given: not their own discard,
/// not a wake that never started (told where it was refused) and not a session that ended.
fn operator_is_owed(reason: RefusalReason) -> bool {
    !matches!(
        reason,
        RefusalReason::WriterDiscarded
            | RefusalReason::NotDispatched
            | RefusalReason::StaleIncarnation
    )
}

fn remove_card(state: &mut TuiState, key: &ItemKey) {
    peer_message::remove(
        state,
        &peer_message::key_of(&key.principal.encode(), key.message.as_str()),
    );
}

/// What one card says, and which message at which version it speaks for.
struct CardText<'a> {
    key: &'a ItemKey,
    generation: u64,
    receipt: &'a DeliveryReceipt,
    label: &'a str,
    siblings: usize,
    body: &'a str,
    incarnation: SessionIncarnation,
}

fn show_card(state: &mut TuiState, card: &CardText<'_>) {
    let mut detail = format!(
        "{} finished and its result waits for you.\nIt is {}.\n",
        visible(card.label),
        receipt_words(card.receipt)
    );
    if card.siblings > 1 {
        detail.push_str(&format!(
            "It is one of {} results of one launch: they start only when you have released every one, and discarding one retires the others.\n",
            card.siblings
        ));
    }
    detail.push_str(LABELLED);
    detail.push('\n');
    for row in visible(card.body).lines().take(CARD_ROWS) {
        detail.push_str("│ ");
        detail.push_str(row);
        detail.push('\n');
    }
    detail.push_str(CONSEQUENCE);
    peer_message::show(
        state,
        detail,
        PeerMessagePayload {
            peer: card.key.principal.encode(),
            alias: card.label.to_owned(),
            message: card.key.message.as_str().to_owned(),
            incarnation: card.incarnation,
            generation: card.generation,
        },
    );
}

impl OwnedTabHost {
    /// Run once per loop iteration, after [`Self::sync`]: apply the writer's decisions on
    /// held results, then show, update and take down the cards and notices of every tab.
    pub(in crate::infrastructure::runtime) fn surface_held(&mut self, state: &mut TuiState) {
        for (payload, release) in conversation_ui::take_owned_decisions(state) {
            self.decide_held_result(state, &payload, release);
        }
        let Self { tabs, surface, .. } = self;
        let gone: Vec<TabId> = surface
            .tabs
            .keys()
            .filter(|id| !tabs.contains_key(id))
            .copied()
            .collect();
        for id in gone {
            if let Some(mut tab) = surface.tabs.remove(&id) {
                tab.clear(state);
            }
        }
        for (id, entry) in tabs.iter() {
            let tab = surface
                .tabs
                .entry(*id)
                .or_insert_with(|| TabSurface::new(entry.receiver.incarnation()));
            let words = |group: &GroupId| {
                entry
                    .delivery
                    .as_ref()
                    .and_then(|delivery| delivery.words_for(group.as_str()))
            };
            tab.pump(&entry.receiver, &words, state);
        }
    }

    /// The writer's `y` or `n` on a card: release or discard exactly that result at the
    /// version the card was prepared against, on the receiver that holds it.
    fn decide_held_result(
        &mut self,
        state: &mut TuiState,
        payload: &PeerMessagePayload,
        release: bool,
    ) {
        let holder = self
            .tabs
            .iter()
            .find(|(_, entry)| entry.receiver.incarnation() == payload.incarnation);
        let Some((tab, entry)) = holder else {
            peer_message::remove(
                state,
                &peer_message::key_of(&payload.peer, &payload.message),
            );
            notifications::warning(
                state,
                NoticeSource::Task,
                format!(
                    "The result of {} is not held any more: its session ended. Nothing was changed.",
                    visible(&payload.alias)
                ),
            );
            return;
        };
        let surface = self.surface.tabs.get_mut(tab);
        if decide_on(&entry.receiver, surface, state, payload, release) {
            // Every result of its group is released: the group goes to the agent.
            let scheduler = std::sync::Arc::clone(&entry.scheduler);
            tokio::spawn(async move {
                scheduler
                    .run(crate::domain::services::conversation_mailbox::Boundary::Idle)
                    .await;
            });
        }
    }
}

/// Apply the writer's decision on `receiver` and say what it did. `true` when the decision
/// released the last held result of a group, which is then ready to start.
fn decide_on(
    receiver: &ConversationReceiver,
    surface: Option<&mut TabSurface>,
    state: &mut TuiState,
    payload: &PeerMessagePayload,
    release: bool,
) -> bool {
    let card = peer_message::key_of(&payload.peer, &payload.message);
    let name = visible(&payload.alias);
    let parsed = PrincipalKey::parse(&payload.peer)
        .ok()
        .zip(MessageId::parse(payload.message.as_str()).ok());
    let Some((principal, message)) = parsed else {
        peer_message::remove(state, &card);
        return false;
    };
    let key = ItemKey { principal, message };
    let decision = if release {
        HeldDecision::Release
    } else {
        HeldDecision::Discard
    };
    let lease = WriterLease::authenticated(WRITER_EPOCH);
    match receiver.decide_held_live(&key, payload.generation, decision, &lease, &|| true) {
        Ok(DecisionOutcome::Released { .. }) => {
            peer_message::remove(state, &card);
            let started = matches!(
                receiver.with_mailbox(|mailbox| mailbox.receipt_of(&key)),
                Some(DeliveryReceipt::Queued)
            );
            if started {
                notifications::info(
                    state,
                    NoticeSource::Task,
                    format!("Released the result of {name}: the agent reads it in its next turn."),
                );
            } else {
                if let Some(surface) = surface {
                    surface.released.insert(key);
                }
                notifications::info(
                    state,
                    NoticeSource::Task,
                    format!(
                        "Released the result of {name}. It starts when you have released every result of its group."
                    ),
                );
            }
            started
        }
        Ok(DecisionOutcome::Discarded) => {
            peer_message::remove(state, &card);
            notifications::info(
                state,
                NoticeSource::Task,
                format!(
                    "Discarded the result of {name}. The rest of its group was retired with it; the output stays readable with read_task_output."
                ),
            );
            false
        }
        Ok(DecisionOutcome::RefusedOnRelease(reason)) => {
            peer_message::remove(state, &card);
            notifications::warning(
                state,
                NoticeSource::Task,
                format!(
                    "The result of {name} could not be released: {}.",
                    receipt_words(&DeliveryReceipt::Refused(reason))
                        .trim_start_matches("refused: ")
                ),
            );
            false
        }
        Err(error) => {
            if matches!(error, DecisionError::NoSuchItem | DecisionError::NotHeld) {
                peer_message::remove(state, &card);
            } else if let Some(surface) = surface {
                // The card was taken down when the key was pressed; the result is still
                // held, so it is shown again at its current version on the next look.
                surface.cards.remove(&key);
                surface.cursor = None;
            }
            notifications::warning(
                state,
                NoticeSource::Task,
                format!("The result of {name} was not changed: {error}."),
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::adapters::conversation::policy::ConversationPolicy;
    use crate::adapters::conversation::test_support::{
        owned_destination, owned_group, owned_member,
    };
    use crate::adapters::tui::decision_queue::DecisionKind;
    use crate::domain::models::conversation_delivery::{LocalPrincipal, SendHandle};
    use crate::domain::services::conversation_mailbox::{Boundary, Startup};

    const HOST: &str = "host";

    /// A receiver whose clock stands still. `Continuation` holds every automatic wake for a
    /// full window (a cold start), so a submitted group is held.
    fn receiver(startup: Startup) -> Arc<ConversationReceiver> {
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse(HOST).unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            startup,
            Arc::new(|| 1_000),
            Arc::new(super::super::NoPairing),
        ));
        assert!(receiver.bind_session(LocalPrincipal::parse(HOST).unwrap()));
        receiver
    }

    fn submit(receiver: &ConversationReceiver, group: &str, messages: &[&str]) {
        let handle = SendHandle::authorize(owned_destination(receiver, HOST));
        let members = messages
            .iter()
            .map(|message| owned_member(receiver, HOST, message, 600_000))
            .collect();
        receiver
            .submit_owned(&handle, owned_group(receiver, HOST, group, members))
            .unwrap();
    }

    fn key(message: &str) -> ItemKey {
        ItemKey {
            principal: PrincipalKey::Local(LocalPrincipal::parse("owned-tab1").unwrap()),
            message: MessageId::parse(message).unwrap(),
        }
    }

    fn words(group: &GroupId) -> Option<String> {
        Some(format!(
            "Background task job-{} (owned-h-{}) finished, but",
            group.as_str(),
            group.as_str()
        ))
    }

    fn notices(state: &TuiState) -> Vec<String> {
        state
            .notifications
            .records()
            .map(|record| record.message.clone())
            .collect()
    }

    fn cards(state: &TuiState) -> usize {
        state.decisions.count(DecisionKind::PeerMessage)
    }

    fn payload_of(state: &TuiState, message: &str) -> PeerMessagePayload {
        state
            .decisions
            .items()
            .find_map(|item| match &item.subject {
                crate::adapters::tui::decision_queue::DecisionSubject::PeerMessage(payload)
                    if payload.message == message =>
                {
                    Some((**payload).clone())
                }
                _ => None,
            })
            .expect("a card for that result")
    }

    /// A tab whose first group of two results is held by a cold start, and its surface.
    fn held_pair() -> (Arc<ConversationReceiver>, TabSurface, TuiState) {
        let receiver = receiver(Startup::Continuation);
        submit(&receiver, "g1", &["a", "b"]);
        let scheduled = receiver.schedule(Boundary::Idle, None);
        assert_eq!(scheduled.held.len(), 2, "the cold start holds the group");
        let surface = TabSurface::new(receiver.incarnation());
        (receiver, surface, TuiState::new(80, 24))
    }

    #[test]
    fn a_held_group_is_told_once_with_the_names_and_listed_as_one_card_each() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 2, "one card for each held result");
        let told = notices(&state);
        assert_eq!(told.len(), 1, "one notice for the group: {told:?}");
        assert!(told[0].contains("job-g1 (owned-h-g1) finished, but their results are held"));
        assert!(told[0].contains("starting up"), "the reason: {}", told[0]);

        // Looking again, with nothing changed or with unrelated changes, says nothing more.
        surface.pump(&receiver, &words, &mut state);
        receiver.schedule(Boundary::Idle, None);
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(notices(&state).len(), 1);
        assert_eq!(cards(&state), 2);
    }

    #[test]
    fn a_card_reads_as_text_the_child_wrote_and_names_what_releasing_does() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);
        let detail = state
            .decisions
            .items()
            .map(|item| item.detail.clone())
            .next()
            .expect("a card");
        assert!(detail.contains("one of 2 results of one launch"));
        assert!(detail.contains(LABELLED));
        assert!(
            detail.contains("│ result of"),
            "the body sits in quoted rows"
        );
        assert!(detail.ends_with(CONSEQUENCE));
    }

    #[test]
    fn releasing_every_result_starts_the_group_and_one_alone_does_not() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);

        let first = payload_of(&state, "a");
        assert!(!decide_on(
            &receiver,
            Some(&mut surface),
            &mut state,
            &first,
            true
        ));
        assert!(
            matches!(
                receiver.with_mailbox(|m| m.receipt_of(&key("a"))),
                Some(DeliveryReceipt::Held(_))
            ),
            "one release does not start the group"
        );
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(
            cards(&state),
            1,
            "the released result's card is gone, not shown again"
        );

        let second = payload_of(&state, "b");
        assert!(decide_on(
            &receiver,
            Some(&mut surface),
            &mut state,
            &second,
            true
        ));
        for message in ["a", "b"] {
            assert_eq!(
                receiver.with_mailbox(|m| m.receipt_of(&key(message))),
                Some(DeliveryReceipt::Queued)
            );
        }
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 0);
        assert_eq!(
            notices(&state).len(),
            3,
            "held, then each decision said once"
        );
    }

    #[test]
    fn discarding_one_retires_the_group_takes_down_every_card_and_says_so_once() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);
        let first = payload_of(&state, "a");
        assert!(!decide_on(
            &receiver,
            Some(&mut surface),
            &mut state,
            &first,
            false
        ));
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 0, "the sibling's card went with its group");
        assert_eq!(
            receiver.with_mailbox(|m| m.receipt_of(&key("b"))),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired))
        );
        let told = notices(&state);
        assert!(
            told.iter()
                .any(|text| text.contains("its result did not wake the agent")
                    || text.contains("their results did not wake the agent")),
            "the retired sibling is told: {told:?}"
        );
        assert!(
            told.iter().all(|text| !text.contains("(discarded by")),
            "the operator's own discard is not reported back as news"
        );
    }

    fn frame_open(state: &TuiState) -> bool {
        state.modal_stack.top().is_some_and(|frame| {
            frame.surface == crate::adapters::tui::presentation::Surface::Decision
        })
    }

    #[test]
    fn a_decision_takes_the_open_card_down_in_the_same_redraw_as_its_key() {
        for release in [false, true] {
            let (receiver, mut surface, mut state) = held_pair();
            surface.pump(&receiver, &words, &mut state);
            let payload = payload_of(&state, "a");
            let card = peer_message::key_of(&payload.peer, &payload.message);
            assert!(crate::adapters::tui::decision_queue::open(
                &mut state, &card
            ));
            assert!(frame_open(&state));
            state.needs_redraw = false;

            // The key press, and nothing of the host's pass yet.
            conversation_ui::decide(&mut state, &payload, release);
            assert!(
                !frame_open(&state),
                "the frame closes with the key, not with the next input (release: {release})"
            );
            assert!(state.needs_redraw, "and the key's own redraw shows it");
            assert_eq!(cards(&state), 1, "only the other result's card remains");

            // The host's pass then applies exactly the decision that was made.
            let decided = conversation_ui::take_owned_decisions(&mut state);
            assert_eq!(decided.len(), 1);
            assert_eq!(decided[0].1, release);
        }
    }

    #[test]
    fn a_decision_refused_as_stale_brings_its_card_back() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);
        let mut stale = payload_of(&state, "a");
        stale.generation += 1_000;
        conversation_ui::decide(&mut state, &stale, true);
        assert_eq!(cards(&state), 1, "taken down with the key");
        for (payload, release) in conversation_ui::take_owned_decisions(&mut state) {
            assert!(!decide_on(
                &receiver,
                Some(&mut surface),
                &mut state,
                &payload,
                release
            ));
        }
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(
            cards(&state),
            2,
            "the result is still held, so its card is back"
        );
        assert_eq!(
            payload_of(&state, "a").generation,
            payload_of(&state, "b").generation - 1,
            "at the version the mailbox holds now"
        );
    }

    #[test]
    fn a_stale_card_changes_nothing_and_says_so() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);
        let mut stale = payload_of(&state, "a");
        stale.generation += 1_000;
        assert!(!decide_on(
            &receiver,
            Some(&mut surface),
            &mut state,
            &stale,
            true
        ));
        assert!(matches!(
            receiver.with_mailbox(|m| m.receipt_of(&key("a"))),
            Some(DeliveryReceipt::Held(_))
        ));
        assert!(
            notices(&state)
                .iter()
                .any(|text| text.contains("was not changed")),
            "{:?}",
            notices(&state)
        );
    }

    #[test]
    fn an_expired_group_is_told_once_and_its_cards_go() {
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
        let ticking = Arc::clone(&clock);
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse(HOST).unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::Continuation,
            Arc::new(move || ticking.load(std::sync::atomic::Ordering::SeqCst)),
            Arc::new(super::super::NoPairing),
        ));
        assert!(receiver.bind_session(LocalPrincipal::parse(HOST).unwrap()));
        let handle = SendHandle::authorize(owned_destination(&receiver, HOST));
        let members = vec![
            owned_member(&receiver, HOST, "a", 5_000),
            owned_member(&receiver, HOST, "b", 600_000),
        ];
        receiver
            .submit_owned(&handle, owned_group(&receiver, HOST, "g1", members))
            .unwrap();
        receiver.schedule(Boundary::Idle, None);
        let mut surface = TabSurface::new(receiver.incarnation());
        let mut state = TuiState::new(80, 24);
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 2);

        clock.store(6_100, std::sync::atomic::Ordering::SeqCst);
        receiver.schedule(Boundary::Idle, None);
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 0);
        let told = notices(&state);
        assert_eq!(told.len(), 2, "held, then expired: {told:?}");
        assert!(told[1].contains("did not wake the agent"));
        assert!(told[1].contains("expired"), "{}", told[1]);
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(notices(&state).len(), 2, "never twice");
    }

    #[test]
    fn a_group_that_is_not_held_makes_no_card_and_no_notice() {
        let receiver = receiver(Startup::ProvenFresh);
        submit(&receiver, "g1", &["a"]);
        assert!(receiver.schedule(Boundary::Idle, None).staged);
        let mut surface = TabSurface::new(receiver.incarnation());
        let mut state = TuiState::new(80, 24);
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 0);
        assert!(notices(&state).is_empty());
    }

    #[test]
    fn a_closed_session_takes_its_cards_down() {
        let (receiver, mut surface, mut state) = held_pair();
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 2);
        receiver.close_session();
        surface.pump(&receiver, &words, &mut state);
        assert_eq!(cards(&state), 0);
    }
}
