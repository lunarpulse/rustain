//! Story 28.6: spend and stop (profile version 8) between real hosts over real iroh QUIC.
//!
//! Real hosts with a join half, a sync half, an ingress and a real store on a disk each, as in
//! the other room families. The request boundary is the product's own: every provider request is
//! opened through `room_dispatch::open` under the scope of a session, against a counting
//! endpoint that stands for the serving provider. The observation is the endpoint's request log,
//! each host's private journal and the signed record every other host folds. Time is the hosts'
//! injected clock and structural barriers (a request held open at the endpoint, a replication
//! pass), never a sleep.
//!
//! Witnesses here: W3 (the room budget, both dimensions, with and without a discussion), W4 (the
//! length of a discussion), W5 (a wake hold between hosts), W6 (what an operator's screen says
//! of a member), W7 (the arithmetic and who is told once). W1 and W2, which need one host only,
//! are in `tests/daemon/room_spend_dispatch.rs`; the counting of twenty live wakes is in the
//! daemon's own `room_wake` tests because the wake sink is private to the daemon.

use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt as _;
use futures::stream::BoxStream;
use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::adapters::shared_room::{
    AgentSay, AgentWork, Attention, Band, CloseReason, Dimension, DiscussionState, EntryStatus,
    ItemBody, NewItem, Product, RuleFiring, SpendBody, ViewAudience, WaitClass, WakeClass,
    spend_view,
};
use rustain::domain::errors::ProviderError;
use rustain::domain::models::pricing::PricingConfig;
use rustain::domain::models::provider::ModelDescriptor;
use rustain::domain::models::usage::UsageInfo;
use rustain::domain::models::{
    AgentId, ArtifactKind, CapabilityTokenId, CompletionOptions, EvidenceArtifactDraft,
    HostBinding, Message, MessageRole, StreamChunk,
};
use rustain::domain::ports::ArtifactStore as _;
use rustain::domain::ports::{ProbeOutcome, StreamingProvider};
use rustain::infrastructure::runtime::room_dispatch::{
    RoomDispatch, RoomScope, RoomStop, RoomWork, open as open_stream, scoped,
};
use tokio::sync::Notify;

use super::*;

const V8: u16 = 8;
const BIG_WAIT: Duration = Duration::from_secs(240);

fn descriptor8(name: &str, domain: &str, own_limit: Budget) -> MemberDescriptor {
    MemberDescriptor {
        supported_versions: (1..=V8).collect(),
        domain: domain.to_owned(),
        own_limit,
        ..descriptor(name)
    }
}

fn create8(
    data: &Path,
    session: &str,
    creator: &AgentSigner,
    budget: Budget,
    own_limit: Budget,
) -> VerifiedEntry {
    let body = GenesisBody {
        name: "Docs room".to_owned(),
        topic: "ship the docs".to_owned(),
        budget,
        creator: descriptor8("creator", "dev", own_limit),
    }
    .to_value()
    .expect("genesis body");
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: V8,
            room: None,
            author: creator.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: 10,
            kind: Kind::Genesis,
            body,
        },
    )
    .expect("genesis signs");
    let genesis = verify_entry(signed.as_bytes()).expect("genesis verifies");
    RoomStore::create(data, session, &genesis).expect("room is created");
    genesis
}

fn admit8(
    data: &Path,
    genesis: &VerifiedEntry,
    creator: &AgentSigner,
    member: &AgentSigner,
    name: &str,
    domain: &str,
    own_limit: Budget,
) {
    let terms = GenesisBody::from_value(&genesis.entry().body, V8)
        .expect("genesis body reads")
        .terms();
    let mut store = open(data, genesis);
    let invite = store
        .append_local(
            creator,
            Draft {
                actor: Actor::Operator,
                at_ms: 5,
                kind: Kind::Invite,
                body: InviteBody {
                    invitee: member.identity().peer_id.clone(),
                    invitee_key: URL_SAFE_NO_PAD.encode(&member.identity().public_key),
                    invitee_relay: Some(RELAY.to_owned()),
                    terms_digest: terms.digest(),
                    issued_ms: 5,
                }
                .to_value()
                .expect("invite body"),
            },
        )
        .expect("invite is stored");
    let acceptance = sign_acceptance(
        member,
        V8,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: terms.digest(),
            descriptor: descriptor8(name, domain, own_limit),
        },
    )
    .expect("acceptance signs");
    store
        .append_local(
            creator,
            Draft {
                actor: Actor::Operator,
                at_ms: 6,
                kind: Kind::Join,
                body: JoinBody { acceptance }.to_value().expect("join body"),
            },
        )
        .expect("join is stored");
}

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

fn both(count: u64, micros: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: Some(micros),
    }
}

/// Kira (creator, domain dev), Mina (dev) and Joon (docs): each paired with the others, each with
/// a disk of its own, the room on Kira's disk only until [`World::replicate`].
struct World {
    kira: Disk,
    mina: Disk,
    joon: Disk,
    genesis: VerifiedEntry,
    room: RoomId,
}

fn world(budget: Budget, limits: [Budget; 3]) -> World {
    let kira = Disk::new(KIRA, &[MINA, JOON]);
    let mina = Disk::new(MINA, &[KIRA, JOON]);
    let joon = Disk::new(JOON, &[KIRA, MINA]);
    let genesis = create8(
        &kira.data(),
        "session-kira",
        &signer(KIRA),
        budget,
        limits[0],
    );
    for (seed, name, domain, limit) in [
        (MINA, "Mina", "dev", limits[1]),
        (JOON, "Joon", "docs", limits[2]),
    ] {
        admit8(
            &kira.data(),
            &genesis,
            &signer(KIRA),
            &signer(seed),
            name,
            domain,
            limit,
        );
    }
    World {
        room: genesis.room_id(),
        kira,
        mina,
        joon,
        genesis,
    }
}

impl World {
    fn replicate(&self) {
        replicate(
            &self.kira.data(),
            &self.mina.data(),
            "session-mina",
            &self.genesis,
        );
        replicate(
            &self.kira.data(),
            &self.joon.data(),
            "session-joon",
            &self.genesis,
        );
    }

    /// The three hosts, over a configuration that prices the route `p/m` at `usd` a million
    /// tokens, introduced and in sync.
    async fn boot(&self, usd: f64) -> (Host, Host, Host) {
        let config = || {
            let mut config = AppConfig::default();
            config.rooms.enabled = true;
            config.model = "m".to_owned();
            let rate = PricingConfig {
                input_per_million: usd,
                output_per_million: usd,
                cache_creation_per_million: None,
                cache_read_per_million: None,
                reasoning_per_million: None,
            };
            config.pricing.insert("p/m".to_owned(), rate);
            Arc::new(ArcSwap::from_pointee(config))
        };
        let kira = boot_with(&self.kira, config()).await;
        let mina = boot_with(&self.mina, config()).await;
        let joon = boot_with(&self.joon, config()).await;
        introduce(&[&kira, &mina, &joon]).await;
        start_all(&[&kira, &mina, &joon]).await;
        quiesce(&[&kira, &mina, &joon]).await;
        (kira, mina, joon)
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("a worker")
}

async fn agent_work(
    host: &Host,
    session: &'static str,
    work: AgentWork,
) -> Result<rustain::adapters::shared_room::WorkReceipt, RoomRefusal> {
    let host = Arc::clone(&host.host);
    blocking(move || host.agent_work(session, work)).await
}

async fn act(host: &Host, session: &'static str, action: RoomAction) -> Result<(), RoomRefusal> {
    let host = Arc::clone(&host.host);
    blocking(move || host.apply(&lease(), session, action).map(|_| ())).await
}

async fn post_items(host: &Host, session: &'static str, items: &[(&str, &str)]) -> Vec<EntryHash> {
    let before = items_of(host, &host_room(host, session));
    act(
        host,
        session,
        RoomAction::PostItems {
            items: items
                .iter()
                .map(|(domain, title)| NewItem {
                    domain: (*domain).to_owned(),
                    title: (*title).to_owned(),
                })
                .collect(),
        },
    )
    .await
    .expect("the creator posts items");
    let room = host_room(host, session);
    items_of(host, &room)
        .into_iter()
        .filter(|entry| !before.contains(entry))
        .collect()
}

fn host_room(host: &Host, session: &str) -> RoomId {
    host.host
        .view_for(session, ViewAudience::Writer)
        .expect("the view reads")
        .room
}

fn items_of(host: &Host, room: &RoomId) -> Vec<EntryHash> {
    host.host
        .read_room(room, |store| {
            store
                .projected()
                .items()
                .iter()
                .map(|item| item.entry)
                .collect()
        })
        .expect("the room is held")
}

fn discussion_of(host: &Host, room: &RoomId, item: &EntryHash) -> (DiscussionState, u32, u32) {
    host.host
        .read_room(room, |store| {
            let found = store.projected().item(item).expect("the item");
            (found.discussion, found.epoch, found.chats)
        })
        .expect("the room is held")
}

fn closed_by(state: &DiscussionState) -> Option<CloseReason> {
    match state {
        DiscussionState::Open => None,
        DiscussionState::Closed { reason, .. } => Some(*reason),
    }
}

fn firings(host: &Host, room: &RoomId) -> Vec<RuleFiring> {
    host.host
        .read_room(room, |store| store.projected().rule_firings())
        .expect("the room is held")
}

fn count_of(firings: &[RuleFiring], wanted: impl Fn(&RuleFiring) -> bool) -> usize {
    firings.iter().filter(|firing| wanted(firing)).count()
}

fn notice_of(host: &Host, session: &str) -> Option<String> {
    host.host
        .view_for(session, ViewAudience::Writer)
        .expect("the view reads")
        .notice
}

fn entries_of(host: &Host, room: &RoomId) -> usize {
    host.host
        .read_room(room, |store| store.set().len())
        .expect("the room is held")
}

// ── the serving endpoint ─────────────────────────────────────────────────────────────────────

/// What reaches the provider. With `hold`, an admitted request waits at the endpoint until it is
/// released: the stream-open barrier.
struct Endpoint {
    requests: AtomicUsize,
    usage: UsageInfo,
    hold: bool,
    arrived: Notify,
    release: Notify,
}

impl Endpoint {
    fn new(input: u32, output: u32, hold: bool) -> Arc<Self> {
        Arc::new(Self {
            requests: AtomicUsize::new(0),
            usage: UsageInfo {
                input_tokens: input,
                output_tokens: output,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                reasoning_tokens: None,
                counters_observed: true,
            },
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
        Ok(Box::pin(futures::stream::iter(vec![
            StreamChunk::Text {
                content: "an answer".to_owned(),
                parent_tool_use_id: None,
            },
            StreamChunk::Usage {
                usage: self.usage.clone(),
                session_id: None,
            },
        ])))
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

fn scope(host: &Host, session: &str, work: RoomWork) -> RoomScope {
    RoomScope {
        dispatch: RoomDispatch::new(Arc::clone(&host.host), session.to_owned()),
        work,
    }
}

/// One request of `session` to `endpoint`, drained; the answer text it produced. `Err` is the
/// sentence the operator reads when the request was not admitted.
async fn call(
    host: &Host,
    session: &str,
    work: RoomWork,
    endpoint: &Arc<Endpoint>,
    max_tokens: u32,
) -> Result<String, String> {
    let options = CompletionOptions {
        reasoning: Default::default(),
        session_id: None,
        model: "m".to_owned(),
        max_tokens,
        system_prompt: "s".to_owned(),
        temperature: None,
        tools: Vec::new(),
    };
    let messages = vec![Message {
        role: MessageRole::User,
        content: "go".to_owned(),
        images: vec![],
        tool_results: vec![],
        tool_uses: vec![],
        context_prefix: None,
        reasoning_content: None,
        provider_replay: vec![],
    }];
    let mut stream = scoped(
        Some(scope(host, session, work)),
        open_stream(endpoint.as_ref(), messages, options),
    )
    .await
    .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    while let Some(chunk) = stream.next().await {
        if let StreamChunk::Text { content, .. } = chunk {
            answer.push_str(&content);
        }
    }
    Ok(answer)
}

/// Barrier: everything `session`'s host settled has reached its own record as a signed total.
async fn reported(host: &Host, session: &str) {
    let gate = host
        .host
        .room_gate(session)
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

fn known(host: &Host, room: &RoomId) -> (u128, u128) {
    host.host
        .read_room(room, |store| {
            let totals = store.projected().room_spend().totals();
            (totals.tokens, totals.cost_micros)
        })
        .expect("the room is held")
}

/// Everyone's fold of the room agrees on `what`.
fn agree<T: PartialEq + std::fmt::Debug>(
    hosts: &[&Host],
    room: &RoomId,
    what: impl Fn(&Host, &RoomId) -> T,
) -> T {
    let first = what(hosts[0], room);
    for host in &hosts[1..] {
        assert_eq!(what(host, room), first, "every host folds the same");
    }
    first
}

// ── W3: the room budget ──────────────────────────────────────────────────────────────────────

/// A room with two open discussions and a free item, one step held open at the endpoint while
/// the budget is crossed in `first`; then what the room still permits.
async fn budget_crossing(first: Dimension) {
    let (usd, input, output) = match first {
        // 1 003 tokens cost about 101 micro-dollars: the tokens cross, the money does not.
        Dimension::Tokens => (0.1, 600, 403),
        // 250 tokens cost 1 250 micro-dollars: the money crosses, the tokens do not.
        Dimension::Cost => (5.0, 100, 150),
    };
    let world = world(
        both(1_000, 1_000),
        [tokens(5_000), tokens(5_000), tokens(5_000)],
    );
    // Kira's two items and the free one are in the room before anybody holds a copy.
    let (kira_only, _) = {
        let item = |domain: &str, title: &str| {
            open(&world.kira.data(), &world.genesis)
                .append_local(
                    &signer(KIRA),
                    Draft {
                        actor: Actor::Operator,
                        at_ms: 30,
                        kind: Kind::Item,
                        body: ItemBody {
                            domain: domain.to_owned(),
                            title: title.to_owned(),
                        }
                        .to_value()
                        .expect("item body"),
                    },
                )
                .expect("the item is stored")
                .hash()
        };
        (
            [
                item("dev", "Parser"),
                item("docs", "Guide"),
                item("dev", "Linter"),
            ],
            (),
        )
    };
    let [by_mina, by_joon, free] = kira_only;
    world.replicate();
    let (kira, mina, joon) = world.boot(usd).await;
    let hosts = [&kira, &mina, &joon];

    agent_work(&mina, "session-mina", AgentWork::Take { item: by_mina })
        .await
        .expect("Mina's agent takes the first item");
    agent_work(&joon, "session-joon", AgentWork::Take { item: by_joon })
        .await
        .expect("Joon's agent takes the second");
    quiesce(&hosts).await;
    for item in [by_mina, by_joon, free] {
        assert_eq!(
            closed_by(&discussion_of(&kira, &world.room, &item).0),
            None,
            "every discussion is open"
        );
    }

    // Mina's step is admitted and held open at the endpoint.
    act(
        &kira,
        "session-kira",
        RoomAction::Post {
            text: "mina, a look at the parser?".to_owned(),
            names: vec![peer_of(MINA)],
            reply_to: Some(by_mina),
        },
    )
    .await
    .expect("Kira names Mina");
    let naming = kira
        .host
        .read_room(&world.room, |store| {
            store.projected().posts().last().map(|post| post.entry)
        })
        .expect("held")
        .expect("a post");
    let held = Endpoint::new(10, 5, true);
    let step = {
        let host = Arc::clone(&mina.host);
        let held = Arc::clone(&held);
        tokio::spawn(async move {
            let scope = RoomScope {
                dispatch: RoomDispatch::new(host, "session-mina".to_owned()),
                work: RoomWork::Named(naming),
            };
            let options = CompletionOptions {
                reasoning: Default::default(),
                session_id: None,
                model: "m".to_owned(),
                max_tokens: 100,
                system_prompt: "s".to_owned(),
                temperature: None,
                tools: Vec::new(),
            };
            let mut stream = scoped(Some(scope), open_stream(held.as_ref(), Vec::new(), options))
                .await
                .expect("admitted before the room stopped");
            let mut answer = String::new();
            while let Some(chunk) = stream.next().await {
                if let StreamChunk::Text { content, .. } = chunk {
                    answer.push_str(&content);
                }
            }
            answer
        })
    };
    held.arrived.notified().await;

    // Kira's direct work crosses the budget.
    let spender = Endpoint::new(input, output, false);
    call(&kira, "session-kira", RoomWork::Operator, &spender, 1_000)
        .await
        .expect("direct work fits Kira's own limit");
    reported(&kira, "session-kira").await;
    quiesce(&hosts).await;
    let reached = agree(&hosts, &world.room, |host, room| {
        host.host
            .read_room(room, |store| {
                let projection = store.projected();
                projection
                    .room_spend()
                    .reached(&projection.terms().0.budget)
            })
            .expect("held")
    });
    assert!(reached, "the signed spend of {first:?} met the budget");

    // Both discussions and the free item's close, by the budget, on every host.
    for item in [by_mina, by_joon, free] {
        let (state, _, _) = agree(&hosts, &world.room, |host, room| {
            discussion_of(host, room, &item)
        });
        assert_eq!(closed_by(&state), Some(CloseReason::Budget));
    }
    // One crossing is one firing of the budget stop, however many discussions it closed.
    let budget_firings = agree(&hosts, &world.room, |host, room| {
        count_of(
            &firings(host, room),
            |firing| matches!(firing, RuleFiring::Budget { dimension, .. } if *dimension == first),
        )
    });
    assert_eq!(budget_firings, 1);

    // The next take has a budget reason, not a missing item.
    assert_eq!(
        agent_work(&kira, "session-kira", AgentWork::Take { item: free })
            .await
            .unwrap_err(),
        RoomRefusal::BudgetStopped
    );

    // The step that was held open finishes with its original response; nothing after it
    // that the room set going reaches the endpoint.
    held.release.notify_one();
    assert_eq!(step.await.expect("the held step ends"), "an answer");
    assert_eq!(held.count(), 1);
    for work in [RoomWork::Named(naming), RoomWork::HeldItem(naming)] {
        let refused = call(&mina, "session-mina", work, &held, 100)
            .await
            .expect_err("the room stopped");
        assert_eq!(refused, RoomStop::RoomStopped.words());
    }
    assert_eq!(held.count(), 1, "no next wake or held continuation request");

    // A direct instruction to another member that is under its own limit still dispatches, and
    // the room's total rises above the budget; the same direct action at an own limit refuses.
    let before = known(&kira, &world.room);
    let other = Endpoint::new(20, 10, false);
    call(&joon, "session-joon", RoomWork::Operator, &other, 100)
        .await
        .expect("direct work is the operator's own");
    reported(&joon, "session-joon").await;
    quiesce(&hosts).await;
    let after = agree(&hosts, &world.room, known);
    assert!(
        after.0 > before.0,
        "the total rises: {before:?} -> {after:?}"
    );
    match first {
        Dimension::Tokens => assert!(after.0 > 1_000, "past the token budget: {after:?}"),
        Dimension::Cost => assert!(after.1 > 1_000, "past the money budget: {after:?}"),
    }
    act(
        &mina,
        "session-mina",
        RoomAction::SetOwnLimit {
            room: world.room,
            limit: tokens(10),
        },
    )
    .await
    .expect("Mina's operator lowers the own limit below what was spent");
    let at_limit = call(&mina, "session-mina", RoomWork::Operator, &held, 100)
        .await
        .expect_err("at its own limit");
    assert_eq!(at_limit, RoomStop::OwnLimit(Dimension::Tokens).words());
    assert_eq!(held.count(), 1);

    for host in [kira, mina, joon] {
        host.stop().await;
    }
}

#[tokio::test]
async fn w3_the_token_budget_crossed_first_closes_every_discussion_and_stops_the_room() {
    tokio::time::timeout(BIG_WAIT, budget_crossing(Dimension::Tokens))
        .await
        .expect("finishes in bounded time");
}

#[tokio::test]
async fn w3_the_money_budget_crossed_first_does_the_same() {
    tokio::time::timeout(BIG_WAIT, budget_crossing(Dimension::Cost))
        .await
        .expect("finishes in bounded time");
}

#[tokio::test]
async fn w3_a_room_with_no_discussion_is_still_stopped_with_one_budget_firing() {
    tokio::time::timeout(BIG_WAIT, async {
        let world = world(tokens(1_000), [tokens(5_000); 3]);
        world.replicate();
        let (kira, mina, joon) = world.boot(0.1).await;
        let hosts = [&kira, &mina, &joon];
        let spender = Endpoint::new(600, 403, false);
        call(&kira, "session-kira", RoomWork::Operator, &spender, 1_000)
            .await
            .expect("direct work");
        reported(&kira, "session-kira").await;
        quiesce(&hosts).await;
        let firings_each = agree(&hosts, &world.room, |host, room| {
            count_of(&firings(host, room), |firing| {
                matches!(firing, RuleFiring::Budget { .. })
            })
        });
        assert_eq!(firings_each, 1, "no discussion closed, one firing");
        let endpoint = Endpoint::new(1, 1, false);
        let naming = EntryHash::from_hash(Hash32::of(b"a naming"));
        assert_eq!(
            call(
                &mina,
                "session-mina",
                RoomWork::Named(naming),
                &endpoint,
                10
            )
            .await
            .unwrap_err(),
            RoomStop::RoomStopped.words()
        );
        assert_eq!(endpoint.count(), 0);
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── W4: the length of a discussion ───────────────────────────────────────────────────────────

/// `count` chats naming nobody in the discussion of `item`, from Mina's and Joon's operators.
async fn item_chats(mina: &Host, joon: &Host, item: EntryHash, count: usize) {
    for at in 0..count {
        let (host, session) = if at % 2 == 0 {
            (mina, "session-mina")
        } else {
            (joon, "session-joon")
        };
        act(
            host,
            session,
            RoomAction::Post {
                text: format!("a word {at}"),
                names: Vec::new(),
                reply_to: Some(item),
            },
        )
        .await
        .expect("an item chat is posted");
    }
}

fn close_of(host: &Host, room: &RoomId, item: &EntryHash) -> EntryHash {
    host.host
        .read_room(room, |store| {
            match store.projected().item(item).expect("item").discussion {
                DiscussionState::Closed { by, .. } => by,
                DiscussionState::Open => panic!("the discussion is open"),
            }
        })
        .expect("held")
}

async fn length_world() -> (World, Host, Host, Host, EntryHash, EntryHash) {
    let world = world(tokens(1_000_000), [tokens(5_000); 3]);
    world.replicate();
    let (kira, mina, joon) = world.boot(0.1).await;
    let items = post_items(
        &kira,
        "session-kira",
        &[("dev", "Parser"), ("dev", "Linter")],
    )
    .await;
    quiesce(&[&kira, &mina, &joon]).await;
    (world, kira, mina, joon, items[0], items[1])
}

#[tokio::test]
async fn w4_the_thirtieth_item_chat_closes_once_and_only_the_opener_reopens() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, kira, mina, joon, item, other) = length_world().await;
        let hosts = [&kira, &mina, &joon];
        let room = world.room;

        // Twenty-nine on the item, with chats on another item and room text between them: still
        // open, and the other item's chats are not this one's.
        item_chats(&mina, &joon, item, 14).await;
        item_chats(&mina, &joon, other, 5).await;
        act(
            &mina,
            "session-mina",
            RoomAction::Post {
                text: "room text, no item".to_owned(),
                names: Vec::new(),
                reply_to: None,
            },
        )
        .await
        .expect("room text");
        item_chats(&mina, &joon, item, 15).await;
        // A summary of the discussion by the mediator's agent counts for nothing.
        kira.host
            .agent_say(
                "session-kira",
                AgentSay::Summary {
                    text: "where we are".to_owned(),
                    covers: vec![item],
                },
            )
            .expect("the mediator's agent summarises the discussion");
        quiesce(&hosts).await;
        let (state, epoch, chats) = agree(&hosts, &room, |host, room| {
            discussion_of(host, room, &item)
        });
        assert_eq!((closed_by(&state), epoch, chats), (None, 0, 29));
        assert_eq!(notice_of(&kira, "session-kira"), None, "nothing to tell yet");

        // The thirtieth closes it once, on every host.
        item_chats(&mina, &joon, item, 1).await;
        quiesce(&hosts).await;
        let (state, epoch, chats) = agree(&hosts, &room, |host, room| {
            discussion_of(host, room, &item)
        });
        assert_eq!((closed_by(&state), epoch, chats), (Some(CloseReason::Length), 0, 30));
        assert_eq!(
            agree(&hosts, &room, |host, room| count_of(&firings(host, room), |firing| {
                matches!(firing, RuleFiring::LengthClose { item: closed, .. } if *closed == item)
            })),
            1
        );
        // Only the opener's operator is told, and it is told once: a notice, not a decision.
        let told = notice_of(&kira, "session-kira").expect("the opener is told");
        assert!(told.contains("30"), "{told}");
        assert_eq!(notice_of(&mina, "session-mina"), None);
        assert_eq!(notice_of(&joon, "session-joon"), None);

        // Another writer cannot reopen; the opener can, once, and a replay of the old close is
        // void.
        let close = close_of(&kira, &room, &item);
        assert_eq!(
            act(
                &mina,
                "session-mina",
                RoomAction::Reopen { room, item, close }
            )
            .await
            .unwrap_err(),
            RoomRefusal::NotOpener
        );
        act(
            &kira,
            "session-kira",
            RoomAction::Reopen { room, item, close },
        )
        .await
        .expect("the opener reopens");
        quiesce(&hosts).await;
        let (state, epoch, chats) = agree(&hosts, &room, |host, room| {
            discussion_of(host, room, &item)
        });
        assert_eq!((closed_by(&state), epoch, chats), (None, 1, 0), "peers record it");
        assert_eq!(
            act(
                &kira,
                "session-kira",
                RoomAction::Reopen { room, item, close }
            )
            .await
            .unwrap_err(),
            RoomRefusal::ReopenRefused,
            "an old close cannot be replayed"
        );

        // Twenty-nine fresh messages still leave it open; the thirtieth closes it again.
        item_chats(&mina, &joon, item, 29).await;
        quiesce(&hosts).await;
        let (state, epoch, chats) = agree(&hosts, &room, |host, room| {
            discussion_of(host, room, &item)
        });
        assert_eq!((closed_by(&state), epoch, chats), (None, 1, 29));
        item_chats(&mina, &joon, item, 1).await;
        quiesce(&hosts).await;
        let (state, epoch, _) = agree(&hosts, &room, |host, room| {
            discussion_of(host, room, &item)
        });
        assert_eq!((closed_by(&state), epoch), (Some(CloseReason::Length), 1));
        assert_eq!(
            agree(&hosts, &room, |host, room| count_of(&firings(host, room), |firing| {
                matches!(firing, RuleFiring::LengthClose { .. })
            })),
            2,
            "one firing per epoch"
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

#[tokio::test]
async fn w4_the_length_stop_runs_without_the_openers_host() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, kira, mina, joon, item, _) = length_world().await;
        let room = world.room;
        // The opener's daemon is off: nobody else may leave the discussion open past 30.
        kira.stop().await;
        item_chats(&mina, &joon, item, 29).await;
        quiesce(&[&mina, &joon]).await;
        act(
            &joon,
            "session-joon",
            RoomAction::Post {
                text: "the thirtieth".to_owned(),
                names: Vec::new(),
                reply_to: Some(item),
            },
        )
        .await
        .expect("the thirtieth chat is posted");
        // The host of the thirtieth chat wrote the close itself, after its own append: it did not
        // wait for another action or another host's entry.
        let (state, _, _) = discussion_of(&joon, &room, &item);
        assert_eq!(closed_by(&state), Some(CloseReason::Length));
        quiesce(&[&mina, &joon]).await;
        for host in [&mina, &joon] {
            let (state, epoch, chats) = discussion_of(host, &room, &item);
            assert_eq!(
                (closed_by(&state), epoch, chats),
                (Some(CloseReason::Length), 0, 30)
            );
        }
        // The thirty-first is refused on the host that wrote the close, not left to be void.
        let late = act(
            &mina,
            "session-mina",
            RoomAction::Post {
                text: "one more".to_owned(),
                names: Vec::new(),
                reply_to: Some(item),
            },
        )
        .await;
        assert!(late.is_err(), "the closed discussion takes no chat");
        for host in [mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

/// The thirtieth chat is the mediator's own, said through the agent's tool: its host writes the
/// close itself, after its own append, before any other host has heard of the chat.
#[tokio::test]
async fn w4_the_host_of_an_agents_thirtieth_chat_writes_the_close_itself() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, kira, mina, joon, item, _) = length_world().await;
        let room = world.room;
        item_chats(&mina, &joon, item, 29).await;
        quiesce(&[&kira, &mina, &joon]).await;
        let (state, _, chats) = discussion_of(&kira, &room, &item);
        assert_eq!((closed_by(&state), chats), (None, 29));
        // The mediator answers the last chat of the discussion.
        let last = kira
            .host
            .read_room(&room, |store| {
                store
                    .projected()
                    .posts()
                    .iter()
                    .rfind(|post| post.status == EntryStatus::Valid)
                    .map(|post| post.entry)
            })
            .expect("held")
            .expect("a chat");
        kira.host
            .agent_say(
                "session-kira",
                AgentSay::Chat {
                    text: "the thirtieth, from the mediator".to_owned(),
                    names: Vec::new(),
                    reply_to: Some(last),
                },
            )
            .expect("the mediator's agent posts on the item");
        // Read at once: a close that arrived from another host cannot be here yet.
        let (state, _, chats) = discussion_of(&kira, &room, &item);
        assert_eq!(
            (closed_by(&state), chats),
            (Some(CloseReason::Length), 30),
            "the host that appended the thirtieth chat wrote the close itself"
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

#[tokio::test]
async fn w4_a_manual_close_at_twenty_nine_and_a_reopen_start_the_count_again() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, kira, mina, joon, item, _) = length_world().await;
        let hosts = [&kira, &mina, &joon];
        let room = world.room;
        item_chats(&mina, &joon, item, 29).await;
        act(
            &kira,
            "session-kira",
            RoomAction::CloseDiscussion {
                item,
                proposal: None,
                kept: false,
            },
        )
        .await
        .expect("the opener closes it by hand");
        quiesce(&hosts).await;
        let (state, _, chats) = agree(&hosts, &room, |host, room| discussion_of(host, room, &item));
        assert_eq!((closed_by(&state), chats), (Some(CloseReason::Opener), 29));
        let close = close_of(&kira, &room, &item);
        act(
            &kira,
            "session-kira",
            RoomAction::Reopen { room, item, close },
        )
        .await
        .expect("a manual close is reopened by the opener");
        quiesce(&hosts).await;
        item_chats(&mina, &joon, item, 29).await;
        quiesce(&hosts).await;
        let (state, epoch, chats) =
            agree(&hosts, &room, |host, room| discussion_of(host, room, &item));
        assert_eq!((closed_by(&state), epoch, chats), (None, 1, 29));
        item_chats(&mina, &joon, item, 1).await;
        quiesce(&hosts).await;
        let (state, epoch, _) = agree(&hosts, &room, |host, room| discussion_of(host, room, &item));
        assert_eq!((closed_by(&state), epoch), (Some(CloseReason::Length), 1));
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

#[tokio::test]
async fn w4_a_holders_contribution_closes_by_contribution_and_nothing_reopens_it() {
    tokio::time::timeout(BIG_WAIT, async {
        let (world, kira, mina, joon, item, _) = length_world().await;
        let hosts = [&kira, &mina, &joon];
        let room = world.room;
        agent_work(&mina, "session-mina", AgentWork::Take { item })
            .await
            .expect("Mina's agent takes it");
        item_chats(&mina, &joon, item, 12).await;
        let space = tempfile::tempdir().expect("workspace");
        assert!(mina.host.bind_workspace(space.path().to_path_buf()));
        assert!(
            mina.host
                .bind_artifacts(Arc::new(FileSystemArtifactStore::new(space.path())))
        );
        let artifact = {
            FileSystemArtifactStore::new(space.path())
                .put(
                    EvidenceArtifactDraft {
                        kind: ArtifactKind::Evidence,
                        producer: AgentId::new(),
                        authority: CapabilityTokenId::nil(),
                        provenance: Vec::new(),
                        depends_on: Vec::new(),
                        review: None,
                        host: HostBinding::new("host", "workspace"),
                    },
                    b"the holder's report",
                )
                .await
                .expect("the artifact is stored")
                .id
        };
        agent_work(
            &mina,
            "session-mina",
            AgentWork::Contribute {
                item,
                artifact,
                summary: "a product".to_owned(),
                product: Product::Report,
                resolves: None,
            },
        )
        .await
        .expect("the holder contributes");
        quiesce(&hosts).await;
        let (state, _, _) = agree(&hosts, &room, |host, room| discussion_of(host, room, &item));
        assert_eq!(closed_by(&state), Some(CloseReason::Contribution));
        assert_eq!(
            agree(&hosts, &room, |host, room| count_of(
                &firings(host, room),
                |firing| { matches!(firing, RuleFiring::LengthClose { .. }) }
            )),
            0,
            "a contribution is not a length firing"
        );
        let close = close_of(&kira, &room, &item);
        assert_eq!(
            act(
                &kira,
                "session-kira",
                RoomAction::Reopen { room, item, close }
            )
            .await
            .unwrap_err(),
            RoomRefusal::ReopenRefused
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── W5: a wake hold between hosts ────────────────────────────────────────────────────────────

#[tokio::test]
async fn w5_a_hold_blocks_the_whole_post_until_the_target_releases_it_in_a_silent_room() {
    tokio::time::timeout(BIG_WAIT, async {
        let world = world(tokens(1_000_000), [tokens(5_000); 3]);
        world.replicate();
        let (kira, mina, joon) = world.boot(0.1).await;
        let hosts = [&kira, &mina, &joon];
        let room = world.room;
        let name = |who: u8, words: &str| RoomAction::Post {
            text: words.to_owned(),
            names: vec![peer_of(who)],
            reply_to: None,
        };

        act(&kira, "session-kira", name(MINA, "mina, please look"))
            .await
            .expect("an ordinary naming");
        let naming = kira
            .host
            .read_room(&room, |store| {
                store.projected().posts().last().map(|post| post.entry)
            })
            .expect("held")
            .expect("a post");
        quiesce(&hosts).await;
        // The target's host publishes the hold; a sender cannot set another target's clock.
        {
            let host = Arc::clone(&mina.host);
            let waker = peer_of(KIRA);
            blocking(move || host.publish_wake_hold(&room, &waker, &naming))
                .await
                .expect("the target's host holds the waker");
        }
        quiesce(&hosts).await;
        // Both operators see one hold, and both are told.
        for (host, session) in [(&kira, "session-kira"), (&mina, "session-mina")] {
            let view = host
                .host
                .view_for(session, ViewAudience::Writer)
                .expect("view");
            assert_eq!(view.spend.holds.len(), 1);
        }
        assert_eq!(
            kira.host
                .read_room(&room, |store| count_of(
                    &store.projected().rule_firings(),
                    |firing| matches!(firing, RuleFiring::WakeHold { .. })
                ))
                .expect("held"),
            1
        );
        assert!(notice_of(&kira, "session-kira").is_some());
        assert!(notice_of(&mina, "session-mina").is_some());

        // The next naming of the same target is refused before anything is written; another
        // target is not held; text that names nobody is not either.
        let written = entries_of(&kira, &room);
        assert_eq!(
            act(&kira, "session-kira", name(MINA, "mina, again"))
                .await
                .unwrap_err(),
            RoomRefusal::WakeHeld
        );
        assert_eq!(entries_of(&kira, &room), written, "no copy, no retry");
        act(&kira, "session-kira", name(JOON, "joon, a look"))
            .await
            .expect("a different target is not held");

        // Only the target's writer releases; nothing else needs to happen in the room.
        let hold = mina
            .host
            .view_for("session-mina", ViewAudience::Writer)
            .expect("view")
            .spend
            .holds[0]
            .entry;
        assert_eq!(
            act(
                &kira,
                "session-kira",
                RoomAction::ReleaseWakeHold { room, hold }
            )
            .await
            .unwrap_err(),
            RoomRefusal::NotHoldTarget,
            "the waker cannot release its own hold"
        );
        act(
            &mina,
            "session-mina",
            RoomAction::ReleaseWakeHold { room, hold },
        )
        .await
        .expect("the target's operator releases it");
        quiesce(&hosts).await;
        act(&kira, "session-kira", name(MINA, "mina, now"))
            .await
            .expect("the hold cleared without another incoming chat");
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

#[tokio::test]
async fn w5_a_quiet_member_spends_nothing_while_two_others_work() {
    tokio::time::timeout(BIG_WAIT, async {
        let world = world(tokens(1_000_000), [tokens(5_000); 3]);
        world.replicate();
        let (kira, mina, joon) = world.boot(0.1).await;
        let hosts = [&kira, &mina, &joon];
        // Joon's docs agent has spent something before the others start.
        let joon_endpoint = Endpoint::new(30, 20, false);
        call(
            &joon,
            "session-joon",
            RoomWork::Operator,
            &joon_endpoint,
            100,
        )
        .await
        .expect("Joon's earlier direct work");
        reported(&joon, "session-joon").await;
        quiesce(&hosts).await;
        let settled = |host: &Host, session: &str| {
            host.host
                .room_gate(session)
                .expect("reads")
                .expect("metered")
                .account
                .reading()
                .settled
        };
        let before = settled(&joon, "session-joon");
        assert_eq!(before.tokens, 50, "a nonzero total to hold unchanged");

        // Two others work, in the room and at their endpoints; nothing names Joon and no item
        // is his domain's.
        for (host, session) in [(&kira, "session-kira"), (&mina, "session-mina")] {
            let endpoint = Endpoint::new(7, 3, false);
            for _ in 0..3 {
                call(host, session, RoomWork::Operator, &endpoint, 50)
                    .await
                    .expect("fits");
            }
            reported(host, session).await;
            act(
                host,
                session,
                RoomAction::Post {
                    text: "working on it".to_owned(),
                    names: Vec::new(),
                    reply_to: None,
                },
            )
            .await
            .expect("room text");
        }
        quiesce(&hosts).await;
        assert_eq!(settled(&joon, "session-joon"), before, "no spend");
        assert_eq!(
            joon_endpoint.count(),
            1,
            "no request reached Joon's endpoint"
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── W6: what an operator's screen says of a member ───────────────────────────────────────────

#[tokio::test]
async fn w6_the_strongest_state_leads_and_the_others_stay_in_details() {
    tokio::time::timeout(BIG_WAIT, async {
        // Kira's own limit is small, so that her own spend can reach it.
        let world = world(
            tokens(1_000_000),
            [tokens(1_500), tokens(5_000), tokens(5_000)],
        );
        let item = open(&world.kira.data(), &world.genesis)
            .append_local(
                &signer(KIRA),
                Draft {
                    actor: Actor::Operator,
                    at_ms: 30,
                    kind: Kind::Item,
                    body: ItemBody {
                        domain: "dev".to_owned(),
                        title: "Parser".to_owned(),
                    }
                    .to_value()
                    .expect("item body"),
                },
            )
            .expect("the item is stored")
            .hash();
        world.replicate();
        let (kira, mina, joon) = world.boot(0.1).await;
        let hosts = [&kira, &mina, &joon];
        let room = world.room;
        let attention = |host: &Host, session: &str| -> Vec<Attention> {
            let view = host
                .host
                .view_for(session, ViewAudience::Writer)
                .expect("view");
            view.spend
                .members
                .iter()
                .find(|member| member.peer == peer_of(KIRA))
                .expect("Kira is a member")
                .attention
                .clone()
        };
        let both_screens = |expected: Vec<Attention>| {
            assert_eq!(attention(&mina, "session-mina"), expected);
            assert_eq!(attention(&joon, "session-joon"), expected);
        };
        both_screens(vec![Attention::Quiet]);

        // Working: Kira's agent holds the item.
        agent_work(&kira, "session-kira", AgentWork::Take { item })
            .await
            .expect("Kira's agent takes it");
        quiesce(&hosts).await;
        both_screens(vec![Attention::Working]);

        // Named: a message that names Kira's agent is queued on its host.
        act(
            &mina,
            "session-mina",
            RoomAction::Post {
                text: "kira, a question".to_owned(),
                names: vec![peer_of(KIRA)],
                reply_to: None,
            },
        )
        .await
        .expect("Mina names Kira");
        let asked = mina
            .host
            .read_room(&room, |store| {
                store.projected().posts().last().map(|post| post.entry)
            })
            .expect("held")
            .expect("a post");
        quiesce(&hosts).await;
        {
            let host = Arc::clone(&kira.host);
            blocking(move || host.record_wake(&room, &asked, WakeClass::Queued, None))
                .await
                .expect("Kira's host records the queued wake");
        }
        quiesce(&hosts).await;
        both_screens(vec![Attention::Named, Attention::Working]);

        // Held: Kira named Mina too often, and Mina's host says so.
        act(
            &kira,
            "session-kira",
            RoomAction::Post {
                text: "mina, a look".to_owned(),
                names: vec![peer_of(MINA)],
                reply_to: None,
            },
        )
        .await
        .expect("Kira names Mina");
        let naming = kira
            .host
            .read_room(&room, |store| {
                store.projected().posts().last().map(|post| post.entry)
            })
            .expect("held")
            .expect("a post");
        quiesce(&hosts).await;
        {
            let host = Arc::clone(&mina.host);
            let waker = peer_of(KIRA);
            blocking(move || host.publish_wake_hold(&room, &waker, &naming))
                .await
                .expect("held");
        }
        quiesce(&hosts).await;
        both_screens(vec![
            Attention::HeldWakeLimit,
            Attention::Named,
            Attention::Working,
        ]);

        // Waiting on approval, and at its own limit, are stronger still.
        {
            let host = Arc::clone(&kira.host);
            blocking(move || host.approval_publish_wait(&room, "req-1", WaitClass::Ordinary))
                .await
                .expect("Kira's agent waits for its operator");
        }
        quiesce(&hosts).await;
        both_screens(vec![
            Attention::WaitingOnApproval,
            Attention::HeldWakeLimit,
            Attention::Named,
            Attention::Working,
        ]);
        let spender = Endpoint::new(1_000, 600, false);
        call(&kira, "session-kira", RoomWork::Operator, &spender, 1_000)
            .await
            .expect("direct work within the room's budget");
        reported(&kira, "session-kira").await;
        quiesce(&hosts).await;
        both_screens(vec![
            Attention::AtLimit,
            Attention::WaitingOnApproval,
            Attention::HeldWakeLimit,
            Attention::Named,
            Attention::Working,
        ]);
        let view = spend_view(
            &kira
                .host
                .read_room(&room, |store| store.projected().clone())
                .expect("held"),
            &peer_of(KIRA),
        );
        assert_eq!(view.own_band, Band::Reached);

        // A naming that was served stands only until the member has spoken since: Kira wrote
        // after Mina's message, so the admitted wake no longer leaves her `named`.
        {
            let host = Arc::clone(&kira.host);
            blocking(move || host.record_wake(&room, &asked, WakeClass::Admitted, None))
                .await
                .expect("Kira's host records the admitted wake");
        }
        quiesce(&hosts).await;
        both_screens(vec![
            Attention::AtLimit,
            Attention::WaitingOnApproval,
            Attention::HeldWakeLimit,
            Attention::Working,
        ]);
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

// ── W7: the arithmetic, and who is told once ─────────────────────────────────────────────────

fn spend_entry(data: &Path, genesis: &VerifiedEntry, who: u8, tokens: u64, micros: Option<u64>) {
    open(data, genesis)
        .append_local(
            &signer(who),
            Draft {
                actor: Actor::Agent,
                at_ms: 50,
                kind: Kind::Spend,
                body: SpendBody {
                    tokens,
                    cost_micros: micros,
                }
                .to_value()
                .expect("spend body"),
            },
        )
        .expect("the report is stored");
}

#[tokio::test]
async fn w7_known_spend_is_a_lower_bound_in_every_delivery_order() {
    // Kira reports $0.40 and then $0.74; Mina $0.84; Aria $0.52; Bram a confirmed $0.00; Joon
    // $0.31 and then leaves; Cleo has made no report. At least $2.41, plus unknown: not $2.81.
    const ARIA: u8 = 61;
    const BRAM: u8 = 62;
    const CLEO: u8 = 63;
    let mut seen = Vec::new();
    for first in [MINA, JOON] {
        tokio::time::timeout(BIG_WAIT, async {
            let world = world(both(1_000_000, 100_000_000), [tokens(5_000); 3]);
            for (seed, name) in [(ARIA, "Aria"), (BRAM, "Bram"), (CLEO, "Cleo")] {
                admit8(
                    &world.kira.data(),
                    &world.genesis,
                    &signer(KIRA),
                    &signer(seed),
                    name,
                    "dev",
                    tokens(5_000),
                );
            }
            world.replicate();
            let data = world.kira.data();
            spend_entry(&data, &world.genesis, KIRA, 400, Some(400_000));
            spend_entry(&data, &world.genesis, KIRA, 740, Some(740_000));
            spend_entry(&data, &world.genesis, ARIA, 520, Some(520_000));
            spend_entry(&data, &world.genesis, BRAM, 10, Some(0));
            // Mina's and Joon's reports are written on their own replicas.
            spend_entry(&world.mina.data(), &world.genesis, MINA, 840, Some(840_000));
            spend_entry(&world.joon.data(), &world.genesis, JOON, 310, Some(310_000));
            let (kira, mina, joon) = world.boot(0.1).await;
            let hosts = [&kira, &mina, &joon];
            let first_host = if first == MINA { &mina } else { &joon };
            pass(first_host, &hosts).await;
            quiesce(&hosts).await;
            // Joon leaves for good; his last report stays counted.
            act(&joon, "session-joon", RoomAction::Leave)
                .await
                .expect("Joon leaves");
            quiesce(&hosts).await;
            let room = world.room;
            let totals = agree(&hosts, &room, |host, room| {
                host.host
                    .read_room(room, |store| {
                        let totals = store.projected().room_spend().totals();
                        (
                            totals.tokens,
                            totals.tokens_unknown,
                            totals.cost_micros,
                            totals.cost_unknown,
                        )
                    })
                    .expect("held")
            });
            assert_eq!(
                totals,
                (740 + 520 + 10 + 840 + 310, true, 2_410_000, true),
                "at least $2.41, plus unknown, not $2.81"
            );
            seen.push((totals, agree(&hosts, &room, firings)));
            for host in [kira, mina, joon] {
                host.stop().await;
            }
        })
        .await
        .expect("finishes in bounded time");
    }
    assert_eq!(seen[0], seen[1], "the same record in either delivery order");
}

#[tokio::test]
async fn w7_a_warning_is_told_once_to_the_audience_it_belongs_to() {
    tokio::time::timeout(BIG_WAIT, async {
        // The room's budget is 1 000 tokens; Mina's own limit is 500.
        let world = world(tokens(1_000), [tokens(5_000), tokens(500), tokens(5_000)]);
        world.replicate();
        let (kira, mina, joon) = world.boot(0.1).await;
        let hosts = [&kira, &mina, &joon];
        let room = world.room;

        // 399 of 500 is just below four fifths of Mina's own limit: nobody is told.
        let step = |usage: u32| Endpoint::new(usage, 0, false);
        call(&mina, "session-mina", RoomWork::Operator, &step(399), 50)
            .await
            .expect("fits");
        reported(&mina, "session-mina").await;
        quiesce(&hosts).await;
        for (host, session) in [(&kira, "session-kira"), (&mina, "session-mina")] {
            assert_eq!(notice_of(host, session), None);
        }

        // One more token is exactly four fifths: only Mina's operator is told, once.
        call(&mina, "session-mina", RoomWork::Operator, &step(1), 50)
            .await
            .expect("fits");
        reported(&mina, "session-mina").await;
        quiesce(&hosts).await;
        let own = notice_of(&mina, "session-mina").expect("the owner is told");
        assert!(own.contains("limit"), "{own}");
        assert_eq!(notice_of(&kira, "session-kira"), None);
        assert_eq!(notice_of(&joon, "session-joon"), None);

        // Redrawing, reconnecting (a new host over the same disk) and replaying tell nothing
        // again: the latch is kept beside the room before the sentence is said.
        let latch = mina
            .host
            .view_for("session-mina", ViewAudience::Writer)
            .expect("view")
            .room;
        assert_eq!(latch, room);
        let told = std::fs::read_to_string(
            world
                .mina
                .data()
                .join("shared-rooms")
                .join(room.to_hex())
                .join("notices.json"),
        )
        .expect("the notice was kept before it was said");
        assert!(told.contains("own-near:tokens:500"), "{told}");

        // The room's warning arrives on every operator's host, once, when known spend meets
        // four fifths of the budget (800), and nobody's own warning is repeated by it.
        call(&kira, "session-kira", RoomWork::Operator, &step(401), 50)
            .await
            .expect("fits");
        reported(&kira, "session-kira").await;
        quiesce(&hosts).await;
        for (host, session) in [
            (&kira, "session-kira"),
            (&mina, "session-mina"),
            (&joon, "session-joon"),
        ] {
            let room_notice = notice_of(host, session).expect("every operator is told");
            assert!(room_notice.contains("room"), "{room_notice}");
        }
        quiesce(&hosts).await;
        let after = std::fs::read_to_string(
            world
                .mina
                .data()
                .join("shared-rooms")
                .join(room.to_hex())
                .join("notices.json"),
        )
        .expect("kept");
        assert!(after.contains("room-near:tokens:1000"), "{after}");
        assert_eq!(
            after.matches("own-near").count(),
            1,
            "the owner's own warning is not told again"
        );
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}

#[tokio::test]
async fn w7_accepted_work_has_no_ratio_before_it_is_accepted() {
    tokio::time::timeout(BIG_WAIT, async {
        let world = world(tokens(1_000_000), [tokens(5_000); 3]);
        world.replicate();
        let (kira, mina, joon) = world.boot(0.1).await;
        let view = kira
            .host
            .view_for("session-kira", ViewAudience::Writer)
            .expect("view");
        assert!(view.spend.accepted.is_none(), "nothing accepted, no ratio");
        for host in [kira, mina, joon] {
            host.stop().await;
        }
    })
    .await
    .expect("finishes in bounded time");
}
