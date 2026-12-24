//! Story 28.1 (slice 2, unit C): `CreateRoom` through the real server and its frames.
//!
//! The switch is read live, a refusal leaves no file and no key behind, only the current
//! trusted-local read-write writer creates a room, a room outlives the server object that made
//! it, two creators of one session leave one room, every limit is refused with its own reason,
//! and no refusal repeats what the writer typed or where the files are.
//!
//! Child module of `server.rs` (declared with `#[cfg(test)] mod shared_room_tests;`), so it
//! reaches the private registry and frame dispatcher.

use super::*;
use crate::adapters::daemon::protocol::CreateRoomOutcome;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::rap::IdentityKeyStore;
use crate::adapters::shared_room::{
    Budget, NewRoom, RoomHost, RoomRefusal, RoomStore, RoomView, bound_room,
};
use crate::domain::clock::SystemClock;
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, PortDimension, PricingConfig, ProviderConfig, RoomsConfig};
use arc_swap::ArcSwap;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

const NAME: &str = "SECRET-ROOM-NAME";
const TOPIC: &str = "SECRET-ROOM-TOPIC";
const KEY_FILE: &str = "peer-identity.pkcs8.der";
const ROOMS_DIR: &str = "shared-rooms";

fn config(rooms_on: bool) -> AppConfig {
    AppConfig {
        rooms: RoomsConfig { enabled: rooms_on },
        ..AppConfig::default()
    }
}

fn rate() -> PricingConfig {
    PricingConfig {
        input_per_million: 1.0,
        output_per_million: 2.0,
        cache_creation_per_million: None,
        cache_read_per_million: None,
        reasoning_per_million: None,
    }
}

/// Rooms on, serving `model`, with a price for each key in `priced` (and no other).
fn routed(model: &str, priced: &[&str]) -> AppConfig {
    AppConfig {
        model: model.to_owned(),
        pricing: priced
            .iter()
            .map(|key| ((*key).to_owned(), rate()))
            .collect(),
        ..config(true)
    }
}

/// Rooms on, serving through the one enabled provider `local` whose model is `model`.
fn via_provider(model: &str, priced: &[&str]) -> AppConfig {
    let provider = ProviderConfig {
        provider_id: "local".to_owned(),
        model_id: model.to_owned(),
        api_key_env: "LOCAL_KEY".to_owned(),
        auth_header: None,
        enabled: true,
        kind: None,
        base_url: None,
        context_window: None,
        supports_tools: None,
        discover_models: false,
        model_filter: vec!["*".to_owned()],
        cache_ttl_seconds: 3600,
        effort_dialect: None,
    };
    AppConfig {
        provider: BTreeMap::from([("local".to_owned(), provider)]),
        ..routed("priced-default", priced)
    }
}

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

fn tokens_and_zero_money() -> Budget {
    Budget {
        tokens: Some(5),
        cost_micros: Some(0),
    }
}

fn no_dimension() -> Budget {
    Budget {
        tokens: None,
        cost_micros: None,
    }
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("a readable directory")
        .map(|entry| entry.expect("an entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The rooms in `data`: every entry of the rooms directory that is not the lock or staging.
fn rooms_in(data: &Path) -> usize {
    let names = names_in(&data.join(ROOMS_DIR));
    names.iter().filter(|n| !n.starts_with('.')).count()
}

fn refusal(outcome: &CreateRoomOutcome) -> RoomRefusal {
    match outcome {
        CreateRoomOutcome::Refused { reason } => *reason,
        CreateRoomOutcome::Created { .. } => panic!("expected a refusal, got a room"),
    }
}

fn created(outcome: CreateRoomOutcome) -> RoomView {
    match outcome {
        CreateRoomOutcome::Created { view } => view,
        CreateRoomOutcome::Refused { reason } => panic!("expected a room, refused: {reason}"),
    }
}

fn text_of(frame: &DaemonFrame) -> String {
    serde_json::to_string(frame).expect("frame encodes")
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

/// One `CreateRoom` frame from `who`, and the one answer it gets.
async fn send(
    server: &AttachServer,
    who: &mut Attached,
    name: &str,
    topic: &str,
    limits: (Budget, Budget),
) -> CreateRoomOutcome {
    let frame = ClientFrame::CreateRoom {
        name: name.to_owned(),
        topic: topic.to_owned(),
        budget: limits.0,
        own_limit: limits.1,
    };
    server
        .handle_client_frame_tiered(frame, who.mode, who.tier, who.id)
        .await;
    let answer = who.rx.try_recv().expect("an answer");
    let DaemonFrame::CreateRoomResult { outcome } = answer else {
        panic!("the answer to CreateRoom is a CreateRoomResult");
    };
    assert!(who.rx.try_recv().is_err(), "exactly one answer");
    outcome
}

fn fine() -> (Budget, Budget) {
    (tokens(1), tokens(1))
}

/// An attach server for `session`, bound to the rooms store in `data`, reading `live` on every
/// frame, with its trusted-local read-write writer (connection 1) holding the lease.
struct Rig {
    server: Arc<AttachServer>,
    writer: Attached,
    /// The daemon's workspace, kept apart from the data directory the tests inspect.
    _workspace: tempfile::TempDir,
}

impl Rig {
    async fn new(data: &Path, session: &str, live: &Arc<ArcSwap<AppConfig>>) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
            workspace.path().to_path_buf(),
            Arc::clone(live),
            Arc::new(NoOpMemory),
            Arc::new(NoOpStorage),
            Arc::new(NoOpSecurity),
            Arc::new(NoOpPersona),
            Arc::new(crate::adapters::rap::PeerTopicStore::new()),
            Box::new(|| {
                Err(AdapterCompositionError::UnknownAdapter {
                    port: PortDimension::Tools,
                    name: "no runtime in a room test".into(),
                    available: vec![],
                })
            }),
        ));
        let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
        let conversation = Conversation {
            id: session.to_owned(),
            ..Conversation::default()
        };
        let server = AttachServer::new(core, Arc::new(Mutex::new(conversation)), domain_tx);
        assert!(server.bind_shared_rooms(data.to_path_buf()));
        let local = ConnectionTier::TrustedLocal;
        let writer = attach(&server, 1, AttachMode::ReadWrite, local).await;
        server.last_writer_conn_id.store(1, Ordering::SeqCst);
        Self {
            server,
            writer,
            _workspace: workspace,
        }
    }

    /// The session this server's conversation is, from now on.
    async fn session(&self, id: &str) {
        self.server.conversation.lock().await.id = id.to_owned();
    }

    async fn ask(
        &mut self,
        name: &str,
        topic: &str,
        limits: (Budget, Budget),
    ) -> CreateRoomOutcome {
        send(&self.server, &mut self.writer, name, topic, limits).await
    }

    /// A well-formed ask: the name and topic the secrecy checks look for.
    async fn create(&mut self) -> CreateRoomOutcome {
        self.ask(NAME, TOPIC, (tokens(10_000), tokens(2_000))).await
    }

    async fn refused(&mut self) -> RoomRefusal {
        refusal(&self.create().await)
    }

    async fn limit(&mut self, name: &str, topic: &str, limits: (Budget, Budget)) -> RoomRefusal {
        refusal(&self.ask(name, topic, limits).await)
    }
}

fn host(data: &Path, live: &Arc<ArcSwap<AppConfig>>, lease_live: bool) -> RoomHost {
    RoomHost::new(
        data.to_path_buf(),
        Arc::clone(live),
        Arc::new(SystemClock::default()),
        Arc::new(move |_: u64| lease_live),
    )
}

fn new_room() -> NewRoom {
    NewRoom {
        session: "session-a".to_owned(),
        name: NAME.to_owned(),
        topic: TOPIC.to_owned(),
        budget: tokens(10_000),
        own_limit: tokens(2_000),
    }
}

/// Rooms off: refused whatever the writer asks, before the key is read and before any file is
/// made. The key here would be refused as unsafe if anyone read it.
#[tokio::test]
async fn rooms_off_refuses_before_a_key_is_read_or_a_file_is_touched() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(false)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    chmod(&data.path().join(KEY_FILE), 0o644);
    let before = names_in(data.path());

    assert_eq!(rig.refused().await, RoomRefusal::RoomsOff);
    assert_eq!(names_in(data.path()), before, "nothing was created");

    // Control: the same frame with the switch on does read the key, and refuses this one.
    live.store(Arc::new(config(true)));
    assert_eq!(rig.refused().await, RoomRefusal::IdentityUnreadable);
    assert_eq!(names_in(data.path()), before, "still nothing was created");
}

/// A host without a peer identity refuses and does not make one: the key is read-only here.
#[tokio::test]
async fn a_host_without_an_identity_refuses_and_creates_neither_key_nor_room() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;

    assert_eq!(rig.refused().await, RoomRefusal::NoIdentity);
    let left = names_in(data.path());
    assert!(left.is_empty(), "no key and no rooms directory: {left:?}");
}

/// The switch is read on every frame: turned off after a room exists, the next ask is refused.
#[tokio::test]
async fn the_switch_is_read_live_on_every_frame() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;

    created(rig.create().await);
    live.store(Arc::new(config(false)));
    rig.session("session-b").await;
    assert_eq!(rig.refused().await, RoomRefusal::RoomsOff);
    assert_eq!(bound_room(data.path(), "session-b").unwrap(), None);
}

/// Only the current trusted-local read-write writer creates a room: an observer, a peer, a
/// replaced writer and a writer that left each get a refusal and no file.
#[tokio::test]
async fn a_stale_or_read_only_writer_creates_nothing() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let local = ConnectionTier::TrustedLocal;
    let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
    let mut peer = attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    // Read-write and trusted-local, but never granted the lease the writer holds.
    let mut replaced = attach(&rig.server, 4, AttachMode::ReadWrite, local).await;
    let limits = (tokens(10_000), tokens(2_000));

    let outcome = send(&rig.server, &mut mirror, NAME, TOPIC, limits).await;
    assert_eq!(refusal(&outcome), RoomRefusal::NotWriter);
    let outcome = send(&rig.server, &mut peer, NAME, TOPIC, limits).await;
    assert_eq!(refusal(&outcome), RoomRefusal::NotTrustedLocal);
    let outcome = send(&rig.server, &mut replaced, NAME, TOPIC, limits).await;
    assert_eq!(refusal(&outcome), RoomRefusal::NotWriter);
    assert!(!data.path().join(ROOMS_DIR).exists());
    assert_eq!(bound_room(data.path(), "session-a").unwrap(), None);

    // Control: the writer itself creates, so the refusals above were the gate's.
    created(rig.create().await);

    // A writer that detached holds no lease; reconnecting under its old id is no new grant.
    rig.session("session-b").await;
    rig.server.registry.lock().await.remove(1);
    let mut ghost = attach(&rig.server, 1, AttachMode::ReadWrite, local).await;
    let outcome = send(&rig.server, &mut ghost, NAME, TOPIC, limits).await;
    assert_eq!(refusal(&outcome), RoomRefusal::NotWriter);
    assert_eq!(bound_room(data.path(), "session-b").unwrap(), None);
}

/// The host asks the lease again immediately before it writes: a writer replaced while the
/// entry was being signed creates nothing, even though its frame passed dispatch.
#[test]
fn a_lease_lost_after_dispatch_creates_nothing() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let lease = WriterLease::authenticated(1);

    let lost = host(data.path(), &live, false).create(&lease, new_room());
    assert_eq!(lost.unwrap_err(), RoomRefusal::NotWriter);
    assert!(!data.path().join(ROOMS_DIR).exists());
    let held = host(data.path(), &live, true).create(&lease, new_room());
    assert!(held.is_ok(), "control");
}

/// The lease the dispatcher checks and the probe the host asks at the write are one fact.
#[tokio::test]
async fn the_probe_the_host_asks_agrees_with_the_live_lease() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let rig = Rig::new(data.path(), "session-a", &live).await;
    let probe = rig.server.lease_probe();
    assert!(probe(1) && rig.server.writer_lease_live(1));

    let _second = attach(
        &rig.server,
        2,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    rig.server.last_writer_conn_id.store(2, Ordering::SeqCst);
    assert!(!probe(1) && probe(2));
    rig.server.registry.lock().await.remove(2);
    assert!(!probe(2) && !rig.server.writer_lease_live(2));
}

/// A created room is answered with its view (the creator alone), is bound to the session
/// through the store, and is still there, signed by the host's identity, when a new server
/// object opens the same data directory.
#[tokio::test]
async fn create_returns_the_view_and_the_room_survives_a_restart() {
    let data = tempfile::tempdir().unwrap();
    let signer = IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;

    let view = created(rig.create().await);
    assert_eq!((view.name.as_str(), view.topic.as_str()), (NAME, TOPIC));
    assert_eq!(view.budget, tokens(10_000));
    assert_eq!(view.version, 1);
    assert_eq!(view.members.len(), 1, "the creator alone");
    let creator = &view.members[0];
    assert!(creator.creator);
    assert_eq!(creator.peer, signer.identity().peer_id);
    assert_eq!(creator.own_limit, tokens(2_000));
    let bound = bound_room(data.path(), "session-a").unwrap();
    assert_eq!(bound, Some(view.room));

    // The server object goes away; a new one over the same directory finds the same room.
    drop(rig);
    let reopened = RoomStore::open_verified(data.path(), &view.room).unwrap();
    assert_eq!(reopened.session(), "session-a");
    let author = &reopened.genesis().entry().author;
    assert_eq!(*author, signer.identity().peer_id);
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    assert_eq!(rig.refused().await, RoomRefusal::AlreadyInRoom);
    assert_eq!(rooms_in(data.path()), 1);
    assert_eq!(bound_room(data.path(), "session-a").unwrap(), bound);
}

/// Two creators of one session (two server objects over one data directory, as two daemons
/// would be) leave exactly one room: one is answered with it, the other is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_creates_of_one_session_leave_one_room() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut one = Rig::new(data.path(), "round-0", &live).await;
    let mut two = Rig::new(data.path(), "round-0", &live).await;

    for round in 0..8_usize {
        let session = format!("round-{round}");
        one.session(&session).await;
        two.session(&session).await;
        let (a, b) = tokio::join!(one.create(), two.create());
        let (made, refused): (Vec<_>, Vec<_>) = [a, b]
            .into_iter()
            .partition(|outcome| matches!(outcome, CreateRoomOutcome::Created { .. }));
        assert_eq!((made.len(), refused.len()), (1, 1), "round {round}");
        assert_eq!(refusal(&refused[0]), RoomRefusal::AlreadyInRoom);
        let view = created(made[0].clone());
        let bound = bound_room(data.path(), &session).unwrap();
        assert_eq!(bound, Some(view.room), "round {round}");
        assert_eq!(rooms_in(data.path()), round + 1, "one room per session");
    }
}

/// Each limit is refused with its own reason and before any file exists: there is no key in
/// this data directory, and no limit refusal asks for it.
#[tokio::test]
async fn each_limit_is_refused_with_its_reason() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let long_name = "n".repeat(41);
    let wide_name = "é".repeat(21); // 21 characters, 42 bytes
    let long_topic = "t".repeat(101);

    let got = rig.limit("", "t", fine()).await;
    assert_eq!(got, RoomRefusal::NameEmpty);
    let got = rig.limit("  ", "t", fine()).await;
    assert_eq!(got, RoomRefusal::NameEmpty);
    let got = rig.limit(&long_name, "t", fine()).await;
    assert_eq!(got, RoomRefusal::NameTooLong);
    let got = rig.limit(&wide_name, "t", fine()).await;
    assert_eq!(got, RoomRefusal::NameTooLong);
    let got = rig.limit("a\nb", "t", fine()).await;
    assert_eq!(got, RoomRefusal::NameNotOneLine);
    let got = rig.limit("n", &long_topic, fine()).await;
    assert_eq!(got, RoomRefusal::TopicTooLong);
    let got = rig.limit("n", "a\r\nb", fine()).await;
    assert_eq!(got, RoomRefusal::TopicNotOneLine);
    let got = rig.limit("n", "t", (no_dimension(), tokens(1))).await;
    assert_eq!(got, RoomRefusal::BudgetNoDimension);
    let got = rig.limit("n", "t", (tokens(0), tokens(1))).await;
    assert_eq!(got, RoomRefusal::BudgetZero);
    let got = rig.limit("n", "t", (money(0), tokens(1))).await;
    assert_eq!(got, RoomRefusal::BudgetZero);
    let got = rig
        .limit("n", "t", (tokens_and_zero_money(), tokens(1)))
        .await;
    assert_eq!(got, RoomRefusal::BudgetZero);
    let got = rig.limit("n", "t", (tokens(1), no_dimension())).await;
    assert_eq!(got, RoomRefusal::OwnLimitNoDimension);
    let got = rig.limit("n", "t", (tokens(1), tokens(0))).await;
    assert_eq!(got, RoomRefusal::OwnLimitZero);
    let got = rig
        .limit("n", "t", (tokens(1), tokens_and_zero_money()))
        .await;
    assert_eq!(got, RoomRefusal::OwnLimitZero);

    assert!(names_in(data.path()).is_empty(), "no refusal made a file");
}

/// The limits' edges are accepted: 40 bytes of name, 100 bytes of topic, an empty topic, one
/// dimension of either kind on a priced route.
#[tokio::test]
async fn the_edges_of_each_limit_are_accepted() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "edge-0", &live).await;

    let (name, topic) = ("n".repeat(40), "t".repeat(100));
    let view = created(rig.ask(&name, &topic, fine()).await);
    assert_eq!((view.name, view.topic), (name, topic));

    rig.session("edge-1").await;
    let name = "é".repeat(20); // 40 bytes
    let view = created(rig.ask(&name, "", (money(1), money(1))).await);
    assert_eq!((view.name, view.topic.as_str()), (name, ""));

    rig.session("edge-2").await;
    let widest = (tokens(u64::MAX), money(u64::MAX));
    let view = created(rig.ask("n", "t", widest).await);
    assert_eq!(view.budget, tokens(u64::MAX));
    assert_eq!(view.members[0].own_limit, money(u64::MAX));
}

/// Money is accepted only where the route has a price, for the room budget and for the own
/// limit alike; a token limit never needs one.
#[tokio::test]
async fn money_needs_a_priced_route() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(routed("unpriced-model", &[])));
    let mut rig = Rig::new(data.path(), "money-0", &live).await;

    let got = rig.limit("n", "t", (money(5), tokens(1))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced);
    let got = rig.limit("n", "t", (tokens(1), money(5))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced);
    let got = rig.limit("n", "t", (money(5), money(5))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced);
    assert!(!data.path().join(ROOMS_DIR).exists());
    created(rig.ask("n", "t", (tokens(5), tokens(5))).await);

    // A price for the model makes the same ask acceptable.
    live.store(Arc::new(routed("priced-model", &["priced-model"])));
    rig.session("money-1").await;
    created(rig.ask("n", "t", (money(5), money(5))).await);

    // The route is the enabled provider's model, not the configured default: a price for
    // the default does not pay for a provider whose model has none.
    live.store(Arc::new(via_provider("local-model", &["priced-default"])));
    rig.session("money-2").await;
    let got = rig.limit("n", "t", (money(5), tokens(1))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced);
    live.store(Arc::new(via_provider(
        "local-model",
        &["local/local-model"],
    )));
    created(rig.ask("n", "t", (money(5), tokens(1))).await);
}

/// No refusal repeats what the writer typed or where the files are, in the frame or in its
/// sentence. Each reason a well-formed ask can meet is produced for real.
#[tokio::test]
async fn no_error_text_echoes_the_name_the_topic_or_a_path() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(false)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let limits = (tokens(10_000), tokens(2_000));
    let mut outcomes = Vec::new();

    let mut mirror = attach(
        &rig.server,
        2,
        AttachMode::ReadOnly,
        ConnectionTier::TrustedLocal,
    )
    .await;
    outcomes.push(send(&rig.server, &mut mirror, NAME, TOPIC, limits).await);
    outcomes.push(rig.create().await);
    live.store(Arc::new(config(true)));
    let long_name = format!("{NAME}{}", "x".repeat(60));
    outcomes.push(rig.ask(&long_name, TOPIC, limits).await);
    let long_topic = format!("{TOPIC}{}", "x".repeat(100));
    outcomes.push(rig.ask(NAME, &long_topic, limits).await);
    outcomes.push(rig.ask(NAME, TOPIC, (tokens(1), tokens(0))).await);
    outcomes.push(rig.create().await); // no identity key yet
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let key = data.path().join(KEY_FILE);
    chmod(&key, 0o644);
    outcomes.push(rig.create().await); // an unsafe key
    chmod(&key, 0o600);
    // An unsafe store directory: the store's own error names its path.
    let rooms = data.path().join(ROOMS_DIR);
    std::fs::create_dir(&rooms).unwrap();
    chmod(&rooms, 0o755);
    outcomes.push(rig.create().await);
    std::fs::remove_dir(&rooms).unwrap();
    created(rig.create().await);
    outcomes.push(rig.create().await); // the session is in a room now

    let reasons: Vec<_> = outcomes.iter().map(refusal).collect();
    let expected = [
        RoomRefusal::NotWriter,
        RoomRefusal::RoomsOff,
        RoomRefusal::NameTooLong,
        RoomRefusal::TopicTooLong,
        RoomRefusal::OwnLimitZero,
        RoomRefusal::NoIdentity,
        RoomRefusal::IdentityUnreadable,
        RoomRefusal::StoreFailed,
        RoomRefusal::AlreadyInRoom,
    ];
    assert_eq!(reasons, expected);
    let path = data.path().to_str().unwrap();
    for outcome in outcomes {
        let sentence = refusal(&outcome).to_string();
        let frame = text_of(&DaemonFrame::CreateRoomResult { outcome });
        for text in [&frame, &sentence] {
            for secret in [NAME, TOPIC, path, KEY_FILE, ROOMS_DIR] {
                assert!(!text.contains(secret), "{secret} appears in {text}");
            }
        }
    }
}
