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
//! items, with the incarnation that ended ([`ReceiptPublisher::tell_retired`]). Receipts of
//! different senders go out at once, each sender's in order, and one that cannot be reached
//! costs a bounded wait and holds up nobody else.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use crate::adapters::conversation::receiver::{ConversationReceiver, RetiredItem};
use crate::adapters::rap::{ConversationLink, ReceiptBody, WIRE_VERSION};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, DeliveryReceipt, EventKind, GrantId, ItemKey, MessageId, PrincipalKey,
    ReadHandle, ReadScope, RefusalReason, SessionIncarnation, ThreadId, UnservedKind, WatchResult,
};

/// Longest the receipts of one sender may take; a sender that cannot be reached simply stays
/// at its last milestone.
const SEND_BOUND: Duration = Duration::from_secs(10);
/// Items whose milestones are followed at once.
const MAX_FOLLOWED: usize = 512;
/// Longest the follower waits with nothing to wake it.
const IDLE_POLL: Duration = Duration::from_secs(30);

/// What a local session is told about one of its messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::adapters::daemon) struct LocalReceipt {
    pub thread: ThreadId,
    pub message: MessageId,
    /// The receiving incarnation speaking.
    pub from_incarnation: SessionIncarnation,
    /// The sending session's incarnation, which is also its selector.
    pub to_incarnation: SessionIncarnation,
    pub receipt: DeliveryReceipt,
}

/// How a receipt reaches a local session. One attempt, no retry; `true` when it was accepted.
#[async_trait::async_trait]
pub(in crate::adapters::daemon) trait LocalReceiptSender:
    Send + Sync
{
    async fn send(&self, receipt: LocalReceipt) -> bool;
}

#[derive(Clone)]
enum Recipient {
    Paired { peer: PeerId, grant: GrantId },
    Session,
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
enum Told {
    Paired(ItemKey, PeerId, ReceiptBody),
    Local(ItemKey, LocalReceipt),
}

/// Who a receipt goes to: the unit that keeps one sender's receipts in order.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Address {
    Peer(PeerId),
    Session(SessionIncarnation),
}

impl Told {
    fn key(&self) -> &ItemKey {
        match self {
            Self::Paired(key, ..) | Self::Local(key, _) => key,
        }
    }

    fn receipt(&self) -> &DeliveryReceipt {
        match self {
            Self::Paired(_, _, body) => &body.receipt,
            Self::Local(_, local) => &local.receipt,
        }
    }

    fn address(&self) -> Address {
        match self {
            Self::Paired(_, peer, _) => Address::Peer(peer.clone()),
            Self::Local(_, local) => Address::Session(local.to_incarnation),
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
    paired: OnceLock<Weak<ConversationLink>>,
    local: OnceLock<Weak<dyn LocalReceiptSender>>,
}

impl ReceiptPublisher {
    /// Start following `receiver`'s stream.
    pub(in crate::adapters::daemon) fn spawn(receiver: &Arc<ConversationReceiver>) -> Arc<Self> {
        let publisher = Arc::new(Self {
            receiver: Arc::downgrade(receiver),
            paired: OnceLock::new(),
            local: OnceLock::new(),
        });
        tokio::spawn(follow(
            receiver.change_notifier(),
            Arc::downgrade(&publisher),
        ));
        publisher
    }

    /// Serve the paired peers through `link`: `true` once.
    pub(in crate::adapters::daemon) fn serve_paired(&self, link: &Arc<ConversationLink>) -> bool {
        self.paired.set(Arc::downgrade(link)).is_ok()
    }

    /// Serve the local sessions through `sender`: `true` once.
    #[cfg(target_os = "linux")]
    pub(in crate::adapters::daemon) fn serve_local(
        &self,
        sender: &Arc<dyn LocalReceiptSender>,
    ) -> bool {
        self.local.set(Arc::downgrade(sender)).is_ok()
    }

    /// Tell the senders of every item the replacements since the last call retired, with
    /// the incarnation that ended. Each is told once; the wait is bounded.
    pub(in crate::adapters::daemon) async fn tell_retired(&self) {
        let Some(receiver) = self.receiver.upgrade() else {
            return;
        };
        let told = receiver
            .take_retired()
            .into_iter()
            .filter(|item| worth_telling(&item.receipt))
            .filter_map(retired_told)
            .collect();
        self.deliver(told).await;
    }

    /// Send every receipt: the senders at once, each sender's in order, and the whole of one
    /// sender's within [`SEND_BOUND`].
    async fn deliver(&self, told: Vec<Told>) {
        let mut lanes: HashMap<Address, Vec<Told>> = HashMap::new();
        for entry in told {
            lanes.entry(entry.address()).or_default().push(entry);
        }
        futures::future::join_all(lanes.into_values().map(|lane| async move {
            let _ = tokio::time::timeout(SEND_BOUND, async {
                for entry in lane {
                    self.send(entry).await;
                }
            })
            .await;
        }))
        .await;
    }

    async fn send(&self, told: Told) {
        match told {
            Told::Paired(_, peer, body) => {
                if let Some(link) = self.paired.get().and_then(Weak::upgrade) {
                    link.send_receipt(&peer, body).await;
                }
            }
            Told::Local(_, receipt) => {
                if let Some(sender) = self.local.get().and_then(Weak::upgrade) {
                    sender.send(receipt).await;
                }
            }
        }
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
            let body = ReceiptBody {
                v: WIRE_VERSION,
                to: peer.as_str().to_owned(),
                thread,
                message: key.message.clone(),
                from_incarnation: destination_incarnation,
                to_incarnation: source_incarnation,
                grant: grant?,
                receipt,
            };
            Some(Told::Paired(key.clone(), peer.clone(), body))
        }
        PrincipalKey::Local(local) if local.is_session() => {
            let receipt = LocalReceipt {
                thread,
                message: key.message.clone(),
                from_incarnation: destination_incarnation,
                to_incarnation: source_incarnation,
                receipt,
            };
            Some(Told::Local(key, receipt))
        }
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
                entry.receipt(),
                DeliveryReceipt::Refused(_) | DeliveryReceipt::Admitted
            ) {
                followed.remove(entry.key());
            }
        }
        publisher.deliver(told).await;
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
    for kind in events {
        match kind {
            EventKind::Arrived(item) => {
                let held = receiver.with_mailbox(|mailbox| {
                    mailbox.receipt_of(&ItemKey {
                        principal: item.origin().principal().key(),
                        message: item.message().clone(),
                    })
                });
                if let Err(error) = remember(receiver, followed, &item, held) {
                    report_unserved(reported, &item, &error);
                }
            }
            EventKind::Item { key, receipt } => {
                let Some(entry) = followed.get_mut(&key) else {
                    continue;
                };
                if !worth_telling(&receipt) || entry.told.as_ref() == Some(&receipt) {
                    continue;
                }
                let next = match &entry.to {
                    Recipient::Paired { peer, grant } => Told::Paired(
                        key.clone(),
                        peer.clone(),
                        ReceiptBody {
                            v: WIRE_VERSION,
                            to: peer.as_str().to_owned(),
                            thread: entry.thread.clone(),
                            message: key.message.clone(),
                            from_incarnation: receiver.incarnation(),
                            to_incarnation: entry.sender_session,
                            grant: grant.clone(),
                            receipt: receipt.clone(),
                        },
                    ),
                    Recipient::Session => Told::Local(
                        key.clone(),
                        LocalReceipt {
                            thread: entry.thread.clone(),
                            message: key.message.clone(),
                            from_incarnation: receiver.incarnation(),
                            to_incarnation: entry.sender_session,
                            receipt: receipt.clone(),
                        },
                    ),
                };
                entry.told = Some(receipt);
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
            let Told::Paired(key, to, body) = &told[0] else {
                panic!("a paired milestone is told to a paired peer: {told:?}");
            };
            assert_eq!(*to, peer(1));
            assert_eq!(key.principal, PrincipalKey::Peer(peer(1)));
            assert_eq!(body.to, peer(1).as_str());
            assert_eq!(body.receipt, DeliveryReceipt::Admitted);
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
        let Told::Paired(_, to, body) = &told[0] else {
            panic!("a paired milestone is told to a paired peer: {told:?}");
        };
        assert_eq!(*to, peer(1));
        assert_eq!(body.receipt, DeliveryReceipt::Admitted);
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
        let [Told::Local(key, receipt)] = told.as_slice() else {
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
        let Some(Told::Local(_, receipt)) = retired_told(retired(session, None)) else {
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
        let Some(Told::Paired(_, to, body)) =
            retired_told(retired(paired.clone(), Some(GrantId::parse("g1").unwrap())))
        else {
            panic!("a paired peer with a grant is told");
        };
        assert_eq!(to, peer(1));
        assert_eq!(
            body.from_incarnation,
            SessionIncarnation::from_bytes([1; 16])
        );
        assert!(
            retired_told(retired(paired, None)).is_none(),
            "no grant, no receipt"
        );
        let child = PrincipalKey::parse("local:laptop-a").unwrap();
        assert!(retired_told(retired(child, None)).is_none());
    }
}
