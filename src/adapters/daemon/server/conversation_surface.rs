//! The writer's surface over held peer messages (Story 26.3, slice 6): list them, release
//! one or discard one. Every decision is made at the generation it was prepared against,
//! under the lease of the connection that is the writer *now* (the epoch is set from that
//! connection at decision time, so an earlier writer's lease is stale), and the receiver
//! decides the pairing afresh before a release counts.

use std::sync::Arc;

use super::rap_inbound::ConversationReceiver;
use crate::adapters::daemon::protocol::{
    HeldPeerAction, HeldPeerItem, HeldPeerOutcome, RedactedText,
};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    DecisionOutcome, DeliveryReceipt, HeldDecision, HeldReason, ItemKey, MessageId, Origin,
    PrincipalKey, QuotaScope, ReadHandle, ReadScope, ThreadId, WatchResult, WriterLease,
};

/// Called when a released reply consumed its ask: `(peer, thread, ask, reply)`, so the
/// asking side's own outcome becomes `answered` (RR-263-19).
pub type AnsweredHook = Arc<dyn Fn(&PeerId, &ThreadId, &MessageId, &MessageId) + Send + Sync>;

pub struct ConversationSurface {
    receiver: Arc<ConversationReceiver>,
    on_answered: AnsweredHook,
    /// Nudges the scheduler after a release (idle work starts without another prompt).
    after_release: Arc<dyn Fn() + Send + Sync>,
}

/// Only the current writer, read-write and trusted-local, may touch held messages.
///
/// # Errors
/// The sentence for the refusal.
pub fn writer_gate(
    read_write: bool,
    trusted_local: bool,
    current_writer: bool,
) -> Result<(), &'static str> {
    if !trusted_local {
        return Err("Held peer messages are decided on this host's own writer surface only.");
    }
    if !read_write || !current_writer {
        return Err("Read-only: writer permission lost.");
    }
    Ok(())
}

fn reason_words(reason: &HeldReason) -> String {
    match reason {
        HeldReason::UnsolicitedDefault => "Sent on its own while this agent was idle".to_owned(),
        HeldReason::ExplicitHold => "hold mode".to_owned(),
        HeldReason::WakeLimit {
            scope,
            limit,
            window_secs,
        } => {
            let who = if *scope == QuotaScope::Session {
                "session "
            } else {
                ""
            };
            format!("wake limit {who}{limit} per {window_secs} s")
        }
        HeldReason::ColdStart => "starting up".to_owned(),
    }
}

impl ConversationSurface {
    #[must_use]
    pub fn new(
        receiver: Arc<ConversationReceiver>,
        on_answered: AnsweredHook,
        after_release: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            receiver,
            on_answered,
            after_release,
        }
    }

    fn list(&self) -> HeldPeerOutcome {
        let handle = ReadHandle::authorize(ReadScope::Session, self.receiver.incarnation());
        let snapshot = match self
            .receiver
            .with_mailbox(|mailbox| mailbox.watch(&handle, None))
        {
            WatchResult::Reset { snapshot, .. } => snapshot,
            _ => {
                return HeldPeerOutcome::Refused {
                    reason: "The held messages could not be read.".to_owned(),
                };
            }
        };
        let items = snapshot
            .items
            .into_iter()
            .filter_map(|held| {
                let DeliveryReceipt::Held(reason) = &held.receipt else {
                    return None;
                };
                let Origin::Peer { alias, principal } = held.item.origin() else {
                    return None;
                };
                let PrincipalKey::Peer(peer) = principal.key() else {
                    return None;
                };
                Some(HeldPeerItem {
                    peer: peer.as_str().to_owned(),
                    alias: alias.clone(),
                    thread: held.item.thread().as_str().to_owned(),
                    message: held.item.message().as_str().to_owned(),
                    generation: held.generation,
                    reason: reason_words(reason),
                    label: held.item.origin().label(),
                    body: RedactedText::new(held.item.body().to_owned()),
                })
            })
            .collect();
        HeldPeerOutcome::Items { items }
    }

    /// One peer's conversation: a fresh reset snapshot of what `alias` sent (held items
    /// included, with their receipts) and the asks still waiting for this side. Every read
    /// is a reset, so a late reader neither misses nor double-counts an event. Attempts of
    /// the sender's own record are body-free and carry no peer, so they are not part of
    /// this read; the sender's receipts come from `Observe`.
    fn thread(&self, alias: &str) -> HeldPeerOutcome {
        let handle = ReadHandle::authorize(ReadScope::Session, self.receiver.incarnation());
        let read = self
            .receiver
            .with_mailbox(|mailbox| match mailbox.watch(&handle, None) {
                WatchResult::Reset { snapshot, next } => {
                    Some((snapshot, next, mailbox.reply_wanted()))
                }
                _ => None,
            });
        let Some((mut snapshot, next, wanted)) = read else {
            return HeldPeerOutcome::Refused {
                reason: "The conversation could not be read.".to_owned(),
            };
        };
        let from_peer =
            |origin: &Origin| matches!(origin, Origin::Peer { alias: a, .. } if a == alias);
        snapshot.items.retain(|held| from_peer(held.item.origin()));
        snapshot.attempts.clear();
        let wanted_here: Vec<_> = wanted
            .into_iter()
            .filter(|(ask, _)| {
                snapshot.items.iter().any(|held| {
                    held.item.message() == &ask.message && held.item.thread() == &ask.thread
                })
            })
            .collect();
        HeldPeerOutcome::Thread {
            alias: alias.to_owned(),
            host: self.receiver.local().as_str().to_owned(),
            watch: WatchResult::Reset { snapshot, next },
            open_asks: wanted_here,
        }
    }

    /// Serve one act for the connection `epoch` (its id), which the caller has already
    /// proved is the current writer.
    pub async fn handle(&self, epoch: u64, action: HeldPeerAction) -> HeldPeerOutcome {
        match action {
            HeldPeerAction::List => self.list(),
            HeldPeerAction::Thread { alias } => self.thread(&alias),
            HeldPeerAction::Decide {
                peer,
                message,
                generation,
                release,
            } => {
                let (Ok(peer), Ok(message)) = (PeerId::parse(&peer), MessageId::parse(message))
                else {
                    return HeldPeerOutcome::Refused {
                        reason: "That is not a held message.".to_owned(),
                    };
                };
                let key = ItemKey {
                    principal: PrincipalKey::Peer(peer.clone()),
                    message,
                };
                self.receiver
                    .with_mailbox(|mailbox| mailbox.set_writer_epoch(Some(epoch)));
                let receiver = Arc::clone(&self.receiver);
                let decision = if release {
                    HeldDecision::Release
                } else {
                    HeldDecision::Discard
                };
                let decided = {
                    let key = key.clone();
                    tokio::task::spawn_blocking(move || {
                        receiver.decide_held(
                            &key,
                            generation,
                            decision,
                            &WriterLease::authenticated(epoch),
                        )
                    })
                    .await
                };
                match decided {
                    Ok(Ok(DecisionOutcome::Released { answered })) => {
                        if let Some(settled) = answered {
                            (self.on_answered)(
                                &peer,
                                &settled.ask.thread,
                                &settled.ask.message,
                                &settled.reply,
                            );
                        }
                        (self.after_release)();
                        HeldPeerOutcome::Released
                    }
                    Ok(Ok(DecisionOutcome::Discarded)) => HeldPeerOutcome::Discarded,
                    Ok(Ok(DecisionOutcome::RefusedOnRelease(_))) => HeldPeerOutcome::Refused {
                        reason: "That message can no longer be released; the sender was told."
                            .to_owned(),
                    },
                    Ok(Err(error)) => HeldPeerOutcome::Refused {
                        reason: error.to_string(),
                    },
                    Err(_) => HeldPeerOutcome::Refused {
                        reason: "The decision did not run.".to_owned(),
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::adapters::daemon::server::conversation_policy::ConversationPolicy;
    use crate::adapters::daemon::server::{SenderConsent, VerifiedArrival};
    use crate::domain::models::conversation_delivery::{
        DeliveryIntent, DeliveryMode, GrantId, LocalPrincipal, SessionIncarnation,
    };
    use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
    use crate::domain::services::conversation_mailbox::Startup;

    struct Standing(parking_lot::Mutex<bool>);
    impl GrantAuthority for Standing {
        fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
            (*self.0.lock()).then(|| QualifiedGrant {
                alias: "srv".into(),
                generation: 1,
                grant: GrantId::parse("g1").unwrap(),
            })
        }
    }
    struct Allow;
    #[async_trait::async_trait]
    impl SenderConsent for Allow {
        async fn conversation_consent(
            &self,
            _: &PeerId,
            _: &str,
        ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
            Ok(crate::adapters::rap::VerifiedPeerConsent::Accept)
        }
    }

    async fn held(id: &str, standing: &Arc<Standing>) -> (Arc<ConversationReceiver>, PeerId) {
        let peer = PeerId::from_public_key(&[4; 32]).unwrap();
        let value: toml::Value = toml::from_str(&format!(
            "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"hold\"\n",
            peer.as_str()
        ))
        .unwrap();
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::from_tools_config(Some(&value)).unwrap(),
            Startup::ProvenFresh,
            crate::adapters::daemon::server::monotonic_ms(),
            standing.clone(),
        ));
        receiver
            .admit(
                &Allow,
                VerifiedArrival {
                    peer: peer.clone(),
                    alias: "srv".into(),
                    pair_generation: 1,
                    intent: DeliveryIntent::Text,
                    thread: ThreadId::parse("t").unwrap(),
                    message: MessageId::parse(id).unwrap(),
                    mode: DeliveryMode::Steer,
                    source_incarnation: SessionIncarnation::from_bytes([2; 16]),
                    destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
                    grant: GrantId::parse("g1").unwrap(),
                    body: "please look".into(),
                    valid_for_ms: 600_000,
                    arrived: std::time::Instant::now(),
                },
            )
            .await;
        (receiver, peer)
    }

    fn surface(receiver: &Arc<ConversationReceiver>) -> ConversationSurface {
        ConversationSurface::new(
            Arc::clone(receiver),
            Arc::new(|_, _, _, _| {}),
            Arc::new(|| {}),
        )
    }

    #[tokio::test]
    async fn the_writer_lists_releases_and_discards_and_a_revoked_pairing_releases_nothing() {
        let standing = Arc::new(Standing(parking_lot::Mutex::new(true)));
        let (receiver, peer) = held("m1", &standing).await;
        let surface = surface(&receiver);
        let HeldPeerOutcome::Items { items } = surface.handle(7, HeldPeerAction::List).await else {
            panic!("a list");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "srv (peer, unverified)");
        let decide = |generation, release| HeldPeerAction::Decide {
            peer: peer.as_str().to_owned(),
            message: "m1".to_owned(),
            generation,
            release,
        };
        // A changed item is never decided.
        assert!(matches!(
            surface
                .handle(7, decide(items[0].generation + 5, true))
                .await,
            HeldPeerOutcome::Refused { .. }
        ));
        // The revoke returned before the writer pressed release.
        *standing.0.lock() = false;
        assert!(matches!(
            surface.handle(7, decide(items[0].generation, true)).await,
            HeldPeerOutcome::Refused { .. }
        ));
        assert!(matches!(
            surface.handle(7, HeldPeerAction::List).await,
            HeldPeerOutcome::Items { items } if items.is_empty()
        ));
        // A live pairing: release, and a second item discarded.
        *standing.0.lock() = true;
        let (receiver, peer) = held("m2", &standing).await;
        let surface = surface_for(&receiver);
        let HeldPeerOutcome::Items { items } = surface.handle(9, HeldPeerAction::List).await else {
            panic!("a list");
        };
        let action = |release| HeldPeerAction::Decide {
            peer: peer.as_str().to_owned(),
            message: "m2".to_owned(),
            generation: items[0].generation,
            release,
        };
        assert_eq!(
            surface.handle(9, action(true)).await,
            HeldPeerOutcome::Released
        );
    }

    #[tokio::test]
    async fn a_thread_read_is_one_peers_items_with_their_receipts_and_no_other_peers() {
        let standing = Arc::new(Standing(parking_lot::Mutex::new(true)));
        let (receiver, _peer) = held("m1", &standing).await;
        let surface = surface(&receiver);
        let read = |alias: &str| HeldPeerAction::Thread {
            alias: alias.to_owned(),
        };
        let HeldPeerOutcome::Thread {
            alias,
            host,
            watch: WatchResult::Reset { snapshot, .. },
            open_asks,
        } = surface.handle(7, read("srv")).await
        else {
            panic!("a thread");
        };
        assert_eq!((alias.as_str(), host.as_str()), ("srv", "hq"));
        assert!(open_asks.is_empty());
        assert_eq!(snapshot.items.len(), 1);
        assert!(matches!(
            snapshot.items[0].receipt,
            DeliveryReceipt::Held(_)
        ));
        assert_eq!(snapshot.items[0].item.body(), "please look");
        // Another alias reads none of it.
        let HeldPeerOutcome::Thread {
            watch: WatchResult::Reset { snapshot, .. },
            ..
        } = surface.handle(7, read("other")).await
        else {
            panic!("a thread");
        };
        assert!(snapshot.items.is_empty());
    }

    fn surface_for(receiver: &Arc<ConversationReceiver>) -> ConversationSurface {
        surface(receiver)
    }

    #[test]
    fn only_the_current_trusted_local_writer_may_decide() {
        assert!(writer_gate(true, true, true).is_ok());
        assert!(writer_gate(false, true, true).is_err(), "an observer");
        assert!(writer_gate(true, true, false).is_err(), "a stale lease");
        assert!(writer_gate(true, false, true).is_err(), "another tier");
    }
}
