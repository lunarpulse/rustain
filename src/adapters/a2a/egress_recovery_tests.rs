//! Story DF-18-9 — a peer that is offline at boot is recovered by the shared
//! egress, through `A2aEgress::compose_with_recovery_sleep` (the production
//! composition with only the retry timer injected). Real loopback sockets, no
//! mocked client: the fixture counts the `GET`s it actually receives.
//!
//! The timer is a hand-advanced gate, never a paused runtime clock: a paused
//! clock auto-advances under live sockets and would trip the 30 s request
//! timeout. Negative claims ("no further GET") are bounded waits of
//! [`QUIET`] on a signal that would otherwise fire.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::adapters::a2a::client::CardSlot;
use crate::adapters::a2a::error::{AnchorCause, AnchorFailure};
use crate::adapters::a2a::send::deliver_text;
use crate::adapters::a2a::test_fixtures::{
    CardAnswer, PeerFixture, Validity, leaf_issued_by, test_ca, unreachable_origin, write_pem,
};
use crate::domain::events::AppEvent;
use crate::domain::models::{
    A2aPeerSource, A2aPeerSpec, PinnedKey, PinnedKeyAlgorithm, RecipientOutcome, RedactedUrl,
    RoomEvent, TrustTier,
};
use crate::domain::ports::{RoomJournal, RoomJournalError};

use super::*;

const SETTLE: Duration = Duration::from_secs(20);
const QUIET: Duration = Duration::from_millis(300);

struct NullJournal;

#[async_trait]
impl RoomJournal for NullJournal {
    async fn record_event(&self, _event: RoomEvent) -> Result<(), RoomJournalError> {
        Ok(())
    }
}

#[async_trait]
impl crate::domain::ports::RoomJournalReader for NullJournal {
    async fn load_entries(
        &self,
    ) -> Result<Vec<crate::domain::models::JournalEntry>, RoomJournalError> {
        Ok(Vec::new())
    }

    async fn latest_seq(&self) -> Result<u64, RoomJournalError> {
        Ok(0)
    }
}

/// A retry timer advanced by the test: every `sleep` records its delay and
/// parks until a permit is released.
struct ManualSleep {
    requested: tokio::sync::Mutex<Vec<Duration>>,
    count: tokio::sync::watch::Sender<usize>,
    permits: tokio::sync::Semaphore,
    dropped: AtomicUsize,
}

struct SleepGuard<'a>(&'a AtomicUsize, bool);

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl RecoverySleep for ManualSleep {
    async fn sleep(&self, delay: Duration) {
        self.requested.lock().await.push(delay);
        self.count.send_modify(|count| *count += 1);
        let mut guard = SleepGuard(&self.dropped, false);
        self.permits.acquire().await.expect("open").forget();
        guard.1 = true;
    }
}

impl ManualSleep {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requested: tokio::sync::Mutex::new(Vec::new()),
            count: tokio::sync::watch::Sender::new(0),
            permits: tokio::sync::Semaphore::new(0),
            dropped: AtomicUsize::new(0),
        })
    }

    fn release(&self, permits: usize) {
        self.permits.add_permits(permits);
    }

    async fn delays(&self) -> Vec<Duration> {
        self.requested.lock().await.clone()
    }

    async fn wait_sleeps(&self, count: usize) {
        let mut rx = self.count.subscribe();
        tokio::time::timeout(SETTLE, rx.wait_for(|seen| *seen >= count))
            .await
            .expect("recovery timer was consulted")
            .expect("sender lives");
    }

    /// `true` when no further sleep beyond `count` is requested within [`QUIET`].
    async fn stays_at(&self, count: usize) -> bool {
        let mut rx = self.count.subscribe();
        tokio::time::timeout(QUIET, rx.wait_for(|seen| *seen > count))
            .await
            .is_err()
    }
}

fn peer(alias: &str, origin: &str) -> A2aPeerSpec {
    A2aPeerSpec::new(alias, RedactedUrl::from(origin), A2aPeerSource::Workspace)
}

fn compose(
    peers: Vec<A2aPeerSpec>,
    sleeper: &Arc<ManualSleep>,
) -> (A2aEgress, UnboundedReceiver<AppEvent>) {
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let keys = tempfile::tempdir().expect("key dir");
    let egress = A2aEgress::compose_with_recovery_sleep(
        peers,
        Default::default(),
        Arc::new(NullJournal),
        Arc::new(NullJournal),
        event_tx,
        crate::adapters::a2a::item_capability::load_item_capability_key(Ok(keys
            .path()
            .to_path_buf())),
        Arc::new(crate::domain::clock::SystemClock::default()),
        sleeper.clone(),
    )
    .expect("compose");
    (egress, event_rx)
}

fn client_of(egress: &A2aEgress, alias: &str) -> Arc<A2aClientAdapter> {
    egress
        .provider()
        .peer_bindings()
        .iter()
        .find(|(spec, _)| spec.id == alias)
        .map(|(_, client)| client.clone())
        .expect("peer is bound")
}

async fn boot_settled(egress: &A2aEgress, alias: &str) {
    tokio::time::timeout(SETTLE, client_of(egress, alias).await_settled())
        .await
        .expect("boot attempt settled");
}

async fn slot(egress: &A2aEgress, alias: &str) -> CardSlot {
    client_of(egress, alias).card_slot().await
}

/// The one catalog notification: `A2aCatalogChanged { peer_id, skill_count }`.
async fn expect_catalog(events: &mut UnboundedReceiver<AppEvent>, alias: &str, skills: usize) {
    let event = tokio::time::timeout(SETTLE, events.recv())
        .await
        .expect("a catalog notification arrives")
        .expect("channel open");
    match event {
        AppEvent::A2aCatalogChanged {
            peer_id,
            skill_count,
        } => {
            assert_eq!(peer_id, alias);
            assert_eq!(skill_count, skills);
        }
        other => panic!("expected A2aCatalogChanged, got {other:?}"),
    }
}

fn no_event(events: &mut UnboundedReceiver<AppEvent>) {
    assert!(
        events.try_recv().is_err(),
        "no catalog notification may exist"
    );
}

/// A closed channel proves no discovery task (every one holds a sender clone)
/// outlived its owner.
async fn expect_all_senders_gone(events: &mut UnboundedReceiver<AppEvent>) {
    let next = tokio::time::timeout(SETTLE, events.recv())
        .await
        .expect("tasks ended");
    assert!(next.is_none(), "a task survived its owner: {next:?}");
}

/// One ordinary operator send through the production send path.
async fn send(egress: &A2aEgress, alias: &str) -> RecipientOutcome {
    deliver_text(egress.runtime(), alias, "df189 body", None, None).await
}

/// The operator-visible refusal for a peer whose card is not usable.
fn assert_refused(outcome: &RecipientOutcome) {
    match outcome {
        RecipientOutcome::Unreachable { cause: Some(cause) } => {
            assert!(cause.as_str().contains("not cached"), "{}", cause.as_str());
        }
        other => panic!("expected an operator-visible refusal, got {other:?}"),
    }
}

/// Every discovery request the fixture saw was anonymous: no credential header
/// of any kind (including `Authorization`), no sentinel value, an empty body.
async fn assert_discovery_anonymous(fixture: &PeerFixture, sentinel: Option<&str>) {
    let gets: Vec<_> = fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.method == "GET")
        .collect();
    assert!(
        !gets.is_empty(),
        "control: discovery requests were recorded"
    );
    for request in gets {
        assert!(!request.head.contains("authorization"), "{}", request.head);
        assert!(!request.head.contains("x-api-key"), "{}", request.head);
        assert!(
            !request.head.contains("transfer-encoding"),
            "a chunked discovery body would hide behind the empty-body check: {}",
            request.head
        );
        if let Some(sentinel) = sentinel {
            // The fixture lowercases the whole request head, values included.
            assert!(
                !request.head.contains(&sentinel.to_ascii_lowercase()),
                "{}",
                request.head
            );
        }
        assert!(request.body.is_empty(), "discovery carries no body");
    }
}

/// Positive control: the same credential does ride an RPC POST, so its absence
/// from every discovery GET is a property of discovery, not of a missing key.
async fn assert_credential_rides_posts_only(
    egress: &A2aEgress,
    fixture: &PeerFixture,
    sentinel: &str,
) {
    send(egress, "pa").await;
    assert_eq!(fixture.api_keys_seen().await, vec![sentinel.to_owned()]);
}

/// Captures this thread's tracing output (spawned tasks of a current-thread
/// test runtime included).
#[derive(Clone)]
struct LogBuffer {
    tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>>>,
}

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let _ = self.tx.send(bytes.to_vec());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LogBuffer {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let buffer = Self {
            tx,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
        };
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(buffer.clone())
                .finish(),
        );
        (buffer, guard)
    }

    /// Everything logged since the previous call.
    async fn text(&self) -> String {
        let mut rx = self.rx.lock().await;
        let mut out = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            out.extend_from_slice(&chunk);
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// AC2 — the capped schedule, one GET per due time, no catch-up, then one
/// notification and silence (AC3). Mutant: remove the retry.
#[tokio::test]
async fn df189_retries_follow_the_capped_schedule_then_stop_after_one_notification() {
    let fixture = PeerFixture::plaintext().await;
    fixture.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &fixture.origin)], &sleeper);
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;
    assert_eq!(fixture.card_gets(), 1);

    let secs = |s: u64| Duration::from_secs(s);
    let expected = [1, 2, 4, 8, 16, 32, 60, 60, 60].map(secs);
    for step in 1..expected.len() {
        // Surplus permits must not cause a burst: one release, one attempt.
        sleeper.release(1);
        sleeper.wait_sleeps(step + 1).await;
        assert_eq!(
            fixture.card_gets(),
            step + 1,
            "exactly one GET per due time"
        );
    }
    assert_eq!(sleeper.delays().await, expected);
    no_event(&mut events);

    fixture.answer_card(CardAnswer::Served).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
    assert!(matches!(slot(&egress, "pa").await, CardSlot::Ready(..)));
    let gets = fixture.card_gets();
    sleeper.release(5);
    assert!(
        sleeper.stays_at(expected.len()).await,
        "no timer is consulted after success"
    );
    assert_eq!(fixture.card_gets(), gets, "no GET after success");
    no_event(&mut events);
}

/// A peer that answers at boot is never retried and notifies once.
#[tokio::test]
async fn df189_boot_success_is_one_notification_and_no_retry() {
    let fixture = PeerFixture::plaintext().await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &fixture.origin)], &sleeper);
    expect_catalog(&mut events, "pa", 1).await;
    boot_settled(&egress, "pa").await;
    sleeper.release(3);
    assert!(sleeper.stays_at(0).await);
    assert_eq!(fixture.card_gets(), 1);
    no_event(&mut events);
}

/// AC1 — a peer that starts after the daemon becomes ready without a restart.
#[tokio::test]
async fn df189_a_peer_started_after_compose_becomes_ready() {
    let origin = unreachable_origin("http").await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("late", &origin)], &sleeper);
    boot_settled(&egress, "late").await;
    assert!(matches!(slot(&egress, "late").await, CardSlot::Unavailable));
    sleeper.wait_sleeps(1).await;

    let fixture = PeerFixture::plaintext_at(&origin).await;
    sleeper.release(1);
    expect_catalog(&mut events, "late", 1).await;
    assert_eq!(fixture.card_gets(), 1);
    assert!(matches!(slot(&egress, "late").await, CardSlot::Ready(..)));
}

/// AC2 — one request in flight per peer; another peer recovers meanwhile.
/// Mutant: remove single-flight (spawn the attempt without awaiting it).
#[tokio::test]
async fn df189_a_held_request_is_never_overlapped_and_other_peers_recover() {
    let held = PeerFixture::plaintext().await;
    let free = PeerFixture::plaintext().await;
    held.answer_card(CardAnswer::Status(503)).await;
    free.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("held", &held.origin), peer("free", &free.origin)],
        &sleeper,
    );
    boot_settled(&egress, "held").await;
    boot_settled(&egress, "free").await;
    sleeper.wait_sleeps(2).await;

    held.gate_cards(false);
    held.answer_card(CardAnswer::Served).await;
    free.answer_card(CardAnswer::Served).await;
    sleeper.release(2);
    expect_catalog(&mut events, "free", 1).await;
    held.wait_card_gets(2).await;

    // Ordinary sends while the recovery GET is held are refused and neither
    // trigger a GET of their own nor reach the peer.
    let (first, second) = tokio::join!(send(&egress, "held"), send(&egress, "held"));
    assert_refused(&first);
    assert_refused(&second);
    assert_eq!(held.card_gets(), 2);
    assert!(held.posts().await.is_empty());

    // Several due times pass while the request is held.
    sleeper.release(6);
    assert!(
        sleeper.stays_at(2).await,
        "no timer while a request is held"
    );
    tokio::time::timeout(QUIET, held.wait_card_gets(3))
        .await
        .expect_err("a held peer never has two requests in flight");
    assert_eq!(held.card_gets(), 2);

    held.gate_cards(true);
    expect_catalog(&mut events, "held", 1).await;
}

/// AC3 — dropping the last owner cancels a task waiting out its delay.
#[tokio::test]
async fn df189_dropping_the_owner_cancels_a_waiting_retry() {
    let fixture = PeerFixture::plaintext().await;
    fixture.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &fixture.origin)], &sleeper);
    sleeper.wait_sleeps(1).await;
    drop(egress);
    expect_all_senders_gone(&mut events).await;
    assert_eq!(sleeper.dropped.load(Ordering::SeqCst), 1);
    sleeper.release(2);
    assert_eq!(fixture.card_gets(), 1, "no GET after shutdown");
}

/// AC3 — dropping the last owner cancels a task holding a request.
#[tokio::test]
async fn df189_dropping_the_owner_cancels_a_held_retry() {
    let fixture = PeerFixture::plaintext().await;
    fixture.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &fixture.origin)], &sleeper);
    sleeper.wait_sleeps(1).await;
    fixture.gate_cards(false);
    fixture.answer_card(CardAnswer::Served).await;
    sleeper.release(1);
    fixture.wait_card_gets(2).await;
    drop(egress);
    expect_all_senders_gone(&mut events).await;
    fixture.gate_cards(true);
    sleeper.release(2);
    assert!(sleeper.stays_at(1).await);
    assert_eq!(fixture.card_gets(), 2);
}

/// AC4 — a redirect to another origin is never dialled; a same-origin one is.
/// Mutant: remove the origin check.
#[tokio::test]
async fn df189_recovery_never_dials_another_origin_on_redirect() {
    // A credential that really exists in this process without mutating the
    // environment: the peer's `auth` names `PATH`. The positive control below
    // shows a POST does carry it, so its absence from discovery is meaningful.
    const KEY_VAR: &str = "PATH";
    let sentinel = crate::infrastructure::utils::env_var_trimmed(KEY_VAR).expect("PATH is set");
    let sentinel = sentinel.as_str();
    let a = PeerFixture::plaintext().await;
    let b = PeerFixture::plaintext().await;
    a.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("pa", &a.origin).with_auth(Some(KEY_VAR.to_owned()))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    a.answer_card(CardAnswer::Redirect(format!(
        "{}/.well-known/agent-card.json",
        b.origin
    )))
    .await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert_eq!(b.card_gets(), 0);
    assert_eq!(
        b.accepted_connections(),
        0,
        "the other origin is not dialled"
    );
    assert!(!matches!(slot(&egress, "pa").await, CardSlot::Ready(..)));
    no_event(&mut events);

    a.answer_card(CardAnswer::Redirect(format!("{}/moved-card", a.origin)))
        .await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
    assert_eq!(b.accepted_connections(), 0);
    assert_discovery_anonymous(&a, Some(sentinel)).await;
    assert_credential_rides_posts_only(&egress, &a, sentinel).await;
}

/// AC4 — a recovered card selecting an RPC endpoint on another origin is not
/// published; the same-origin one is.
#[tokio::test]
async fn df189_recovery_refuses_a_card_selecting_another_origin_endpoint() {
    // A credential that really exists in this process without mutating the
    // environment: the peer's `auth` names `PATH`. The positive control below
    // shows a POST does carry it, so its absence from discovery is meaningful.
    const KEY_VAR: &str = "PATH";
    let sentinel = crate::infrastructure::utils::env_var_trimmed(KEY_VAR).expect("PATH is set");
    let sentinel = sentinel.as_str();
    let a = PeerFixture::plaintext().await;
    let b = PeerFixture::plaintext().await;
    a.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("pa", &a.origin).with_auth(Some(KEY_VAR.to_owned()))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    a.answer_card(CardAnswer::Served).await;
    a.serve_endpoint(&format!("{}/", b.origin)).await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert!(client_of(&egress, "pa").ready_card().await.is_none());
    assert_eq!((b.card_gets(), b.accepted_connections()), (0, 0));
    no_event(&mut events);

    a.serve_endpoint(&format!("{}/", a.origin)).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
    assert_discovery_anonymous(&a, Some(sentinel)).await;
    assert_credential_rides_posts_only(&egress, &a, sentinel).await;
    assert_eq!(b.accepted_connections(), 0);
}

fn card_for(origin: &str) -> serde_json::Value {
    serde_json::json!({
        "name": "Signed Peer",
        "url": format!("{origin}/"),
        "preferredTransport": "JSONRPC",
        "skills": [{ "id": "scan", "name": "Scan" }],
    })
}

fn sign(mut card: serde_json::Value, key: &SigningKey) -> serde_json::Value {
    let protected = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&serde_json::json!({ "alg": "EdDSA", "kid": "df189" })).unwrap(),
    );
    let payload = URL_SAFE_NO_PAD.encode(serde_jcs::to_vec(&card).unwrap());
    let signature = key.sign(format!("{protected}.{payload}").as_bytes());
    card.as_object_mut().unwrap().insert(
        "signatures".to_owned(),
        serde_json::json!([{
            "protected": protected,
            "signature": URL_SAFE_NO_PAD.encode(signature.to_bytes()),
        }]),
    );
    card
}

/// AC5 — every refused card stays unusable and silent; the correctly signed
/// card then recovers as `Verified`. Mutant: remove the pin gate.
#[tokio::test]
async fn df189_recovery_keeps_refusing_cards_the_pin_rejects() {
    let pinned = SigningKey::from_bytes(&[7u8; 32]);
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let fixture = PeerFixture::plaintext().await;
    fixture.answer_card(CardAnswer::Status(503)).await;
    let pin = PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        URL_SAFE_NO_PAD.encode(pinned.verifying_key().to_bytes()),
        None,
    );
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("pa", &fixture.origin).with_pinned_key(Some(pin))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    let unsigned = card_for(&fixture.origin);
    let mut tampered = sign(card_for(&fixture.origin), &pinned);
    tampered["name"] = serde_json::json!("Tampered");
    let wrong_key = sign(card_for(&fixture.origin), &other);
    for (round, body) in [unsigned, tampered, wrong_key].into_iter().enumerate() {
        fixture.answer_card(CardAnswer::Raw(body.to_string())).await;
        sleeper.release(1);
        sleeper.wait_sleeps(round + 2).await;
        assert!(client_of(&egress, "pa").ready_card().await.is_none());
        no_event(&mut events);
        assert_refused(&send(&egress, "pa").await);
        assert!(
            fixture.posts().await.is_empty(),
            "no POST for a refused card"
        );
    }

    let good = sign(card_for(&fixture.origin), &pinned);
    fixture.answer_card(CardAnswer::Raw(good.to_string())).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
    let (_, trust) = client_of(&egress, "pa").ready_card().await.expect("ready");
    assert_eq!(trust, TrustTier::Verified);
    let outcome = send(&egress, "pa").await;
    // The fixture peer completes the task without an item: accepted, not refused.
    assert!(
        matches!(outcome, RecipientOutcome::AcceptedWithoutItem),
        "{outcome:?}"
    );
    assert_eq!(fixture.posts().await.len(), 1);
}

/// AC5 — a mismatching TLS leaf keeps its anchor refusal across retries; a
/// matching leaf under the same configured CA recovers.
#[tokio::test]
async fn df189_recovery_keeps_the_tls_anchor_refusal_until_a_matching_leaf() {
    let ca = test_ca("df189 anchor CA", Validity::Current);
    let stranger = test_ca("df189 stranger CA", Validity::Current);
    let bad = leaf_issued_by(&stranger, "df189 bad leaf", "localhost", Validity::Current);
    let good = leaf_issued_by(&ca, "df189 good leaf", "localhost", Validity::Current);
    let dir = tempfile::tempdir().unwrap();
    let anchor = write_pem(dir.path(), "anchor.pem", &ca.anchor_pem);
    let fixture = PeerFixture::tls(&bad).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("pa", &fixture.origin).with_ca_cert(Some(anchor))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert!(matches!(
        slot(&egress, "pa").await,
        CardSlot::AnchorRefused(AnchorCause::Validation(AnchorFailure::Mismatch))
    ));
    no_event(&mut events);

    fixture.rotate(&good).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
}

/// A locally unloadable anchor cannot recover: zero connections, no timer.
#[tokio::test]
async fn df189_an_unloadable_anchor_issues_no_requests_and_no_retries() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.pem");
    let fixture = PeerFixture::plaintext().await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("pa", &fixture.origin).with_ca_cert(Some(missing))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.release(2);
    assert!(sleeper.stays_at(0).await);
    assert_eq!(fixture.accepted_connections(), 0);
    assert!(matches!(
        slot(&egress, "pa").await,
        CardSlot::AnchorRefused(AnchorCause::Unloadable { .. })
    ));
    no_event(&mut events);
}

/// S1 — userinfo is a credential (reqwest sends it as `Authorization: Basic`):
/// a redirect or endpoint carrying it is refused before any request is built.
#[tokio::test]
async fn df189_recovery_refuses_urls_carrying_userinfo() {
    let a = PeerFixture::plaintext().await;
    a.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &a.origin)], &sleeper);
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    let with_userinfo = a.origin.replacen("://", "://operator:hunter2@", 1);
    a.answer_card(CardAnswer::Redirect(format!("{with_userinfo}/moved-card")))
        .await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert_eq!(a.card_gets(), 2, "the userinfo hop is never dialled");
    assert!(client_of(&egress, "pa").ready_card().await.is_none());
    no_event(&mut events);

    a.answer_card(CardAnswer::Served).await;
    a.serve_endpoint(&format!("{with_userinfo}/")).await;
    sleeper.release(1);
    sleeper.wait_sleeps(3).await;
    assert!(client_of(&egress, "pa").ready_card().await.is_none());
    no_event(&mut events);

    a.serve_endpoint(&format!("{}/", a.origin)).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
    assert_discovery_anonymous(&a, Some("hunter2")).await;
}

/// An opted-in peer whose card selects (through the legacy declaration) an
/// endpoint with userinfo is never published, at boot or in recovery. The
/// selection helper already refuses such a URL, so the card must be rejected
/// before that refusal is stored. Mutant: publish the card with the stored
/// refusal (drop the userinfo check on the raw selection).
#[tokio::test]
async fn df189_an_opted_in_peer_card_selecting_userinfo_is_never_published() {
    let a = PeerFixture::plaintext().await;
    let with_userinfo = a.origin.replacen("://", "://operator:hunter2@", 1);
    a.serve_endpoint(&format!("{with_userinfo}/")).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &a.origin).with_allow_v1(true)], &sleeper);
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;
    assert!(
        client_of(&egress, "pa").ready_card().await.is_none(),
        "boot: the credential-bearing selection is not published"
    );
    no_event(&mut events);

    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert!(
        client_of(&egress, "pa").ready_card().await.is_none(),
        "recovery: still not published, and still retrying"
    );
    no_event(&mut events);

    a.serve_endpoint(&format!("{}/", a.origin)).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
}

/// Recovery confines an opted-in, unpinned peer's selected endpoint to the
/// configured origin by rejecting the card (so recovery keeps retrying), not by
/// publishing it with a stored refusal that ends recovery. Mutant: run the
/// unverified-origin refusal before the confinement check.
#[tokio::test]
async fn df189_recovery_rejects_an_opted_in_unverified_card_selecting_another_origin() {
    let a = PeerFixture::plaintext().await;
    let b = PeerFixture::plaintext().await;
    a.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(vec![peer("pa", &a.origin).with_allow_v1(true)], &sleeper);
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    a.answer_card(CardAnswer::Served).await;
    a.serve_endpoint(&format!("{}/", b.origin)).await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert!(
        client_of(&egress, "pa").ready_card().await.is_none(),
        "the off-origin card is rejected, not published with a refusal"
    );
    assert_eq!((b.card_gets(), b.accepted_connections()), (0, 0));
    no_event(&mut events);

    a.serve_endpoint(&format!("{}/", a.origin)).await;
    sleeper.release(1);
    expect_catalog(&mut events, "pa", 1).await;
}

/// S2 — signature work is bounded before any entry is verified: a card with
/// a thousand entries is refused outright, and stays refused by recovery.
#[tokio::test]
async fn df189_recovery_refuses_a_card_with_unbounded_signatures() {
    let pinned = SigningKey::from_bytes(&[7u8; 32]);
    let pin = PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        URL_SAFE_NO_PAD.encode(pinned.verifying_key().to_bytes()),
        None,
    );
    let fixture = PeerFixture::plaintext().await;
    fixture.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![peer("pa", &fixture.origin).with_pinned_key(Some(pin.clone()))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","kid":"df189"}"#);
    let entry = serde_json::json!({
        "protected": header,
        "signature": URL_SAFE_NO_PAD.encode([0u8; 64]),
    });
    let mut card = card_for(&fixture.origin);
    card["signatures"] = serde_json::Value::Array(vec![entry; 1000]);
    let body = card.to_string();
    assert!(matches!(
        crate::adapters::a2a::jws::verify_card(&body, &pin),
        Err(crate::adapters::a2a::error::A2aError::TooManySignatures { .. })
    ));
    fixture.answer_card(CardAnswer::Raw(body)).await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    assert!(client_of(&egress, "pa").ready_card().await.is_none());
    no_event(&mut events);
    assert_refused(&send(&egress, "pa").await);
}

/// S3 — retry logs carry a fixed category, never the peer's own text.
#[tokio::test]
async fn df189_retry_logs_a_category_not_peer_controlled_text() {
    let (logs, _guard) = LogBuffer::capture();
    let pinned = SigningKey::from_bytes(&[7u8; 32]);
    let pin = PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        URL_SAFE_NO_PAD.encode(pinned.verifying_key().to_bytes()),
        None,
    );
    let fixture = PeerFixture::plaintext().await;
    fixture.answer_card(CardAnswer::Status(503)).await;
    let sleeper = ManualSleep::new();
    let (egress, _events) = compose(
        vec![peer("pa", &fixture.origin).with_pinned_key(Some(pin))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;

    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"df189-peer-sentinel-alg","kid":"k"}"#);
    let mut card = card_for(&fixture.origin);
    card["signatures"] = serde_json::json!([{
        "protected": header,
        "signature": URL_SAFE_NO_PAD.encode([0u8; 64]),
    }]);
    fixture.answer_card(CardAnswer::Raw(card.to_string())).await;
    sleeper.release(1);
    sleeper.wait_sleeps(2).await;
    let text = logs.text().await;
    assert!(text.contains("card-signature"), "control: {text}");
    assert!(!text.contains("df189-peer-sentinel-alg"), "{text}");
}

/// C7 — a terminal (unloadable) anchor is not described as retrying.
#[tokio::test]
async fn df189_an_unloadable_anchor_is_logged_as_terminal() {
    let (logs, _guard) = LogBuffer::capture();
    let dir = tempfile::tempdir().unwrap();
    let fixture = PeerFixture::plaintext().await;
    let sleeper = ManualSleep::new();
    let (egress, _events) = compose(
        vec![peer("pa", &fixture.origin).with_ca_cert(Some(dir.path().join("absent.pem")))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    assert!(sleeper.stays_at(0).await);
    let text = logs.text().await;
    assert!(
        text.contains("repair the configured anchor and restart"),
        "{text}"
    );
    assert!(!text.contains("retrying in the background"), "{text}");
}

/// S4 — the BOOT path refuses credential-bearing URLs too: a redirect hop
/// with userinfo is never dialled, and a card selecting such an endpoint is
/// never published.
#[tokio::test]
async fn df189_boot_discovery_refuses_userinfo_redirects_and_endpoints() {
    let target = PeerFixture::plaintext().await;
    let with_userinfo = target.origin.replacen("://", "://operator:hunter2@", 1);

    let redirecting = PeerFixture::plaintext().await;
    redirecting
        .answer_card(CardAnswer::Redirect(format!("{with_userinfo}/moved-card")))
        .await;
    let selecting = PeerFixture::plaintext().await;
    selecting.serve_endpoint(&format!("{with_userinfo}/")).await;
    let sleeper = ManualSleep::new();
    let (egress, mut events) = compose(
        vec![
            peer("redirect", &redirecting.origin),
            peer("endpoint", &selecting.origin),
        ],
        &sleeper,
    );
    boot_settled(&egress, "redirect").await;
    boot_settled(&egress, "endpoint").await;
    for alias in ["redirect", "endpoint"] {
        assert!(client_of(&egress, alias).ready_card().await.is_none());
    }
    no_event(&mut events);
    assert_eq!(
        (target.card_gets(), target.accepted_connections()),
        (0, 0),
        "the credential-bearing destination received no request"
    );
    assert!(target.requests().await.is_empty());
}

/// S5 — the first (boot) failure logs a category too, not the peer's text.
#[tokio::test]
async fn df189_first_failure_logs_a_category_not_peer_controlled_text() {
    let (logs, _guard) = LogBuffer::capture();
    let pinned = SigningKey::from_bytes(&[7u8; 32]);
    let pin = PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        URL_SAFE_NO_PAD.encode(pinned.verifying_key().to_bytes()),
        None,
    );
    let fixture = PeerFixture::plaintext().await;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"df189-boot-sentinel-alg","kid":"k"}"#);
    let mut card = card_for(&fixture.origin);
    card["signatures"] = serde_json::json!([{
        "protected": header,
        "signature": URL_SAFE_NO_PAD.encode([0u8; 64]),
    }]);
    fixture.answer_card(CardAnswer::Raw(card.to_string())).await;
    let sleeper = ManualSleep::new();
    let (egress, _events) = compose(
        vec![peer("pa", &fixture.origin).with_pinned_key(Some(pin))],
        &sleeper,
    );
    boot_settled(&egress, "pa").await;
    sleeper.wait_sleeps(1).await;
    let text = logs.text().await;
    assert!(text.contains("card-signature"), "control: {text}");
    assert!(!text.contains("df189-boot-sentinel-alg"), "{text}");
}
