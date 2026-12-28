//! Story 28.6, witnesses W1 and W2: the request boundary of a room-bound session, through the
//! product's own doors. A room is made with `RoomHost::create` (a profile-8 room), a session is
//! bound to it, and every request goes through `room_dispatch::open` to a counting endpoint
//! that stands for the serving provider. The observation is the endpoint's own request log, the
//! private reservation journal and the signed record, never a call into the inner account alone.
//!
//! W2 kills a real child process after the endpoint admitted a request and before anything was
//! settled, then restarts the same data directory twice.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use rustain::adapters::shared_room::{Budget, Dimension, NewRoom, RoomAction, RoomHost, RoomId};
use rustain::domain::clock::MockClock;
use rustain::domain::errors::ProviderError;
use rustain::domain::models::conversation_delivery::WriterLease;
use rustain::domain::models::pricing::PricingConfig;
use rustain::domain::models::provider::ModelDescriptor;
use rustain::domain::models::usage::UsageInfo;
use rustain::domain::models::{
    AppConfig, CompletionOptions, Message, MessageRole, StreamChunk, TurnOrigin,
};
use rustain::domain::ports::{ProbeOutcome, StreamingProvider};
use rustain::infrastructure::runtime::room_dispatch::{
    RoomDispatch, RoomScope, RoomStop, RoomWork, current, open, scope_for, scoped, with_cause,
};
use tokio::sync::Notify;

const SESSION: &str = "session-kira";
const CHILD_DIR: &str = "RUSTAIN_W2_CHILD_DIR";

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

fn money(micros: u64) -> Budget {
    Budget {
        tokens: None,
        cost_micros: Some(micros),
    }
}

fn store_identity(data: &Path) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

/// The price the room's money limit is counted at: `p/m` costs half a micro-dollar a token.
fn priced() -> HashMap<String, PricingConfig> {
    let rate = PricingConfig {
        input_per_million: 0.5,
        output_per_million: 0.5,
        cache_creation_per_million: None,
        cache_read_per_million: None,
        reasoning_per_million: None,
    };
    // The serving route of the endpoint, and the route the room's create door checks.
    HashMap::from([
        ("p/m".to_owned(), rate.clone()),
        ("anthropic/m".to_owned(), rate),
    ])
}

fn host_over(data: &Path) -> Arc<RoomHost> {
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    config.rooms.operator = Some("Kira".to_owned());
    config.pricing = priced();
    config.model = "m".to_owned();
    Arc::new(RoomHost::new(
        data.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ))
}

/// A host and a room made through the product's create door, bound to [`SESSION`].
fn rig(room_budget: Budget, own_limit: Budget) -> (tempfile::TempDir, Arc<RoomHost>, RoomId) {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path());
    let host = host_over(data.path());
    let view = host
        .create(
            &WriterLease::authenticated(1),
            NewRoom {
                session: SESSION.to_owned(),
                name: "Spend room".to_owned(),
                topic: "keep count".to_owned(),
                budget: room_budget,
                own_limit,
            },
        )
        .expect("the room is made");
    assert_eq!(view.version, 8, "a new room meters spend");
    (data, host, view.room)
}

/// The serving endpoint: counts what reaches it. With `hold`, an admitted request waits there
/// until released, which is the stream-open barrier of the witnesses.
struct Endpoint {
    requests: AtomicUsize,
    usage: Option<UsageInfo>,
    refuse: bool,
    hold: bool,
    arrived: Notify,
    release: Notify,
}

impl Endpoint {
    fn new(usage: Option<UsageInfo>, refuse: bool, hold: bool) -> Arc<Self> {
        Arc::new(Self {
            requests: AtomicUsize::new(0),
            usage,
            refuse,
            hold,
            arrived: Notify::new(),
            release: Notify::new(),
        })
    }

    fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StreamingProvider for Endpoint {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.hold {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        if self.refuse {
            return Err(ProviderError::Other("refused".to_owned()));
        }
        let mut chunks = vec![StreamChunk::Text {
            content: "hi".to_owned(),
            parent_tool_use_id: None,
        }];
        if let Some(usage) = &self.usage {
            chunks.push(StreamChunk::Usage {
                usage: usage.clone(),
                session_id: None,
            });
        }
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "p".to_owned()
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        Vec::new()
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
        Ok(ProbeOutcome {
            latency: Duration::ZERO,
        })
    }
}

fn observed(input: u32, output: u32) -> UsageInfo {
    UsageInfo {
        input_tokens: input,
        output_tokens: output,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
        reasoning_tokens: None,
        counters_observed: true,
    }
}

fn message() -> Vec<Message> {
    vec![Message {
        role: MessageRole::User,
        content: "go".to_owned(),
        images: vec![],
        tool_results: vec![],
        tool_uses: vec![],
        context_prefix: None,
        reasoning_content: None,
        provider_replay: vec![],
    }]
}

fn options(model: &str, max_tokens: u32) -> CompletionOptions {
    CompletionOptions {
        reasoning: Default::default(),
        session_id: None,
        model: model.to_owned(),
        max_tokens,
        system_prompt: "s".to_owned(),
        temperature: None,
        tools: Vec::new(),
    }
}

fn scope(host: &Arc<RoomHost>, session: &str, work: RoomWork) -> RoomScope {
    RoomScope {
        dispatch: RoomDispatch::new(Arc::clone(host), session.to_owned()),
        work,
    }
}

/// One request under `scope`, drained to its end. `Err` is the sentence the operator reads
/// when the request was not admitted.
async fn call(
    scope: &RoomScope,
    endpoint: &Arc<Endpoint>,
    model: &str,
    max_tokens: u32,
) -> Result<(), String> {
    let mut stream = scoped(
        Some(scope.clone()),
        open(endpoint.as_ref(), message(), options(model, max_tokens)),
    )
    .await
    .map_err(|error| error.to_string())?;
    while stream.next().await.is_some() {}
    Ok(())
}

/// The barrier after a settlement: the host's own publication of the new cumulative total has
/// reached the room. It runs off the request path, so this watches the account until nothing of
/// it is unreported.
async fn reported(host: &RoomHost) {
    let gate = host
        .room_gate(SESSION)
        .expect("reads")
        .expect("a metered room");
    tokio::time::timeout(Duration::from_secs(30), async {
        while gate.account.unpublished().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the settlement is reported");
}

fn settled_tokens(host: &RoomHost) -> u64 {
    host.room_gate(SESSION)
        .expect("reads")
        .expect("a metered room")
        .account
        .reading()
        .settled
        .tokens
}

fn reports_of(host: &RoomHost, room: &RoomId) -> Vec<(u64, Option<u64>)> {
    host.read_room(room, |store| {
        store
            .projected()
            .room_spend()
            .reports()
            .iter()
            .map(|report| (report.tokens, report.cost_micros))
            .collect()
    })
    .expect("the room reads")
}

fn entries(host: &RoomHost, room: &RoomId) -> usize {
    host.read_room(room, |store| store.set().len())
        .expect("the room reads")
}

fn an_entry() -> rustain::adapters::shared_room::EntryHash {
    rustain::adapters::shared_room::EntryHash::from_hash(
        rustain::adapters::shared_room::Hash32::of(b"a naming"),
    )
}

// ── W1: own allowance ────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn w1_an_identical_direct_call_reaches_the_endpoint_once_then_never() {
    let (_data, host, room) = rig(tokens(1_000_000), tokens(5_000));
    let endpoint = Endpoint::new(None, false, false);
    let direct = scope(&host, SESSION, RoomWork::Operator);

    call(&direct, &endpoint, "m", 4_000)
        .await
        .expect("the first call fits");
    assert_eq!(endpoint.count(), 1);

    let refused = call(&direct, &endpoint, "m", 4_000)
        .await
        .expect_err("the limit is spent");
    assert_eq!(refused, RoomStop::OwnLimit(Dimension::Tokens).words());
    assert_eq!(
        endpoint.count(),
        1,
        "a refusal is an empty request log, not an absent receipt"
    );
    assert!(settled_tokens(&host) >= 4_000);
    reported(&host).await;
    assert_eq!(
        reports_of(&host, &room).len(),
        1,
        "the settlement reached the room as one signed total"
    );
}

#[tokio::test]
async fn w1_every_kind_of_work_stops_at_the_limit_and_a_spawned_child_inherits_the_gate() {
    let (_data, host, _room) = rig(tokens(1_000_000), tokens(5_000));
    let endpoint = Endpoint::new(None, false, false);
    call(
        &scope(&host, SESSION, RoomWork::Operator),
        &endpoint,
        "m",
        4_990,
    )
    .await
    .expect("spends nearly all of it");
    assert_eq!(endpoint.count(), 1);

    let naming = an_entry();
    for work in [
        RoomWork::Operator,
        RoomWork::Named(naming),
        RoomWork::HeldItem(naming),
        RoomWork::Unattributed,
    ] {
        let refused = call(&scope(&host, SESSION, work), &endpoint, "m", 4_500)
            .await
            .expect_err("at its limit");
        assert!(
            refused == RoomStop::OwnLimit(Dimension::Tokens).words()
                || refused == RoomStop::RoomStopped.words(),
            "{refused}"
        );
    }

    // A child and a grandchild are spawned with the scope handed to them by value: a task-local
    // does not cross a spawn, and a child that lost it would be sent unmetered.
    let held = scope(&host, SESSION, RoomWork::Named(naming));
    let (child, grandchild) = scoped(Some(held), async {
        let inherited = current().expect("the scope is in force");
        let endpoint = Arc::clone(&endpoint);
        tokio::spawn(scoped(Some(inherited.clone()), {
            let endpoint = Arc::clone(&endpoint);
            async move {
                let near = call(&current().expect("child scope"), &endpoint, "m", 4_500).await;
                let deeper =
                        tokio::spawn(scoped(current(), {
                            let endpoint = Arc::clone(&endpoint);
                            async move {
                                call(&current().expect("grandchild"), &endpoint, "m", 4_500).await
                            }
                        }))
                        .await
                        .expect("the grandchild runs");
                (near, deeper)
            }
        }))
        .await
        .expect("the child runs")
    })
    .await;
    assert!(child.is_err() && grandchild.is_err());

    // A retry of a request that was refused is refused again, and an auxiliary request (one
    // that names another session id in its own options) is judged by the scope, not its label.
    for _ in 0..2 {
        call(
            &scope(&host, SESSION, RoomWork::Operator),
            &endpoint,
            "m",
            4_500,
        )
        .await
        .expect_err("still at the limit");
    }
    let mut title = options("m", 30);
    title.session_id = Some(format!("{SESSION}:title"));
    let blocked = scoped(
        Some(scope(&host, SESSION, RoomWork::Operator)),
        open(endpoint.as_ref(), message(), title),
    )
    .await;
    assert!(blocked.is_err());
    assert_eq!(endpoint.count(), 1, "nothing else reached the endpoint");
}

#[tokio::test]
async fn w1_an_unrelated_session_and_the_own_limit_changes() {
    let (_data, host, room) = rig(tokens(1_000_000), tokens(5_000));
    let endpoint = Endpoint::new(Some(observed(10, 5)), false, false);
    let direct = scope(&host, SESSION, RoomWork::Operator);
    let outside = scope(&host, "an-unrelated-session", RoomWork::Operator);

    call(&direct, &endpoint, "m", 4_000).await.expect("fits");
    reported(&host).await;
    let before = reports_of(&host, &room);
    assert_eq!(
        before,
        vec![(15, Some(8))],
        "measured usage, priced to a whole micro-dollar, not the reserve"
    );

    // The same daemon's other session is outside the room: it dispatches whatever the room's
    // member has spent, and adds nothing to the room's spend.
    for _ in 0..3 {
        call(&outside, &endpoint, "m", 4_000_000)
            .await
            .expect("an unrelated session is not metered");
    }
    assert_eq!(endpoint.count(), 4);
    assert_eq!(reports_of(&host, &room), before);

    // Lowering the own limit below the spend refuses; the spend stays. Raising lets it go on.
    let lease = WriterLease::authenticated(1);
    host.apply(
        &lease,
        SESSION,
        RoomAction::SetOwnLimit {
            room,
            limit: tokens(20),
        },
    )
    .expect("the operator lowers the limit");
    call(&direct, &endpoint, "m", 100)
        .await
        .expect_err("the request no longer fits");
    assert_eq!(endpoint.count(), 4);
    assert_eq!(settled_tokens(&host), 15, "the paid spend stays");
    host.apply(
        &lease,
        SESSION,
        RoomAction::SetOwnLimit {
            room,
            limit: tokens(10_000),
        },
    )
    .expect("the operator raises it");
    call(&direct, &endpoint, "m", 100)
        .await
        .expect("it fits again");
    assert_eq!(endpoint.count(), 5);
    assert_eq!(settled_tokens(&host), 30);
}

#[tokio::test]
async fn w1_two_simultaneous_last_fitting_requests_reserve_only_one() {
    let (_data, host, _room) = rig(tokens(1_000_000), tokens(5_000));
    let endpoint = Endpoint::new(Some(observed(1, 1)), false, true);
    let first = {
        let (host, endpoint) = (Arc::clone(&host), Arc::clone(&endpoint));
        tokio::spawn(async move {
            call(
                &scope(&host, SESSION, RoomWork::Operator),
                &endpoint,
                "m",
                3_000,
            )
            .await
        })
    };
    // The stream-open barrier: the first request is at the endpoint, so it holds its reserve.
    endpoint.arrived.notified().await;
    let second = call(
        &scope(&host, SESSION, RoomWork::Operator),
        &endpoint,
        "m",
        3_000,
    )
    .await
    .expect_err("only one of the two fits");
    assert_eq!(second, RoomStop::OwnLimit(Dimension::Tokens).words());
    assert_eq!(endpoint.count(), 1);
    endpoint.release.notify_one();
    first
        .await
        .expect("the first finishes")
        .expect("the first was admitted");
    assert_eq!(endpoint.count(), 1);
    assert_eq!(
        settled_tokens(&host),
        2,
        "the measured total, not the reserve"
    );
}

#[tokio::test]
async fn w1_money_limits_count_priced_routes_in_whole_micro_dollars_and_refuse_unpriced_ones() {
    let (_data, host, room) = rig(tokens(1_000_000), money(1_000));
    let endpoint = Endpoint::new(Some(observed(1, 0)), false, false);
    let direct = scope(&host, SESSION, RoomWork::Operator);

    // One input token at half a micro-dollar is charged as one whole micro-dollar, each time.
    call(&direct, &endpoint, "m", 200).await.expect("priced");
    call(&direct, &endpoint, "m", 200).await.expect("priced");
    reported(&host).await;
    let gate = host.room_gate(SESSION).expect("reads").expect("metered");
    assert_eq!(gate.account.reading().settled.cost_micros, Some(2));
    assert_eq!(reports_of(&host, &room).last(), Some(&(2, Some(2))));

    // A route with no price under a money limit sends nothing.
    let refused = call(&direct, &endpoint, "unpriced-model", 10)
        .await
        .expect_err("no price, no money limit");
    assert_eq!(refused, RoomStop::Unpriced.words());
    assert_eq!(endpoint.count(), 2);

    // A request whose worst case does not fit what is left is refused before the endpoint.
    let refused = call(&direct, &endpoint, "m", 2_000)
        .await
        .expect_err("worst case is 1 000 micros");
    assert_eq!(refused, RoomStop::OwnLimit(Dimension::Cost).words());
    assert_eq!(endpoint.count(), 2);

    // A token-only limit does not need a price at all.
    let (_data, tokens_only, _room) = rig(tokens(1_000_000), tokens(5_000));
    let unpriced = Endpoint::new(None, false, false);
    call(
        &scope(&tokens_only, SESSION, RoomWork::Operator),
        &unpriced,
        "unpriced-model",
        100,
    )
    .await
    .expect("tokens are counted without a price");
    assert_eq!(unpriced.count(), 1);
}

#[tokio::test]
async fn w1_a_room_turn_is_scoped_with_the_cause_that_started_it() {
    let (_data, host, _room) = rig(tokens(1_000_000), tokens(5_000));
    let naming = an_entry();
    let named = with_cause(RoomWork::Named(naming), async {
        scope_for(Some(Arc::clone(&host)), SESSION, &TurnOrigin::Interactive)
    })
    .await
    .expect("a host is bound");
    assert_eq!(
        named.work,
        RoomWork::Named(naming),
        "the declared cause wins"
    );
    let held = with_cause(RoomWork::HeldItem(naming), async {
        scope_for(Some(Arc::clone(&host)), SESSION, &TurnOrigin::Cron)
    })
    .await
    .expect("a host is bound");
    assert_eq!(held.work, RoomWork::HeldItem(naming));
    let direct = scope_for(Some(Arc::clone(&host)), SESSION, &TurnOrigin::Interactive)
        .expect("a host is bound");
    assert_eq!(direct.work, RoomWork::Operator);
    let other =
        scope_for(Some(Arc::clone(&host)), SESSION, &TurnOrigin::Cron).expect("a host is bound");
    assert_eq!(
        other.work,
        RoomWork::Unattributed,
        "missing provenance is not direct work"
    );
    assert!(scope_for(None, SESSION, &TurnOrigin::Interactive).is_none());
}

// ── W2: a crash between admission and settlement ──────────────────────────────────────────────

/// The child of the kill witness. It is an ordinary test that only does anything when the
/// parent started it with the data directory in the environment; it admits one request to an
/// endpoint that never answers, says so, and waits to be killed.
#[test]
#[ignore = "the child process of w2_a_killed_host_is_charged_in_full_exactly_once"]
fn w2_child_host_admitted_and_waiting() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let host = host_over(&dir);
        let endpoint = Endpoint::new(None, false, true);
        let marker = dir.join("admitted");
        let watcher = {
            let endpoint = Arc::clone(&endpoint);
            tokio::spawn(async move {
                endpoint.arrived.notified().await;
                std::fs::write(marker, b"at the endpoint").expect("the marker is written");
            })
        };
        let _ = call(
            &scope(&host, SESSION, RoomWork::Operator),
            &endpoint,
            "m",
            700,
        )
        .await;
        watcher.abort();
    });
}

#[test]
fn w2_a_killed_host_is_charged_in_full_exactly_once() {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path());
    let room = {
        let host = host_over(data.path());
        host.create(
            &WriterLease::authenticated(1),
            NewRoom {
                session: SESSION.to_owned(),
                name: "Spend room".to_owned(),
                topic: "keep count".to_owned(),
                budget: tokens(1_000_000),
                own_limit: tokens(5_000),
            },
        )
        .expect("the room is made")
        .room
    };

    let mut child = Command::new(std::env::current_exe().expect("this test binary"))
        .args([
            "--ignored",
            "--exact",
            "room_spend_dispatch::w2_child_host_admitted_and_waiting",
            "--test-threads=1",
        ])
        .env(CHILD_DIR, data.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the child host starts");
    let marker = data.path().join("admitted");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never reached the endpoint"
        );
        assert!(
            child.try_wait().expect("polls").is_none(),
            "the child ended before it reached the endpoint"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The endpoint has the request and nothing was settled: the host dies here.
    child.kill().expect("the child is killed");
    child.wait().expect("the child is reaped");

    let wal = data
        .path()
        .join("shared-rooms")
        .join(room.to_hex())
        .join("reservations.jsonl");
    let before = std::fs::read_to_string(&wal).expect("the journal survived");
    assert!(before.contains(r#""op":"reserve""#), "{before}");
    assert!(
        !before.contains(r#""op":"settle""#),
        "nothing was settled: {before}"
    );

    // First restart: the full reservation is charged before anything is admitted, and the
    // signed cumulative total catches up.
    let first = host_over(data.path());
    let gate = first
        .room_gate(SESSION)
        .expect("reads")
        .expect("a metered room");
    let charged = gate.account.reading();
    assert!(
        charged.settled.tokens >= 700,
        "the bounded reservation is charged in full"
    );
    assert_eq!(charged.outstanding_tokens, 0);
    let reports = reports_of(&first, &room);
    assert_eq!(
        reports,
        vec![(charged.settled.tokens, charged.settled.cost_micros)],
        "the signed total is exactly what the journal charged"
    );
    let seen = entries(&first, &room);
    let paid = charged.settled.tokens;
    drop(gate);
    drop(first);

    // Second restart: charged once, reported once.
    let second = host_over(data.path());
    assert_eq!(settled_tokens(&second), paid, "no double charge");
    assert_eq!(entries(&second, &room), seen, "no second report");
    assert_eq!(reports_of(&second, &room).len(), 1);
    drop(second);
    let third = host_over(data.path());
    assert_eq!(settled_tokens(&third), paid);
}

#[tokio::test]
async fn w2_a_settlement_before_its_report_and_a_refused_journal_never_free_credit() {
    let (data, host, room) = rig(tokens(1_000_000), tokens(5_000));
    let endpoint = Endpoint::new(Some(observed(10, 5)), false, false);
    let direct = scope(&host, SESSION, RoomWork::Operator);

    // A clean settlement below the reserve is charged what was measured.
    call(&direct, &endpoint, "m", 4_000).await.expect("fits");
    assert_eq!(settled_tokens(&host), 15);

    // A usage receipt that never arrived cannot free credit: the whole reserve is charged.
    let silent = Endpoint::new(None, false, false);
    call(&direct, &silent, "m", 1_000).await.expect("fits");
    let after_silent = settled_tokens(&host);
    assert!(after_silent >= 15 + 1_000);

    // Crash after a durable settlement and before its report: the restart reports it once.
    drop(host);
    let restarted = host_over(data.path());
    assert_eq!(settled_tokens(&restarted), after_silent);
    let last = reports_of(&restarted, &room);
    assert_eq!(last.last().map(|report| report.0), Some(after_silent));
}

#[tokio::test]
async fn w2_a_journal_that_cannot_be_written_sends_nothing() {
    let (data, host, room) = rig(tokens(1_000_000), tokens(5_000));
    drop(host);
    // The restarted host finds a journal it cannot append to (here a directory stands where
    // the file was): no account, so no request may leave this machine.
    let wal = data
        .path()
        .join("shared-rooms")
        .join(room.to_hex())
        .join("reservations.jsonl");
    let _ = std::fs::remove_file(&wal);
    std::fs::create_dir(&wal).expect("a directory in its place");
    let restarted = host_over(data.path());
    let endpoint = Endpoint::new(None, false, false);
    let refused = call(
        &scope(&restarted, SESSION, RoomWork::Operator),
        &endpoint,
        "m",
        10,
    )
    .await
    .expect_err("no durable reserve, no dispatch");
    assert_eq!(refused, RoomStop::Unavailable.words());
    assert_eq!(endpoint.count(), 0);
}
