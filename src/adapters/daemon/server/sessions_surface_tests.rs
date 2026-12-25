//! Story 27.1 slice 3: the writer's controls over messaging between sessions, through the
//! real server and its frames, and through the real `/sessions` line parser.
//!
//! The directory of live sessions is a fake the test steers (the lister and the registry
//! have their own tests); the receiver, the writer lease, the dispatcher, the frames, the
//! parser and `/clear` are the production ones.
//!
//! Child module of `sessions_surface`, so it reaches the private registry and dispatcher of
//! `server.rs`.

use super::super::*;
use super::{Listed, ListedSession, MAX_ROWS, SessionsDirectory};
use crate::adapters::conversation::policy::{Accept, ConversationPolicy};
use crate::adapters::conversation::receiver::{
    Admission, ConversationReceiver, LocalArrival, LocalIntent, monotonic_ms,
};
use crate::adapters::daemon::attach_sessions::{SessionsLine, outcome_text, sessions_line};
use crate::adapters::daemon::protocol::{SessionAccept, SessionsAction, SessionsOutcome};
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::{
    DeliveryMode, DeliveryReceipt, GrantId, LocalPrincipal, MessageId, SessionIncarnation, ThreadId,
};
use crate::domain::models::{AppConfig, PortDimension};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use crate::domain::services::conversation_mailbox::{IngestOutcome, Startup};
use arc_swap::ArcSwap;

struct Qualified;
impl GrantAuthority for Qualified {
    fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
        Some(QualifiedGrant {
            alias: "srv".into(),
            generation: 1,
            grant: GrantId::parse("g1").unwrap(),
        })
    }
}

/// A selector whose first eight characters are `n` written four times.
fn sel(n: u8) -> String {
    format!("{n:02x}").repeat(16)
}

fn scope(n: u8) -> String {
    format!("session-{}", sel(n))
}

fn incarnation(n: u8) -> SessionIncarnation {
    SessionIncarnation::from_bytes([n; 16])
}

const OWN: u8 = 0x10;
const B: u8 = 0x20;
const C: u8 = 0x30;

#[derive(Default)]
struct FakeState {
    own: Option<String>,
    sessions: Vec<(String, bool)>,
    scopes: std::collections::HashMap<String, String>,
    incomplete: bool,
    block: bool,
}

/// The sessions around this one, as the test arranges them.
#[derive(Default)]
struct Fake {
    state: parking_lot::Mutex<FakeState>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Fake {
    fn with(sessions: &[(u8, bool)]) -> Arc<Self> {
        let fake = Arc::new(Self::default());
        {
            let mut state = fake.state.lock();
            state.own = Some(sel(OWN));
            state.sessions.push((sel(OWN), false));
            state.scopes.insert(sel(OWN), scope(OWN));
            for (n, busy) in sessions {
                state.sessions.push((sel(*n), *busy));
                state.scopes.insert(sel(*n), scope(*n));
            }
        }
        fake
    }

    fn add(&self, selector: &str, scope: &str) {
        let mut state = self.state.lock();
        state.sessions.push((selector.to_owned(), false));
        state.scopes.insert(selector.to_owned(), scope.to_owned());
    }

    fn remove(&self, selector: &str) {
        self.state.lock().sessions.retain(|(s, _)| s != selector);
    }
}

#[async_trait::async_trait]
impl SessionsDirectory for Fake {
    fn own(&self) -> Option<String> {
        self.state.lock().own.clone()
    }

    async fn list(&self) -> Listed {
        // One listing waits at the barrier, when the test asks for one.
        let block = std::mem::take(&mut self.state.lock().block);
        if block {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let state = self.state.lock();
        Listed {
            sessions: state
                .sessions
                .iter()
                .map(|(selector, busy)| ListedSession {
                    selector: selector.clone(),
                    busy: *busy,
                })
                .collect(),
            incomplete: state.incomplete,
        }
    }

    fn scope_of(&self, selector: &str) -> Option<LocalPrincipal> {
        let state = self.state.lock();
        state
            .sessions
            .iter()
            .any(|(s, _)| s == selector)
            .then(|| state.scopes.get(selector))
            .flatten()
            .and_then(|scope| LocalPrincipal::parse(scope).ok())
    }
}

fn bare_server(dir: &std::path::Path) -> Arc<AttachServer> {
    let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
        dir.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(AppConfig::default())),
        Arc::new(NoOpMemory),
        Arc::new(NoOpStorage),
        Arc::new(NoOpSecurity),
        Arc::new(NoOpPersona),
        Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        Box::new(|| {
            Err(AdapterCompositionError::UnknownAdapter {
                port: PortDimension::Tools,
                name: "no runtime in a sessions test".into(),
                available: vec![],
            })
        }),
    ));
    let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
    AttachServer::new(
        core,
        Arc::new(Mutex::new(crate::domain::models::Conversation::default())),
        domain_tx,
    )
}

/// A daemon with local sessions on: the receiver composed as the daemon composes it, bound
/// as session `OWN`, and a directory of the given live sessions.
fn daemon(
    dir: &std::path::Path,
    others: &[(u8, bool)],
) -> (Arc<AttachServer>, Arc<ConversationReceiver>, Arc<Fake>) {
    let server = bare_server(dir);
    let (receiver, _scheduler) = server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            incarnation(1),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Qualified),
        )
    });
    assert!(receiver.bind_session(LocalPrincipal::parse(scope(OWN)).unwrap()));
    let fake = Fake::with(others);
    assert!(server.bind_sessions(fake.clone()));
    (server, receiver, fake)
}

struct Attached {
    id: u64,
    mode: AttachMode,
    tier: ConnectionTier,
    rx: mpsc::Receiver<DaemonFrame>,
}

async fn attach(
    server: &AttachServer,
    id: u64,
    mode: AttachMode,
    tier: ConnectionTier,
) -> Attached {
    let (tx, rx) = mpsc::channel(16);
    server.registry.lock().await.conns.push(Conn {
        id,
        tx,
        terminal_tx: watch::channel(None).0,
        mode,
        tier,
        approval_ready: true,
    });
    Attached { id, mode, tier, rx }
}

/// The writer: connection 1, read-write, trusted-local, holding the lease.
async fn writer(server: &AttachServer) -> Attached {
    let who = attach(
        server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    who
}

async fn send(
    server: &AttachServer,
    who: &mut Attached,
    action: SessionsAction,
) -> SessionsOutcome {
    server
        .handle_client_frame_tiered(
            ClientFrame::SessionsAct { action },
            who.mode,
            who.tier,
            who.id,
        )
        .await;
    // Frames that are not the answer (the context state a `/clear` sends) are read past.
    for _ in 0..8 {
        match who.rx.try_recv() {
            Ok(DaemonFrame::SessionsResult { outcome }) => {
                assert!(
                    !matches!(who.rx.try_recv(), Ok(DaemonFrame::SessionsResult { .. })),
                    "exactly one answer"
                );
                return outcome;
            }
            Ok(_) => {}
            Err(error) => panic!("expected the sessions answer, got {error:?}"),
        }
    }
    panic!("no sessions answer among the first frames");
}

/// One line as the operator types it: the real parser, the real frame, the real server,
/// and the line the answer becomes: whether it is a refusal, the text, and whether the
/// client sent a frame at all.
async fn typed(server: &AttachServer, who: &mut Attached, line: &str) -> (bool, String, bool) {
    let (name, args) =
        crate::domain::services::slash_command::parse_slash_command(line).expect("a slash command");
    assert_eq!(name, "sessions");
    match sessions_line(args, who.mode == AttachMode::ReadOnly) {
        SessionsLine::Refused(text) => {
            assert!(who.rx.try_recv().is_err(), "nothing was sent");
            (true, text, false)
        }
        SessionsLine::Frame(ClientFrame::SessionsAct { action }) => {
            let outcome = send(server, who, action).await;
            let (refused, text) = outcome_text(&outcome);
            (refused, text, true)
        }
        SessionsLine::Frame(other) => panic!("another frame: {other:?}"),
    }
}

fn state_of(
    outcome: SessionsOutcome,
) -> (
    SessionAccept,
    Vec<(String, bool)>,
    Vec<(String, bool, bool)>,
) {
    match outcome {
        SessionsOutcome::State {
            policy,
            targets,
            sessions,
            ..
        } => (
            policy,
            targets.into_iter().map(|t| (t.selector, t.live)).collect(),
            sessions
                .into_iter()
                .map(|row| (row.selector, row.own, row.allowed))
                .collect(),
        ),
        SessionsOutcome::Refused { reason } => panic!("refused: {reason}"),
        SessionsOutcome::Sends { .. } | SessionsOutcome::AgentSends { .. } => {
            panic!("a state expected, got a sends answer")
        }
    }
}

fn refusal(outcome: &SessionsOutcome) -> &str {
    match outcome {
        SessionsOutcome::Refused { reason } => reason,
        SessionsOutcome::State { .. }
        | SessionsOutcome::Sends { .. }
        | SessionsOutcome::AgentSends { .. } => {
            panic!("expected a refusal, got {outcome:?}")
        }
    }
}

fn arrival(receiver: &ConversationReceiver, id: &str) -> LocalArrival {
    LocalArrival {
        source: LocalPrincipal::parse(scope(B)).unwrap(),
        display_id: "20202020".into(),
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(id).unwrap(),
        mode: DeliveryMode::Steer,
        source_incarnation: incarnation(B),
        destination_incarnation: receiver.incarnation(),
        body: "a message".into(),
        lifetime_ms: 60_000,
        arrived: std::time::Instant::now(),
        intent: LocalIntent::Text,
    }
}

fn receipt_of(admission: Admission) -> Option<DeliveryReceipt> {
    match admission {
        Admission::Decided(IngestOutcome::Accepted { receipt, .. }) => Some(receipt),
        _ => None,
    }
}

#[test]
fn the_frames_round_trip_with_their_camel_case_names() {
    for action in [
        SessionsAction::Status,
        SessionsAction::Policy {
            accept: SessionAccept::Refuse,
        },
        SessionsAction::AllowSend { selector: sel(B) },
        SessionsAction::WithdrawSend { selector: sel(B) },
    ] {
        let frame = ClientFrame::SessionsAct { action };
        let text = serde_json::to_string(&frame).unwrap();
        assert!(text.contains("sessionsAct"), "{text}");
        let back: ClientFrame = serde_json::from_str(&text).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), text);
    }
    let answer = DaemonFrame::SessionsResult {
        outcome: SessionsOutcome::Refused {
            reason: "no".into(),
        },
    };
    let text = serde_json::to_string(&answer).unwrap();
    assert!(text.contains("sessionsResult"), "{text}");
    assert!(matches!(
        serde_json::from_str::<DaemonFrame>(&text).unwrap(),
        DaemonFrame::SessionsResult { .. }
    ));
}

#[tokio::test]
async fn every_form_of_the_line_reads_or_changes_exactly_what_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, _fake) = daemon(dir.path(), &[(B, true), (C, false)]);
    let mut writer = writer(&server).await;

    // The read: this session's ID, the default policy, no targets, the live sessions.
    let (refused, text, sent) = typed(&server, &mut writer, "/sessions").await;
    assert!(!refused && sent, "{text}");
    assert!(text.contains("This session: 10101010."), "{text}");
    assert!(text.contains("hold (each message waits"), "{text}");
    assert!(text.contains("may write to no other session"), "{text}");
    assert!(
        text.contains("20202020 (busy)") && text.contains("30303030 (idle)"),
        "{text}"
    );
    assert!(!text.contains(&sel(B)), "the ID is shortened: {text}");

    // The policy, in each of its three words.
    for (word, expected) in [
        ("accept", Accept::Allow),
        ("refuse", Accept::Refuse),
        ("hold", Accept::Hold),
    ] {
        let (refused, text, _) =
            typed(&server, &mut writer, &format!("/sessions policy {word}")).await;
        assert!(!refused, "{text}");
        assert_eq!(receiver.session_policy(), expected, "{word}");
        assert!(text.contains(word), "{text}");
    }

    // Allow one target by a prefix of eight characters, and the state says so.
    let (refused, text, _) = typed(&server, &mut writer, "/sessions allow-send 20202020").await;
    assert!(!refused, "{text}");
    assert!(receiver.target_allowed(&LocalPrincipal::parse(scope(B)).unwrap(), incarnation(B)));
    assert!(
        !receiver.target_allowed(&LocalPrincipal::parse(scope(C)).unwrap(), incarnation(C)),
        "the other session is not allowed"
    );
    assert!(text.contains("may write to: 20202020."), "{text}");
    assert!(text.contains("20202020 (busy, allowed)"), "{text}");

    // The whole selector names the same one; allowing twice changes nothing more.
    let (refused, _, _) = typed(
        &server,
        &mut writer,
        &format!("/sessions allow-send {}", sel(C)),
    )
    .await;
    assert!(!refused);
    assert_eq!(receiver.allowed_targets().len(), 2);
    typed(
        &server,
        &mut writer,
        &format!("/sessions allow-send {}", sel(C)),
    )
    .await;
    assert_eq!(receiver.allowed_targets().len(), 2);

    // The withdrawal takes one back and only that one.
    let (refused, text, _) = typed(&server, &mut writer, "/sessions withdraw-send 20202020").await;
    assert!(
        !refused && text.contains("may write to: 30303030."),
        "{text}"
    );
    assert!(!receiver.target_allowed(&LocalPrincipal::parse(scope(B)).unwrap(), incarnation(B)));
    assert!(receiver.target_allowed(&LocalPrincipal::parse(scope(C)).unwrap(), incarnation(C)));
}

#[tokio::test]
async fn every_wrong_form_changes_nothing_and_a_wrong_id_is_refused_by_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, _fake) = daemon(dir.path(), &[(B, false)]);
    let mut writer = writer(&server).await;

    // Wrong forms never leave the client.
    for line in [
        "/sessions policy",
        "/sessions policy allow",
        "/sessions policy accept now",
        "/sessions allow-send",
        "/sessions allow-send 20202020 30303030",
        "/sessions withdraw-send",
        "/sessions list",
    ] {
        let (refused, text, sent) = typed(&server, &mut writer, line).await;
        assert!(
            refused && !sent && text.starts_with("Usage: /sessions"),
            "{line}: {text}"
        );
    }
    assert_eq!(receiver.session_policy(), Accept::Hold);
    assert!(receiver.allowed_targets().is_empty());

    // A malformed ID reaches the daemon, which refuses it without touching anything.
    let too_long = format!("/sessions allow-send {}0", sel(B));
    for line in [
        "/sessions allow-send abc",
        "/sessions allow-send 2020202",
        "/sessions allow-send zzzzzzzz",
        "/sessions allow-send 20202020\u{1b}[2J",
        too_long.as_str(),
        "/sessions withdraw-send abc",
    ] {
        let (refused, text, sent) = typed(&server, &mut writer, line).await;
        assert!(refused && sent, "{line}: {text}");
        assert!(text.contains("not a session ID"), "{line}: {text}");
        assert!(!text.chars().any(char::is_control));
    }
    assert!(receiver.allowed_targets().is_empty());
}

#[tokio::test]
async fn an_id_that_matches_two_sessions_or_none_or_this_one_is_refused_with_a_hint_to_list_again()
{
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, fake) = daemon(dir.path(), &[(B, false)]);
    let mut writer = writer(&server).await;
    let twin_a = format!("abcdef01{}", "0".repeat(24));
    let twin_b = format!("abcdef01{}", "1".repeat(24));
    fake.add(&twin_a, &scope(0x41));
    fake.add(&twin_b, &scope(0x42));

    let (refused, text, sent) = typed(&server, &mut writer, "/sessions allow-send abcdef01").await;
    assert!(
        refused && sent && text.contains("more than one session"),
        "{text}"
    );
    assert!(text.contains("/sessions"), "the hint: {text}");
    let (refused, text, _) = typed(&server, &mut writer, "/sessions allow-send 99999999").await;
    assert!(
        refused && text.contains("No live session matches"),
        "{text}"
    );
    assert!(text.contains("/sessions"), "the hint: {text}");
    assert!(receiver.allowed_targets().is_empty(), "neither was allowed");

    // More characters tell the twins apart.
    let (refused, _, _) = typed(
        &server,
        &mut writer,
        &format!("/sessions allow-send {}", &twin_a[..9]),
    )
    .await;
    assert!(!refused);
    assert_eq!(receiver.allowed_targets().len(), 1);
    assert!(receiver.target_allowed(
        &LocalPrincipal::parse(scope(0x41)).unwrap(),
        SessionIncarnation::from_bytes([
            0xab, 0xcd, 0xef, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ])
    ));

    // This session is not a target of itself.
    let (refused, text, _) = typed(&server, &mut writer, "/sessions allow-send 10101010").await;
    assert!(refused && text.contains("cannot write to itself"), "{text}");

    // A listing that may be missing sessions does not match a prefix; a whole selector,
    // which no hidden session can share, still does.
    fake.state.lock().incomplete = true;
    let (refused, text, _) = typed(&server, &mut writer, "/sessions allow-send 20202020").await;
    assert!(refused && text.contains("incomplete"), "{text}");
    let (refused, _, _) = typed(
        &server,
        &mut writer,
        &format!("/sessions allow-send {}", sel(B)),
    )
    .await;
    assert!(!refused);
    let text = typed(&server, &mut writer, "/sessions").await.1;
    assert!(text.contains("may be missing some"), "{text}");
}

#[tokio::test]
async fn a_withdrawal_names_an_allowed_target_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, _fake) = daemon(dir.path(), &[(B, false), (C, false)]);
    let mut writer = writer(&server).await;
    typed(&server, &mut writer, "/sessions allow-send 20202020").await;
    let (refused, text, _) = typed(&server, &mut writer, "/sessions withdraw-send 30303030").await;
    assert!(
        refused && text.contains("not one of the allowed targets"),
        "{text}"
    );
    assert_eq!(receiver.allowed_targets().len(), 1, "B stays allowed");
}

#[tokio::test]
async fn an_observer_may_read_but_changes_nothing_and_a_peer_tier_client_gets_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, _fake) = daemon(dir.path(), &[(B, false)]);
    let mut writer = writer(&server).await;
    let mut observer = attach(
        &server,
        2,
        AttachMode::ReadOnly,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut peer_ro = attach(&server, 3, AttachMode::ReadOnly, ConnectionTier::Peer).await;
    let mut peer_rw = attach(&server, 4, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    typed(&server, &mut writer, "/sessions allow-send 20202020").await;

    // The observer reads the state, and each change frame sent past its client is refused.
    let read = send(&server, &mut observer, SessionsAction::Status).await;
    let (policy, targets, _) = state_of(read);
    assert_eq!((policy, targets.len()), (SessionAccept::Hold, 1));
    let changes = [
        SessionsAction::Policy {
            accept: SessionAccept::Allow,
        },
        SessionsAction::AllowSend { selector: sel(B) },
        SessionsAction::WithdrawSend { selector: sel(B) },
    ];
    for change in changes.clone() {
        let outcome = send(&server, &mut observer, change).await;
        assert!(refusal(&outcome).contains("Read-only"), "{outcome:?}");
    }
    // The observer's own client does not even send it.
    let (refused, _, sent) = typed(&server, &mut observer, "/sessions policy accept").await;
    assert!(refused && !sent);

    // A Peer-tier client, read-write or not and even as the last writer, gets a refusal
    // that carries no state, for a read as for a change.
    server.last_writer_conn_id.store(4, Ordering::SeqCst);
    for who in [&mut peer_ro, &mut peer_rw] {
        for action in changes.iter().cloned().chain([SessionsAction::Status]) {
            let outcome = send(&server, who, action).await;
            assert!(refusal(&outcome).contains("own attachment"), "{outcome:?}");
            let text = serde_json::to_string(&outcome).unwrap();
            assert!(
                !text.contains(&sel(B)) && !text.contains(&sel(OWN)),
                "{text}"
            );
        }
    }

    assert_eq!(receiver.session_policy(), Accept::Hold);
    assert_eq!(receiver.allowed_targets().len(), 1, "unchanged");
}

#[tokio::test]
async fn a_writer_that_was_replaced_changes_nothing_not_even_at_the_last_moment() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, fake) = daemon(dir.path(), &[(B, false)]);
    let mut old = writer(&server).await;
    let _newer = attach(
        &server,
        2,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;

    // Replaced before it asks.
    server.last_writer_conn_id.store(2, Ordering::SeqCst);
    for change in [
        SessionsAction::Policy {
            accept: SessionAccept::Allow,
        },
        SessionsAction::AllowSend { selector: sel(B) },
    ] {
        let outcome = send(&server, &mut old, change).await;
        assert!(
            refusal(&outcome).contains("writer permission lost"),
            "{outcome:?}"
        );
    }
    assert_eq!(receiver.session_policy(), Accept::Hold);
    assert!(receiver.allowed_targets().is_empty());

    // Replaced while its allow-send waits for the listing: the lease is asked again right
    // before the change, so the change does not happen.
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    fake.state.lock().block = true;
    let act = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let mut old = old;
            send(
                &server,
                &mut old,
                SessionsAction::AllowSend { selector: sel(B) },
            )
            .await
        }
    });
    fake.entered.notified().await;
    server.last_writer_conn_id.store(2, Ordering::SeqCst);
    fake.release.notify_one();
    let outcome = act.await.unwrap();
    assert!(
        refusal(&outcome).contains("writer permission lost"),
        "{outcome:?}"
    );
    assert!(receiver.allowed_targets().is_empty(), "nothing was allowed");

    // Control: the same wait with the lease kept does allow it.
    fake.state.lock().block = true;
    let mut again = attach(
        &server,
        5,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.last_writer_conn_id.store(5, Ordering::SeqCst);
    let act = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            send(
                &server,
                &mut again,
                SessionsAction::AllowSend { selector: sel(B) },
            )
            .await
        }
    });
    fake.entered.notified().await;
    fake.release.notify_one();
    assert!(matches!(act.await.unwrap(), SessionsOutcome::State { .. }));
    assert_eq!(receiver.allowed_targets().len(), 1);
}

#[tokio::test]
async fn an_allowed_target_names_one_incarnation_and_the_state_says_when_it_was_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, fake) = daemon(dir.path(), &[(B, false)]);
    let mut writer = writer(&server).await;
    typed(&server, &mut writer, "/sessions allow-send 20202020").await;

    // B is replaced: its successor lists under a new selector and the same scope.
    fake.remove(&sel(B));
    fake.add(&sel(0x21), &scope(B));
    let (_, targets, rows) = state_of(send(&server, &mut writer, SessionsAction::Status).await);
    assert_eq!(
        targets,
        [(sel(B), false)],
        "the allowed one is not live any more"
    );
    let successor = rows.iter().find(|row| row.0 == sel(0x21)).unwrap();
    assert!(!successor.2, "the successor is not allowed");
    assert!(
        !receiver.target_allowed(&LocalPrincipal::parse(scope(B)).unwrap(), incarnation(0x21)),
        "the sender would refuse it"
    );
    let (_, text, _) = typed(&server, &mut writer, "/sessions").await;
    assert!(text.contains("20202020 (ended)"), "{text}");

    // It can be withdrawn, and the successor allowed by its own ID.
    let (refused, text, _) = typed(&server, &mut writer, "/sessions withdraw-send 20202020").await;
    assert!(
        !refused && text.contains("may write to no other session"),
        "{text}"
    );
    let (refused, _, _) = typed(&server, &mut writer, "/sessions allow-send 21212121").await;
    assert!(!refused);
    assert!(receiver.target_allowed(&LocalPrincipal::parse(scope(B)).unwrap(), incarnation(0x21)));
}

#[tokio::test]
async fn the_policy_governs_the_next_message_and_the_one_that_waits_and_refuse_is_not_undone() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, _fake) = daemon(dir.path(), &[(B, false)]);
    let mut writer = writer(&server).await;

    // Hold: the message waits for the writer.
    let held = receipt_of(receiver.admit_local(arrival(&receiver, "m1")));
    assert!(matches!(held, Some(DeliveryReceipt::Held(_))), "{held:?}");

    // Accept: the next one is queued, and the one that waits is not released by it.
    typed(&server, &mut writer, "/sessions policy accept").await;
    let queued = receipt_of(receiver.admit_local(arrival(&receiver, "m2")));
    assert_eq!(queued, Some(DeliveryReceipt::Queued));
    let before = receiver.with_mailbox(|mailbox| mailbox.principals().len());
    assert_eq!(before, 1);

    // Refuse: both that wait are refused, new ones are turned away, and a change back
    // does not bring them back.
    typed(&server, &mut writer, "/sessions policy refuse").await;
    assert!(receiver.with_mailbox(|mailbox| mailbox.principals().is_empty()));
    assert!(matches!(
        receiver.admit_local(arrival(&receiver, "m3")),
        Admission::NotAccepted
    ));
    typed(&server, &mut writer, "/sessions policy accept").await;
    assert!(
        receiver.with_mailbox(|mailbox| mailbox.principals().is_empty()),
        "nothing came back"
    );
    let after = receipt_of(receiver.admit_local(arrival(&receiver, "m4")));
    assert_eq!(
        after,
        Some(DeliveryReceipt::Queued),
        "control: new ones are taken again"
    );
}

#[tokio::test]
async fn clear_forgets_the_policy_and_the_targets() {
    let dir = tempfile::tempdir().unwrap();
    let (server, receiver, _fake) = daemon(dir.path(), &[(B, false)]);
    let mut writer = writer(&server).await;
    typed(&server, &mut writer, "/sessions policy accept").await;
    typed(&server, &mut writer, "/sessions allow-send 20202020").await;
    assert_eq!(receiver.session_policy(), Accept::Allow);

    server.clear_conversation_for_test().await;

    let (policy, targets, rows) =
        state_of(send(&server, &mut writer, SessionsAction::Status).await);
    assert_eq!(policy, SessionAccept::Hold);
    assert!(targets.is_empty(), "{targets:?}");
    assert!(rows.iter().all(|row| !row.2), "no row is allowed");
    assert!(receiver.allowed_targets().is_empty());
}

#[tokio::test]
async fn a_daemon_without_the_opt_in_says_local_sessions_are_off_and_names_the_setting() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    // A conversation may exist (a paired one); without a directory sessions are off.
    let (receiver, _scheduler) = server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            incarnation(1),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Qualified),
        )
    });
    let mut writer = writer(&server).await;
    for line in [
        "/sessions",
        "/sessions policy accept",
        "/sessions allow-send 20202020",
        "/sessions withdraw-send 20202020",
    ] {
        let (refused, text, sent) = typed(&server, &mut writer, line).await;
        assert!(refused && sent, "{line}");
        assert!(text.contains("off in this daemon"), "{text}");
        assert!(text.contains("RUSTAIN_LOCAL_SESSIONS=1"), "{text}");
    }
    assert_eq!(receiver.session_policy(), Accept::Hold);

    // No conversation at all: said as well, and nothing is composed by asking.
    let dir = tempfile::tempdir().unwrap();
    let bare = bare_server(dir.path());
    assert!(bare.bind_sessions(Fake::with(&[])));
    let mut writer = self::writer(&bare).await;
    let outcome = send(&bare, &mut writer, SessionsAction::Status).await;
    assert!(refusal(&outcome).contains("no conversation"), "{outcome:?}");
    assert!(bare.conversation_receiver().is_none());
}

#[tokio::test]
async fn the_listing_is_bounded_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _receiver, fake) = daemon(dir.path(), &[]);
    let mut writer = writer(&server).await;
    for n in 0..(MAX_ROWS as u8 + 8) {
        fake.add(&sel(0x40 + n), &scope(0x40 + n));
    }
    let SessionsOutcome::State {
        sessions,
        own,
        incomplete,
        ..
    } = send(&server, &mut writer, SessionsAction::Status).await
    else {
        panic!("a state");
    };
    assert_eq!(sessions.len(), MAX_ROWS);
    assert!(sessions[0].own, "this session's row comes first");
    assert_eq!(own, Some(sel(OWN)));
    assert!(incomplete.is_some_and(|note| note.contains("first 32")));
}
