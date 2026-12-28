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
use crate::adapters::daemon::protocol::{CreateRoomOutcome, RoomOutcome};
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::rap::{AgentSigner, IdentityKeyStore};
use crate::adapters::shared_room::{
    Actor, Budget, Draft, EntryKind, GenesisBody, InviteBody, JoinBody, Kind, LeaseProbe,
    MemberDescriptor, MemberStateView, NewRoom, OutcomeView, Profile, RoomAction, RoomHost, RoomId,
    RoomRefusal, RoomStore, RoomView, UnsignedAcceptance, UnsignedEntry, VerifiedEntry,
    ViewAudience, VoidWhy, bound_room, operator_label, sign_acceptance, sign_entry, verify_entry,
};
use crate::domain::clock::{MockClock, SystemClock};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::failover::{FailoverConfig, FailoverRouteConfig, ModelTarget};
use crate::domain::models::{AppConfig, PortDimension, PricingConfig, ProviderConfig, RoomsConfig};
use arc_swap::ArcSwap;
use std::collections::BTreeMap;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const NAME: &str = "SECRET-ROOM-NAME";
const TOPIC: &str = "SECRET-ROOM-TOPIC";
const KEY_FILE: &str = "peer-identity.pkcs8.der";
const ROOMS_DIR: &str = "shared-rooms";

fn config(rooms_on: bool) -> AppConfig {
    AppConfig {
        rooms: RoomsConfig {
            enabled: rooms_on,
            ..RoomsConfig::default()
        },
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

/// `via_provider` with a failover route whose alternative serves the same model id from
/// another provider entry.
fn shared_model(priced: &[&str]) -> AppConfig {
    let route = FailoverRouteConfig {
        provider: "local".to_owned(),
        model: "priced-default".to_owned(),
        alternatives: vec![ModelTarget::new("other", "priced-default")],
    };
    AppConfig {
        failover: FailoverConfig {
            roles: BTreeMap::new(),
            routes: vec![route],
        },
        ..via_provider("local-model", priced)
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
        CreateRoomOutcome::Created { view } => *view,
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
    // A change the host pushed meanwhile (the room that now exists) is not the answer.
    let mut answers = Vec::new();
    while let Ok(frame) = who.rx.try_recv() {
        match frame {
            DaemonFrame::CreateRoomResult { outcome } => answers.push(outcome),
            DaemonFrame::RoomInvites { .. }
            | DaemonFrame::RoomInviteNotice { .. }
            | DaemonFrame::Roster { .. } => {}
            other => panic!("the answer to CreateRoom is a CreateRoomResult, got {other:?}"),
        }
    }
    assert_eq!(answers.len(), 1, "exactly one answer");
    answers.remove(0)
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

fn host_with(data: &Path, live: &Arc<ArcSwap<AppConfig>>, probe: LeaseProbe) -> RoomHost {
    RoomHost::new(
        data.to_path_buf(),
        Arc::clone(live),
        Arc::new(SystemClock::default()),
        probe,
    )
}

fn host(data: &Path, live: &Arc<ArcSwap<AppConfig>>, lease_live: bool) -> RoomHost {
    host_with(data, live, Arc::new(move |_: u64| lease_live))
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
    assert_eq!(bound_room(data.path(), "session-a").unwrap(), None);
    assert_eq!(rooms_in(data.path()), 0, "no room was made");
    let held = host(data.path(), &live, true).create(&lease, new_room());
    assert!(held.is_ok(), "control");
}

/// The lease is asked while the binding lock is held, after any wait for it: a writer replaced
/// during that wait must not create the room. The probe tries the lock itself, so it sees
/// whether the host holds it at the moment it is asked.
#[test]
fn the_lease_is_asked_under_the_binding_lock() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let lock_path = data.path().join(ROOMS_DIR).join(".bindings.lock");
    let held_when_asked = Arc::new(AtomicBool::new(false));
    let probe: LeaseProbe = {
        let held = Arc::clone(&held_when_asked);
        Arc::new(move |_: u64| {
            let other = std::fs::File::open(&lock_path).expect("the lock file exists by now");
            // SAFETY: `other` owns a valid descriptor for the call.
            let got = unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            held.store(got != 0, Ordering::SeqCst);
            true
        })
    };
    let lease = WriterLease::authenticated(1);

    let made = host_with(data.path(), &live, probe).create(&lease, new_room());
    assert!(made.is_ok());
    assert!(held_when_asked.load(Ordering::SeqCst));
}

/// Two sessions of one host that make byte-identical rooms in the same millisecond collide on
/// the room's identity. The second is told so, not that its session is already in a room.
#[test]
fn an_identical_room_in_the_same_instant_is_a_collision_not_a_bound_session() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let lease = WriterLease::authenticated(1);
    let make = |session: &str| {
        let host = RoomHost::new(
            data.path().to_path_buf(),
            Arc::clone(&live),
            Arc::new(MockClock::at_wall_ms(1_700_000_000_000)),
            Arc::new(|_: u64| true),
        );
        let mut room = new_room();
        room.session = session.to_owned();
        host.create(&lease, room)
    };

    assert!(make("session-a").is_ok());
    assert_eq!(make("session-b").unwrap_err(), RoomRefusal::RoomCollision);
    assert_eq!(bound_room(data.path(), "session-b").unwrap(), None);
    assert_eq!(make("session-a").unwrap_err(), RoomRefusal::AlreadyInRoom);
}

/// The creator's descriptor carries the labels of the effective configuration, and the room
/// is signed with them: the same text is in the view and in the stored genesis.
#[tokio::test]
async fn the_creators_labels_come_from_the_configuration() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let labelled = AppConfig {
        rooms: RoomsConfig {
            enabled: true,
            operator: Some("Kira".to_owned()),
            agent: "scribe".to_owned(),
            domain: "docs".to_owned(),
        },
        ..AppConfig::default()
    };
    let live = Arc::new(ArcSwap::from_pointee(labelled));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;

    let view = created(rig.create().await);
    let creator = &view.members[0];
    assert_eq!(creator.operator_label, "Kira");
    assert_eq!(creator.agent_name, "scribe");
    assert_eq!(creator.domain, "docs");
    let stored = RoomStore::open_verified(data.path(), &view.room).unwrap();
    let body = GenesisBody::from_value(&stored.genesis().entry().body, 1).unwrap();
    assert_eq!(body.creator.operator_label, "Kira");
    assert_eq!(body.creator.agent_name, "scribe");
    assert_eq!(body.creator.domain, "docs");
}

/// An unset operator stays unset in the configuration; the label is resolved where the
/// descriptor is built: the account name of the effective user, never the environment. A
/// configured label wins, and an invalid one yields no label, so no room is created with it.
#[tokio::test]
async fn an_unset_operator_resolves_to_the_account_name_where_the_descriptor_is_built() {
    assert_eq!(RoomsConfig::default().operator, None);
    assert_eq!(AppConfig::default().rooms, RoomsConfig::default());
    let account = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let account = String::from_utf8_lossy(&account.stdout).trim().to_owned();
    let unset = RoomsConfig::default();
    assert_eq!(operator_label(&unset), Some(account.clone()));
    let set = |label: &str| RoomsConfig {
        operator: Some(label.to_owned()),
        ..RoomsConfig::default()
    };
    assert_eq!(operator_label(&set("Kira")), Some("Kira".to_owned()));
    assert_eq!(operator_label(&set("Ki\u{202e}ra")), None);
    assert_eq!(operator_label(&set("")), None);

    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let view = created(rig.create().await);
    assert_eq!(view.members[0].operator_label, account);

    live.store(Arc::new(AppConfig {
        rooms: RoomsConfig {
            enabled: true,
            ..set("Ki\u{202e}ra")
        },
        ..AppConfig::default()
    }));
    rig.session("session-b").await;
    assert_eq!(rig.refused().await, RoomRefusal::NoOperatorLabel);
    assert_eq!(bound_room(data.path(), "session-b").unwrap(), None);
}

/// Text that is not one visible line (a line separator, a direction override, a zero-width
/// character) is refused in the name and the topic, though it is not a control character.
#[tokio::test]
async fn a_name_or_topic_that_is_not_one_visible_line_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;

    for unsafe_text in [
        "auth\u{2028}flow",
        "auth\u{202e}flow",
        "\u{200b}",
        "a\u{2066}b",
    ] {
        let got = rig.limit(unsafe_text, "t", fine()).await;
        assert_eq!(got, RoomRefusal::NameNotOneLine, "{unsafe_text:?}");
        let got = rig.limit("n", unsafe_text, fine()).await;
        assert_eq!(got, RoomRefusal::TopicNotOneLine, "{unsafe_text:?}");
    }
    assert!(names_in(data.path()).is_empty(), "no refusal made a file");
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
    assert_eq!(
        view.version,
        Profile::HIGHEST_VERSION,
        "a new room is of the newest profile"
    );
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

    // The route is judged by the model a turn is really served with (`config.model`, after
    // the router), not by the provider entry's own default model id.
    live.store(Arc::new(via_provider("local-model", &["local-model"])));
    rig.session("money-2").await;
    let got = rig.limit("n", "t", (money(5), tokens(1))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced);
    live.store(Arc::new(via_provider("local-model", &["priced-default"])));
    created(rig.ask("n", "t", (money(5), tokens(1))).await);

    // A model id that two provider entries serve needs a price of its own for each entry
    // (the strict tariff rule of the 23.7 spend limit), the alternatives of the route included.
    live.store(Arc::new(shared_model(&["priced-default"])));
    rig.session("money-3").await;
    let got = rig.limit("n", "t", (money(5), tokens(1))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced);
    let one_entry_priced = &["local/priced-default"];
    live.store(Arc::new(shared_model(one_entry_priced)));
    let got = rig.limit("n", "t", (money(5), tokens(1))).await;
    assert_eq!(got, RoomRefusal::MoneyUnpriced, "the alternative has none");
    let both_priced = &["local/priced-default", "other/priced-default"];
    live.store(Arc::new(shared_model(both_priced)));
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

// ── slice 3, unit C: the writer acts in its room ─────────────────────────────────────────────

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use std::sync::atomic::AtomicUsize;

const SECRET: &str = "SECRET-POST-TEXT";

fn post(text: &str) -> RoomAction {
    RoomAction::Post {
        text: text.to_owned(),
        names: Vec::new(),
        reply_to: None,
    }
}

fn refusal_of_room(outcome: &RoomOutcome) -> RoomRefusal {
    match outcome {
        RoomOutcome::Refused { reason } => *reason,
        RoomOutcome::View { .. } => panic!("expected a refusal, got a view"),
    }
}

fn viewed(outcome: RoomOutcome) -> RoomView {
    match outcome {
        RoomOutcome::View { view } => *view,
        RoomOutcome::Refused { reason } => panic!("expected a view, refused: {reason}"),
    }
}

/// One room frame from `who`, and the one `RoomResult` it gets.
async fn room_frame(server: &AttachServer, who: &mut Attached, frame: ClientFrame) -> RoomOutcome {
    server
        .handle_client_frame_tiered(frame, who.mode, who.tier, who.id)
        .await;
    // A change the host pushed meanwhile (what the room says now) is not the answer.
    let mut answers = Vec::new();
    while let Ok(frame) = who.rx.try_recv() {
        match frame {
            DaemonFrame::RoomResult { outcome } => answers.push(outcome),
            DaemonFrame::RoomInvites { .. }
            | DaemonFrame::RoomInviteNotice { .. }
            | DaemonFrame::Roster { .. } => {}
            other => panic!("the answer to a room frame is a RoomResult, got {other:?}"),
        }
    }
    assert_eq!(answers.len(), 1, "exactly one answer");
    answers.remove(0)
}

async fn act_as(server: &AttachServer, who: &mut Attached, action: RoomAction) -> RoomOutcome {
    room_frame(server, who, ClientFrame::RoomAct { action }).await
}

async fn get_as(server: &AttachServer, who: &mut Attached) -> RoomOutcome {
    room_frame(server, who, ClientFrame::GetRoom).await
}

impl Rig {
    async fn act(&mut self, action: RoomAction) -> RoomOutcome {
        act_as(&self.server, &mut self.writer, action).await
    }

    async fn get(&mut self) -> RoomOutcome {
        get_as(&self.server, &mut self.writer).await
    }
}

fn seeded(seed: u8) -> AgentSigner {
    AgentSigner::from_signing_key(SigningKey::from_bytes(&[seed; 32]))
}

fn descriptor_of(operator: &str) -> MemberDescriptor {
    MemberDescriptor {
        agent_name: format!("{operator}-agent"),
        domain: "docs".to_owned(),
        operator_label: operator.to_owned(),
        home_relay: None,
        own_limit: tokens(5_000),
        supported_versions: Profile::SUPPORTED.to_vec(),
    }
}

/// `creator` invites `who` on the room's current terms, straight into the signed files.
fn invite_by(
    data: &Path,
    room: &RoomId,
    creator: &AgentSigner,
    who: &AgentSigner,
) -> VerifiedEntry {
    let mut store = RoomStore::open_verified(data, room).unwrap();
    let digest = store.projection().terms().0.digest();
    let body = InviteBody {
        invitee: who.identity().peer_id.clone(),
        invitee_key: URL_SAFE_NO_PAD.encode(&who.identity().public_key),
        invitee_relay: None,
        terms_digest: digest,
        issued_ms: 5,
    }
    .to_value()
    .unwrap();
    let draft = Draft {
        actor: Actor::Operator,
        at_ms: 5,
        kind: Kind::Invite,
        body,
    };
    store.append_local(creator, draft).unwrap()
}

/// `who` joins the room: the invite, the signed acceptance and the join, in the creator's feed.
fn admit(data: &Path, room: &RoomId, creator: &AgentSigner, who: &AgentSigner, operator: &str) {
    let invite = invite_by(data, room, creator, who);
    let mut store = RoomStore::open_verified(data, room).unwrap();
    let digest = store.projection().terms().0.digest();
    let acceptance = sign_acceptance(
        who,
        1,
        UnsignedAcceptance {
            invite: invite.hash(),
            terms_digest: digest,
            descriptor: descriptor_of(operator),
        },
    )
    .unwrap();
    let draft = Draft {
        actor: Actor::Operator,
        at_ms: 6,
        kind: Kind::Join,
        body: JoinBody { acceptance }.to_value().unwrap(),
    };
    store.append_local(creator, draft).unwrap();
}

/// A room created by `creator`, a key that is not this host's, bound to `session`.
fn foreign_room(data: &Path, session: &str, creator: &AgentSigner) -> RoomId {
    let body = GenesisBody {
        name: "foreign".to_owned(),
        topic: "topic".to_owned(),
        budget: tokens(10_000),
        creator: descriptor_of("Kira"),
    }
    .to_value()
    .unwrap();
    let signed = sign_entry(
        creator,
        UnsignedEntry {
            v: 1,
            room: None,
            author: creator.identity().peer_id.clone(),
            membership: None,
            seq: 0,
            prev: None,
            deps: Vec::new(),
            actor: Actor::Operator,
            at_ms: 1,
            kind: Kind::Genesis,
            body,
        },
    )
    .unwrap();
    let genesis = verify_entry(signed.as_bytes()).unwrap();
    RoomStore::create(data, session, &genesis).unwrap()
}

fn host_key(data: &Path) -> AgentSigner {
    IdentityKeyStore::new(data).load_or_generate().unwrap()
}

/// The room's stored entries, read again from the files.
fn stored_entries(data: &Path, room: &RoomId) -> usize {
    RoomStore::open_verified(data, room).unwrap().set().len()
}

/// A rig over a fresh data directory with a host identity and the creator's room made.
async fn rig_with_room(
    data: &Path,
    live: &Arc<ArcSwap<AppConfig>>,
) -> (Rig, RoomView, AgentSigner) {
    let signer = host_key(data);
    let mut rig = Rig::new(data, "session-a", live).await;
    let view = created(rig.create().await);
    (rig, view, signer)
}

/// A solo creator posts, the server goes away, and a new one over the same directory shows the
/// posts in order, as the operator's, with no member outcome to report in a room of one.
#[tokio::test]
async fn a_solo_creator_posts_restarts_and_sees_the_post() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, _, signer) = rig_with_room(data.path(), &live).await;

    let view = viewed(rig.act(post("first")).await);
    let [first] = view.posts.as_slice() else {
        panic!("one post: {:?}", view.posts);
    };
    assert_eq!(first.text, "first");
    assert_eq!(first.actor, Actor::Operator);
    assert_eq!(first.author, signer.identity().peer_id);
    assert_eq!(
        first.operator_label,
        operator_label(&live.load().rooms),
        "unset: the account name"
    );
    assert!(first.outcomes.is_empty(), "nobody else to hold it");
    viewed(rig.act(post("second\nline two")).await);

    drop(rig);
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let view = viewed(rig.get().await);
    let texts: Vec<&str> = view.posts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, ["first", "second\nline two"]);
    assert_eq!(view.audience, ViewAudience::Writer);
    assert_eq!(view.members.len(), 1);
    assert!(view.voids.is_empty());
}

/// An observer, a peer attachment, a replaced writer and a writer that left each get a refusal
/// and the record does not move. The writer's own post is the control.
#[tokio::test]
async fn a_stale_replaced_observer_or_peer_cannot_act() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, _) = rig_with_room(data.path(), &live).await;
    let local = ConnectionTier::TrustedLocal;
    let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
    let mut peer = attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    let mut replaced = attach(&rig.server, 4, AttachMode::ReadWrite, local).await;

    for (who, want) in [
        (&mut mirror, RoomRefusal::NotWriter),
        (&mut peer, RoomRefusal::NotTrustedLocal),
        (&mut replaced, RoomRefusal::NotWriter),
    ] {
        for action in [
            post("nope"),
            RoomAction::Leave,
            RoomAction::Terms {
                topic: "nope".to_owned(),
                budget: tokens(1),
            },
        ] {
            let outcome = act_as(&rig.server, who, action).await;
            assert_eq!(refusal_of_room(&outcome), want);
        }
    }
    assert_eq!(stored_entries(data.path(), &room.room), 1, "genesis only");

    // Control: the writer posts, so the refusals above were the gate's.
    viewed(rig.act(post("mine")).await);
    assert_eq!(stored_entries(data.path(), &room.room), 2);

    // A writer that detached holds no lease; reconnecting under its old id is no new grant.
    rig.server.registry.lock().await.remove(1);
    let mut ghost = attach(&rig.server, 1, AttachMode::ReadWrite, local).await;
    let outcome = act_as(&rig.server, &mut ghost, post("ghost")).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::NotWriter);
    assert_eq!(stored_entries(data.path(), &room.room), 2);
}

/// A peer attachment is told nothing about the room; an observer reads the record but is shown
/// no waiting invite, only how many there are; the writer sees them.
#[tokio::test]
async fn each_audience_reads_what_the_design_allows() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let signer = host_key(data.path());
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let room = created(rig.create().await).room;
    let invite = invite_by(data.path(), &room, &signer, &seeded(7));
    let local = ConnectionTier::TrustedLocal;
    let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
    let mut peer = attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    let mut ghost = attach(&rig.server, 4, AttachMode::ReadWrite, local).await;

    let outcome = get_as(&rig.server, &mut peer).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::NotTrustedLocal);
    let outcome = act_as(&rig.server, &mut rig.writer, post("hello")).await;
    let writer = viewed(outcome);
    assert_eq!((writer.audience, writer.waiting), (ViewAudience::Writer, 1));
    assert_eq!(writer.invites.len(), 1);
    assert_eq!(writer.invites[0].entry, invite.hash());

    for who in [&mut mirror, &mut ghost] {
        let view = viewed(get_as(&rig.server, who).await);
        assert_eq!(view.audience, ViewAudience::Observer);
        assert_eq!(view.waiting, 1, "the count is told");
        assert!(view.invites.is_empty(), "the invites are not");
        assert_eq!(view.posts.len(), 1, "the record is");
    }
}

/// The switch is read on every frame: turned off, the next act and the next read are refused
/// and the record is as it was; turned on again, the same room answers.
#[tokio::test]
async fn a_switch_turned_off_refuses_the_next_action_and_leaves_the_record() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, _) = rig_with_room(data.path(), &live).await;
    viewed(rig.act(post("kept")).await);

    live.store(Arc::new(config(false)));
    for action in [post("lost"), RoomAction::Leave] {
        let outcome = rig.act(action).await;
        assert_eq!(refusal_of_room(&outcome), RoomRefusal::RoomsOff);
    }
    assert_eq!(refusal_of_room(&rig.get().await), RoomRefusal::RoomsOff);
    assert_eq!(stored_entries(data.path(), &room.room), 2);

    live.store(Arc::new(config(true)));
    let view = viewed(rig.get().await);
    let texts: Vec<&str> = view.posts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, ["kept"]);
}

/// The lease and the switch are asked again immediately before the write: a writer replaced,
/// or a switch turned off, after the action was judged changes nothing.
#[test]
fn a_lease_or_switch_lost_after_dispatch_writes_nothing() {
    let data = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(data.path())
        .load_or_generate()
        .unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let lease = WriterLease::authenticated(1);
    let room = host(data.path(), &live, true)
        .create(&lease, new_room())
        .unwrap()
        .room;

    // The lease holds at the first ask and is gone at the second.
    let asks = Arc::new(AtomicUsize::new(0));
    let probe: LeaseProbe = {
        let asks = Arc::clone(&asks);
        Arc::new(move |_: u64| asks.fetch_add(1, Ordering::SeqCst) == 0)
    };
    let replaced = RoomHost::new(
        data.path().to_path_buf(),
        Arc::clone(&live),
        Arc::new(SystemClock::default()),
        probe,
    );
    let got = replaced.apply(&lease, "session-a", post("lost"));
    assert_eq!(got.unwrap_err(), RoomRefusal::NotWriter);
    assert_eq!(
        asks.load(Ordering::SeqCst),
        2,
        "asked again before the write"
    );
    assert_eq!(stored_entries(data.path(), &room), 1);

    // The switch holds at the first ask and is off at the second.
    let flip = Arc::clone(&live);
    let probe: LeaseProbe = Arc::new(move |_: u64| {
        flip.store(Arc::new(config(false)));
        true
    });
    let switched = RoomHost::new(
        data.path().to_path_buf(),
        Arc::clone(&live),
        Arc::new(SystemClock::default()),
        probe,
    );
    let got = switched.apply(&lease, "session-a", post("lost"));
    assert_eq!(got.unwrap_err(), RoomRefusal::RoomsOff);
    assert_eq!(stored_entries(data.path(), &room), 1);

    live.store(Arc::new(config(true)));
    let held = host(data.path(), &live, true).apply(&lease, "session-a", post("kept"));
    assert!(held.is_ok(), "control: nothing else was wrong");
    assert_eq!(stored_entries(data.path(), &room), 2);
}

/// The creator cannot leave or be removed, and a removal of a stranger is refused by name;
/// each refusal is made before anything is signed, so the record is the genesis alone.
#[tokio::test]
async fn the_creator_cannot_leave_or_be_removed() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, signer) = rig_with_room(data.path(), &live).await;

    let outcome = rig.act(RoomAction::Leave).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::CreatorCannotLeave);
    let myself = RoomAction::Remove {
        target: signer.identity().peer_id.clone(),
    };
    let outcome = rig.act(myself).await;
    assert_eq!(
        refusal_of_room(&outcome),
        RoomRefusal::CreatorCannotBeRemoved
    );
    let stranger = RoomAction::Remove {
        target: seeded(5).identity().peer_id.clone(),
    };
    let outcome = rig.act(stranger).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::TargetNotMember);

    assert_eq!(
        stored_entries(data.path(), &room.room),
        1,
        "nothing was signed"
    );
    let view = viewed(rig.get().await);
    assert_eq!(view.members.len(), 1);
    assert_eq!(view.members[0].state, MemberStateView::Current);
    assert!(view.voids.is_empty());
}

/// A changed topic voids the invites that were open, and the view says so with the reason; a
/// budget alone does the same for what is open then, and a post is untouched either way.
#[tokio::test]
async fn a_changed_topic_voids_open_invites_in_the_view() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let signer = host_key(data.path());
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let room = created(rig.create().await).room;
    let first = invite_by(data.path(), &room, &signer, &seeded(7));

    let before = viewed(rig.get().await);
    assert_eq!(before.waiting, 1);
    assert!(before.voids.is_empty());

    let change = RoomAction::Terms {
        topic: "a new topic".to_owned(),
        budget: tokens(10_000),
    };
    let after = viewed(rig.act(change).await);
    assert_eq!(after.topic, "a new topic");
    assert_eq!((after.waiting, after.invites.len()), (0, 0));
    let [void] = after.voids.as_slice() else {
        panic!("one void entry: {:?}", after.voids);
    };
    assert_eq!(void.entry, first.hash());
    assert_eq!(void.kind, EntryKind::Invite);
    assert_eq!(
        void.why,
        VoidWhy::TermsChanged {
            topic: true,
            budget: false
        }
    );

    // The budget alone is named as such, for the next invite.
    let second = invite_by(data.path(), &room, &signer, &seeded(8));
    let change = RoomAction::Terms {
        topic: "a new topic".to_owned(),
        budget: tokens(20_000),
    };
    let after = viewed(rig.act(change).await);
    assert_eq!(after.budget, tokens(20_000));
    let reason = after
        .voids
        .iter()
        .find(|v| v.entry == second.hash())
        .map(|v| v.why);
    let wanted = VoidWhy::TermsChanged {
        topic: false,
        budget: true,
    };
    assert_eq!(reason, Some(wanted));
}

/// A member who is not the creator cannot change the terms or remove anyone; leaving ends the
/// membership, after which the copy is read-only but still readable, with each other member's
/// own record outcome of the post.
#[tokio::test]
async fn a_member_cannot_change_terms_or_remove_and_a_leaver_reads_only() {
    let data = tempfile::tempdir().unwrap();
    let member = host_key(data.path());
    let creator = seeded(9);
    let room = foreign_room(data.path(), "session-a", &creator);
    admit(data.path(), &room, &creator, &member, "Mina");
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let mut rig = Rig::new(data.path(), "session-a", &live).await;

    let terms = RoomAction::Terms {
        topic: "mine now".to_owned(),
        budget: tokens(1),
    };
    let outcome = rig.act(terms).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::NotCreator);
    let remove = RoomAction::Remove {
        target: creator.identity().peer_id.clone(),
    };
    let outcome = rig.act(remove).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::NotCreator);

    let view = viewed(rig.act(post("from Mina")).await);
    let [mine] = view.posts.as_slice() else {
        panic!("one post: {:?}", view.posts);
    };
    assert_eq!(mine.operator_label.as_deref(), Some("Mina"));
    let [theirs] = mine.outcomes.as_slice() else {
        panic!("the creator's outcome: {:?}", mine.outcomes);
    };
    assert_eq!(theirs.peer, creator.identity().peer_id);
    assert_eq!(theirs.outcome, OutcomeView::Pending, "no evidence yet");
    let entry = mine.entry;

    let view = viewed(rig.act(RoomAction::Leave).await);
    let me = view
        .members
        .iter()
        .find(|m| m.peer == member.identity().peer_id);
    assert_eq!(me.map(|m| m.state), Some(MemberStateView::Left));
    let outcome = rig.act(post("after leaving")).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::NotCurrentMember);
    let outcome = rig.act(RoomAction::Leave).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::NotCurrentMember);
    // The read-only copy still reads, and still opens a post's details.
    let details = viewed(rig.act(RoomAction::Details { entry }).await);
    assert_eq!(details.posts.len(), 1);
    assert_eq!(viewed(rig.get().await).posts.len(), 1);
}

/// The creator removes a member once; the second removal names a member who is not current.
#[tokio::test]
async fn the_creator_removes_a_member_once() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let signer = host_key(data.path());
    let mut rig = Rig::new(data.path(), "session-a", &live).await;
    let room = created(rig.create().await).room;
    let mina = seeded(6);
    admit(data.path(), &room, &signer, &mina, "Mina");
    let remove = || RoomAction::Remove {
        target: mina.identity().peer_id.clone(),
    };

    let view = viewed(rig.act(remove()).await);
    let gone = view
        .members
        .iter()
        .find(|m| m.peer == mina.identity().peer_id);
    assert_eq!(gone.map(|m| m.state), Some(MemberStateView::Removed));
    assert_eq!(
        view.members.len(),
        2,
        "the former member stays in the record"
    );
    let outcome = rig.act(remove()).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::TargetNotMember);
}

/// Text is judged before any file: empty, over 4 KiB and control characters are refused with
/// their own reasons; the 4 KiB edge, a line break and a tab are accepted.
#[tokio::test]
async fn text_is_bounded_before_anything_is_written() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, _) = rig_with_room(data.path(), &live).await;

    let long = "x".repeat(4 * 1024 + 1);
    let outcome = rig.act(post(&long)).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::TextTooLong);
    let wide = "é".repeat(2 * 1024 + 1); // 2,049 characters, 4,098 bytes
    let outcome = rig.act(post(&wide)).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::TextTooLong);
    for blank in ["", "  \n\t "] {
        let outcome = rig.act(post(blank)).await;
        assert_eq!(refusal_of_room(&outcome), RoomRefusal::TextEmpty);
    }
    for hostile in ["red \u{1b}[31m", "nul\0", "bell\u{7}", "carriage\r"] {
        let outcome = rig.act(post(hostile)).await;
        assert_eq!(
            refusal_of_room(&outcome),
            RoomRefusal::TextNotPlain,
            "{hostile:?}"
        );
    }
    assert_eq!(
        stored_entries(data.path(), &room.room),
        1,
        "nothing was written"
    );

    let edge = "x".repeat(4 * 1024);
    viewed(rig.act(post(&edge)).await);
    viewed(rig.act(post("two\nlines\tand a tab")).await);
    assert_eq!(stored_entries(data.path(), &room.room), 3);
}

/// The terms the writer asks for meet the room's own limits: a long or multi-line topic, a
/// budget without a dimension or with a zero, and money without a priced route.
#[tokio::test]
async fn terms_meet_the_room_limits() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, _) = rig_with_room(data.path(), &live).await;
    let terms = |topic: &str, budget| RoomAction::Terms {
        topic: topic.to_owned(),
        budget,
    };

    let got = rig.act(terms(&"t".repeat(101), tokens(1))).await;
    assert_eq!(refusal_of_room(&got), RoomRefusal::TopicTooLong);
    let got = rig.act(terms("a\nb", tokens(1))).await;
    assert_eq!(refusal_of_room(&got), RoomRefusal::TopicNotOneLine);
    let got = rig.act(terms("t", no_dimension())).await;
    assert_eq!(refusal_of_room(&got), RoomRefusal::BudgetNoDimension);
    let got = rig.act(terms("t", tokens(0))).await;
    assert_eq!(refusal_of_room(&got), RoomRefusal::BudgetZero);
    // The default model has a built-in price, so money is refused only on a route without one.
    live.store(Arc::new(routed("unpriced-model", &[])));
    let got = rig.act(terms("t", money(5))).await;
    assert_eq!(refusal_of_room(&got), RoomRefusal::MoneyUnpriced);
    assert_eq!(stored_entries(data.path(), &room.room), 1);

    let view = viewed(rig.act(terms(&"t".repeat(100), tokens(7))).await);
    assert_eq!((view.topic.len(), view.budget), (100, tokens(7)));
}

/// Details names a post of this room, or is refused; it writes nothing.
#[tokio::test]
async fn details_name_a_post_and_write_nothing() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, _) = rig_with_room(data.path(), &live).await;
    let view = viewed(rig.act(post("hello")).await);
    let entry = view.posts[0].entry;

    let view = viewed(rig.act(RoomAction::Details { entry }).await);
    assert_eq!(view.posts.len(), 1);
    // The genesis is an entry, but not a post.
    let store = RoomStore::open_verified(data.path(), &room.room).unwrap();
    let genesis = store.genesis().hash();
    let outcome = rig.act(RoomAction::Details { entry: genesis }).await;
    assert_eq!(refusal_of_room(&outcome), RoomRefusal::UnknownEntry);
    assert_eq!(stored_entries(data.path(), &room.room), 2);
}

/// Two hosts over one data directory (a second daemon) never corrupt the record: a host whose
/// copy another owner outdated reads the files again and then writes, so every post lands in
/// one verified chain.
#[tokio::test]
async fn a_copy_another_owner_outdated_is_read_again_before_the_write() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut one, room, _) = rig_with_room(data.path(), &live).await;
    let mut two = Rig::new(data.path(), "session-a", &live).await;
    assert!(
        viewed(two.get().await).posts.is_empty(),
        "two holds a copy now"
    );

    viewed(one.act(post("a")).await);
    let view = viewed(two.act(post("b")).await);
    assert_eq!(view.posts.len(), 2, "two read the files again");
    let view = viewed(one.act(post("c")).await);
    let texts: Vec<&str> = view.posts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, ["a", "b", "c"]);
    assert_eq!(stored_entries(data.path(), &room.room), 4);
}

/// No refusal repeats what the writer typed, the peer it named or where the files are, in the
/// frame or in its sentence. Each reason is produced for real.
#[tokio::test]
async fn a_refusal_echoes_no_content() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, _, _) = rig_with_room(data.path(), &live).await;
    let stranger = seeded(5).identity().peer_id.clone();
    let mut mirror = attach(
        &rig.server,
        2,
        AttachMode::ReadOnly,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut outcomes = Vec::new();

    outcomes.push(
        rig.act(post(&format!("{SECRET}{}", "x".repeat(4_100))))
            .await,
    );
    outcomes.push(rig.act(post(&format!("{SECRET}\u{1b}[2J"))).await);
    outcomes.push(act_as(&rig.server, &mut mirror, post(SECRET)).await);
    let topic = format!("{SECRET}{}", "t".repeat(100));
    let terms = RoomAction::Terms {
        topic,
        budget: tokens(1),
    };
    outcomes.push(rig.act(terms).await);
    outcomes.push(
        rig.act(RoomAction::Remove {
            target: stranger.clone(),
        })
        .await,
    );
    outcomes.push(rig.act(RoomAction::Leave).await);
    live.store(Arc::new(config(false)));
    outcomes.push(rig.act(post(SECRET)).await);

    let reasons: Vec<_> = outcomes.iter().map(refusal_of_room).collect();
    let expected = [
        RoomRefusal::TextTooLong,
        RoomRefusal::TextNotPlain,
        RoomRefusal::NotWriter,
        RoomRefusal::TopicTooLong,
        RoomRefusal::TargetNotMember,
        RoomRefusal::CreatorCannotLeave,
        RoomRefusal::RoomsOff,
    ];
    assert_eq!(reasons, expected);
    let path = data.path().to_str().unwrap();
    for outcome in outcomes {
        let sentence = refusal_of_room(&outcome).to_string();
        let frame = text_of(&DaemonFrame::RoomResult { outcome });
        for text in [&frame, &sentence] {
            for secret in [SECRET, path, stranger.as_str(), KEY_FILE, ROOMS_DIR] {
                assert!(!text.contains(secret), "{secret} appears in {text}");
            }
        }
    }
}

/// The action is a closed set on the wire: a known one round-trips and an unknown one, or an
/// extra field, does not parse.
#[test]
fn the_room_action_is_a_closed_set_on_the_wire() {
    let frame = ClientFrame::RoomAct { action: post("hi") };
    let wire = serde_json::to_value(&frame).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({"roomAct": {"action": {"post": {"text": "hi"}}}})
    );
    let back: ClientFrame = serde_json::from_value(wire).unwrap();
    assert_eq!(
        serde_json::to_value(back).unwrap()["roomAct"]["action"]["post"]["text"],
        "hi"
    );
    for bad in [
        serde_json::json!({"roomAct": {"action": {"shout": {"text": "hi"}}}}),
        serde_json::json!({"roomAct": {"action": {"post": {"text": "hi", "as": "agent"}}}}),
    ] {
        assert!(
            serde_json::from_value::<ClientFrame>(bad.clone()).is_err(),
            "{bad}"
        );
    }
    let leave: ClientFrame =
        serde_json::from_value(serde_json::json!({"roomAct": {"action": "leave"}})).unwrap();
    assert!(matches!(
        leave,
        ClientFrame::RoomAct {
            action: RoomAction::Leave
        }
    ));
}

/// Entries another owner stored (a link frame opens its own copy and writes the files) show in
/// the next read, though the host kept its copy of the room open.
#[tokio::test]
async fn a_read_shows_what_another_owner_stored_since() {
    let data = tempfile::tempdir().unwrap();
    let live = Arc::new(ArcSwap::from_pointee(config(true)));
    let (mut rig, room, signer) = rig_with_room(data.path(), &live).await;
    assert_eq!(
        viewed(rig.get().await).waiting,
        0,
        "the host holds a copy now"
    );

    invite_by(data.path(), &room.room, &signer, &seeded(7));
    assert_eq!(viewed(rig.get().await).waiting, 1);
}

/// Slice 5, unit A: the writer's invites through the real server and its frames, with a fake
/// join half behind the seam the daemon builds the real one on.
mod invites {
    use super::*;
    use crate::adapters::daemon::protocol::InviteOutcome;
    use crate::adapters::shared_room::wire::DeclineReason;
    use crate::adapters::shared_room::wire::{RosterLine, Terms};
    use crate::adapters::shared_room::{
        CardBlock, EntryHash, Hash32, InviteAction, InviteCard, InviteChoice, InviteDoor,
        PairedPeer, PairedPeers, ReceivedInvite, ReceivedState, SentInvite,
    };
    use crate::domain::models::PeerId;
    use async_trait::async_trait;
    use parking_lot::Mutex as SyncMutex;

    const SECRET_LABEL: &str = "SECRET-DECLARED-LABEL";

    fn peer(seed: u8) -> PeerId {
        seeded(seed).identity().peer_id.clone()
    }

    fn hash(tag: &str) -> EntryHash {
        EntryHash::from_hash(Hash32::of(tag.as_bytes()))
    }

    fn received(tag: &str, budget: Budget) -> ReceivedInvite {
        ReceivedInvite {
            hash: hash(tag),
            from: peer(10),
            room: RoomId::from_hash(Hash32::of(b"someone else's room")),
            terms: Terms {
                name: "auth-flow".to_owned(),
                topic: "ship the login".to_owned(),
                budget,
            },
            inviter: MemberDescriptor {
                agent_name: "kira-agent".to_owned(),
                domain: "backend".to_owned(),
                operator_label: SECRET_LABEL.to_owned(),
                home_relay: None,
                own_limit: tokens(1),
                supported_versions: Profile::SUPPORTED.to_vec(),
            },
            roster: vec![
                RosterLine {
                    peer: peer(10),
                    operator_label: SECRET_LABEL.to_owned(),
                    agent_name: "kira-agent".to_owned(),
                },
                RosterLine {
                    peer: peer(11),
                    operator_label: "Mina".to_owned(),
                    agent_name: "mina-agent".to_owned(),
                },
                RosterLine {
                    peer: peer(12),
                    operator_label: "Joon".to_owned(),
                    agent_name: "joon-agent".to_owned(),
                },
            ],
            received_at_ms: 1_000,
            state: ReceivedState::Open,
            newer: None,
            changed: Default::default(),
        }
    }

    /// The join half as a test sees it: what it holds, and every call made on it.
    #[derive(Default)]
    struct FakeDoor {
        held: SyncMutex<Vec<ReceivedInvite>>,
        calls: SyncMutex<Vec<String>>,
        /// Run inside `received`, which the host calls after it judged the request and before
        /// it carries the answer out.
        during: SyncMutex<Option<Box<dyn Fn() + Send>>>,
    }

    impl FakeDoor {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().clone()
        }
    }

    #[async_trait]
    impl InviteDoor for FakeDoor {
        fn received(&self) -> Vec<ReceivedInvite> {
            if let Some(hook) = self.during.lock().as_ref() {
                hook();
            }
            self.held.lock().clone()
        }

        fn sent(&self, _room: &RoomId) -> Vec<SentInvite> {
            Vec::new()
        }

        async fn offer(&self, room: &RoomId, to: &PeerId) -> Result<EntryHash, RoomRefusal> {
            self.calls.lock().push(format!("offer {room} {to}"));
            Ok(hash("sent"))
        }

        async fn accept(
            &self,
            invite: &EntryHash,
            session: &str,
            own_limit: Budget,
        ) -> Result<ReceivedState, RoomRefusal> {
            self.calls
                .lock()
                .push(format!("accept {invite} {session} {own_limit:?}"));
            Ok(ReceivedState::Waiting)
        }

        async fn decline(
            &self,
            invite: &EntryHash,
            reason: DeclineReason,
        ) -> Result<(), RoomRefusal> {
            self.calls
                .lock()
                .push(format!("decline {invite} {reason:?}"));
            Ok(())
        }

        async fn withdraw(&self, invite: &EntryHash) -> Result<(), RoomRefusal> {
            self.calls.lock().push(format!("withdraw {invite}"));
            Ok(())
        }
    }

    struct Pairs(Vec<PairedPeer>);

    impl PairedPeers for Pairs {
        fn list(&self) -> Vec<PairedPeer> {
            self.0.clone()
        }
    }

    fn pairs() -> Arc<Pairs> {
        let known = |seed: u8, alias: &str| PairedPeer {
            peer: peer(seed),
            alias: alias.to_owned(),
        };
        Arc::new(Pairs(vec![
            known(10, "kira-box"),
            known(11, "mina-box"),
            known(13, "pearl-box"),
        ]))
    }

    /// A rig whose host has the fake join half and the fake pairings bound.
    fn wired(rig: &Rig, held: Vec<ReceivedInvite>) -> Arc<FakeDoor> {
        let door = Arc::new(FakeDoor::default());
        *door.held.lock() = held;
        let host = rig.server.shared_room_host().expect("a host");
        assert!(host.bind_door(door.clone()));
        host.bind_peers(pairs());
        door
    }

    async fn invite_frame(
        server: &AttachServer,
        who: &mut Attached,
        action: InviteAction,
    ) -> InviteOutcome {
        let frame = ClientFrame::RoomInvite { action };
        server
            .handle_client_frame_tiered(frame, who.mode, who.tier, who.id)
            .await;
        // An earlier change may have pushed its event to this connection already; the answer is
        // the one `RoomInviteResult`.
        let mut results = Vec::new();
        while let Ok(frame) = who.rx.try_recv() {
            match frame {
                DaemonFrame::RoomInviteResult { outcome } => results.push(outcome),
                DaemonFrame::RoomInvites { .. }
                | DaemonFrame::RoomInviteNotice { .. }
                | DaemonFrame::Roster { .. } => {}
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert_eq!(results.len(), 1, "exactly one answer");
        results.remove(0)
    }

    /// The next frame that is not a roster push (the room is also a row of the roster now).
    async fn next_room_frame(rx: &mut mpsc::Receiver<DaemonFrame>) -> DaemonFrame {
        loop {
            let frame = next_frame(rx).await;
            if !matches!(frame, DaemonFrame::Roster { .. }) {
                return frame;
            }
        }
    }

    async fn next_frame(rx: &mut mpsc::Receiver<DaemonFrame>) -> DaemonFrame {
        tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("a pushed frame")
            .expect("an open queue")
    }

    fn refused(outcome: &InviteOutcome) -> RoomRefusal {
        match outcome {
            InviteOutcome::Refused { reason } => *reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn cards(outcome: InviteOutcome) -> Vec<InviteCard> {
        match outcome {
            InviteOutcome::Cards { cards } => cards,
            other => panic!("expected cards, got {other:?}"),
        }
    }

    fn answer(invite: EntryHash, choice: InviteChoice, own_limit: Option<Budget>) -> InviteAction {
        InviteAction::Answer {
            invite,
            choice,
            own_limit,
        }
    }

    fn accept(invite: EntryHash, limit: Budget) -> InviteAction {
        answer(invite, InviteChoice::Accept, Some(limit))
    }

    async fn ask(rig: &mut Rig, action: InviteAction) -> InviteOutcome {
        invite_frame(&rig.server, &mut rig.writer, action).await
    }

    /// Only the current trusted-local read-write writer lists or answers: an observer, a peer
    /// attachment and a replaced writer are refused for every kind, the join half is never
    /// called, and the writer's own frame is the control.
    #[tokio::test]
    async fn only_the_current_writer_lists_and_answers() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, vec![received("a", tokens(100))]);
        let local = ConnectionTier::TrustedLocal;
        let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
        let mut peer_conn =
            attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
        let mut replaced = attach(&rig.server, 4, AttachMode::ReadWrite, local).await;

        for (who, want) in [
            (&mut mirror, RoomRefusal::NotWriter),
            (&mut peer_conn, RoomRefusal::NotTrustedLocal),
            (&mut replaced, RoomRefusal::NotWriter),
        ] {
            for action in [
                InviteAction::ListInvitable,
                InviteAction::ListInvites,
                InviteAction::Invite { peer: peer(13) },
                accept(hash("a"), tokens(5)),
                answer(hash("a"), InviteChoice::Decline, None),
            ] {
                let outcome = invite_frame(&rig.server, who, action).await;
                assert_eq!(refused(&outcome), want);
            }
        }
        assert!(door.calls().is_empty(), "nothing reached the join half");

        assert_eq!(
            cards(ask(&mut rig, InviteAction::ListInvites).await).len(),
            1
        );
        let outcome = ask(&mut rig, accept(hash("a"), tokens(5))).await;
        assert!(matches!(outcome, InviteOutcome::Answered { .. }));
        assert_eq!(door.calls().len(), 1);
    }

    /// Taking back an answer is the writer's alone, and only while the answer still waits: an
    /// observer, a peer and a replaced writer are refused before the join half is called, an
    /// open card and an unknown one are refused by the host, and the writer's own frame on a
    /// waiting card reaches the join half once and answers `Withdrawn`.
    #[tokio::test]
    async fn only_the_writer_withdraws_and_only_a_waiting_answer() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let mut waiting = received("w", tokens(100));
        waiting.state = ReceivedState::Waiting;
        let door = wired(&rig, vec![waiting, received("o", tokens(100))]);
        let local = ConnectionTier::TrustedLocal;
        let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
        let mut peer_conn =
            attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
        let mut replaced = attach(&rig.server, 4, AttachMode::ReadWrite, local).await;
        let withdraw = |name: &str| answer(hash(name), InviteChoice::Withdraw, None);

        for (who, want) in [
            (&mut mirror, RoomRefusal::NotWriter),
            (&mut peer_conn, RoomRefusal::NotTrustedLocal),
            (&mut replaced, RoomRefusal::NotWriter),
        ] {
            let outcome = invite_frame(&rig.server, who, withdraw("w")).await;
            assert_eq!(refused(&outcome), want);
        }
        assert!(door.calls().is_empty(), "nothing reached the join half");

        // A card that is open, or not held at all, has no answer to take back.
        let outcome = ask(&mut rig, withdraw("o")).await;
        assert_eq!(refused(&outcome), RoomRefusal::InviteNotOpen);
        let outcome = ask(&mut rig, withdraw("nobody")).await;
        assert_eq!(refused(&outcome), RoomRefusal::UnknownInvite);
        assert!(door.calls().is_empty(), "still nothing");

        let outcome = ask(&mut rig, withdraw("w")).await;
        assert!(matches!(
            outcome,
            InviteOutcome::Answered {
                state: ReceivedState::Withdrawn,
                ..
            }
        ));
        assert_eq!(door.calls(), vec![format!("withdraw {}", hash("w"))]);
    }

    /// The card carries everything the invite card shows: the inviter as the viewer's own alias
    /// with its declared labels marked unverified, the terms, who was introduced by whom, and
    /// what accepting would sign.
    #[tokio::test]
    async fn a_card_shows_the_alias_the_unverified_labels_and_what_accepting_shares() {
        let data = tempfile::tempdir().unwrap();
        let mut cfg = config(true);
        cfg.rooms.operator = Some("Lena".to_owned());
        cfg.rooms.agent = "lena-agent".to_owned();
        cfg.rooms.domain = "docs".to_owned();
        cfg.model = "unpriced-model".to_owned();
        let live = Arc::new(ArcSwap::from_pointee(cfg));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        wired(&rig, vec![received("a", tokens(100))]);

        let mut listed = cards(ask(&mut rig, InviteAction::ListInvites).await);
        let card = listed.pop().expect("one card");
        assert_eq!(card.invite, hash("a"));
        assert_eq!(card.room_name, "auth-flow");
        assert_eq!(card.topic, "ship the login");
        assert_eq!(card.budget, tokens(100));
        assert_eq!(card.inviter.alias.as_deref(), Some("kira-box"));
        assert_eq!(card.inviter.declared.operator_label, SECRET_LABEL);
        assert!(
            card.inviter.declared.unverified,
            "declared words are not verified"
        );
        assert_eq!(card.state, ReceivedState::Open);
        assert_eq!(card.expires_ms, 1_000 + 24 * 60 * 60 * 1000);
        assert_eq!(card.blocked, None);

        let by_peer = |seed: u8| {
            card.roster
                .iter()
                .find(|member| member.peer == peer(seed))
                .expect("on the roster")
        };
        assert_eq!(
            by_peer(10).introduced_by,
            None,
            "the inviter introduces itself to no one"
        );
        assert_eq!(by_peer(11).alias.as_deref(), Some("mina-box"));
        assert_eq!(by_peer(11).introduced_by, None, "paired with the viewer");
        assert_eq!(by_peer(12).alias, None);
        assert_eq!(by_peer(12).introduced_by, Some(peer(10)));
        assert!(by_peer(12).declared.unverified);

        assert_eq!(card.shares.operator_label, "Lena");
        assert_eq!(card.shares.agent_name, "lena-agent");
        assert_eq!(card.shares.domain, "docs");
        assert!(card.shares.tokens_measurable);
        assert!(!card.shares.money_measurable, "no price is set");
    }

    /// The picker lists paired agents by alias and nothing else about them, and leaves out the
    /// agents already in the room.
    #[tokio::test]
    async fn the_picker_shows_aliases_only_and_not_members() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let (mut rig, view, signer) = rig_with_room(data.path(), &live).await;
        wired(&rig, Vec::new());

        let outcome = ask(&mut rig, InviteAction::ListInvitable).await;
        let InviteOutcome::Invitable { peers } = &outcome else {
            panic!("expected the picker, got {outcome:?}");
        };
        assert_eq!(peers.len(), 3);
        let json = serde_json::to_value(&outcome).unwrap();
        let rows = json["invitable"]["peers"].as_array().expect("rows");
        for row in rows {
            let mut keys: Vec<&str> = row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, ["alias", "peer"], "no operator name, no label");
        }

        admit(data.path(), &view.room, &signer, &seeded(11), "Mina");
        let outcome = ask(&mut rig, InviteAction::ListInvitable).await;
        let InviteOutcome::Invitable { peers } = outcome else {
            panic!("expected the picker");
        };
        let aliases: Vec<&str> = peers.iter().map(|p| p.alias.as_str()).collect();
        assert_eq!(
            aliases,
            ["kira-box", "pearl-box"],
            "Mina is in the room already"
        );
    }

    /// An invite goes to a paired agent only, from the creator's room, and the join half is
    /// asked exactly once, for that room and that agent.
    #[tokio::test]
    async fn an_invite_goes_to_a_paired_non_member_of_the_room_and_reaches_the_join_half() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let (mut rig, view, signer) = rig_with_room(data.path(), &live).await;
        let door = wired(&rig, Vec::new());

        let outcome = ask(&mut rig, InviteAction::Invite { peer: peer(99) }).await;
        assert_eq!(refused(&outcome), RoomRefusal::NotPaired);
        admit(data.path(), &view.room, &signer, &seeded(11), "Mina");
        let outcome = ask(&mut rig, InviteAction::Invite { peer: peer(11) }).await;
        assert_eq!(refused(&outcome), RoomRefusal::AlreadyMember);
        assert!(door.calls().is_empty());

        let outcome = ask(&mut rig, InviteAction::Invite { peer: peer(13) }).await;
        let InviteOutcome::Invited {
            invite,
            view: after,
        } = outcome
        else {
            panic!("expected the invite to be sent, got {outcome:?}");
        };
        assert_eq!(invite, hash("sent"));
        assert_eq!(after.room, view.room);
        assert_eq!(door.calls(), [format!("offer {} {}", view.room, peer(13))]);
    }

    /// No room, no invite: a session that is in none has nothing to invite to.
    #[tokio::test]
    async fn an_invite_needs_the_session_to_be_in_a_room() {
        let data = tempfile::tempdir().unwrap();
        host_key(data.path());
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, Vec::new());
        let outcome = ask(&mut rig, InviteAction::Invite { peer: peer(13) }).await;
        assert_eq!(refused(&outcome), RoomRefusal::NotInRoom);
        assert!(door.calls().is_empty());
    }

    /// The answer is bound to the exact hash the card showed: a card that was replaced has
    /// another hash, and the old key press finds nothing to answer.
    #[tokio::test]
    async fn an_answer_is_bound_to_the_hash_the_card_showed() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, vec![received("old", tokens(100))]);
        let shown = cards(ask(&mut rig, InviteAction::ListInvites).await).remove(0);

        // The inviter replaced its card: same room, same inviter, another invite.
        *door.held.lock() = vec![received("new", tokens(500))];
        let outcome = ask(&mut rig, accept(shown.invite, tokens(5))).await;
        assert_eq!(refused(&outcome), RoomRefusal::UnknownInvite);
        let outcome = ask(&mut rig, answer(shown.invite, InviteChoice::Decline, None)).await;
        assert_eq!(refused(&outcome), RoomRefusal::UnknownInvite);
        assert!(
            door.calls().is_empty(),
            "the replaced card answered nothing"
        );

        // An invite that is no longer waiting cannot be answered either.
        let mut waiting = received("new", tokens(500));
        waiting.state = ReceivedState::Waiting;
        *door.held.lock() = vec![waiting];
        let outcome = ask(&mut rig, accept(hash("new"), tokens(5))).await;
        assert_eq!(refused(&outcome), RoomRefusal::InviteNotOpen);
        assert!(door.calls().is_empty());

        // Control: the card as it stands is answered.
        *door.held.lock() = vec![received("new", tokens(500))];
        ask(&mut rig, accept(hash("new"), tokens(5))).await;
        assert_eq!(door.calls().len(), 1);
    }

    /// Accept carries the daemon's own session and the limit as typed; Decline tells the
    /// reason; Later changes nothing.
    #[tokio::test]
    async fn the_daemons_own_session_accepts_and_later_leaves_the_card() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "the-daemons-session", &live).await;
        let door = wired(&rig, vec![received("a", tokens(100))]);

        let outcome = ask(&mut rig, answer(hash("a"), InviteChoice::Later, None)).await;
        let InviteOutcome::Answered { state, cards } = outcome else {
            panic!("expected an answer");
        };
        assert_eq!((state, cards.len()), (ReceivedState::Open, 1));
        assert!(door.calls().is_empty());

        let outcome = ask(&mut rig, accept(hash("a"), tokens(7))).await;
        let InviteOutcome::Answered { state, .. } = outcome else {
            panic!("expected an answer");
        };
        assert_eq!(state, ReceivedState::Waiting);
        let want = format!("accept {} the-daemons-session {:?}", hash("a"), tokens(7));
        assert_eq!(door.calls(), [want]);

        let outcome = ask(&mut rig, answer(hash("a"), InviteChoice::Decline, None)).await;
        assert!(matches!(outcome, InviteOutcome::Answered { .. }));
        assert_eq!(door.calls()[1], format!("decline {} Declined", hash("a")));
    }

    /// A limit needs one positive measurable dimension; money only where the route has a
    /// strict price. Each refusal names the dimension, and nothing reaches the join half.
    #[tokio::test]
    async fn an_own_limit_is_measurable_and_named() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(routed("unpriced-model", &[])));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, vec![received("a", tokens(100))]);
        let both = Budget {
            tokens: Some(5),
            cost_micros: Some(5),
        };

        for (limit, want) in [
            (money(5), RoomRefusal::MoneyUnpriced),
            (both, RoomRefusal::MoneyUnpriced),
            (no_dimension(), RoomRefusal::OwnLimitNoDimension),
            (tokens(0), RoomRefusal::OwnLimitTokensZero),
            (money(0), RoomRefusal::OwnLimitMoneyZero),
        ] {
            let outcome = ask(&mut rig, accept(hash("a"), limit)).await;
            assert_eq!(refused(&outcome), want, "{limit:?}");
        }
        let outcome = ask(&mut rig, answer(hash("a"), InviteChoice::Accept, None)).await;
        assert_eq!(refused(&outcome), RoomRefusal::OwnLimitNoDimension);
        assert!(door.calls().is_empty());

        // A token limit is measurable on any route.
        ask(&mut rig, accept(hash("a"), tokens(5))).await;
        assert_eq!(door.calls().len(), 1);

        // A price makes the money dimension measurable.
        live.store(Arc::new(routed("priced-model", &["priced-model"])));
        ask(&mut rig, accept(hash("a"), both)).await;
        assert_eq!(door.calls().len(), 2);
    }

    /// A money budget on a route this host cannot price cannot be accepted and the card says
    /// so; declining it tells the inviter why.
    #[tokio::test]
    async fn a_money_budget_without_a_price_cannot_be_accepted() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(routed("unpriced-model", &[])));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, vec![received("a", money(5_000))]);

        let card = cards(ask(&mut rig, InviteAction::ListInvites).await).remove(0);
        assert_eq!(card.blocked, Some(CardBlock::MoneyUnmeasurable));
        let outcome = ask(&mut rig, accept(hash("a"), tokens(5))).await;
        assert_eq!(refused(&outcome), RoomRefusal::BudgetMoneyUnmeasurable);
        assert!(door.calls().is_empty());

        ask(&mut rig, answer(hash("a"), InviteChoice::Decline, None)).await;
        assert_eq!(door.calls(), [format!("decline {} Unpriced", hash("a"))]);
    }

    /// A session that is in a room cannot accept another; the card says so.
    #[tokio::test]
    async fn a_session_already_in_a_room_cannot_accept() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let (mut rig, _, _) = rig_with_room(data.path(), &live).await;
        let door = wired(&rig, vec![received("a", tokens(100))]);

        let card = cards(ask(&mut rig, InviteAction::ListInvites).await).remove(0);
        assert_eq!(card.blocked, Some(CardBlock::AlreadyInRoom));
        let outcome = ask(&mut rig, accept(hash("a"), tokens(5))).await;
        assert_eq!(refused(&outcome), RoomRefusal::AlreadyInRoom);
        assert!(door.calls().is_empty());
    }

    /// A turned-off switch refuses every kind and shows no card; the switch and the lease are
    /// asked again after the card was judged and before the answer leaves.
    #[tokio::test]
    async fn the_switch_and_the_lease_are_asked_again_before_the_answer_leaves() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, vec![received("a", tokens(100))]);

        live.store(Arc::new(config(false)));
        for action in [
            InviteAction::ListInvitable,
            InviteAction::ListInvites,
            InviteAction::Invite { peer: peer(13) },
            accept(hash("a"), tokens(5)),
        ] {
            let outcome = ask(&mut rig, action).await;
            assert_eq!(refused(&outcome), RoomRefusal::RoomsOff);
        }
        assert!(door.calls().is_empty());
        let host = rig.server.shared_room_host().unwrap();
        assert!(
            host.push_snapshot("session-a").is_none(),
            "nothing is pushed while off"
        );
        live.store(Arc::new(config(true)));

        // The switch turns off while the answer is being judged.
        let off = Arc::clone(&live);
        *door.during.lock() = Some(Box::new(move || off.store(Arc::new(config(false)))));
        let outcome = ask(&mut rig, accept(hash("a"), tokens(5))).await;
        assert_eq!(refused(&outcome), RoomRefusal::RoomsOff);
        assert!(door.calls().is_empty());
        live.store(Arc::new(config(true)));

        // The writer is replaced while the answer is being judged.
        let writer = Arc::clone(&rig.server.last_writer_conn_id);
        *door.during.lock() = Some(Box::new(move || writer.store(9, Ordering::SeqCst)));
        let outcome = ask(&mut rig, accept(hash("a"), tokens(5))).await;
        assert_eq!(refused(&outcome), RoomRefusal::NotWriter);
        assert!(door.calls().is_empty());
    }

    /// Without a peer transport there is no join half, and every kind says so.
    #[tokio::test]
    async fn without_a_peer_connection_every_kind_says_so() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        for action in [
            InviteAction::ListInvitable,
            InviteAction::ListInvites,
            InviteAction::Invite { peer: peer(13) },
            accept(hash("a"), tokens(5)),
            answer(hash("a"), InviteChoice::Decline, None),
        ] {
            let outcome = ask(&mut rig, action).await;
            assert_eq!(refused(&outcome), RoomRefusal::NoPeerConnection);
        }
    }

    /// An arrival reaches the writer with the card and the read-only mirror as a count alone;
    /// a Peer attachment is told nothing. A change that leaves the cards as they were is not
    /// pushed again.
    #[tokio::test]
    async fn the_event_gives_the_writer_the_card_and_the_observer_a_count() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let door = wired(&rig, Vec::new());
        let local = ConnectionTier::TrustedLocal;
        let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
        let mut peer_conn =
            attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
        let host = rig.server.shared_room_host().unwrap();

        door.held.lock().push(received("a", tokens(100)));
        host.invites_changed();
        let DaemonFrame::RoomInvites { cards } = next_frame(&mut rig.writer.rx).await else {
            panic!("the writer is pushed the cards");
        };
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].invite, hash("a"));
        let notice = next_frame(&mut mirror.rx).await;
        assert!(matches!(
            notice,
            DaemonFrame::RoomInviteNotice { waiting: 1 }
        ));
        let json = text_of(&notice);
        for secret in [SECRET_LABEL, "auth-flow", "ship the login", "kira"] {
            assert!(
                !json.contains(secret),
                "the observer's notice leaks {secret}"
            );
        }

        // The same cards again are not pushed; the next real change is the next frame.
        host.invites_changed();
        host.invites_changed();
        door.held.lock().push(received("b", tokens(100)));
        host.invites_changed();
        let DaemonFrame::RoomInvites { cards } = next_frame(&mut rig.writer.rx).await else {
            panic!("the writer is pushed the cards");
        };
        assert_eq!(cards.len(), 2, "the repeats were coalesced into this one");
        let notice = next_frame(&mut mirror.rx).await;
        assert!(matches!(
            notice,
            DaemonFrame::RoomInviteNotice { waiting: 2 }
        ));
        assert!(rig.writer.rx.try_recv().is_err());
        assert!(mirror.rx.try_recv().is_err());
        assert!(peer_conn.rx.try_recv().is_err(), "a peer is told nothing");

        // A void card is still the writer's to read, but no decision waits for it.
        let mut void = received("a", tokens(100));
        void.state = ReceivedState::Waiting;
        door.held.lock()[0] = void;
        host.invites_changed();
        let DaemonFrame::RoomInvites { cards } = next_frame(&mut rig.writer.rx).await else {
            panic!("the writer is pushed the cards");
        };
        assert_eq!(cards.len(), 2);
        let notice = next_frame(&mut mirror.rx).await;
        assert!(matches!(
            notice,
            DaemonFrame::RoomInviteNotice { waiting: 1 }
        ));
        assert!(peer_conn.rx.try_recv().is_err());
    }

    /// What the room says changes for an observer too: a room that appears, and a post, are
    /// told to the read-only mirror (as the count it already gets), so its open door re-reads.
    #[tokio::test]
    async fn a_change_in_the_room_is_told_to_the_observer_and_the_writer() {
        let data = tempfile::tempdir().unwrap();
        IdentityKeyStore::new(data.path())
            .load_or_generate()
            .unwrap();
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let _door = wired(&rig, Vec::new());
        let local = ConnectionTier::TrustedLocal;
        let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
        let mut peer_conn =
            attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
        let before = rig.create().await;
        assert!(
            matches!(before, CreateRoomOutcome::Created { .. }),
            "{before:?}"
        );
        let notice = next_room_frame(&mut mirror.rx).await;
        assert!(
            matches!(notice, DaemonFrame::RoomInviteNotice { .. }),
            "the room that appeared is told"
        );
        let json = text_of(&notice);
        for secret in [NAME, TOPIC] {
            assert!(!json.contains(secret), "the notice leaks {secret}");
        }
        act_as(&rig.server, &mut rig.writer, post("hello")).await;
        assert!(matches!(
            next_room_frame(&mut mirror.rx).await,
            DaemonFrame::RoomInviteNotice { .. }
        ));
        assert!(peer_conn.rx.try_recv().is_err(), "a peer is told nothing");
    }

    /// No refusal repeats what an invite said, in its frame or in its sentence.
    #[tokio::test]
    async fn a_refusal_echoes_no_text_of_the_invite() {
        let data = tempfile::tempdir().unwrap();
        let live = Arc::new(ArcSwap::from_pointee(routed("unpriced-model", &[])));
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        let mut invite = received("a", money(5));
        invite.terms.name = "SECRET-ROOM-NAME".to_owned();
        invite.terms.topic = "SECRET-ROOM-TOPIC".to_owned();
        wired(&rig, vec![invite]);

        let mut outcomes = vec![
            ask(&mut rig, accept(hash("a"), tokens(5))).await,
            ask(&mut rig, accept(hash("gone"), tokens(5))).await,
            ask(&mut rig, accept(hash("a"), money(5))).await,
        ];
        live.store(Arc::new(config(false)));
        outcomes.push(ask(&mut rig, accept(hash("a"), tokens(5))).await);
        for outcome in outcomes {
            let reason = refused(&outcome);
            let json = text_of(&DaemonFrame::RoomInviteResult { outcome });
            for secret in [
                SECRET_LABEL,
                "SECRET-ROOM-NAME",
                "SECRET-ROOM-TOPIC",
                "kira",
                data.path().to_str().unwrap(),
            ] {
                assert!(!json.contains(secret), "{json} echoes {secret}");
                assert!(!reason.words().contains(secret));
            }
        }
    }

    /// The invite action is a closed set on the wire.
    #[test]
    fn the_invite_action_is_a_closed_set_on_the_wire() {
        for bad in [
            serde_json::json!({"roomInvite": {"action": {"answer": {"invite": hash("a"), "choice": "accept", "extra": 1}}}}),
            serde_json::json!({"roomInvite": {"action": "everything"}}),
            serde_json::json!({"roomInvite": {"action": {"invite": {"peer": "x", "as": "creator"}}}}),
        ] {
            assert!(
                serde_json::from_value::<ClientFrame>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        let list: ClientFrame =
            serde_json::from_value(serde_json::json!({"roomInvite": {"action": "listInvites"}}))
                .unwrap();
        assert!(matches!(
            list,
            ClientFrame::RoomInvite {
                action: InviteAction::ListInvites
            }
        ));
    }
}

/// Story 28.1, slice 7: the rooms switch through the real server, with every layer that can
/// decide, a failed write, another session's membership and a lease that is not the writer's.
mod switch {
    use super::*;
    use crate::adapters::daemon::protocol::SwitchOutcome;
    use crate::adapters::shared_room::{RoomsLayer, SwitchAction, SwitchRefusal};
    use crate::domain::models::RoomsSettingSource;

    fn sourced(on: bool, source: RoomsSettingSource) -> AppConfig {
        AppConfig {
            rooms_source: source,
            ..config(on)
        }
    }

    async fn ask(server: &AttachServer, who: &mut Attached, action: SwitchAction) -> SwitchOutcome {
        let frame = ClientFrame::RoomsSwitch { action };
        server
            .handle_client_frame_tiered(frame, who.mode, who.tier, who.id)
            .await;
        // The roster the switch changed is pushed beside the answer.
        let mut answers = Vec::new();
        while let Ok(frame) = who.rx.try_recv() {
            match frame {
                DaemonFrame::RoomsSwitchResult { outcome } => answers.push(outcome),
                DaemonFrame::Roster { .. } => {}
                other => panic!("the answer to RoomsSwitch is a RoomsSwitchResult, got {other:?}"),
            }
        }
        assert_eq!(answers.len(), 1, "exactly one answer");
        answers.remove(0)
    }

    fn refusal_of(outcome: SwitchOutcome) -> SwitchRefusal {
        match outcome {
            SwitchOutcome::Refused { reason } => reason,
            SwitchOutcome::Switch { switch } => panic!("expected a refusal, got {switch:?}"),
        }
    }

    /// A rig whose switch edits `<dir>/config.toml`.
    async fn rigged(live: &Arc<ArcSwap<AppConfig>>) -> (Rig, tempfile::TempDir, tempfile::TempDir) {
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let rig = Rig::new(data.path(), "session-a", live).await;
        let host = rig.server.shared_room_host().expect("a bound host");
        assert!(host.bind_config_path(&dir.path().join("config.toml")));
        (rig, data, dir)
    }

    fn file_of(dir: &tempfile::TempDir) -> Option<String> {
        std::fs::read_to_string(dir.path().join("config.toml")).ok()
    }

    #[tokio::test]
    async fn turning_rooms_on_writes_the_user_file_and_takes_effect_at_once() {
        let live = Arc::new(ArcSwap::from_pointee(config(false)));
        let (mut rig, data, dir) = rigged(&live).await;
        IdentityKeyStore::new(data.path())
            .load_or_generate()
            .unwrap();
        assert_eq!(rig.refused().await, RoomRefusal::RoomsOff);

        let SwitchOutcome::Switch { switch } = ask(
            &rig.server,
            &mut rig.writer,
            SwitchAction::Set { enable: true },
        )
        .await
        else {
            panic!("turned on");
        };
        assert!(switch.enabled);
        assert_eq!(switch.layer, RoomsLayer::User);
        let path = dir.path().join("config.toml");
        assert_eq!(switch.config_path, Some(path.display().to_string()));
        let written = file_of(&dir).expect("the user file exists");
        assert!(written.contains("[rooms]") && written.contains("enabled = true"));
        assert!(live.load().rooms.enabled);
        assert_eq!(live.load().rooms_source, RoomsSettingSource::User);
        // Effective with no restart: the very next frame creates a room.
        created(rig.create().await);

        // Turning it off while this session's agent is in the room is refused, by name, and
        // writes nothing.
        let outcome = ask(
            &rig.server,
            &mut rig.writer,
            SwitchAction::Set { enable: false },
        )
        .await;
        assert_eq!(
            refusal_of(outcome),
            SwitchRefusal::InRoom {
                room: NAME.to_owned()
            }
        );
        assert_eq!(file_of(&dir), Some(written));
        assert!(live.load().rooms.enabled, "still on");
    }

    #[tokio::test]
    async fn turning_rooms_off_with_no_room_refuses_the_next_frame() {
        let live = Arc::new(ArcSwap::from_pointee(config(false)));
        let (mut rig, data, dir) = rigged(&live).await;
        IdentityKeyStore::new(data.path())
            .load_or_generate()
            .unwrap();
        for enable in [true, false] {
            let outcome = ask(&rig.server, &mut rig.writer, SwitchAction::Set { enable }).await;
            assert!(
                matches!(outcome, SwitchOutcome::Switch { switch } if switch.enabled == enable)
            );
        }
        assert!(file_of(&dir).unwrap().contains("enabled = false"));
        assert_eq!(rig.refused().await, RoomRefusal::RoomsOff);
    }

    #[tokio::test]
    async fn a_member_of_another_session_keeps_rooms_on() {
        let live = Arc::new(ArcSwap::from_pointee(config(true)));
        let (mut rig, data, dir) = rigged(&live).await;
        IdentityKeyStore::new(data.path())
            .load_or_generate()
            .unwrap();
        created(rig.create().await);
        rig.session("session-b").await;
        let outcome = ask(
            &rig.server,
            &mut rig.writer,
            SwitchAction::Set { enable: false },
        )
        .await;
        assert_eq!(
            refusal_of(outcome),
            SwitchRefusal::InOtherSession {
                room: NAME.to_owned()
            }
        );
        assert_eq!(file_of(&dir), None, "nothing was written");
        assert!(live.load().rooms.enabled);
    }

    /// Each layer above the user file decides, whichever way it decides: the answer names it
    /// and neither the file nor the live setting changes.
    #[tokio::test]
    async fn a_higher_layer_is_named_and_nothing_changes() {
        let layers = [
            (RoomsSettingSource::Override, RoomsLayer::Override),
            (RoomsSettingSource::Environment, RoomsLayer::Environment),
            (
                RoomsSettingSource::ExplicitFile("/etc/rustain.toml".into()),
                RoomsLayer::ExplicitFile {
                    path: Some("/etc/rustain.toml".to_owned()),
                },
            ),
        ];
        for (source, layer) in layers {
            for (on, enable) in [(false, true), (true, false)] {
                let live = Arc::new(ArcSwap::from_pointee(sourced(on, source.clone())));
                let (mut rig, _data, dir) = rigged(&live).await;
                let outcome = ask(&rig.server, &mut rig.writer, SwitchAction::Set { enable }).await;
                assert_eq!(
                    refusal_of(outcome),
                    SwitchRefusal::HigherLayer {
                        layer: layer.clone()
                    }
                );
                assert_eq!(file_of(&dir), None, "{source:?}: no file");
                assert_eq!(live.load().rooms.enabled, on, "{source:?}: unchanged");
                // The read says the same, and tells a read-only mirror no path.
                let local = ConnectionTier::TrustedLocal;
                let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
                let SwitchOutcome::Switch { switch } =
                    ask(&rig.server, &mut mirror, SwitchAction::Get).await
                else {
                    panic!("a mirror reads the switch");
                };
                assert_eq!(switch.enabled, on);
                assert_eq!(switch.config_path, None);
                if let RoomsLayer::ExplicitFile { path } = &switch.layer {
                    assert_eq!(*path, None, "the mirror is not told the file's path");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_failed_write_says_so_and_changes_nothing() {
        let live = Arc::new(ArcSwap::from_pointee(config(false)));
        let data = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut rig = Rig::new(data.path(), "session-a", &live).await;
        // The configuration path is a directory: it cannot be written.
        let host = rig.server.shared_room_host().unwrap();
        assert!(host.bind_config_path(dir.path()));
        let outcome = ask(
            &rig.server,
            &mut rig.writer,
            SwitchAction::Set { enable: true },
        )
        .await;
        assert_eq!(
            refusal_of(outcome),
            SwitchRefusal::NotSaved {
                config_path: dir.path().display().to_string()
            }
        );
        assert!(!live.load().rooms.enabled, "rooms are still off");
        assert_eq!(live.load().rooms_source, RoomsSettingSource::Default);
    }

    /// Only the current trusted-local read-write writer turns the switch; a lease lost after
    /// dispatch is caught inside the host, before the file is touched.
    #[tokio::test]
    async fn only_the_current_writer_turns_the_switch() {
        let live = Arc::new(ArcSwap::from_pointee(config(false)));
        let (mut rig, _data, dir) = rigged(&live).await;
        let local = ConnectionTier::TrustedLocal;
        let mut mirror = attach(&rig.server, 2, AttachMode::ReadOnly, local).await;
        let mut peer = attach(&rig.server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
        let mut replaced = attach(&rig.server, 4, AttachMode::ReadWrite, local).await;
        let on = SwitchAction::Set { enable: true };
        for (who, reason) in [
            (&mut mirror, RoomRefusal::NotWriter),
            (&mut peer, RoomRefusal::NotTrustedLocal),
            (&mut replaced, RoomRefusal::NotWriter),
        ] {
            let outcome = ask(&rig.server, who, on).await;
            assert_eq!(refusal_of(outcome), SwitchRefusal::Gate { reason });
        }
        let outcome = ask(&rig.server, &mut peer, SwitchAction::Get).await;
        assert_eq!(
            refusal_of(outcome),
            SwitchRefusal::Gate {
                reason: RoomRefusal::NotTrustedLocal
            }
        );
        assert_eq!(file_of(&dir), None);
        assert!(!live.load().rooms.enabled);

        let data = tempfile::tempdir().unwrap();
        let lost = host(data.path(), &live, false);
        assert!(lost.bind_config_path(&dir.path().join("config.toml")));
        let lease = WriterLease::authenticated(1);
        let refused = lost.set_switch(&lease, "session-a", true).unwrap_err();
        assert_eq!(
            refused,
            SwitchRefusal::Gate {
                reason: RoomRefusal::NotWriter
            }
        );
        assert_eq!(file_of(&dir), None, "the lease was asked before the file");

        // Control: the writer itself turns it on.
        let outcome = ask(&rig.server, &mut rig.writer, on).await;
        assert!(matches!(outcome, SwitchOutcome::Switch { switch } if switch.enabled));
    }
}
