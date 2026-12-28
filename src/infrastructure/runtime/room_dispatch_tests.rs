//! The request boundary against a real host and a counting provider (Story 28.6, unit 3): what
//! reaches the endpoint, what is charged, and which work a stopped room still lets through.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::BoxStream;

use super::*;
use crate::adapters::shared_room::{Budget, NewRoom};
use crate::domain::clock::MockClock;
use crate::domain::errors::ProviderError;
use crate::domain::models::AppConfig;
use crate::domain::models::MessageRole;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::provider::ModelDescriptor;
use crate::domain::ports::ProbeOutcome;

const SESSION: &str = "session-kira";

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

fn store_identity(data: &std::path::Path) {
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

fn host_over(data: &std::path::Path, config: Arc<ArcSwap<AppConfig>>) -> Arc<RoomHost> {
    Arc::new(RoomHost::new(
        data.to_path_buf(),
        config,
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ))
}

/// A host and a room of `budget` with the own limit `own`, on a configuration `tweak` shapes.
fn host_for(
    budget: Budget,
    own: Budget,
    tweak: impl FnOnce(&mut AppConfig),
) -> (tempfile::TempDir, Arc<RoomHost>, Arc<ArcSwap<AppConfig>>) {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path());
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    config.rooms.operator = Some("Kira".to_owned());
    tweak(&mut config);
    let config = Arc::new(ArcSwap::from_pointee(config));
    let host = host_over(data.path(), Arc::clone(&config));
    host.create(
        &WriterLease::authenticated(1),
        NewRoom {
            session: SESSION.to_owned(),
            name: "Spend room".to_owned(),
            topic: "keep count".to_owned(),
            budget,
            own_limit: own,
        },
    )
    .expect("the room is made");
    (data, host, config)
}

fn host_with(room_budget: u64) -> (tempfile::TempDir, Arc<RoomHost>) {
    let (data, host, _) = host_for(tokens(room_budget), tokens(5_000), |_| {});
    (data, host)
}

/// A provider that counts the requests that reach it.
struct Endpoint {
    requests: AtomicUsize,
    usage: Option<UsageInfo>,
    refuse: bool,
}

impl Endpoint {
    fn new(usage: Option<UsageInfo>, refuse: bool) -> Arc<Self> {
        Arc::new(Self {
            requests: AtomicUsize::new(0),
            usage,
            refuse,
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
            latency: std::time::Duration::ZERO,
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

fn options(max_tokens: u32) -> CompletionOptions {
    CompletionOptions {
        reasoning: Default::default(),
        session_id: None,
        model: "m".to_owned(),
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

async fn run(
    scope: &RoomScope,
    endpoint: &Arc<Endpoint>,
    max_tokens: u32,
    drain: bool,
) -> Result<(), String> {
    let opened = scoped(
        Some(scope.clone()),
        open(endpoint.as_ref(), message(), options(max_tokens)),
    )
    .await
    .map_err(|error| error.to_string())?;
    if drain {
        let mut stream = opened;
        while stream.next().await.is_some() {}
    } else {
        drop(opened);
    }
    Ok(())
}

fn settled(host: &RoomHost) -> u64 {
    host.room_gate(SESSION)
        .expect("reads")
        .expect("metered")
        .account
        .reading()
        .settled
        .tokens
}

#[tokio::test]
async fn a_session_outside_every_room_is_not_metered() {
    let (_data, host) = host_with(100_000);
    let endpoint = Endpoint::new(None, false);
    let outside = scope(&host, "some-other-session", RoomWork::Operator);
    for _ in 0..3 {
        run(&outside, &endpoint, 4_000_000, true)
            .await
            .expect("sent");
    }
    assert_eq!(endpoint.count(), 3);
    assert_eq!(settled(&host), 0, "nothing of it is the room's spend");
}

#[tokio::test]
async fn the_request_that_does_not_fit_the_own_limit_never_reaches_the_endpoint() {
    let (_data, host) = host_with(100_000);
    let endpoint = Endpoint::new(None, false);
    let own = scope(&host, SESSION, RoomWork::Operator);
    run(&own, &endpoint, 4_000, true).await.expect("fits once");
    assert_eq!(endpoint.count(), 1);
    // No usage came back: the whole reservation is spent.
    assert!(settled(&host) >= 4_000);
    let refused = run(&own, &endpoint, 4_000, true)
        .await
        .expect_err("refused");
    assert_eq!(refused, RoomStop::OwnLimit(Dimension::Tokens).words());
    assert_eq!(
        endpoint.count(),
        1,
        "an empty request log, not an absent receipt"
    );
}

#[tokio::test]
async fn measured_usage_settles_below_the_reservation_and_frees_the_rest() {
    let (_data, host) = host_with(100_000);
    let endpoint = Endpoint::new(Some(observed(10, 5)), false);
    let own = scope(&host, SESSION, RoomWork::Operator);
    run(&own, &endpoint, 4_000, true).await.expect("sent");
    assert_eq!(settled(&host), 15);
    run(&own, &endpoint, 4_000, true)
        .await
        .expect("room for it again");
    assert_eq!(endpoint.count(), 2);
}

#[tokio::test]
async fn a_stream_dropped_before_its_end_and_a_failed_open_are_charged_in_full() {
    let (_data, host) = host_with(100_000);
    let own = scope(&host, SESSION, RoomWork::Operator);
    let cancelled = Endpoint::new(Some(observed(1, 1)), false);
    run(&own, &cancelled, 2_000, false).await.expect("opened");
    assert!(settled(&host) >= 2_000, "no usage was proved");
    let failing = Endpoint::new(None, true);
    let before = settled(&host);
    run(&own, &failing, 1_000, true)
        .await
        .expect_err("refused by the endpoint");
    assert_eq!(failing.count(), 1);
    assert!(settled(&host) >= before + 1_000);
}

#[tokio::test]
async fn a_stopped_room_refuses_what_the_room_set_going_and_lets_the_operator_through() {
    let (_data, host) = host_with(1_000);
    let endpoint = Endpoint::new(None, false);
    let operator = scope(&host, SESSION, RoomWork::Operator);
    run(&operator, &endpoint, 1_000, true)
        .await
        .expect("the first step");
    let gate = host.room_gate(SESSION).expect("reads").expect("metered");
    // The report that carries the total reaches the record before the next dispatch.
    host.publish_spend(&gate.room, &gate.account)
        .expect("published");
    let entry = crate::adapters::shared_room::EntryHash::from_hash(
        crate::adapters::shared_room::Hash32::of(b"a naming"),
    );
    for work in [RoomWork::Named(entry), RoomWork::HeldItem(entry)] {
        let refused = run(&scope(&host, SESSION, work), &endpoint, 10, true)
            .await
            .expect_err("the room stopped");
        assert_eq!(refused, RoomStop::RoomStopped.words());
    }
    assert_eq!(endpoint.count(), 1);
    run(&operator, &endpoint, 10, true)
        .await
        .expect("direct work goes on while the own limit allows it");
    assert_eq!(endpoint.count(), 2);
}

fn money(micros: u64) -> Budget {
    Budget {
        tokens: None,
        cost_micros: Some(micros),
    }
}

fn rate() -> crate::domain::models::pricing::PricingConfig {
    crate::domain::models::pricing::PricingConfig {
        input_per_million: 0.5,
        output_per_million: 0.5,
        cache_creation_per_million: None,
        cache_read_per_million: None,
        reasoning_per_million: None,
    }
}

async fn run_on(
    scope: &RoomScope,
    provider: &dyn StreamingProvider,
    max_tokens: u32,
) -> Result<(), String> {
    let mut stream = scoped(
        Some(scope.clone()),
        open(provider, message(), options(max_tokens)),
    )
    .await
    .map_err(|error| error.to_string())?;
    while stream.next().await.is_some() {}
    Ok(())
}

fn journal_of(data: &std::path::Path, host: &RoomHost) -> std::path::PathBuf {
    let room = host
        .room_gate(SESSION)
        .expect("reads")
        .expect("metered")
        .room;
    data.join("shared-rooms")
        .join(room.to_hex())
        .join("reservations.jsonl")
}

#[tokio::test]
async fn a_request_through_the_router_is_priced_as_the_provider_that_serves_it() {
    use crate::adapters::provider::router::ProviderRouter;
    let (_data, host, _) = host_for(tokens(1_000_000), money(1_000_000), |config| {
        config.model = "m".to_owned();
        config.pricing = [
            ("p/m".to_owned(), rate()),
            ("anthropic/m".to_owned(), rate()),
        ]
        .into();
    });
    let endpoint = Endpoint::new(Some(observed(10, 5)), false);
    let router = ProviderRouter::new("p".to_owned());
    router.register(endpoint.clone());
    let own = scope(&host, SESSION, RoomWork::Operator);
    run_on(&own, &router, 4_000)
        .await
        .expect("the serving route has a price, so the money limit is kept, not refused");
    assert_eq!(endpoint.count(), 1);
    let cost = host
        .room_gate(SESSION)
        .expect("reads")
        .expect("metered")
        .account
        .reading()
        .settled
        .cost_micros;
    assert!(cost.is_some_and(|micros| micros > 0), "{cost:?}");
}

#[tokio::test]
async fn a_model_served_by_two_entries_with_one_model_only_price_stays_unknown() {
    use crate::adapters::provider::router::ProviderRouter;
    use crate::domain::models::failover::ModelTarget;
    let (_data, host, _) = host_for(tokens(1_000_000), tokens(100_000), |config| {
        config.model = "m".to_owned();
        // Two entries serve `m`; only a price for the model id alone exists.
        config
            .failover
            .roles
            .insert("a".to_owned(), ModelTarget::new("p", "m"));
        config
            .failover
            .roles
            .insert("b".to_owned(), ModelTarget::new("q", "m"));
        config.pricing = [("m".to_owned(), rate())].into();
    });
    let endpoint = Endpoint::new(Some(observed(10, 5)), false);
    let router = ProviderRouter::new("p".to_owned());
    router.register(endpoint.clone());
    run_on(&scope(&host, SESSION, RoomWork::Operator), &router, 4_000)
        .await
        .expect("a token limit does not need a price");
    let settled = host
        .room_gate(SESSION)
        .expect("reads")
        .expect("metered")
        .account
        .reading()
        .settled;
    assert_eq!(settled.tokens, 15);
    assert_eq!(
        settled.cost_micros, None,
        "a guessed price is never charged"
    );
}

#[tokio::test]
async fn rooms_switched_off_do_not_free_a_bound_session_and_a_step_sees_its_unreported_spend() {
    let (_data, host, config) = host_for(tokens(1_000), tokens(5_000), |_| {});
    let endpoint = Endpoint::new(None, false);
    let mut off = (**config.load()).clone();
    off.rooms.enabled = false;
    config.store(Arc::new(off));
    let operator = scope(&host, SESSION, RoomWork::Operator);
    run(&operator, &endpoint, 1_000, true)
        .await
        .expect("the first step");
    // The report cannot be written while rooms are off, yet the room's budget is reached by
    // what this host settled.
    let entry = crate::adapters::shared_room::EntryHash::from_hash(
        crate::adapters::shared_room::Hash32::of(b"a naming"),
    );
    let refused = run(
        &scope(&host, SESSION, RoomWork::Named(entry)),
        &endpoint,
        10,
        true,
    )
    .await
    .expect_err("the room is stopped by what this host settled");
    assert_eq!(refused, RoomStop::RoomStopped.words());
    // The own limit holds too: about 1 000 spent, 3 800 more fit, 1 000 more do not.
    run(&operator, &endpoint, 3_800, true).await.expect("fits");
    let refused = run(&operator, &endpoint, 1_000, true)
        .await
        .expect_err("the own limit is in force while rooms are off");
    assert_eq!(refused, RoomStop::OwnLimit(Dimension::Tokens).words());
    assert_eq!(endpoint.count(), 2);
}

#[tokio::test]
async fn an_admission_that_is_dropped_while_it_waits_gives_its_reservation_back() {
    let (data, host) = host_with(100_000);
    let endpoint = Endpoint::new(None, false);
    let own = scope(&host, SESSION, RoomWork::Operator);
    let journal = journal_of(data.path(), &host);
    let mut waiting = Box::pin(scoped(
        Some(own.clone()),
        open(endpoint.as_ref(), message(), options(4_000)),
    ));
    assert!(
        futures::poll!(waiting.as_mut()).is_pending(),
        "the worker is reserving"
    );
    drop(waiting);
    // The worker finishes on its own: wait for it to write a release (or a charge).
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let text = std::fs::read_to_string(&journal).unwrap_or_default();
            if text.contains("\"op\":\"release\"") || text.contains("\"op\":\"settle\"") {
                return text;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker ends");
    assert!(outcome.contains("\"op\":\"release\""), "{outcome}");
    assert_eq!(settled(&host), 0, "nothing was sent, so nothing is spent");
    assert_eq!(endpoint.count(), 0);
}

/// The answer was already sent when the asker went away: the grant it holds is given back, not
/// charged in full.
#[tokio::test]
async fn a_waiter_dropped_after_the_answer_was_sent_gives_the_grant_back() {
    let (data, host) = host_with(100_000);
    let journal = journal_of(data.path(), &host);
    let dispatch = RoomDispatch::new(Arc::clone(&host), SESSION.to_owned());
    let grant = dispatch
        .admit(&RoomWork::Operator, "p", "m", 100, 4_000)
        .await
        .expect("admitted")
        .expect("a metered room");
    let (send, receive) = tokio::sync::oneshot::channel();
    assert!(send.send(Ok(Some(grant))).is_ok());
    drop(Waiting(receive));
    let text = std::fs::read_to_string(&journal).unwrap_or_default();
    assert!(text.contains("\"op\":\"release\""), "{text}");
    assert!(!text.contains("\"op\":\"settle\""), "{text}");
    assert_eq!(settled(&host), 0, "nothing was sent, so nothing is spent");
}

#[tokio::test]
async fn a_lost_journal_does_not_reset_the_own_allowance() {
    let (data, host, config) = host_for(tokens(100_000), tokens(5_000), |_| {});
    let endpoint = Endpoint::new(None, false);
    let own = scope(&host, SESSION, RoomWork::Operator);
    run(&own, &endpoint, 4_000, true).await.expect("fits once");
    let gate = host.room_gate(SESSION).expect("reads").expect("metered");
    host.publish_spend(&gate.room, &gate.account)
        .expect("the report reaches the record");
    let spent = gate.account.reading().settled.tokens;
    assert!(spent >= 4_000);
    // The journal is deleted (or restored from an older copy) and the daemon starts again.
    std::fs::remove_file(journal_of(data.path(), &host)).expect("journal removed");
    let again = host_over(data.path(), config);
    let account = again
        .room_gate(SESSION)
        .expect("reads")
        .expect("metered")
        .account;
    assert_eq!(
        account.reading().settled.tokens,
        spent,
        "the account is at least what this feed's signed report says"
    );
    let refused = run(
        &scope(&again, SESSION, RoomWork::Operator),
        &endpoint,
        4_000,
        true,
    )
    .await
    .expect_err("the allowance is not new");
    assert_eq!(refused, RoomStop::OwnLimit(Dimension::Tokens).words());
}

#[tokio::test]
async fn an_external_agent_is_not_started_in_a_metered_room_and_is_in_none() {
    let (_data, host) = host_with(100_000);
    let metered = RoomDispatch::new(Arc::clone(&host), SESSION.to_owned());
    assert_eq!(metered.admit_external().await, Err(RoomStop::ExternalAgent));
    let outside = RoomDispatch::new(host, "some-other-session".to_owned());
    assert_eq!(outside.admit_external().await, Ok(()));
}

/// A refusal is shown as a toast, which is half a 120-column pane: no sentence may be cut.
#[test]
fn every_refusal_sentence_fits_one_toast_whole() {
    for stop in [
        RoomStop::OwnLimit(Dimension::Tokens),
        RoomStop::OwnLimit(Dimension::Cost),
        RoomStop::Unpriced,
        RoomStop::RoomStopped,
        RoomStop::Unavailable,
        RoomStop::ExternalAgent,
    ] {
        let cells = crate::adapters::tui::text_geometry::cells(stop.words());
        assert!(cells <= 52, "{stop:?} is {cells} cells: {}", stop.words());
    }
}
