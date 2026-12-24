//! Tells a sender what became of its message after the immediate verdict (Story 26.3,
//! RR-263-19..22): held, released to the queue, admitted by the provider, refused, as
//! separate body-free receipt frames over the same signed conversation wire.
//!
//! The receiver's own read stream is the one source: every change of an item's receipt is
//! already an event there, whichever path made it (a writer's release, the scheduler, the
//! provider hook, a drop). This task follows that stream from a cursor and sends each
//! *new* milestone once. What it never sends: `answered` (the asker concludes it from the
//! reply its own mailbox matched), `unknown` (the sender concludes it from its horizon: an
//! ambiguous provider dispatch is published as nothing, so the sender's record ends at its
//! last confirmed milestone), and anything about a revoked pairing.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use super::super::server::DaemonConversationHost;
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::rap::{ConversationHost, ConversationLink, ReceiptBody, WIRE_VERSION};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, DeliveryReceipt, EventKind, GrantId, ItemKey, PrincipalKey, ReadHandle,
    ReadScope, RefusalReason, SessionIncarnation, ThreadId, UnservedKind, WatchResult,
};

/// Longest one receipt frame may take; a sender that cannot be reached simply stays at
/// its last milestone.
const SEND_BOUND: Duration = Duration::from_secs(10);
/// Items whose milestones are followed at once.
const MAX_FOLLOWED: usize = 512;
/// Longest the follower waits with nothing to wake it.
const IDLE_POLL: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Followed {
    peer: PeerId,
    thread: ThreadId,
    sender_session: SessionIncarnation,
    grant: GrantId,
    /// The last receipt the sender was told (the verdict, or a published milestone).
    told: Option<DeliveryReceipt>,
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

pub(super) fn spawn(
    receiver: &Arc<ConversationReceiver>,
    host: &Arc<DaemonConversationHost>,
    link: &Arc<ConversationLink>,
) {
    let notify = receiver.change_notifier();
    let receiver = Arc::downgrade(receiver);
    let host = Arc::downgrade(host);
    let link = Arc::downgrade(link);
    tokio::spawn(async move {
        let mut cursor = None;
        let mut followed: HashMap<ItemKey, Followed> = HashMap::new();
        let mut reported: HashSet<ItemKey> = HashSet::new();
        loop {
            let (Some(receiver), Some(host), Some(link)) =
                (receiver.upgrade(), host.upgrade(), link.upgrade())
            else {
                return;
            };
            let woken = notify.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let handle = ReadHandle::authorize(ReadScope::Session, receiver.incarnation());
            let mut kinds = Vec::new();
            match host.watch(&handle, cursor.as_ref()) {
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
            for (key, peer, body) in plan(&receiver, &mut followed, &mut reported, kinds) {
                let receipt = body.receipt.clone();
                let _ = tokio::time::timeout(SEND_BOUND, link.send_receipt(&peer, body)).await;
                if matches!(
                    receipt,
                    DeliveryReceipt::Refused(_) | DeliveryReceipt::Admitted
                ) {
                    followed.remove(&key);
                }
            }
            drop((receiver, host, link));
            let _ = tokio::time::timeout(IDLE_POLL, woken).await;
        }
    });
}

/// The receipt frames the events call for, in order: `(item, recipient, body)`. An event
/// names the exact item it is about (sender and message id: an id alone is unique only per
/// sender), and a milestone is told to that item's own sender, once.
///
/// An item of a principal this publisher does not serve (it tells paired peers only) is
/// reported through `reported`, and follows nothing: the paired items go on. Once per item
/// holds as long as the item is in `reported`, which keeps at most `MAX_FOLLOWED` items; one
/// that fell out of it (an arbitrary one is dropped) and arrives again is reported again.
fn plan(
    receiver: &ConversationReceiver,
    followed: &mut HashMap<ItemKey, Followed>,
    reported: &mut HashSet<ItemKey>,
    events: Vec<EventKind>,
) -> Vec<(ItemKey, PeerId, ReceiptBody)> {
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
                let body = ReceiptBody {
                    v: WIRE_VERSION,
                    to: entry.peer.as_str().to_owned(),
                    thread: entry.thread.clone(),
                    message: key.message.clone(),
                    from_incarnation: receiver.incarnation(),
                    to_incarnation: entry.sender_session,
                    grant: entry.grant.clone(),
                    receipt: receipt.clone(),
                };
                entry.told = Some(receipt);
                told.push((key, entry.peer.clone(), body));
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
    let peer = match &principal {
        PrincipalKey::Peer(peer) => peer.clone(),
        PrincipalKey::Local(_) => {
            return Err(UnservedKind::new(
                ConversationConsumer::ReceiptPublisher,
                &principal,
            ));
        }
    };
    let key = ItemKey {
        principal,
        message: item.message().clone(),
    };
    let Some(grant) = receiver.grant_of(&key) else {
        return Ok(());
    };
    if followed.len() >= MAX_FOLLOWED
        && let Some(oldest) = followed.keys().next().cloned()
    {
        followed.remove(&oldest);
    }
    followed.insert(
        key,
        Followed {
            peer,
            thread: item.thread().clone(),
            sender_session: item.source_incarnation(),
            grant,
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
            let (key, to, body) = &told[0];
            assert_eq!(*to, peer(1));
            assert_eq!(key.principal, PrincipalKey::Peer(peer(1)));
            assert_eq!(body.to, peer(1).as_str());
            assert_eq!(body.receipt, DeliveryReceipt::Admitted);
        }
    }

    /// A principal the publisher does not serve (it tells paired peers only) is an error that
    /// names the publisher, reported once per item, and the paired items keep flowing.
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
        assert_eq!(told[0].1, peer(1));
        assert_eq!(told[0].2.receipt, DeliveryReceipt::Admitted);
        assert_eq!(reported.len(), 1);
    }
}
