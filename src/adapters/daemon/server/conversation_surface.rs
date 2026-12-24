//! The writer's surface over held peer messages (Story 26.3, slice 6): list them, release
//! one or discard one. Every decision is made at the generation it was prepared against,
//! under the lease of the connection that is the writer *now* (the epoch is set from that
//! connection at decision time, so an earlier writer's lease is stale), and the receiver
//! decides the pairing afresh before a release counts.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::daemon::protocol::{
    HeldPeerAction, HeldPeerItem, HeldPeerOutcome, RedactedText,
};
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, Cursor, DecisionOutcome, DeliveryReceipt, EventKind, HeldDecision,
    HeldReason, ItemKey, MessageId, Origin, Principal, PrincipalKey, QuotaScope, ReadHandle,
    ReadScope, ThreadId, UnservedKind, WatchResult, WriterLease,
};

/// Called when a released reply consumed its ask: `(principal, thread, ask, reply)`, so
/// the asking side's own outcome becomes `answered` (RR-263-19). A principal whose kind
/// the hook has no record for is an error naming the hook, which the surface reports.
pub type AnsweredHook = Arc<
    dyn Fn(&PrincipalKey, &ThreadId, &MessageId, &MessageId) -> Result<(), UnservedKind>
        + Send
        + Sync,
>;

/// Whether the connection `epoch` is the writer *now*: asked at the moment a decision
/// commits, not sampled when it arrived.
pub type LeaseLive = Arc<dyn Fn(u64) -> bool + Send + Sync>;

pub struct ConversationSurface {
    receiver: Arc<ConversationReceiver>,
    on_answered: AnsweredHook,
    /// Nudges the scheduler after a release (idle work starts without another prompt).
    after_release: Arc<dyn Fn() + Send + Sync>,
    lease_live: LeaseLive,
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

impl AttachServer {
    /// Whether connection `conn_id` holds the writer lease *now*: it is the most recently
    /// granted writer and has not left. Asked again at the moment a decision commits, so a
    /// writer that was evicted or replaced while its decision waited decides nothing.
    #[must_use]
    pub fn writer_lease_live(&self, conn_id: u64) -> bool {
        self.last_writer_conn_id.load(Ordering::SeqCst) == conn_id
            && self.writers_gone.load(Ordering::SeqCst) < conn_id
    }

    /// One writer act on held peer messages. Only the current writer, trusted-local and
    /// read-write, may list or decide; anyone else is refused before the mailbox is touched.
    pub(super) async fn held_peer_messages(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: HeldPeerAction,
    ) -> HeldPeerOutcome {
        let current_writer = self.last_writer_conn_id.load(Ordering::SeqCst) == conn_id;
        if let Err(reason) = writer_gate(
            mode == AttachMode::ReadWrite,
            tier == ConnectionTier::TrustedLocal,
            current_writer,
        ) {
            return HeldPeerOutcome::Refused {
                reason: reason.to_owned(),
            };
        }
        match self.held_surface.get() {
            Some(surface) => {
                if let Some(refusal) = self.thread_view_refusal(&action).await {
                    return refusal;
                }
                surface.handle(conn_id, action).await
            }
            None => HeldPeerOutcome::Refused {
                reason: "This daemon holds no peer conversation.".to_owned(),
            },
        }
    }
}

impl AttachServer {
    /// A thread is read by a paired peer's alias. An alias that parses as a local
    /// principal's key and that no peer here carries names no such thread: refused by the
    /// thread view, never answered with an empty one. A peer named exactly so is a paired
    /// alias and gets its thread as ever; so does any alias the roster cannot decide
    /// (unreadable, conflicting), which is never taken for a local key. Only an alias that
    /// parses as a local key reads the roster, off the async thread.
    async fn thread_view_refusal(&self, action: &HeldPeerAction) -> Option<HeldPeerOutcome> {
        let HeldPeerAction::Thread { alias, .. } = action else {
            return None;
        };
        let principal @ PrincipalKey::Local(_) = PrincipalKey::parse(alias).ok()? else {
            return None;
        };
        let (workspace, named) = (self.core.workspace.clone(), alias.clone());
        let resolved = tokio::task::spawn_blocking(move || {
            crate::adapters::peer_authority::resolve_alias(&workspace, &named)
        })
        .await;
        matches!(
            resolved,
            Ok(crate::adapters::peer_authority::AliasResolution::UnknownAlias)
        )
        .then(|| HeldPeerOutcome::Refused {
            reason: UnservedKind::new(ConversationConsumer::ThreadView, &principal).to_string(),
        })
    }
}

impl ConversationSurface {
    #[must_use]
    pub fn new(
        receiver: Arc<ConversationReceiver>,
        on_answered: AnsweredHook,
        after_release: Arc<dyn Fn() + Send + Sync>,
        lease_live: LeaseLive,
    ) -> Self {
        Self {
            receiver,
            on_answered,
            after_release,
            lease_live,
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
                // Every kind is listed: the opaque principal key is a peer ID as it always
                // was, or an encoded local principal, and the label is the origin's own.
                let (alias, principal) = match held.item.origin() {
                    Origin::Peer { alias, principal } => (alias.clone(), principal.key()),
                    Origin::Local { principal, .. } => (
                        principal.as_str().to_owned(),
                        PrincipalKey::Local(principal.clone()),
                    ),
                };
                Some(HeldPeerItem {
                    peer: principal.encode(),
                    alias,
                    thread: held.item.thread().as_str().to_owned(),
                    message: held.item.message().as_str().to_owned(),
                    incarnation: self.receiver.incarnation(),
                    generation: held.generation,
                    reason: reason_words(reason),
                    label: held.item.origin().label(),
                    body: RedactedText::new(held.item.body().to_owned()),
                })
            })
            .collect();
        HeldPeerOutcome::Items { items }
    }

    /// One peer's conversation from `cursor` (the beginning of what is retained when there is
    /// none): the events since, or a reset snapshot of what `alias` sent (held items included,
    /// with their receipts) when the mailbox no longer holds that far back. Only an arrival carries a body, and only the arrivals of `alias` are passed;
    /// every other event is ids and receipts, which the reader matches against what it
    /// holds. A reader that keeps its cursor sees a message after the scheduler took it,
    /// which a snapshot of the waiting items alone would never show again. The asks still
    /// waiting for this side are those of `alias`'s pairing. The sender's own attempts are
    /// body-free and carry no peer, so their receipts come from `Observe`, not from here.
    fn thread(&self, alias: &str, cursor: Option<Cursor>) -> HeldPeerOutcome {
        let incarnation = self.receiver.incarnation();
        let handle = ReadHandle::authorize(ReadScope::Session, incarnation);
        // A first read starts from the beginning of what the mailbox still retains: the
        // events carry every arrival, so a message the scheduler already took is still in the
        // thread. Only when history reaches back no further does the mailbox answer a reset
        // snapshot, and it says how much it no longer holds.
        let cursor = cursor.unwrap_or(Cursor {
            incarnation,
            scope: ReadScope::Session,
            seq: 0,
        });
        let (result, wanted) = self.receiver.with_mailbox(|mailbox| {
            (
                mailbox.watch(&handle, Some(&cursor)),
                mailbox.reply_wanted(),
            )
        });
        // `alias` names a paired peer. An item of a local principal never belongs to
        // that thread, whatever alias it carries.
        let from_alias = |origin: &Origin| match origin {
            Origin::Peer {
                alias: a,
                principal,
            } => match principal.key() {
                PrincipalKey::Peer(_) => a == alias,
                PrincipalKey::Local(_) => false,
            },
            Origin::Local { .. } => false,
        };
        let watch = match result {
            WatchResult::Reset { mut snapshot, next } => {
                snapshot.items.retain(|held| from_alias(held.item.origin()));
                snapshot.attempts.clear();
                WatchResult::Reset { snapshot, next }
            }
            WatchResult::Events { mut events, next } => {
                events.retain(|event| match &event.kind {
                    EventKind::Arrived(item) => from_alias(item.origin()),
                    EventKind::Item { key, .. } => match key.principal {
                        PrincipalKey::Peer(_) => true,
                        PrincipalKey::Local(_) => false,
                    },
                    EventKind::Attempt { .. } => false,
                });
                WatchResult::Events { events, next }
            }
            refused @ WatchResult::Refused(_) => refused,
        };
        let open_asks = wanted
            .into_iter()
            .filter(|(ask, _)| match &ask.asker {
                Principal::Paired { peer, .. } => {
                    self.receiver.alias_of(peer).as_deref() == Some(alias)
                }
                Principal::Local(_) => false,
            })
            .collect();
        HeldPeerOutcome::Thread {
            alias: alias.to_owned(),
            host: self.receiver.local().as_str().to_owned(),
            watch,
            open_asks,
        }
    }

    /// Serve one act for the connection `epoch` (its id), which the caller has already
    /// proved is the current writer.
    pub async fn handle(&self, epoch: u64, action: HeldPeerAction) -> HeldPeerOutcome {
        match action {
            HeldPeerAction::List => self.list(),
            HeldPeerAction::Thread { alias, cursor } => self.thread(&alias, cursor),
            HeldPeerAction::Decide {
                peer,
                message,
                incarnation,
                generation,
                release,
            } => {
                let (Ok(principal), Ok(message)) =
                    (PrincipalKey::parse(&peer), MessageId::parse(message))
                else {
                    return HeldPeerOutcome::Refused {
                        reason: "That is not a held message.".to_owned(),
                    };
                };
                if incarnation != self.receiver.incarnation() {
                    // A card from another session: its version means nothing here.
                    return HeldPeerOutcome::Refused {
                        reason: "That message belongs to an earlier session. Read the list again."
                            .to_owned(),
                    };
                }
                let key = ItemKey { principal, message };
                let receiver = Arc::clone(&self.receiver);
                let lease_live = Arc::clone(&self.lease_live);
                let decision = if release {
                    HeldDecision::Release
                } else {
                    HeldDecision::Discard
                };
                let decided = {
                    let key = key.clone();
                    tokio::task::spawn_blocking(move || {
                        receiver.decide_held_live(
                            &key,
                            generation,
                            decision,
                            &WriterLease::authenticated(epoch),
                            &|| lease_live(epoch),
                        )
                    })
                    .await
                };
                match decided {
                    Ok(Ok(DecisionOutcome::Released { answered })) => {
                        if let Some(settled) = answered
                            && let Err(error) = (self.on_answered)(
                                &key.principal,
                                &settled.ask.thread,
                                &settled.ask.message,
                                &settled.reply,
                            )
                        {
                            // The release is done; only the asker's record of it is not.
                            tracing::warn!(%error, consumer = ConversationConsumer::AnsweredHook.name(),
                                "a released reply could not be recorded as answered");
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

    use crate::adapters::conversation::policy::ConversationPolicy;
    use crate::adapters::conversation::receiver::{SenderConsent, VerifiedArrival};
    use crate::domain::models::PeerId;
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
            crate::adapters::conversation::receiver::monotonic_ms(),
            standing.clone(),
        ));
        arrive(&receiver, &peer, id).await;
        (receiver, peer)
    }

    async fn arrive(receiver: &Arc<ConversationReceiver>, peer: &PeerId, id: &str) {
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
                    body: format!("please look {id}"),
                    valid_for_ms: 600_000,
                    arrived: std::time::Instant::now(),
                },
            )
            .await;
    }

    fn surface(receiver: &Arc<ConversationReceiver>) -> ConversationSurface {
        ConversationSurface::new(
            Arc::clone(receiver),
            Arc::new(|_, _, _, _| Ok(())),
            Arc::new(|| {}),
            Arc::new(|_| true),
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
            incarnation: SessionIncarnation::from_bytes([1; 16]),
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
            incarnation: SessionIncarnation::from_bytes([1; 16]),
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
            cursor: None,
        };
        let HeldPeerOutcome::Thread {
            alias,
            host,
            watch: WatchResult::Events { events, .. },
            open_asks,
        } = surface.handle(7, read("srv")).await
        else {
            panic!("a thread");
        };
        assert_eq!((alias.as_str(), host.as_str()), ("srv", "hq"));
        assert!(open_asks.is_empty());
        let arrived: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Arrived(item) => Some((item.message().as_str(), item.body())),
                _ => None,
            })
            .collect();
        assert_eq!(arrived, [("m1", "please look m1")]);
        assert!(
            events.iter().any(|event| matches!(
                &event.kind,
                EventKind::Item {
                    receipt: DeliveryReceipt::Held(_),
                    ..
                }
            )),
            "the held receipt travels with it"
        );
        // Another alias reads none of the text.
        let HeldPeerOutcome::Thread {
            watch: WatchResult::Events { events, .. },
            ..
        } = surface.handle(7, read("other")).await
        else {
            panic!("a thread");
        };
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.kind, EventKind::Arrived(_)))
        );
    }

    #[tokio::test]
    async fn a_reader_that_keeps_its_cursor_sees_a_message_after_it_was_taken_and_only_its_own_peers()
     {
        let standing = Arc::new(Standing(parking_lot::Mutex::new(true)));
        let (receiver, peer) = held("m1", &standing).await;
        let surface = surface(&receiver);
        let read = |alias: &str, cursor| HeldPeerAction::Thread {
            alias: alias.to_owned(),
            cursor,
        };
        let first = surface.handle(7, read("srv", None)).await;
        let HeldPeerOutcome::Thread {
            watch: WatchResult::Events { next, .. },
            ..
        } = first
        else {
            panic!("a first read: {first:?}");
        };
        // The writer discards the first message: it leaves the mailbox's waiting items.
        let HeldPeerOutcome::Items { items } = surface.handle(7, HeldPeerAction::List).await else {
            panic!("a list");
        };
        assert_eq!(
            surface
                .handle(
                    7,
                    HeldPeerAction::Decide {
                        peer: peer.as_str().to_owned(),
                        message: "m1".to_owned(),
                        incarnation: SessionIncarnation::from_bytes([1; 16]),
                        generation: items[0].generation,
                        release: false,
                    },
                )
                .await,
            HeldPeerOutcome::Discarded
        );
        arrive(&receiver, &peer, "m2").await;
        let HeldPeerOutcome::Thread {
            watch: WatchResult::Events { events, .. },
            ..
        } = surface.handle(7, read("srv", Some(next.clone()))).await
        else {
            panic!("newer events");
        };
        let arrivals: Vec<&str> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Arrived(item) => Some(item.message().as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(arrivals, ["m2"], "only the newer arrival, with its body");
        // Another alias, same cursor: no arrival of this peer's text.
        let HeldPeerOutcome::Thread {
            watch: WatchResult::Events { events, .. },
            ..
        } = surface.handle(7, read("other", Some(next))).await
        else {
            panic!("newer events");
        };
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.kind, EventKind::Arrived(_))),
            "another peer's text crossed"
        );
    }

    #[tokio::test]
    async fn a_card_from_another_session_incarnation_decides_nothing() {
        let standing = Arc::new(Standing(parking_lot::Mutex::new(true)));
        let (receiver, peer) = held("m1", &standing).await;
        let surface = surface(&receiver);
        let HeldPeerOutcome::Items { items } = surface.handle(7, HeldPeerAction::List).await else {
            panic!("a list");
        };
        assert_eq!(items[0].incarnation, receiver.incarnation());
        let decide = |incarnation| HeldPeerAction::Decide {
            peer: peer.as_str().to_owned(),
            message: "m1".to_owned(),
            incarnation,
            generation: items[0].generation,
            release: true,
        };
        // The very version the item has now, but named for another session of this host.
        assert!(matches!(
            surface
                .handle(7, decide(SessionIncarnation::from_bytes([9; 16])))
                .await,
            HeldPeerOutcome::Refused { .. }
        ));
        assert!(matches!(
            surface.handle(7, HeldPeerAction::List).await,
            HeldPeerOutcome::Items { items } if items.len() == 1
        ));
        assert_eq!(
            surface.handle(7, decide(items[0].incarnation)).await,
            HeldPeerOutcome::Released
        );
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
