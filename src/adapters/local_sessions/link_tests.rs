//! Story 27.1 slice 2 witnesses for the two ends of a local conversation: the sender
//! ([`LocalLink`]) and the receiver's door ([`LocalInbox`]), over real Unix sockets, real
//! registrations, real receivers and real sender records. Only the turn port is a stand-in,
//! and the clock of each sender record is injected.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;

use super::MAX_MESH_HANDLERS;
use super::link::{
    LocalInbox, LocalLink, LocalSend, LocalSubmitted, OBSERVE_GRACE_MS, SessionIdentity,
};
use super::registry::{Incarnation, Publication};
use super::server::{MeshConfig, MeshInbox, MeshListener, StatusSource, VerifiedSession};
use super::wire::{ContentAnswer, ContentFrame, ReceiptFrame, SessionState};
use crate::adapters::conversation::attempts::{AttemptTracker, Observed};
use crate::adapters::conversation::policy::{Accept, ConversationPolicy};
use crate::adapters::conversation::receiver::{ConversationReceiver, monotonic_ms};
use crate::adapters::conversation::scheduler::{
    ConversationScheduler, ConversationTurnPort, RunningTurn,
};
use crate::adapters::conversation_attempt_store::FileAttemptStore;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    AskAddressee, DeliveryIntent, DeliveryMode, DeliveryReceipt, LastConfirmed, LocalAuthor,
    LocalPrincipal, NotSentReason, RefusalReason, SessionIncarnation,
};
use crate::domain::ports::conversation_delivery::{
    AttemptStore, GrantAuthority, QualifiedGrant, SubmitError,
};
use crate::domain::services::conversation_mailbox::Startup;

const BOUND: Duration = Duration::from_secs(30);

struct Idle;

#[async_trait]
impl StatusSource for Idle {
    async fn state(&self) -> SessionState {
        SessionState::Idle
    }
}

/// No paired peer exists in these tests.
struct NoPairing;

impl GrantAuthority for NoPairing {
    fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
        None
    }
}

/// A turn port that never has a turn: an accepted item is only ever queued or held.
struct NoTurns;

#[async_trait]
impl ConversationTurnPort for NoTurns {
    fn idle(&self) -> bool {
        false
    }

    async fn running_turn(&self) -> Option<RunningTurn> {
        None
    }

    async fn turn_ended(&self, _: u64) -> bool {
        true
    }

    async fn start_turn(&self) -> bool {
        false
    }
}

fn scope_of(byte: u8) -> LocalPrincipal {
    LocalPrincipal::parse(format!("session-{}", hex::encode([byte; 16]))).unwrap()
}

/// How a node's listener serves, so a witness can watch or break the exchange.
type Serve = Box<dyn FnOnce(Arc<LocalInbox>) -> Arc<dyn MeshInbox>>;

fn plain() -> Serve {
    Box::new(|inbox| inbox)
}

/// One complete session: receiver, tracker over a real sender record, link, inbox and a
/// published registration served by the production listener.
struct Node {
    scope: LocalPrincipal,
    incarnation: Arc<Incarnation>,
    receiver: Arc<ConversationReceiver>,
    link: Arc<LocalLink>,
    identity: Arc<SessionIdentity>,
    store: Arc<dyn AttemptStore>,
    clock: Arc<AtomicI64>,
    publication: Publication,
    mesh: MeshListener,
    _record: tempfile::TempDir,
}

impl Node {
    async fn start(base: &Path, scope_byte: u8, serve: Serve) -> Self {
        Self::start_with(base, scope_byte, serve, MeshConfig::default()).await
    }

    async fn start_with(base: &Path, scope_byte: u8, serve: Serve, config: MeshConfig) -> Self {
        let scope = scope_of(scope_byte);
        let incarnation = Arc::new(Incarnation::new());
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse("host").unwrap(),
            incarnation.session(),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(NoPairing),
        ));
        assert!(receiver.bind_session(scope.clone()));
        let scheduler = Arc::new(ConversationScheduler::new(
            Arc::clone(&receiver),
            Arc::new(NoTurns),
        ));
        let record = tempfile::tempdir().unwrap();
        let store: Arc<dyn AttemptStore> = Arc::new(FileAttemptStore::open(record.path()).unwrap());
        let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
        let wall = Arc::clone(&clock);
        let accepted = Arc::clone(&receiver);
        let attempts = Arc::new(AttemptTracker::new(
            Arc::clone(&store),
            Arc::new(move || wall.load(Ordering::SeqCst)),
            Arc::new(move |ask| {
                accepted.with_mailbox(|mailbox| mailbox.clear_reply_wanted(ask));
            }),
            64,
        ));
        let (publication, listener) = Publication::create(base, &incarnation).expect("create");
        let registry = Arc::new(publication.registry_root().expect("root"));
        let inbox = serve(LocalInbox::new(
            Arc::clone(&receiver),
            scheduler,
            Arc::clone(&attempts),
        ));
        let mesh = MeshListener::spawn_with(
            listener,
            config,
            Arc::clone(&incarnation),
            Arc::new(Idle),
            Some(inbox),
            Arc::clone(&registry),
            Arc::new(tokio::sync::Semaphore::new(MAX_MESH_HANDLERS)),
        );
        publication
            .publish(&incarnation, std::process::id(), &scope)
            .expect("publish");
        let identity = Arc::new(SessionIdentity::new(Arc::clone(&incarnation)));
        let link = LocalLink::new(
            Arc::clone(&receiver),
            registry,
            Arc::clone(&identity),
            scope.clone(),
            attempts,
        );
        Self {
            scope,
            incarnation,
            receiver,
            link,
            identity,
            store,
            clock,
            publication,
            mesh,
            _record: record,
        }
    }

    fn selector(&self) -> String {
        self.incarnation.selector()
    }

    fn session(&self) -> SessionIncarnation {
        self.incarnation.session()
    }

    /// Withdraw and stop, as a daemon that exits does.
    async fn exit(mut self) {
        self.publication.withdraw();
        self.mesh.shutdown().await;
    }
}

fn base() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("rustain").join("sessions");
    (tmp, base)
}

fn send(to: &Node, author: LocalAuthor, intent: DeliveryIntent, body: &str) -> LocalSend {
    LocalSend {
        target: to.selector(),
        author,
        thread: None,
        intent,
        mode: DeliveryMode::Queue,
        body: body.to_owned(),
    }
}

/// The events of `attempt` until there are `count`, however they arrive.
async fn events(node: &Node, sent: &LocalSubmitted, count: usize) -> Vec<Observed> {
    let mut seen = Vec::new();
    let mut after = 0;
    tokio::time::timeout(BOUND, async {
        while seen.len() < count {
            let observation = node
                .link
                .observe(&sent.attempt, after, Duration::from_secs(5))
                .await
                .expect("the attempt is tracked");
            after = observation.next;
            seen.extend(observation.events);
        }
    })
    .await
    .expect("the events arrive");
    seen
}

fn first(seen: &[Observed]) -> &DeliveryReceipt {
    &seen[0].receipt
}

/// Text, an ask and its reply between two real daemons: the verdicts land on the sender's
/// own record, and the reply that the asker's mailbox accepts settles the ask as answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_an_ask_and_its_reply_cross_real_sockets_and_settle_the_askers_record() {
    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let b = Node::start(&base, 2, plain()).await;
    a.receiver.set_session_policy(Accept::Allow);
    b.receiver.set_session_policy(Accept::Allow);

    let text = a
        .link
        .submit(send(&b, LocalAuthor::Writer, DeliveryIntent::Text, "hello"))
        .await
        .expect("sent");
    assert_eq!(*first(&events(&a, &text, 1).await), DeliveryReceipt::Queued);

    let ask = a
        .link
        .submit(send(
            &b,
            LocalAuthor::Writer,
            DeliveryIntent::Ask(AskAddressee::Agent),
            "what is 2+2?",
        ))
        .await
        .expect("asked");
    assert_eq!(*first(&events(&a, &ask, 1).await), DeliveryReceipt::Queued);

    // B sees exactly the ask of the session behind A's selector, and none for a selector
    // that names nobody.
    let wanted = b.link.open_asks_from(&a.selector());
    assert_eq!(wanted.len(), 1, "{wanted:?}");
    assert_eq!(wanted[0].1, AskAddressee::Agent);
    assert_eq!(wanted[0].0.message, ask.message);
    assert!(b.link.open_asks_from(&"0".repeat(32)).is_empty());

    let reply = b
        .link
        .submit(send(
            &a,
            LocalAuthor::Writer,
            DeliveryIntent::Reply(wanted[0].0.clone()),
            "4",
        ))
        .await
        .expect("replied");
    assert_eq!(
        reply.thread, ask.thread,
        "a reply stays in the ask's thread"
    );
    assert_eq!(
        *first(&events(&b, &reply, 1).await),
        DeliveryReceipt::Queued
    );

    // The asker's record of the ask ends as answered by exactly that reply.
    let answered = events(&a, &ask, 2).await;
    assert_eq!(
        answered[1].receipt,
        DeliveryReceipt::Answered(reply.message.clone())
    );
    // The replier's marker for that ask is retired once its reply was accepted.
    assert!(b.link.open_asks_from(&a.selector()).is_empty());
}

/// A session with the default policy holds what it receives and says so; one that refuses
/// says that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_verdict_is_held_by_default_and_refused_when_the_writer_refuses() {
    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let held = Node::start(&base, 2, plain()).await;
    let refusing = Node::start(&base, 3, plain()).await;
    refusing.receiver.set_session_policy(Accept::Refuse);

    let to_held = a
        .link
        .submit(send(
            &held,
            LocalAuthor::Writer,
            DeliveryIntent::Text,
            "wait",
        ))
        .await
        .unwrap();
    assert!(matches!(
        first(&events(&a, &to_held, 1).await),
        DeliveryReceipt::Held(_)
    ));
    let to_refusing = a
        .link
        .submit(send(
            &refusing,
            LocalAuthor::Writer,
            DeliveryIntent::Text,
            "no",
        ))
        .await
        .unwrap();
    assert_eq!(
        *first(&events(&a, &to_refusing, 1).await),
        DeliveryReceipt::Refused(RefusalReason::ConsentDeclined)
    );
}

/// A target the writer did not select, this session itself and a target replaced since it
/// was listed are not sent, and leave no row anywhere: nothing in the sender's record and
/// nothing in the receiver's mailbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unselected_self_or_replaced_target_is_not_sent_and_leaves_no_foreign_row() {
    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let b = Node::start(&base, 2, plain()).await;
    b.receiver.set_session_policy(Accept::Allow);

    // The model may send only to a target the writer selected.
    let refused = a
        .link
        .submit(send(
            &b,
            LocalAuthor::Agent,
            DeliveryIntent::Text,
            "uninvited",
        ))
        .await;
    assert_eq!(
        refused,
        Err(SubmitError::NotSent(NotSentReason::NotAuthorized))
    );

    // A selection binds the incarnation: the next occupant of the scope is not selected.
    a.receiver.allow_target(b.scope.clone(), b.session());
    let own = a
        .link
        .submit(send(&a, LocalAuthor::Agent, DeliveryIntent::Text, "myself"))
        .await;
    assert_eq!(own, Err(SubmitError::NotSent(NotSentReason::NotAuthorized)));
    let writers_own = a
        .link
        .submit(send(
            &a,
            LocalAuthor::Writer,
            DeliveryIntent::Text,
            "myself",
        ))
        .await;
    assert_eq!(
        writers_own,
        Err(SubmitError::NotSent(NotSentReason::NotAuthorized)),
        "not even the writer addresses this session itself"
    );

    let old_selector = b.selector();
    let old_session = b.session();
    b.exit().await;
    let reached = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reached);
    let replacement = Node::start(
        &base,
        2,
        Box::new(move |inbox| {
            Arc::new(Counted {
                inner: inbox,
                reached: counted,
            })
        }),
    )
    .await;
    replacement.receiver.set_session_policy(Accept::Allow);
    let stale = a
        .link
        .submit(LocalSend {
            target: old_selector,
            author: LocalAuthor::Agent,
            thread: None,
            intent: DeliveryIntent::Text,
            mode: DeliveryMode::Queue,
            body: "late".to_owned(),
        })
        .await;
    assert_eq!(stale, Err(SubmitError::NotSent(NotSentReason::Preflight)));
    assert_ne!(replacement.session(), old_session);
    let to_new = a
        .link
        .submit(send(
            &replacement,
            LocalAuthor::Agent,
            DeliveryIntent::Text,
            "who are you?",
        ))
        .await;
    assert_eq!(
        to_new,
        Err(SubmitError::NotSent(NotSentReason::NotAuthorized)),
        "the selection named the incarnation that left"
    );

    assert!(a.store.records().is_empty(), "no attempt was ever recorded");
    assert_eq!(
        reached.load(Ordering::SeqCst),
        0,
        "no content frame reached the replacement"
    );
}

/// Counts the content frames that reach a receiver, and serves them as usual.
struct Counted {
    inner: Arc<LocalInbox>,
    reached: Arc<AtomicUsize>,
}

#[async_trait]
impl MeshInbox for Counted {
    async fn content(&self, from: VerifiedSession, frame: ContentFrame) -> ContentAnswer {
        self.reached.fetch_add(1, Ordering::SeqCst);
        self.inner.content(from, frame).await
    }

    async fn receipt(&self, from: VerifiedSession, frame: ReceiptFrame) -> bool {
        self.inner.receipt(from, frame).await
    }
}

/// What a receiver watches at the moment the first content byte reaches it.
struct Probe {
    inner: Arc<LocalInbox>,
    /// What the sender's record held when the frame arrived: attempts, and whether the
    /// one attempt had no receipt yet.
    seen: Arc<Mutex<Vec<(usize, bool)>>>,
    sender_store: Arc<Mutex<Option<Arc<dyn AttemptStore>>>>,
}

#[async_trait]
impl MeshInbox for Probe {
    async fn content(&self, from: VerifiedSession, frame: ContentFrame) -> ContentAnswer {
        if let Some(store) = self.sender_store.lock().as_ref() {
            let records = store.records();
            self.seen
                .lock()
                .push((records.len(), records.iter().all(|r| r.receipt.is_none())));
        }
        self.inner.content(from, frame).await
    }

    async fn receipt(&self, from: VerifiedSession, frame: ReceiptFrame) -> bool {
        self.inner.receipt(from, frame).await
    }
}

/// The durable, body-free record is down before the receiver can read a single byte of the
/// content frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_durable_record_exists_before_the_first_content_byte_is_read() {
    let (_tmp, base) = base();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sender_store = Arc::new(Mutex::new(None));
    let (watch, store_slot) = (Arc::clone(&seen), Arc::clone(&sender_store));
    let a = Node::start(&base, 1, plain()).await;
    *sender_store.lock() = Some(Arc::clone(&a.store));
    let b = Node::start(
        &base,
        2,
        Box::new(move |inbox| {
            Arc::new(Probe {
                inner: inbox,
                seen: watch,
                sender_store: store_slot,
            })
        }),
    )
    .await;
    b.receiver.set_session_policy(Accept::Allow);
    let sent = a
        .link
        .submit(send(&b, LocalAuthor::Writer, DeliveryIntent::Text, "x"))
        .await
        .unwrap();
    events(&a, &sent, 1).await;
    assert_eq!(*seen.lock(), vec![(1, true)]);
    let record = a.store.get(&sent.attempt).expect("the attempt is recorded");
    assert_eq!(record.message, sent.message);
}

/// A receiver that read the frame and never answered: the attempt is `unknown`, the frame
/// is not sent a second time, and a receipt that arrives later is late evidence that never
/// rewrites the unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_connection_after_the_frame_is_unknown_and_a_later_receipt_is_late() {
    struct Stall {
        arrived: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MeshInbox for Stall {
        async fn content(&self, _: VerifiedSession, _: ContentFrame) -> ContentAnswer {
            self.arrived.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }

        async fn receipt(&self, _: VerifiedSession, _: ReceiptFrame) -> bool {
            false
        }
    }

    let (_tmp, base) = base();
    let arrived = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&arrived);
    let a = Node::start(&base, 1, plain()).await;
    let b = Node::start_with(
        &base,
        2,
        Box::new(move |_| Arc::new(Stall { arrived: counted })),
        MeshConfig {
            handshake_deadline: Duration::from_millis(300),
            ..MeshConfig::default()
        },
    )
    .await;
    let sent = a
        .link
        .submit(send(&b, LocalAuthor::Writer, DeliveryIntent::Text, "once"))
        .await
        .unwrap();
    let seen = events(&a, &sent, 1).await;
    assert_eq!(
        seen[0],
        Observed {
            receipt: DeliveryReceipt::Unknown(LastConfirmed::Nothing),
            late: false
        }
    );
    assert_eq!(
        arrived.load(Ordering::SeqCst),
        1,
        "written once, never resent"
    );

    // The receiver tells the sender later, over the same proofs.
    let told = b
        .link
        .tell(&ReceiptFrame {
            thread: sent.thread.clone(),
            message: sent.message.clone(),
            from_incarnation: b.session(),
            to_incarnation: a.session(),
            receipt: DeliveryReceipt::Admitted,
        })
        .await;
    assert!(told, "the sender accepted the evidence");
    let late = events(&a, &sent, 2).await;
    assert_eq!(
        late[1],
        Observed {
            receipt: DeliveryReceipt::Admitted,
            late: true
        }
    );
    assert_eq!(arrived.load(Ordering::SeqCst), 1);
}

/// Evidence only counts for a message this session sent, from the session it sent it to,
/// under both incarnations.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_receipt_from_another_session_or_for_another_incarnation_changes_nothing() {
    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let b = Node::start(&base, 2, plain()).await;
    let stranger = Node::start(&base, 3, plain()).await;
    b.receiver.set_session_policy(Accept::Allow);
    let sent = a
        .link
        .submit(send(&b, LocalAuthor::Writer, DeliveryIntent::Text, "x"))
        .await
        .unwrap();
    assert_eq!(*first(&events(&a, &sent, 1).await), DeliveryReceipt::Queued);

    let frame = |from: &Node| ReceiptFrame {
        thread: sent.thread.clone(),
        message: sent.message.clone(),
        from_incarnation: from.session(),
        to_incarnation: a.session(),
        receipt: DeliveryReceipt::Admitted,
    };
    assert!(
        !stranger.link.tell(&frame(&stranger)).await,
        "not the receiver"
    );
    let wrong_sender = ReceiptFrame {
        to_incarnation: SessionIncarnation::from_bytes([9; 16]),
        ..frame(&b)
    };
    assert!(
        !b.link.tell(&wrong_sender).await,
        "not this session's incarnation"
    );
    assert_eq!(
        a.store.get(&sent.attempt).unwrap().receipt,
        Some(DeliveryReceipt::Queued)
    );
    assert!(b.link.tell(&frame(&b)).await);
    assert_eq!(
        events(&a, &sent, 2).await[1].receipt,
        DeliveryReceipt::Admitted
    );
    // The clock is the sender record's own: advancing it past the horizon (the item's hour
    // and the grace) ends the observation, and nothing later is taken for it.
    a.clock.fetch_add(
        i64::try_from(3_600_000 + OBSERVE_GRACE_MS).unwrap() + 1,
        Ordering::SeqCst,
    );
    let ended = a
        .link
        .observe(&sent.attempt, 2, Duration::from_millis(1))
        .await
        .unwrap();
    assert!(ended.terminal);
}

/// The item lives an hour at the receiver, and the sender's record outlives it by a grace,
/// so that the receiver's `refused: expired`, which can only follow the item's end, still
/// reaches the record; past the grace the record has ended the observation as unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_messages_expiry_reaches_the_senders_record_within_the_grace_only() {
    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let b = Node::start(&base, 2, plain()).await;
    let sent = a
        .link
        .submit(send(&b, LocalAuthor::Writer, DeliveryIntent::Text, "held"))
        .await
        .unwrap();
    assert!(matches!(
        first(&events(&a, &sent, 1).await),
        DeliveryReceipt::Held(_)
    ));
    let expired = ReceiptFrame {
        thread: sent.thread.clone(),
        message: sent.message.clone(),
        from_incarnation: b.session(),
        to_incarnation: a.session(),
        receipt: DeliveryReceipt::Refused(RefusalReason::Expired),
    };
    // One hour and a second: the item has ended, the record has not.
    a.clock.fetch_add(3_601_000, Ordering::SeqCst);
    assert!(
        b.link.tell(&expired).await,
        "the record still takes evidence"
    );
    assert_eq!(
        events(&a, &sent, 2).await[1].receipt,
        DeliveryReceipt::Refused(RefusalReason::Expired)
    );

    // Another message, told only after the grace: the record already ended it.
    let late = a
        .link
        .submit(send(&b, LocalAuthor::Writer, DeliveryIntent::Text, "later"))
        .await
        .unwrap();
    events(&a, &late, 1).await;
    a.clock.fetch_add(
        i64::try_from(3_600_000 + OBSERVE_GRACE_MS).unwrap() + 1,
        Ordering::SeqCst,
    );
    let too_late = ReceiptFrame {
        thread: late.thread.clone(),
        message: late.message.clone(),
        ..expired
    };
    assert!(!b.link.tell(&too_late).await);
}

/// A send whose session was replaced between `submit` and the write never leaves: the
/// attempt ends as `not sent` and no content frame reaches the target. A single-threaded
/// runtime keeps the write task from running before the replacement.
#[tokio::test(flavor = "current_thread")]
async fn a_send_whose_session_was_replaced_before_the_write_is_not_sent() {
    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let reached = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reached);
    let b = Node::start(
        &base,
        2,
        Box::new(move |inbox| {
            Arc::new(Counted {
                inner: inbox,
                reached: counted,
            })
        }),
    )
    .await;
    let sent = a
        .link
        .submit(send(
            &b,
            LocalAuthor::Writer,
            DeliveryIntent::Text,
            "too late",
        ))
        .await
        .unwrap();
    // The session is replaced before the write task has had a turn.
    a.identity.replace(Some(Arc::new(Incarnation::new())));
    assert_eq!(
        first(&events(&a, &sent, 1).await),
        &DeliveryReceipt::NotSent(NotSentReason::Preflight)
    );
    assert_eq!(
        reached.load(Ordering::SeqCst),
        0,
        "no content byte was sent"
    );
}

/// A session's own newest sends: newest first, at most eight, the display ID of the target
/// and the last receipt, never a body; a wake limit names its scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recent_sends_are_the_newest_eight_with_display_ids_and_receipts() {
    use super::link::{MAX_RECENT_SENDS, RecentSend, SendKind};
    use crate::domain::models::conversation_delivery::{HeldReason, QuotaScope};

    let (_tmp, base) = base();
    let a = Node::start(&base, 1, plain()).await;
    let b = Node::start(&base, 2, plain()).await;
    assert!(a.link.recent_sends().is_empty());

    let mut sent = Vec::new();
    for n in 0..MAX_RECENT_SENDS + 1 {
        let one = a
            .link
            .submit(send(
                &b,
                LocalAuthor::Writer,
                DeliveryIntent::Text,
                &format!("SECRET-BODY-{n}"),
            ))
            .await
            .unwrap();
        events(&a, &one, 1).await;
        sent.push(one);
    }
    let recent = a.link.recent_sends();
    assert_eq!(recent.len(), MAX_RECENT_SENDS);
    assert_eq!(
        recent[0].message, sent[MAX_RECENT_SENDS].message,
        "newest first"
    );
    assert_eq!(recent[MAX_RECENT_SENDS - 1].message, sent[1].message);
    assert!(
        recent
            .iter()
            .all(|send| send.target == LocalLink::display_id(&b.selector()))
    );
    assert!(recent.iter().all(|send| send.kind == SendKind::Text));
    assert!(matches!(recent[0].receipt, Some(DeliveryReceipt::Held(_))));
    assert!(
        !format!("{recent:?}").contains("SECRET-BODY"),
        "no body in the view"
    );
    assert!(
        b.link.recent_sends().is_empty(),
        "only this session's own sends"
    );

    let parked = RecentSend {
        receipt: Some(DeliveryReceipt::Held(HeldReason::WakeLimit {
            scope: QuotaScope::Session,
            limit: 3,
            window_secs: 60,
        })),
        ..recent[0].clone()
    };
    assert_eq!(parked.limiting_scope(), Some(QuotaScope::Session));
    assert_eq!(parked.words(), "held: wake limit session 3 per 60 s");
    assert_eq!(recent[0].limiting_scope(), None);
    assert_eq!(
        RecentSend {
            receipt: None,
            ..recent[0].clone()
        }
        .words(),
        "no answer yet"
    );
}
