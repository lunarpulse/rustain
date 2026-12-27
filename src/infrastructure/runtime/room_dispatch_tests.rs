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

fn host_with(room_budget: u64) -> (tempfile::TempDir, Arc<RoomHost>) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let data = tempfile::tempdir().expect("temp dir");
    let der = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.path().join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    config.rooms.operator = Some("Kira".to_owned());
    let host = Arc::new(RoomHost::new(
        data.path().to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ));
    host.create(
        &WriterLease::authenticated(1),
        NewRoom {
            session: SESSION.to_owned(),
            name: "Spend room".to_owned(),
            topic: "keep count".to_owned(),
            budget: tokens(room_budget),
            own_limit: tokens(5_000),
        },
    )
    .expect("the room is made");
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
