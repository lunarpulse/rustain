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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::super::server::{ConversationReceiver, DaemonConversationHost};
use crate::adapters::rap::{ConversationHost, ConversationLink, ReceiptBody, WIRE_VERSION};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    DeliveryReceipt, EventKind, GrantId, ItemKey, PrincipalKey, ReadHandle, ReadScope,
    RefusalReason, SessionIncarnation, ThreadId, WatchResult,
};

/// Longest one receipt frame may take; a sender that cannot be reached simply stays at
/// its last milestone.
const SEND_BOUND: Duration = Duration::from_secs(10);
/// Items whose milestones are followed at once.
const MAX_FOLLOWED: usize = 512;
/// Longest the follower waits with nothing to wake it.
const IDLE_POLL: Duration = Duration::from_secs(30);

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
            let mut tell: Vec<(ItemKey, DeliveryReceipt)> = Vec::new();
            match host.watch(&handle, cursor.as_ref()) {
                WatchResult::Reset { snapshot, next } => {
                    followed.clear();
                    for held in snapshot.items {
                        remember(&receiver, &mut followed, &held.item, Some(held.receipt));
                    }
                    cursor = Some(next);
                }
                WatchResult::Events { events, next } => {
                    for event in events {
                        match event.kind {
                            EventKind::Arrived(item) => {
                                let told = receiver.with_mailbox(|mailbox| {
                                    mailbox.receipt_of(&ItemKey {
                                        principal: item.origin().principal().key(),
                                        message: item.message().clone(),
                                    })
                                });
                                remember(&receiver, &mut followed, &item, told);
                            }
                            EventKind::Item { message, receipt } => {
                                // The principal is whichever followed peer owns the message.
                                let key =
                                    followed.keys().find(|key| key.message == message).cloned();
                                if let Some(key) = key {
                                    tell.push((key, receipt));
                                }
                            }
                            EventKind::Attempt { .. } => {}
                        }
                    }
                    cursor = Some(next);
                }
                WatchResult::Refused(_) => cursor = None,
            }
            for (key, receipt) in tell {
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
                entry.told = Some(receipt.clone());
                let peer = entry.peer.clone();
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

fn remember(
    receiver: &ConversationReceiver,
    followed: &mut HashMap<ItemKey, Followed>,
    item: &crate::domain::models::conversation_delivery::ConversationItem,
    told: Option<DeliveryReceipt>,
) {
    let PrincipalKey::Peer(peer) = item.origin().principal().key() else {
        return;
    };
    let key = ItemKey {
        principal: PrincipalKey::Peer(peer.clone()),
        message: item.message().clone(),
    };
    let Some(grant) = receiver.grant_of(&key) else {
        return;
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
}
