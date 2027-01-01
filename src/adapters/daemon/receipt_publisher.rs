//! Tells a sender what became of its message after the immediate verdict (Story 26.3,
//! RR-263-19..22; Story 27.1 slice 2): held, released to the queue, admitted by the provider,
//! refused, as separate body-free receipts, to a paired peer over the signed conversation
//! wire and to a local session over the mesh.
//!
//! The receiver's own read stream is the one source: every change of an item's receipt is
//! already an event there, whichever path made it (a writer's release, the scheduler, the
//! provider hook, a drop). One publisher per session follows that stream from a cursor and
//! sends each *new* milestone once, whichever kind of principal sent the item. What it never
//! sends: `answered` (the asker concludes it from the reply its own mailbox matched),
//! `unknown` (the sender concludes it from its horizon: an ambiguous provider dispatch is
//! published as nothing, so the sender's record ends at its last confirmed milestone), and
//! anything about a revoked pairing.
//!
//! After a replacement of the session the publisher also tells the senders of the retired
//! items, with the incarnation that ended ([`ReceiptPublisher::tell_retired`]).
//!
//! Delivery never holds the follower up. Each sender address has one ordered, bounded queue
//! and one worker; the time bound is per send, so a sender that cannot be reached costs only
//! its own queue, and a slow one still gets every later receipt. At most [`Bounds::lanes`]
//! workers run, each with at most [`Bounds::queue`] receipts waiting, and local sessions
//! may hold no more than [`Bounds::local_lanes`] of them, so that a flood of them cannot
//! leave the paired peers unserved (who keep the whole bound they always had). A receipt
//! that finds its queue (or no free lane) full is dropped and logged: its sender stays at
//! its last milestone and ends the attempt by its own horizon. A worker ends when its
//! queue has been idle for [`Bounds::idle`], and all end
//! with the session; a lane whose worker is gone any other way (it panicked) is replaced by
//! the next receipt for its address.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use crate::adapters::conversation::receiver::{ConversationReceiver, RetiredItem};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, DeliveryReceipt, EventKind, GrantId, ItemKey, MessageId, PrincipalKey,
    ReadHandle, ReadScope, RefusalReason, SessionIncarnation, ThreadId, UnservedKind, WatchResult,
};

/// What bounds delivery.
#[derive(Clone, Copy, Debug)]
pub(in crate::adapters::daemon) struct Bounds {
    /// Longest one receipt may take; a sender that cannot be reached simply stays at its
    /// last milestone.
    pub send: Duration,
    /// Sender addresses served at once (one worker each).
    pub lanes: usize,
    /// Of those, the most that local sessions may take; paired peers may take them all.
    pub local_lanes: usize,
    /// Receipts waiting for one address.
    pub queue: usize,
    /// How long an idle worker stays.
    pub idle: Duration,
    /// Longest [`ReceiptPublisher::tell_retired`] waits for the retired senders to be told,
    /// before the caller withdraws the registration that signs those receipts.
    pub retired: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            send: Duration::from_secs(10),
            lanes: 64,
            local_lanes: 32,
            queue: 64,
            idle: Duration::from_secs(30),
            retired: Duration::from_secs(10),
        }
    }
}
/// Items whose milestones are followed at once.
const MAX_FOLLOWED: usize = 512;
/// Longest the follower waits with nothing to wake it.
const IDLE_POLL: Duration = Duration::from_secs(30);

/// What a sender is told about one of its messages. Body-free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::adapters::daemon) struct ReceiptNote {
    pub thread: ThreadId,
    pub message: MessageId,
    /// The receiving incarnation speaking.
    pub from_incarnation: SessionIncarnation,
    /// The sending session's incarnation (for a local session, also its selector).
    pub to_incarnation: SessionIncarnation,
    pub receipt: DeliveryReceipt,
}

/// Who a receipt goes to, as the item's own admission recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::adapters::daemon) enum Recipient {
    /// A paired peer, told with the grant the item was admitted under.
    Paired { peer: PeerId, grant: GrantId },
    /// A local session, at the selector of the incarnation the note names.
    Session,
}

/// How a receipt reaches a sender of one kind. One attempt, no retry; `true` when it was
/// accepted. A sender answers `false` for a recipient of another kind.
#[async_trait::async_trait]
pub(in crate::adapters::daemon) trait ReceiptSender:
    Send + Sync
{
    async fn send(&self, to: &Recipient, note: ReceiptNote) -> bool;
}

#[derive(Clone)]
struct Followed {
    to: Recipient,
    thread: ThreadId,
    sender_session: SessionIncarnation,
    /// The last receipt the sender was told (the verdict, or a published milestone).
    told: Option<DeliveryReceipt>,
}

/// One receipt to send, with the item it is about.
#[derive(Debug)]
struct Told {
    key: ItemKey,
    to: Recipient,
    note: ReceiptNote,
    /// Fired when this receipt has been sent, timed out or dropped.
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

/// Who a receipt goes to: the unit that keeps one sender's receipts in order.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Address {
    Peer(PeerId),
    Session(SessionIncarnation),
}

impl Address {
    fn is_paired(&self) -> bool {
        matches!(self, Self::Peer(_))
    }
}

impl Told {
    fn address(&self) -> Address {
        match &self.to {
            Recipient::Paired { peer, .. } => Address::Peer(peer.clone()),
            Recipient::Session => Address::Session(self.note.to_incarnation),
        }
    }
}

fn worth_telling(receipt: &DeliveryReceipt) -> bool {
    match receipt {
        DeliveryReceipt::Queued | DeliveryReceipt::Held(_) | DeliveryReceipt::Admitted => true,
        // A revoked pairing cannot hear it, and the sender ends it by its own horizon.
        DeliveryReceipt::Refused(reason) => *reason != RefusalReason::Revoked,
        DeliveryReceipt::Answered(_)
        | DeliveryReceipt::NotSent(_)
        | DeliveryReceipt::Unknown(_) => false,
    }
}

/// The session's one receipt publisher. It follows the receiver from the moment it exists;
/// each kind of sender is served from the moment its route is bound.
pub(in crate::adapters::daemon) struct ReceiptPublisher {
    receiver: Weak<ConversationReceiver>,
    paired: OnceLock<Weak<dyn ReceiptSender>>,
    local: OnceLock<Weak<dyn ReceiptSender>>,
    bounds: Bounds,
    me: Weak<Self>,
    /// One queue per sender address; its worker takes from the other end.
    lanes: parking_lot::Mutex<HashMap<Address, tokio::sync::mpsc::Sender<Told>>>,
}

impl ReceiptPublisher {
    /// Start following `receiver`'s stream.
    pub(in crate::adapters::daemon) fn spawn(receiver: &Arc<ConversationReceiver>) -> Arc<Self> {
        Self::spawn_with(receiver, Bounds::default())
    }

    /// [`Self::spawn`] with explicit bounds.
    pub(in crate::adapters::daemon) fn spawn_with(
        receiver: &Arc<ConversationReceiver>,
        bounds: Bounds,
    ) -> Arc<Self> {
        let publisher = Arc::new_cyclic(|me| Self {
            receiver: Arc::downgrade(receiver),
            paired: OnceLock::new(),
            local: OnceLock::new(),
            bounds,
            me: me.clone(),
            lanes: parking_lot::Mutex::new(HashMap::new()),
        });
        tokio::spawn(follow(
            receiver.change_notifier(),
            Arc::downgrade(&publisher),
        ));
        publisher
    }

    /// Serve the paired peers through `sender`: `true` once.
    #[cfg(feature = "p2p")]
    pub(in crate::adapters::daemon) fn serve_paired(
        &self,
        sender: &Arc<dyn ReceiptSender>,
    ) -> bool {
        self.paired.set(Arc::downgrade(sender)).is_ok()
    }

    /// Serve the local sessions through `sender`: `true` once.
    #[cfg(target_os = "linux")]
    pub(in crate::adapters::daemon) fn serve_local(&self, sender: &Arc<dyn ReceiptSender>) -> bool {
        self.local.set(Arc::downgrade(sender)).is_ok()
    }

    /// Tell the senders of every item the replacements since the last call retired, with
    /// the incarnation that ended, and wait (at most [`Bounds::retired`]) until each has been
    /// sent, timed out or dropped: the caller withdraws the registration that signs these
    /// receipts only afterwards. Each is told once.
    pub(in crate::adapters::daemon) async fn tell_retired(&self) {
        let Some(receiver) = self.receiver.upgrade() else {
            return;
        };
        let mut waits = Vec::new();
        let told: Vec<Told> = receiver
            .take_retired()
            .into_iter()
            .filter(|item| worth_telling(&item.receipt))
            .filter_map(retired_told)
            .map(|mut told| {
                let (done, wait) = tokio::sync::oneshot::channel();
                told.done = Some(done);
                waits.push(wait);
                told
            })
            .collect();
        drop(receiver);
        self.enqueue(told);
        // A dropped sender (a full queue, a worker that ended) is as final as a sent one.
        let _ = tokio::time::timeout(self.bounds.retired, futures::future::join_all(waits)).await;
    }

    /// Queue every receipt on its sender's lane, in order, and return at once. Returns how
    /// many were dropped because their lane's queue was full, or because every lane (of
    /// their kind) was taken. A lane whose worker is gone is replaced.
    fn enqueue(&self, told: Vec<Told>) -> usize {
        use tokio::sync::mpsc::error::TrySendError;

        let mut dropped = 0;
        let mut lanes = self.lanes.lock();
        for mut entry in told {
            let address = entry.address();
            if let Some(lane) = lanes.get(&address) {
                match lane.try_send(entry) {
                    Ok(()) => continue,
                    Err(TrySendError::Full(_)) => {
                        // Dropped, which fires its `done`.
                        dropped += 1;
                        tracing::warn!(
                            "a conversation receipt was dropped: its sender's queue is full"
                        );
                        continue;
                    }
                    // The worker is gone without having left through the idle path: this
                    // address gets a new one below, with the receipt that found it out.
                    Err(TrySendError::Closed(back)) => {
                        entry = back;
                        lanes.remove(&address);
                    }
                }
            }
            let local_lanes = lanes.keys().filter(|other| !other.is_paired()).count();
            if lanes.len() >= self.bounds.lanes
                || (!address.is_paired() && local_lanes >= self.bounds.local_lanes)
            {
                dropped += 1;
                tracing::warn!(
                    "a conversation receipt was dropped: no lane is free for its sender"
                );
                continue;
            }
            let (lane, queue) = tokio::sync::mpsc::channel(self.bounds.queue.max(1));
            tokio::spawn(work(self.me.clone(), address.clone(), queue));
            // A fresh queue has room for one.
            let _ = lane.try_send(entry);
            lanes.insert(address, lane);
        }
        dropped
    }

    /// Sender addresses with a worker now.
    #[cfg(test)]
    fn lane_count(&self) -> usize {
        self.lanes.lock().len()
    }

    /// Send one receipt on its route, within [`Bounds::send`].
    async fn send(&self, told: Told) {
        let route = match told.to {
            Recipient::Paired { .. } => &self.paired,
            Recipient::Session => &self.local,
        };
        if let Some(sender) = route.get().and_then(Weak::upgrade) {
            let _ = tokio::time::timeout(self.bounds.send, sender.send(&told.to, told.note)).await;
        }
        if let Some(done) = told.done {
            let _ = done.send(());
        }
    }
}

/// The worker of one address: takes its receipts in order, one bounded send each. Ends when
/// the publisher (the session) is gone, or when the queue has been idle.
async fn work(
    publisher: Weak<ReceiptPublisher>,
    address: Address,
    mut queue: tokio::sync::mpsc::Receiver<Told>,
) {
    loop {
        let Some(idle) = publisher.upgrade().map(|p| p.bounds.idle) else {
            return;
        };
        let next = match tokio::time::timeout(idle, queue.recv()).await {
            Ok(Some(told)) => told,
            // The publisher dropped its end: the session is over.
            Ok(None) => return,
            Err(_) => {
                let Some(owner) = publisher.upgrade() else {
                    return;
                };
                // Leave under the lock enqueueing takes, so nothing is queued to a worker
                // that is gone.
                let mut lanes = owner.lanes.lock();
                match queue.try_recv() {
                    Ok(told) => {
                        drop(lanes);
                        told
                    }
                    Err(_) => {
                        lanes.remove(&address);
                        return;
                    }
                }
            }
        };
        let Some(owner) = publisher.upgrade() else {
            return;
        };
        owner.send(next).await;
    }
}

fn told_item(
    key: ItemKey,
    to: Recipient,
    thread: ThreadId,
    from_incarnation: SessionIncarnation,
    to_incarnation: SessionIncarnation,
    receipt: DeliveryReceipt,
) -> Told {
    let message = key.message.clone();
    Told {
        key,
        to,
        done: None,
        note: ReceiptNote {
            thread,
            message,
            from_incarnation,
            to_incarnation,
            receipt,
        },
    }
}

/// The receipt that tells the sender of a retired item what became of it.
fn retired_told(item: RetiredItem) -> Option<Told> {
    let RetiredItem {
        key,
        thread,
        source_incarnation,
        destination_incarnation,
        grant,
        receipt,
    } = item;
    match &key.principal {
        PrincipalKey::Peer(peer) => {
            let to = Recipient::Paired {
                peer: peer.clone(),
                grant: grant?,
            };
            Some(told_item(
                key,
                to,
                thread,
                destination_incarnation,
                source_incarnation,
                receipt,
            ))
        }
        PrincipalKey::Local(local) if local.is_session() => Some(told_item(
            key,
            Recipient::Session,
            thread,
            destination_incarnation,
            source_incarnation,
            receipt,
        )),
        PrincipalKey::Local(_) => None,
    }
}

async fn follow(notify: Arc<tokio::sync::Notify>, publisher: Weak<ReceiptPublisher>) {
    let mut cursor = None;
    let mut followed: HashMap<ItemKey, Followed> = HashMap::new();
    let mut reported: HashSet<ItemKey> = HashSet::new();
    loop {
        let Some(publisher) = publisher.upgrade() else {
            return;
        };
        let Some(receiver) = publisher.receiver.upgrade() else {
            return;
        };
        let woken = notify.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let handle = ReadHandle::authorize(ReadScope::Session, receiver.incarnation());
        let mut kinds = Vec::new();
        match receiver.with_mailbox(|mailbox| mailbox.watch(&handle, cursor.as_ref())) {
            WatchResult::Reset { snapshot, next } => {
                followed.clear();
                for held in snapshot.items {
                    if let Err(error) =
                        remember(&receiver, &mut followed, &held.item, Some(held.receipt))
                    {
                        report_unserved(&mut reported, &held.item, &error);
                    }
                }
                cursor = Some(next);
            }
            WatchResult::Events { events, next } => {
                kinds = events.into_iter().map(|event| event.kind).collect();
                cursor = Some(next);
            }
            WatchResult::Refused(_) => cursor = None,
        }
        let told = plan(&receiver, &mut followed, &mut reported, kinds);
        for entry in &told {
            if matches!(
                entry.note.receipt,
                DeliveryReceipt::Refused(_) | DeliveryReceipt::Admitted
            ) {
                followed.remove(&entry.key);
            }
        }
        publisher.enqueue(told);
        drop((publisher, receiver));
        let _ = tokio::time::timeout(IDLE_POLL, woken).await;
    }
}

/// The receipts the events call for, in order. An event names the exact item it is about
/// (sender and message id: an id alone is unique only per sender), and a milestone is told
/// to that item's own sender, once.
///
/// An item of a principal this publisher does not serve (an owned child) is reported through
/// `reported`, and follows nothing: the other items go on. Once per item holds as long as the
/// item is in `reported`, which keeps at most `MAX_FOLLOWED` items; one that fell out of it
/// (an arbitrary one is dropped) and arrives again is reported again.
fn plan(
    receiver: &ConversationReceiver,
    followed: &mut HashMap<ItemKey, Followed>,
    reported: &mut HashSet<ItemKey>,
    events: Vec<EventKind>,
) -> Vec<Told> {
    let mut told = Vec::new();
    for (at, kind) in events.iter().enumerate() {
        match kind {
            EventKind::Arrived(item) => {
                let key = ItemKey {
                    principal: item.origin().principal().key(),
                    message: item.message().clone(),
                };
                // The sender was told the verdict of the arrival in the answer to its
                // frame, and the arrival is followed at once by an event of that verdict.
                // That is what it knows, not what the mailbox says now: when this pass
                // runs late, a drop or a release since then is a milestone still to tell,
                // and the receipt read from the mailbox would already be it.
                let verdict = events[at + 1..].iter().find_map(|later| match later {
                    EventKind::Item { key: of, receipt } if *of == key => Some(receipt.clone()),
                    _ => None,
                });
                let held =
                    verdict.or_else(|| receiver.with_mailbox(|mailbox| mailbox.receipt_of(&key)));
                if let Err(error) = remember(receiver, followed, item, held) {
                    report_unserved(reported, item, &error);
                }
            }
            EventKind::Item { key, receipt } => {
                let Some(entry) = followed.get_mut(key) else {
                    continue;
                };
                if !worth_telling(receipt) || entry.told.as_ref() == Some(receipt) {
                    continue;
                }
                let next = told_item(
                    key.clone(),
                    entry.to.clone(),
                    entry.thread.clone(),
                    receiver.incarnation(),
                    entry.sender_session,
                    receipt.clone(),
                );
                entry.told = Some(receipt.clone());
                told.push(next);
            }
            EventKind::Attempt { .. } => {}
        }
    }
    told
}

/// Say, once per item, that the publisher does not serve its principal.
fn report_unserved(
    reported: &mut HashSet<ItemKey>,
    item: &crate::domain::models::conversation_delivery::ConversationItem,
    error: &UnservedKind,
) {
    let key = ItemKey {
        principal: item.origin().principal().key(),
        message: item.message().clone(),
    };
    if reported.len() >= MAX_FOLLOWED
        && let Some(dropped) = reported.iter().next().cloned()
    {
        reported.remove(&dropped);
    }
    if reported.insert(key) {
        tracing::warn!(%error, "a conversation item is not followed by receipts");
    }
}

fn remember(
    receiver: &ConversationReceiver,
    followed: &mut HashMap<ItemKey, Followed>,
    item: &crate::domain::models::conversation_delivery::ConversationItem,
    told: Option<DeliveryReceipt>,
) -> Result<(), UnservedKind> {
    let principal = item.origin().principal().key();
    let key = ItemKey {
        principal: principal.clone(),
        message: item.message().clone(),
    };
    let to = match principal {
        PrincipalKey::Peer(peer) => {
            // A paired item is told with the grant it was admitted under.
            let Some(grant) = receiver.grant_of(&key) else {
                return Ok(());
            };
            Recipient::Paired { peer, grant }
        }
        PrincipalKey::Local(session) if session.is_session() => Recipient::Session,
        PrincipalKey::Local(_) => {
            return Err(UnservedKind::new(
                ConversationConsumer::ReceiptPublisher,
                &key.principal,
            ));
        }
    };
    if followed.len() >= MAX_FOLLOWED
        && let Some(oldest) = followed.keys().next().cloned()
    {
        followed.remove(&oldest);
    }
    followed.insert(
        key,
        Followed {
            to,
            thread: item.thread().clone(),
            sender_session: item.source_incarnation(),
            told,
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::adapters::conversation::policy::ConversationPolicy;
    use crate::adapters::conversation::receiver::{SenderConsent, VerifiedArrival, monotonic_ms};
    use crate::adapters::provider::request_evidence::Witness;
    use crate::domain::models::conversation_delivery::{
        Cursor, DeliveryIntent, DeliveryMode, LocalPrincipal, MessageId,
    };
    use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
    use crate::domain::services::conversation_mailbox::Startup;
    use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

    struct Standing;
    impl GrantAuthority for Standing {
        fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
            Some(QualifiedGrant {
                alias: "peer".into(),
                generation: 1,
                grant: GrantId::parse("g1").unwrap(),
            })
        }
    }

    struct Allow;
    #[async_trait::async_trait]
    impl crate::adapters::conversation::receiver::SenderConsent for Allow {
        async fn conversation_consent(
            &self,
            _: &PeerId,
            _: &str,
        ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
            Ok(crate::adapters::rap::VerifiedPeerConsent::Accept)
        }
    }

    fn peer(n: u8) -> PeerId {
        PeerId::from_public_key(&[n; 32]).unwrap()
    }

    async fn arrive(receiver: &ConversationReceiver, n: u8, id: &str) {
        let consent: &dyn SenderConsent = &Allow;
        receiver
            .admit(
                consent,
                VerifiedArrival {
                    peer: peer(n),
                    alias: format!("peer{n}"),
                    pair_generation: 1,
                    intent: DeliveryIntent::Text,
                    thread: ThreadId::parse("t").unwrap(),
                    message: MessageId::parse(id).unwrap(),
                    mode: DeliveryMode::Steer,
                    source_incarnation: SessionIncarnation::from_bytes([10 + n; 16]),
                    destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
                    grant: GrantId::parse("g1").unwrap(),
                    body: format!("from {n}"),
                    valid_for_ms: 600_000,
                    arrived: std::time::Instant::now(),
                },
            )
            .await;
    }

    fn events_since(receiver: &ConversationReceiver, seq: u64) -> (Vec<EventKind>, u64) {
        let handle = ReadHandle::authorize(ReadScope::Session, receiver.incarnation());
        let cursor = Cursor {
            incarnation: receiver.incarnation(),
            scope: ReadScope::Session,
            seq,
        };
        match receiver.with_mailbox(|mailbox| mailbox.watch(&handle, Some(&cursor))) {
            WatchResult::Events { events, next } => (
                events.into_iter().map(|event| event.kind).collect(),
                next.seq,
            ),
            other => panic!("events expected, got {other:?}"),
        }
    }

    /// The pass that follows an arrival may run after the item was dropped to make room for a
    /// later one: the sender was told what the arrival said (`held`), and the drop is still a
    /// milestone to tell, whatever the mailbox holds by then.
    #[test]
    fn an_item_dropped_before_its_arrival_is_followed_is_still_told_it_was_dropped() {
        use crate::adapters::conversation::test_support::inject_local;

        let receiver = ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Standing),
        );
        receiver.step_began();
        let session = format!("session-{}", "ab".repeat(16));
        for n in 0..32 {
            inject_local(
                &receiver,
                "abababab",
                &session,
                &format!("m{n}"),
                "x",
                false,
            );
        }
        let (first, seen) = events_since(&receiver, 0);
        // The 33rd arrival drops the oldest before the follower looks at the first 32.
        inject_local(&receiver, "abababab", &session, "m32", "x", false);
        let (second, _) = events_since(&receiver, seen);

        let mut followed = HashMap::new();
        let mut reported = HashSet::new();
        assert!(plan(&receiver, &mut followed, &mut reported, first).is_empty());
        let told = plan(&receiver, &mut followed, &mut reported, second);
        let dropped: Vec<_> = told
            .iter()
            .filter(|entry| entry.note.receipt == DeliveryReceipt::Refused(RefusalReason::Dropped))
            .map(|entry| entry.note.message.as_str().to_owned())
            .collect();
        assert_eq!(dropped, ["m0"], "{told:?}");
    }

    #[tokio::test]
    async fn two_peers_with_the_same_message_id_each_hear_only_their_own_milestone() {
        let policy: toml::Value = toml::from_str(&format!(
            "[conversation]\nenabled = true\n\
             [conversation.peers.{}]\naccept = \"allow\"\n\
             [conversation.peers.{}]\naccept = \"allow\"\n",
            peer(1).as_str(),
            peer(2).as_str()
        ))
        .unwrap();
        let receiver = ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::from_tools_config(Some(&policy)).unwrap(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Standing),
        );
        receiver.step_began();
        arrive(&receiver, 1, "m1").await;
        arrive(&receiver, 2, "m1").await;
        let (arrivals, seen) = events_since(&receiver, 0);
        let mut followed = HashMap::new();
        assert!(plan(&receiver, &mut followed, &mut HashSet::new(), arrivals).is_empty());
        // Only peer 1's provider call is made: its block is taken and accepted. Peer 2's
        // message, with the very same id, stays queued.
        let injection = receiver.take(true).expect("peer 1's block is served");
        receiver.witness(injection.id, Witness::Accepted);
        let (milestones, _) = events_since(&receiver, seen);
        // The follower's hash order is random; a misrouted milestone must not be a matter of luck.
        for _ in 0..32 {
            // A fresh map each time: a new random hash order.
            let mut followed: HashMap<ItemKey, Followed> = followed
                .iter()
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect();
            let told = plan(
                &receiver,
                &mut followed,
                &mut HashSet::new(),
                milestones.clone(),
            );
            assert_eq!(told.len(), 1, "one milestone, one recipient: {told:?}");
            let Recipient::Paired { peer: to, .. } = &told[0].to else {
                panic!("a paired milestone is told to a paired peer: {told:?}");
            };
            assert_eq!(*to, peer(1));
            assert_eq!(told[0].key.principal, PrincipalKey::Peer(peer(1)));
            assert_eq!(told[0].note.receipt, DeliveryReceipt::Admitted);
        }
    }

    /// A principal the publisher does not serve (an owned child) is an error that names the
    /// publisher, reported once per item, and the paired items keep flowing.
    #[tokio::test]
    async fn a_local_item_is_reported_once_and_paired_items_keep_their_receipts() {
        use crate::adapters::conversation::test_support::{inject_local, local_item};
        use crate::domain::models::conversation_delivery::ConversationConsumer;

        let policy: toml::Value = toml::from_str(&format!(
            "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"allow\"\n",
            peer(1).as_str()
        ))
        .unwrap();
        let receiver = ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::from_tools_config(Some(&policy)).unwrap(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Standing),
        );
        receiver.step_began();
        arrive(&receiver, 1, "m1").await;
        inject_local(
            &receiver,
            "laptop",
            "laptop-a",
            "l1",
            "from a local session",
            true,
        );
        let (arrivals, seen) = events_since(&receiver, 0);

        // The local item is no one this publisher tells: a typed error naming it.
        let mut followed = HashMap::new();
        let verified = local_item(&receiver, "laptop", "laptop-a", "l2", "x");
        let error = remember(&receiver, &mut followed, &verified.item, None)
            .expect_err("a local item is not followed");
        assert_eq!(error.consumer, ConversationConsumer::ReceiptPublisher);
        assert!(error.to_string().contains("receipt publisher"), "{error}");
        assert!(followed.is_empty());

        // Planned twice (a snapshot and the events can both carry it), it is reported once.
        let mut reported = HashSet::new();
        assert!(plan(&receiver, &mut followed, &mut reported, arrivals.clone()).is_empty());
        assert!(plan(&receiver, &mut followed, &mut reported, arrivals).is_empty());
        assert_eq!(reported.len(), 1, "once per item");
        assert!(
            reported
                .iter()
                .all(|key| matches!(key.principal, PrincipalKey::Local(_)))
        );

        // The paired item still gets its milestone.
        let injection = receiver.take(true).expect("the queued block is served");
        receiver.witness(injection.id, Witness::Accepted);
        let (milestones, _) = events_since(&receiver, seen);
        let told = plan(&receiver, &mut followed, &mut reported, milestones);
        assert_eq!(told.len(), 1, "{told:?}");
        let Recipient::Paired { peer: to, .. } = &told[0].to else {
            panic!("a paired milestone is told to a paired peer: {told:?}");
        };
        assert_eq!(*to, peer(1));
        assert_eq!(told[0].note.receipt, DeliveryReceipt::Admitted);
        assert_eq!(reported.len(), 1);
    }
    /// A local session's item is told its milestones at the selector of its own incarnation,
    /// with the receiving incarnation speaking; no grant is involved.
    #[tokio::test]
    async fn a_local_sessions_item_is_told_its_milestone_at_its_own_selector() {
        use crate::adapters::conversation::test_support::inject_local;

        let receiver = ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Standing),
        );
        receiver.step_began();
        let session = format!("session-{}", "ab".repeat(16));
        inject_local(
            &receiver,
            "abababab",
            &session,
            "l1",
            "from a session",
            true,
        );
        let (arrivals, seen) = events_since(&receiver, 0);
        let mut followed = HashMap::new();
        assert!(plan(&receiver, &mut followed, &mut HashSet::new(), arrivals).is_empty());
        assert_eq!(followed.len(), 1, "a session's item is followed");

        let injection = receiver.take(true).expect("the queued block is served");
        receiver.witness(injection.id, Witness::Accepted);
        let (milestones, _) = events_since(&receiver, seen);
        let told = plan(&receiver, &mut followed, &mut HashSet::new(), milestones);
        let [
            Told {
                key,
                to: Recipient::Session,
                note: receipt,
                done: _,
            },
        ] = told.as_slice()
        else {
            panic!("one local receipt expected: {told:?}");
        };
        assert_eq!(
            key.principal,
            PrincipalKey::parse(&format!("local:{session}")).unwrap()
        );
        assert_eq!(receipt.message, MessageId::parse("l1").unwrap());
        assert_eq!(receipt.receipt, DeliveryReceipt::Admitted);
        assert_eq!(
            receipt.from_incarnation,
            SessionIncarnation::from_bytes([1; 16])
        );
        assert_eq!(
            receipt.to_incarnation,
            SessionIncarnation::from_bytes([77; 16])
        );
    }

    /// What a replacement retired is told to the senders that can hear it, with the
    /// incarnation that ended: a paired peer with the grant the item was admitted under,
    /// and a local session at its own incarnation. An owned child, or a peer item with no
    /// recorded grant, is told nothing.
    #[test]
    fn retired_items_are_told_with_the_incarnation_that_ended() {
        let retired = |principal: PrincipalKey, grant: Option<GrantId>| RetiredItem {
            key: ItemKey {
                principal,
                message: MessageId::parse("m1").unwrap(),
            },
            thread: ThreadId::parse("t").unwrap(),
            source_incarnation: SessionIncarnation::from_bytes([2; 16]),
            destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
            grant,
            receipt: DeliveryReceipt::Refused(RefusalReason::StaleIncarnation),
        };
        let session = PrincipalKey::parse(&format!("local:session-{}", "cd".repeat(16))).unwrap();
        let Some(Told {
            to: Recipient::Session,
            note: receipt,
            ..
        }) = retired_told(retired(session, None))
        else {
            panic!("a session is told");
        };
        assert_eq!(
            receipt.from_incarnation,
            SessionIncarnation::from_bytes([1; 16])
        );
        assert_eq!(
            receipt.to_incarnation,
            SessionIncarnation::from_bytes([2; 16])
        );
        assert_eq!(
            receipt.receipt,
            DeliveryReceipt::Refused(RefusalReason::StaleIncarnation)
        );

        let paired = PrincipalKey::Peer(peer(1));
        let Some(Told {
            to: Recipient::Paired { peer: to, grant },
            note,
            ..
        }) = retired_told(retired(paired.clone(), Some(GrantId::parse("g1").unwrap())))
        else {
            panic!("a paired peer with a grant is told");
        };
        assert_eq!(to, peer(1));
        assert_eq!(grant, GrantId::parse("g1").unwrap());
        assert_eq!(
            note.from_incarnation,
            SessionIncarnation::from_bytes([1; 16])
        );
        assert!(
            retired_told(retired(paired, None)).is_none(),
            "no grant, no receipt"
        );
        let child = PrincipalKey::parse("local:laptop-a").unwrap();
        assert!(retired_told(retired(child, None)).is_none());
    }
    /// The delivery machinery, driven with a stand-in sender and the clock paused: receipts go
    /// to `Recipient::Session` lanes, whose address is the incarnation the note names.
    #[cfg(target_os = "linux")]
    mod lanes {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::mpsc;

        const LIVE: u8 = 1;
        const DEAD: u8 = 2;
        const SLOW_ONCE: u8 = 3;
        const PANIC_ONCE: u8 = 4;

        /// A sender that never answers for `DEAD`, never answers a first receipt for
        /// `SLOW_ONCE`, and reports every other receipt it is given.
        struct Stand {
            seen: mpsc::UnboundedSender<(u8, MessageId, SessionIncarnation)>,
            slow_first: AtomicUsize,
            panic_first: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl ReceiptSender for Stand {
            async fn send(&self, _: &Recipient, note: ReceiptNote) -> bool {
                let to = note.to_incarnation.as_bytes()[0];
                if to == PANIC_ONCE && self.panic_first.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("a sender that fails once");
                }
                if to == DEAD
                    || (to == SLOW_ONCE && self.slow_first.fetch_add(1, Ordering::SeqCst) == 0)
                {
                    std::future::pending::<()>().await;
                }
                let _ = self.seen.send((to, note.message, note.from_incarnation));
                true
            }
        }

        struct Rig {
            receiver: Arc<ConversationReceiver>,
            publisher: Arc<ReceiptPublisher>,
            seen: mpsc::UnboundedReceiver<(u8, MessageId, SessionIncarnation)>,
            _sender: Arc<dyn ReceiptSender>,
        }

        fn rig(bounds: Bounds) -> Rig {
            rig_on(bounds, monotonic_ms())
        }

        fn rig_on(bounds: Bounds, now: Arc<dyn Fn() -> u64 + Send + Sync>) -> Rig {
            let receiver = Arc::new(ConversationReceiver::new(
                LocalPrincipal::parse("hq").unwrap(),
                SessionIncarnation::from_bytes([1; 16]),
                ConversationPolicy::disabled(),
                Startup::ProvenFresh,
                now,
                Arc::new(Standing),
            ));
            let publisher = ReceiptPublisher::spawn_with(&receiver, bounds);
            let (seen_tx, seen) = mpsc::unbounded_channel();
            let sender: Arc<dyn ReceiptSender> = Arc::new(Stand {
                seen: seen_tx,
                slow_first: AtomicUsize::new(0),
                panic_first: AtomicUsize::new(0),
            });
            assert!(publisher.serve_local(&sender));
            Rig {
                receiver,
                publisher,
                seen,
                _sender: sender,
            }
        }

        fn told(to: u8, message: &str) -> Told {
            let session = format!("session-{}", "ab".repeat(16));
            told_item(
                ItemKey {
                    principal: PrincipalKey::parse(&format!("local:{session}")).unwrap(),
                    message: MessageId::parse(message).unwrap(),
                },
                Recipient::Session,
                ThreadId::parse("t").unwrap(),
                SessionIncarnation::from_bytes([1; 16]),
                SessionIncarnation::from_bytes([to; 16]),
                DeliveryReceipt::Queued,
            )
        }

        /// A sender that cannot be reached delays no other sender, however many receipts
        /// wait for it.
        #[tokio::test(start_paused = true)]
        async fn a_dead_sender_delays_nobody_else() {
            let mut rig = rig(Bounds::default());
            let start = tokio::time::Instant::now();
            let dropped =
                rig.publisher
                    .enqueue(vec![told(DEAD, "d1"), told(DEAD, "d2"), told(LIVE, "l1")]);
            assert_eq!(dropped, 0);
            let (to, message, _) = rig.seen.recv().await.expect("delivered");
            assert_eq!((to, message.as_str()), (LIVE, "l1"));
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "no one waited for the dead lane"
            );
        }

        /// The bound is per send: a receipt that times out costs its own bound and the next
        /// receipt of the same sender is still sent.
        #[tokio::test(start_paused = true)]
        async fn a_slow_send_times_out_alone_and_the_next_receipt_is_still_sent() {
            let mut rig = rig(Bounds::default());
            let start = tokio::time::Instant::now();
            rig.publisher
                .enqueue(vec![told(SLOW_ONCE, "s1"), told(SLOW_ONCE, "s2")]);
            let (_, message, _) = rig.seen.recv().await.expect("delivered");
            assert_eq!(message.as_str(), "s2", "the first was cut, the second sent");
            let waited = start.elapsed();
            assert!(waited >= Bounds::default().send, "{waited:?}");
            assert!(waited < Bounds::default().send * 2, "{waited:?}");
        }

        /// A full queue drops the newest receipt, says so, and fires its completion; a full
        /// set of lanes does the same for a new address. Nothing waits and nothing grows.
        #[tokio::test(start_paused = true)]
        async fn a_full_queue_or_no_free_lane_drops_the_receipt() {
            let rig = rig(Bounds {
                queue: 2,
                lanes: 1,
                ..Bounds::default()
            });
            // The worker has not run: two fit, three do not.
            let dropped = rig
                .publisher
                .enqueue((0..5).map(|n| told(DEAD, &format!("d{n}"))).collect());
            assert_eq!(dropped, 3);
            assert_eq!(rig.publisher.lane_count(), 1);
            // The only lane is taken: another address finds none.
            assert_eq!(rig.publisher.enqueue(vec![told(LIVE, "l1")]), 1);
            assert_eq!(rig.publisher.lane_count(), 1);
        }

        /// A session with nothing running.
        struct IdleSession;

        #[async_trait::async_trait]
        impl crate::adapters::conversation::scheduler::ConversationTurnPort for IdleSession {
            fn idle(&self) -> bool {
                true
            }
            async fn running_turn(
                &self,
            ) -> Option<crate::adapters::conversation::scheduler::RunningTurn> {
                None
            }
            async fn turn_ended(&self, _: u64) -> bool {
                true
            }
            async fn start_turn(&self) -> bool {
                false
            }
        }

        /// A held local message that nobody decides on, at a receiver that is otherwise idle,
        /// runs out: its sender is told at that deadline (and not earlier), without any other
        /// arrival, release or turn end to prompt the receiver.
        #[tokio::test(start_paused = true)]
        async fn the_sender_of_a_held_item_is_told_it_expired_by_an_idle_receiver() {
            use crate::adapters::conversation::receiver::{LocalArrival, LocalIntent};
            use crate::adapters::conversation::scheduler::ConversationScheduler;
            use std::sync::atomic::AtomicU64;

            let clock = Arc::new(AtomicU64::new(1_000));
            let ticking = Arc::clone(&clock);
            let mut rig = rig_on(
                Bounds::default(),
                Arc::new(move || ticking.load(Ordering::SeqCst)),
            );
            let scheduler = Arc::new(ConversationScheduler::new(
                Arc::clone(&rig.receiver),
                Arc::new(IdleSession),
            ));
            scheduler.watch_deadlines();
            assert!(rig.receiver.bind_session(
                LocalPrincipal::parse(format!("session-{}", "cd".repeat(16))).unwrap()
            ));
            let sender = LocalPrincipal::parse(format!("session-{}", "ab".repeat(16))).unwrap();
            let admitted = rig.receiver.admit_local(LocalArrival {
                source: sender,
                display_id: "abababab".to_owned(),
                thread: ThreadId::parse("t").unwrap(),
                message: MessageId::parse("h1").unwrap(),
                mode: DeliveryMode::Steer,
                source_incarnation: SessionIncarnation::from_bytes([77; 16]),
                destination_incarnation: rig.receiver.incarnation(),
                body: "waiting for the operator".to_owned(),
                lifetime_ms: 60_000,
                arrived: std::time::Instant::now(),
                intent: LocalIntent::Text,
            });
            assert!(matches!(
                admitted,
                crate::adapters::conversation::receiver::Admission::Decided(_)
            ));
            let deadline = rig.receiver.next_deadline_ms().expect("the item waits");
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }

            clock.store(deadline - 1, Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(deadline - 1_000 - 1)).await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            assert!(
                rig.seen.try_recv().is_err(),
                "told nothing before the deadline"
            );

            clock.store(deadline, Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(1)).await;
            // The decision fences on a blocking worker: wait for it in real time.
            let mut told = None;
            for _ in 0..5_000 {
                if let Ok(seen) = rig.seen.try_recv() {
                    told = Some(seen);
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
                tokio::task::yield_now().await;
            }
            let (to, message, from) = told.expect("the sender is told");
            assert_eq!(to, 77);
            assert_eq!(message.as_str(), "h1");
            assert_eq!(from, rig.receiver.incarnation());
            let key = ItemKey {
                principal: PrincipalKey::parse(&format!("local:session-{}", "ab".repeat(16)))
                    .unwrap(),
                message,
            };
            assert_eq!(
                rig.receiver
                    .with_mailbox(|mailbox| mailbox.receipt_of(&key)),
                Some(DeliveryReceipt::Refused(RefusalReason::Expired))
            );
        }

        /// A paired sender that records who it was asked to tell and what.
        #[cfg(feature = "p2p")]
        struct PairedStand(mpsc::UnboundedSender<(Recipient, ReceiptNote)>);

        #[cfg(feature = "p2p")]
        #[async_trait::async_trait]
        impl ReceiptSender for PairedStand {
            async fn send(&self, to: &Recipient, note: ReceiptNote) -> bool {
                let _ = self.0.send((to.clone(), note));
                true
            }
        }

        /// A waiting paired item at an otherwise idle receiver runs out: its sender is told
        /// `refused(expired)`, through the paired lane and with the grant it was admitted
        /// under, at the item's own deadline and not before (D-186: that deadline is the
        /// signed item lifetime, not the frame's validity).
        #[cfg(feature = "p2p")]
        #[tokio::test(start_paused = true)]
        async fn the_sender_of_a_waiting_paired_item_is_told_it_expired_at_its_deadline() {
            use crate::adapters::conversation::scheduler::ConversationScheduler;
            use std::sync::atomic::AtomicU64;

            let clock = Arc::new(AtomicU64::new(1_000));
            let ticking = Arc::clone(&clock);
            let table: toml::Value = toml::from_str(&format!(
                "[tools.config.conversation]\nenabled = true\n\
                 [tools.config.conversation.peers.{}]\naccept = \"allow\"\ncan_interrupt = false\n",
                peer(7).as_str()
            ))
            .unwrap();
            let policy = ConversationPolicy::from_tools_config(
                table.get("tools").and_then(|t| t.get("config")),
            )
            .expect("policy");
            let receiver = Arc::new(ConversationReceiver::new(
                LocalPrincipal::parse("hq").unwrap(),
                SessionIncarnation::from_bytes([1; 16]),
                policy,
                Startup::ProvenFresh,
                Arc::new(move || ticking.load(Ordering::SeqCst)),
                Arc::new(Standing),
            ));
            let publisher = ReceiptPublisher::spawn_with(&receiver, Bounds::default());
            let (told_tx, mut told) = mpsc::unbounded_channel();
            let sender: Arc<dyn ReceiptSender> = Arc::new(PairedStand(told_tx));
            assert!(publisher.serve_paired(&sender));
            let scheduler = Arc::new(ConversationScheduler::new(
                Arc::clone(&receiver),
                Arc::new(IdleSession),
            ));
            scheduler.watch_deadlines();
            arrive(&receiver, 7, "p1").await;
            let deadline = receiver.next_deadline_ms().expect("the item waits");
            assert!(deadline > 1_000 + 60_000, "it outlives a frame's minute");
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            // Whatever it was told on arrival, it has not been told `expired`.
            while let Ok((_, note)) = told.try_recv() {
                assert_ne!(
                    note.receipt,
                    DeliveryReceipt::Refused(RefusalReason::Expired)
                );
            }

            clock.store(deadline - 1, Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(deadline - 1_000 - 1)).await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            while let Ok((_, note)) = told.try_recv() {
                assert_ne!(
                    note.receipt,
                    DeliveryReceipt::Refused(RefusalReason::Expired)
                );
            }

            clock.store(deadline, Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(1)).await;
            // The decision fences on a blocking worker, which keeps the paused clock from
            // running ahead: await the publisher's own send instead of polling for it.
            let (to, note) = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let (to, note) = told.recv().await.expect("the publisher is alive");
                    if note.receipt == DeliveryReceipt::Refused(RefusalReason::Expired) {
                        return (to, note);
                    }
                }
            })
            .await
            .expect("the sender is told it expired");
            assert_eq!(
                to,
                Recipient::Paired {
                    peer: peer(7),
                    grant: GrantId::parse("g1").unwrap()
                }
            );
            assert_eq!(note.message.as_str(), "p1");
            assert_eq!(note.from_incarnation, receiver.incarnation());
            assert_eq!(
                note.to_incarnation,
                SessionIncarnation::from_bytes([17; 16])
            );
        }

        /// A receipt for a paired peer, which the stand-in does not serve: it only takes a lane.
        fn told_paired(peer_byte: u8, message: &str) -> Told {
            told_item(
                ItemKey {
                    principal: PrincipalKey::Peer(peer(peer_byte)),
                    message: MessageId::parse(message).unwrap(),
                },
                Recipient::Paired {
                    peer: peer(peer_byte),
                    grant: GrantId::parse("g1").unwrap(),
                },
                ThreadId::parse("t").unwrap(),
                SessionIncarnation::from_bytes([1; 16]),
                SessionIncarnation::from_bytes([peer_byte; 16]),
                DeliveryReceipt::Queued,
            )
        }

        /// A sender can have as many receipts waiting as its mailbox holds items: the 32
        /// pending of one peer plus the milestones they pass through fit, the next does not.
        #[tokio::test(start_paused = true)]
        async fn a_senders_queue_holds_sixty_four_receipts() {
            let rig = rig(Bounds::default());
            let dropped = rig
                .publisher
                .enqueue((0..64).map(|n| told(DEAD, &format!("d{n}"))).collect());
            assert_eq!(dropped, 0);
            assert_eq!(rig.publisher.enqueue(vec![told(DEAD, "d64")]), 1);
        }

        /// A flood of local sessions stops at its share of the lanes, and the paired peers
        /// keep the rest; paired peers alone may still take every lane, as they always could.
        #[tokio::test(start_paused = true)]
        async fn local_sessions_have_a_share_of_the_lanes_and_paired_peers_the_whole_bound() {
            let all_paired = rig(Bounds {
                lanes: 4,
                local_lanes: 2,
                ..Bounds::default()
            });
            let peers: Vec<Told> = (1..=5).map(|n| told_paired(n, "p")).collect();
            assert_eq!(
                all_paired.publisher.enqueue(peers),
                1,
                "four lanes, one dropped"
            );
            assert_eq!(all_paired.publisher.lane_count(), 4);

            let rig = rig(Bounds {
                lanes: 4,
                local_lanes: 2,
                ..Bounds::default()
            });
            let flood: Vec<Told> = (10..20).map(|n| told(n, "f")).collect();
            assert_eq!(
                rig.publisher.enqueue(flood),
                8,
                "two local lanes, eight dropped"
            );
            assert_eq!(rig.publisher.lane_count(), 2);
            let peers: Vec<Told> = (1..=5).map(|n| told_paired(n, "p")).collect();
            assert_eq!(
                rig.publisher.enqueue(peers),
                3,
                "the two lanes left to paired peers, three dropped"
            );
            assert_eq!(rig.publisher.lane_count(), 4);
        }

        /// A worker that died (here: its send panicked) leaves a closed lane behind. The next
        /// receipt for that address replaces it and is delivered, instead of being dropped for
        /// good with every later one.
        #[tokio::test(start_paused = true)]
        async fn a_lane_whose_worker_is_gone_is_replaced_by_the_next_receipt() {
            let mut rig = rig(Bounds::default());
            assert_eq!(rig.publisher.enqueue(vec![told(PANIC_ONCE, "p1")]), 0);
            tokio::time::timeout(Duration::from_secs(5), async {
                while !rig
                    .publisher
                    .lanes
                    .lock()
                    .values()
                    .all(|lane| lane.is_closed())
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the worker died with its send");

            assert_eq!(rig.publisher.enqueue(vec![told(PANIC_ONCE, "p2")]), 0);
            let (_, message, _) = tokio::time::timeout(Duration::from_secs(5), rig.seen.recv())
                .await
                .expect("the replacement lane delivers")
                .expect("delivered");
            assert_eq!(message.as_str(), "p2");
            assert_eq!(rig.publisher.lane_count(), 1, "replaced, not added");
        }

        /// An idle worker leaves, and its address gets a new one when it is needed again.
        #[tokio::test(start_paused = true)]
        async fn an_idle_worker_ends_and_the_address_gets_a_new_one_later() {
            let mut rig = rig(Bounds::default());
            rig.publisher.enqueue(vec![told(LIVE, "l1")]);
            assert_eq!(rig.seen.recv().await.expect("delivered").1.as_str(), "l1");
            assert_eq!(rig.publisher.lane_count(), 1);
            tokio::time::advance(Bounds::default().idle + Duration::from_secs(1)).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while rig.publisher.lane_count() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the idle worker left");
            rig.publisher.enqueue(vec![told(LIVE, "l2")]);
            assert_eq!(rig.seen.recv().await.expect("delivered").1.as_str(), "l2");
        }

        /// The retired senders are told with the incarnation that ended, and the caller
        /// waits for that, but never longer than the bound when a sender cannot be reached.
        #[tokio::test(start_paused = true)]
        async fn the_retired_are_told_with_the_old_incarnation_and_the_wait_is_bounded() {
            use crate::adapters::conversation::test_support::inject_local;

            let mut rig = rig(Bounds::default());
            // `inject_local` items carry the sender incarnation `77` and a local principal.
            let session = format!("session-{}", "ab".repeat(16));
            inject_local(&rig.receiver, "abababab", &session, "r1", "text", true);
            let old = rig.receiver.incarnation();
            rig.receiver.close_session();
            let start = tokio::time::Instant::now();
            // The stand-in answers for the incarnation byte of the sender: 77 is neither
            // dead nor slow, so it hears at once, from the incarnation that ended.
            rig.publisher.tell_retired().await;
            let (_, message, from) = rig.seen.recv().await.expect("told");
            assert_eq!(message.as_str(), "r1");
            assert_eq!(from, old);
            assert!(start.elapsed() < Duration::from_secs(1));
            assert!(rig.receiver.take_retired().is_empty(), "each is told once");

            // A receipt whose sender never answers completes at the per-send bound, which is
            // what `tell_retired` waits for.
            let start = tokio::time::Instant::now();
            let (done, wait) = tokio::sync::oneshot::channel::<()>();
            let mut dead = told(DEAD, "r2");
            dead.done = Some(done);
            rig.publisher.enqueue(vec![dead]);
            wait.await.expect("completed at the bound");
            assert!(start.elapsed() >= Bounds::default().send);
        }
    }
}
