//! The production composition of the paired conversation (Story 26.3, slice 6), reached
//! through the daemon's own listener composition over real QUIC: off by default, on only by
//! the operator's profile, and fail-closed when the host cannot enforce the sender consent
//! the conversation needs.

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use tokio::sync::{Mutex, mpsc};

use super::super::server::AttachServer;
use super::*;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::peer_authority::Pairings;
use crate::adapters::rap::{
    SendRequest, VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler,
};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::{
    DeliveryIntent, DeliveryMode, DeliveryReceipt, LastConfirmed, LocalAuthor, NotSentReason,
};
use crate::domain::models::profile::{AdapterRef, ProfileSelection};
use crate::domain::models::{
    AgentId, AgentMessage, AppConfig, Conversation, PeerId, PortDimension,
};
use crate::domain::ports::{
    AgentMessageBus, PeerDeliveryRecord, PeerInteractionRecorder, RelationshipDeliveryPolicy,
    TransportRefusalRecord,
};
use crate::domain::services::pairing::{Hex, Proof};
use crate::infrastructure::runtime::event_bus::EventBus;
use crate::infrastructure::subagent::{LocalMessageBus, NodeTree};

const BOUND: Duration = Duration::from_secs(60);

fn key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&key(seed).verifying_key().to_bytes()).expect("peer id")
}

fn pair(dir: &Path, ceremony: Hex<16>, alias: &str, peer_key: [u8; 32]) {
    let journal = Pairings::for_workspace(dir);
    journal
        .begin_pending(ceremony, alias, Hex(peer_key))
        .expect("begin pairing");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("the roster accepts the peer");
    journal
        .promote(&Proof {
            ceremony,
            peer: grant.remote.clone(),
            relay: String::new(),
            generation: grant.generation,
            alias: grant.alias.clone(),
            route_rev: grant.route_new.clone(),
        })
        .expect("promote");
}

/// The operator's profile for one host: conversation on, the other peer allowed.
fn selection(other: Option<&PeerId>) -> ProfileSelection {
    let mut selection = ProfileSelection::default();
    if let Some(other) = other {
        let config: toml::Value = toml::from_str(&format!(
            "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"allow\"\n",
            other.as_str()
        ))
        .expect("toml");
        selection.dimensions.insert(
            PortDimension::Tools,
            AdapterRef {
                adapter: "builtin".to_owned(),
                _config: Some(config),
            },
        );
    }
    selection
}

/// [`selection`] with the session's wake meter set to one wake per window.
#[cfg(target_os = "linux")]
fn selection_one_session_wake(other: &PeerId) -> ProfileSelection {
    let mut selection = ProfileSelection::default();
    let config: toml::Value = toml::from_str(&format!(
        "[conversation]\nenabled = true\nsession_wakes = 1\n\
         [conversation.peers.{}]\naccept = \"allow\"\n",
        other.as_str()
    ))
    .expect("toml");
    selection.dimensions.insert(
        PortDimension::Tools,
        AdapterRef {
            adapter: "builtin".to_owned(),
            _config: Some(config),
        },
    );
    selection
}

/// A daemon whose sandbox is configured off: the test directories live under `/tmp`, which
/// the sandbox would otherwise treat as writable by tool commands.
fn server(dir: &Path) -> (Arc<AttachServer>, EventBus) {
    server_with(
        dir,
        AppConfig {
            sandbox: crate::domain::models::SandboxConfig {
                adapter: "noop".to_owned(),
                ..Default::default()
            },
            ..AppConfig::default()
        },
    )
}

fn server_with(dir: &Path, config: AppConfig) -> (Arc<AttachServer>, EventBus) {
    let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
        dir.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(NoOpMemory),
        Arc::new(NoOpStorage),
        Arc::new(NoOpSecurity),
        Arc::new(NoOpPersona),
        Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        Box::new(|| {
            Err(AdapterCompositionError::UnknownAdapter {
                port: PortDimension::Tools,
                name: "no runtime in a composition test".into(),
                available: vec![],
            })
        }),
    ));
    let (bus, _rx) = EventBus::new(64);
    let server = AttachServer::new(
        core,
        Arc::new(Mutex::new(Conversation::default())),
        bus.domain_tx.clone(),
    );
    (server, bus)
}

fn front_door() -> Arc<VerifiedPeerFrameHandler> {
    struct Refuses;
    #[async_trait]
    impl VerifiedPeerConsumer for Refuses {
        async fn consent(
            &self,
            _: &AgentId,
            _: &AgentMessage,
            _: &PeerId,
        ) -> Result<VerifiedPeerConsent, String> {
            Ok(VerifiedPeerConsent::Decline)
        }
        async fn ingest(&self, _: &AgentId, _: AgentMessage, _: &PeerId) -> Result<(), String> {
            Err("the one-way message front door must not be reached".to_owned())
        }
    }
    struct Recorder;
    #[async_trait]
    impl PeerInteractionRecorder for Recorder {
        async fn record_peer_delivery(&self, _: PeerDeliveryRecord) -> Result<(), String> {
            Ok(())
        }
        async fn record_transport_refusal(&self, _: TransportRefusalRecord) -> Result<(), String> {
            Ok(())
        }
    }
    let (domain_tx, rx) = mpsc::unbounded_channel();
    std::mem::forget(rx);
    let node_tree = NodeTree::new();
    let bus = Arc::new(LocalMessageBus::new(
        node_tree.clone(),
        Arc::new(RelationshipDeliveryPolicy),
    )) as Arc<dyn AgentMessageBus>;
    Arc::new(VerifiedPeerFrameHandler::new(
        node_tree,
        Arc::new(ArcSwap::from_pointee(bus)),
        domain_tx,
        Arc::new(Refuses),
        Arc::new(Recorder),
    ))
}

struct Host {
    _dir: Arc<tempfile::TempDir>,
    _attempts: Arc<tempfile::TempDir>,
    _bus: EventBus,
    server: Arc<AttachServer>,
    listener: super::super::P2pListener,
    peer: PeerId,
    shutdown: tokio_util::sync::CancellationToken,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn host(seed: u8, other: u8, alias: &str, profile: ProfileSelection) -> Host {
    host_with(seed, other, alias, profile, LocalStart::Off).await
}

/// Whether, and how, local sessions start before the paired composition.
#[derive(Clone, Copy)]
enum LocalStart {
    Off,
    /// The receiver is composed at start-up with a usable first-start marker directory.
    #[cfg(target_os = "linux")]
    Normal,
    /// The receiver is composed at start-up, but its marker directory does not exist.
    #[cfg(target_os = "linux")]
    UnusableMarkerDir,
}

/// [`host`], optionally with local sessions on first: the session's receiver is composed
/// at start-up (as the daemon does for `RUSTAIN_LOCAL_SESSIONS=1`), before the paired
/// composition runs.
async fn host_with(
    seed: u8,
    other: u8,
    alias: &str,
    profile: ProfileSelection,
    local: LocalStart,
) -> Host {
    host_on(
        seed,
        other,
        alias,
        profile,
        local,
        Arc::new(tempfile::tempdir().expect("workspace")),
        Arc::new(tempfile::tempdir().expect("attempts")),
    )
    .await
}

/// [`host_with`] on the given workspace and conversation root, which another host may
/// share.
async fn host_on(
    seed: u8,
    other: u8,
    alias: &str,
    profile: ProfileSelection,
    local: LocalStart,
    dir: Arc<tempfile::TempDir>,
    attempts: Arc<tempfile::TempDir>,
) -> Host {
    pair(
        dir.path(),
        Hex([other; 16]),
        alias,
        key(other).verifying_key().to_bytes(),
    );
    let (server, bus) = server(dir.path());
    let shutdown = tokio_util::sync::CancellationToken::new();
    #[cfg(target_os = "linux")]
    {
        let marker_dir = match local {
            LocalStart::Off => None,
            LocalStart::Normal => Some(attempts.path().to_path_buf()),
            LocalStart::UnusableMarkerDir => Some(attempts.path().join("missing")),
        };
        if let Some(marker_dir) = marker_dir {
            assert!(
                super::super::conversation_receiver::compose_for_local_sessions(
                    &server,
                    &profile,
                    dir.path(),
                    Some(marker_dir),
                )
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    assert!(
        matches!(local, LocalStart::Off),
        "local sessions exist on Linux only"
    );
    let deps = ConversationDeps {
        server: server.clone(),
        selection: profile,
        attempts_dir: Some(attempts.path().to_path_buf()),
    };
    let listener = super::super::compose_p2p_listener(
        dir.path(),
        front_door(),
        key(seed).to_bytes(),
        shutdown.child_token(),
        Some(&deps),
    )
    .await
    .expect("the production listener composes");
    Host {
        _dir: dir,
        _attempts: attempts,
        _bus: bus,
        server,
        listener,
        peer: peer(seed),
        shutdown,
    }
}

async fn join(hq: &Host, srv: &Host) {
    hq.listener
        .transport
        .stage_route(&srv.peer, &srv.listener.transport.local_address().unwrap())
        .await
        .expect("route to srv");
    srv.listener
        .transport
        .stage_route(&hq.peer, &hq.listener.transport.local_address().unwrap())
        .await
        .expect("route to hq");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daemon_whose_operator_did_not_enable_conversation_composes_none_of_it() {
    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host(2, 1, "hq", selection(None)).await;
        join(&hq, &srv).await;
        assert!(
            srv.listener.conversation.is_none(),
            "no link without a policy"
        );
        // The off side has no front door on its ingress: the sender cannot even obtain an
        // incarnation, so nothing is ever written.
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert_eq!(
            link.negotiate(&srv.peer).await.err(),
            Some(NotSentReason::Preflight)
        );
        // And nothing of it is bound on the off daemon: no session was composed, so no
        // held-message surface was bound with it, and this probe's is the first.
        let probe = Arc::new(
            crate::adapters::conversation::receiver::ConversationReceiver::new(
                crate::domain::models::conversation_delivery::LocalPrincipal::parse("probe")
                    .unwrap(),
                crate::domain::models::conversation_delivery::SessionIncarnation::from_bytes(
                    [9; 16],
                ),
                ConversationPolicy::disabled(),
                crate::domain::services::conversation_mailbox::Startup::ProvenFresh,
                crate::adapters::conversation::receiver::monotonic_ms(),
                Arc::new(
                    crate::adapters::daemon::server::WorkspaceGrantAuthority::new(
                        srv._dir.path().to_path_buf(),
                    ),
                ),
            ),
        );
        assert!(
            srv.server.bind_held_surface(Arc::new(
                crate::adapters::daemon::server::conversation_surface::ConversationSurface::new(
                    probe,
                    Arc::new(|_, _, _, _| Ok(())),
                    Arc::new(|| {}),
                    Arc::new(|_| false),
                )
            )),
            "no session was composed on the off daemon"
        );
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operators_policy_binds_the_wire_scheduler_link_and_tool_and_fails_closed_without_consent()
 {
    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host(2, 1, "hq", selection(Some(&peer(1)))).await;
        join(&hq, &srv).await;
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert!(srv.listener.conversation.is_some(), "srv composed");
        // The wire is bound on srv's ingress: hello gets the receiver's offer.
        let destination = link.negotiate(&srv.peer).await.expect("an offer");
        assert!(destination.grant.is_some(), "the offer names srv's grant");
        // The session and the tool are taken on both daemons: a later caller gets the very
        // receiver the composition made, composes nothing, and cannot claim the paired
        // parts a second time.
        let (first, _) = srv
            .server
            .conversation_session(|| unreachable!("the session is already composed"));
        let (again, _) = srv
            .server
            .conversation_session(|| unreachable!("the session is already composed"));
        assert!(Arc::ptr_eq(&first, &again));
        assert!(
            !srv.server.claim_paired_conversation(),
            "paired parts already composed"
        );
        let tool = Arc::new(ConversationTool::new(
            Arc::clone(&link),
            Arc::new(WorkspacePeerDirectory::new(hq._dir.path())),
        ));
        assert!(
            !hq.server.bind_conversation_tool(tool),
            "tool already bound"
        );

        // Content to a daemon whose consent cannot be enforced (this test server has no
        // consent manager) is neither admitted nor shown as refused or not sent: it is
        // unknown, never a success.
        let sent = link
            .submit_request(SendRequest {
                peer: srv.peer.clone(),
                author: LocalAuthor::Writer,
                thread: None,
                intent: DeliveryIntent::Text,
                mode: DeliveryMode::Steer,
                body: "are you there?".to_owned(),
            })
            .await
            .expect("handed to the link");
        let seen = link
            .observe(&sent.attempt, 0, Duration::from_secs(30))
            .await
            .expect("tracked");
        let last = seen.events.last().expect("a receipt").receipt.clone();
        assert!(
            matches!(last, DeliveryReceipt::Unknown(LastConfirmed::Nothing)),
            "{last:?}"
        );
    })
    .await
    .expect("bounded");
}

/// Whether `server` had no conversation receiver until now: the first call composes the
/// session's receiver, so it runs only if a refused composition left none behind.
fn had_no_receiver(server: &Arc<AttachServer>, workspace: &Path) -> bool {
    let mut none_before = false;
    server.conversation_session(|| {
        none_before = true;
        super::super::conversation_receiver::build(
            workspace,
            crate::adapters::conversation::policy::ConversationPolicy::disabled(),
            crate::domain::services::conversation_mailbox::Startup::Continuation,
        )
    });
    none_before
}

/// The record directories a conversation root holds, by name: one per workspace scope.
fn record_dirs(root: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(root)
        .expect("conversation root")
        .map(|entry| entry.expect("entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    names.sort();
    names
}

/// Story 27.1, ADR-27-1-02 §5: the sender record is per workspace. Two workspaces of one
/// account on one data directory both compose paired conversation, each with a record of
/// its own under its scope; the first-start marker is the directory's, so only the first
/// start there is proven fresh, and the second waits a window before an automatic wake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workspaces_on_one_data_directory_compose_with_separate_records_and_one_fresh_start() {
    use crate::adapters::conversation::test_support::inject_local;
    use crate::domain::models::conversation_delivery::HeldReason;
    use crate::domain::services::conversation_mailbox::Boundary;

    tokio::time::timeout(BOUND, async {
        let root = Arc::new(tempfile::tempdir().expect("data dir"));
        let first = host_on(
            1,
            2,
            "a",
            selection(Some(&peer(2))),
            LocalStart::Off,
            Arc::new(tempfile::tempdir().expect("workspace")),
            Arc::clone(&root),
        )
        .await;
        let second = host_on(
            3,
            4,
            "b",
            selection(Some(&peer(4))),
            LocalStart::Off,
            Arc::new(tempfile::tempdir().expect("workspace")),
            Arc::clone(&root),
        )
        .await;
        assert!(first.listener.conversation.is_some(), "the first composed");
        assert!(
            second.listener.conversation.is_some(),
            "the second composed"
        );

        let records = record_dirs(root.path());
        assert_eq!(records.len(), 2, "one record directory per workspace");
        for record in &records {
            assert!(
                root.path()
                    .join(record)
                    .join("conversation-attempts.lock")
                    .exists(),
                "each record is its own store"
            );
        }
        assert!(
            !root.path().join("conversation-attempts.json").exists(),
            "nothing is written at the root"
        );
        assert!(root.path().join("started").exists());

        let wake = |host: &Host| {
            let (receiver, _) = host
                .server
                .conversation_session(|| unreachable!("composed with the paired parts"));
            inject_local(&receiver, "one", "local-a", "m1", "hello", true);
            receiver.schedule(Boundary::Idle, None)
        };
        assert!(wake(&first).staged, "the first start is proven fresh");
        let continued = wake(&second);
        assert!(!continued.staged, "the second start is not");
        assert!(matches!(
            continued.held.first().map(|held| &held.reason),
            Some(HeldReason::ColdStart)
        ));
    })
    .await
    .expect("bounded");
}

/// One workspace has one sender record and one owner: a second composition of the same
/// workspace on the same data directory is refused and binds nothing while the first
/// is alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_composition_of_the_same_workspace_is_refused_while_the_first_owns_its_record() {
    tokio::time::timeout(BOUND, async {
        let root = Arc::new(tempfile::tempdir().expect("data dir"));
        let first = host_on(
            1,
            2,
            "a",
            selection(Some(&peer(2))),
            LocalStart::Off,
            Arc::new(tempfile::tempdir().expect("workspace")),
            Arc::clone(&root),
        )
        .await;
        assert!(first.listener.conversation.is_some());

        let (again, _bus) = server(first._dir.path());
        let deps = ConversationDeps {
            server: again.clone(),
            selection: selection(Some(&peer(2))),
            attempts_dir: Some(root.path().to_path_buf()),
        };
        assert!(
            compose(
                &deps,
                first._dir.path(),
                first.listener.transport.clone(),
                [1; 32]
            )
            .is_none(),
            "the record is owned"
        );
        assert!(had_no_receiver(&again, first._dir.path()));
        assert_eq!(record_dirs(root.path()).len(), 1, "no second record");
    })
    .await
    .expect("bounded");
}

/// A scope record that cannot be used turns paired conversation off (the daemon still
/// composes) and is not repaired; a send record at the old path, the conversation root
/// itself, is neither read nor changed by a daemon that composes without trouble.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unusable_scope_turns_paired_conversation_off_and_an_old_record_is_left_alone() {
    tokio::time::timeout(BOUND, async {
        let broken = Arc::new(tempfile::tempdir().expect("data dir"));
        std::fs::write(broken.path().join("scopes"), b"not a directory").expect("plant");
        let off = host_on(
            1,
            2,
            "a",
            selection(Some(&peer(2))),
            LocalStart::Off,
            Arc::new(tempfile::tempdir().expect("workspace")),
            Arc::clone(&broken),
        )
        .await;
        assert!(off.listener.conversation.is_none(), "no scope, no sender");
        assert_eq!(
            std::fs::read(broken.path().join("scopes")).expect("still there"),
            b"not a directory"
        );

        let root = Arc::new(tempfile::tempdir().expect("data dir"));
        let old = root.path().join("conversation-attempts.json");
        std::fs::write(&old, b"not json at all").expect("plant");
        let on = host_on(
            3,
            4,
            "b",
            selection(Some(&peer(4))),
            LocalStart::Off,
            Arc::new(tempfile::tempdir().expect("workspace")),
            Arc::clone(&root),
        )
        .await;
        assert!(
            on.listener.conversation.is_some(),
            "the old path is not read"
        );
        assert_eq!(std::fs::read(&old).expect("old record"), b"not json at all");
    })
    .await
    .expect("bounded");
}

/// A record directory that is a link, a file, or has another mode turns paired conversation
/// off, and nothing is written through it or repaired.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unsafe_record_directory_turns_paired_conversation_off_and_is_left_alone() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    tokio::time::timeout(BOUND, async {
        for plant in ["link", "file", "open"] {
            let root = Arc::new(tempfile::tempdir().expect("data dir"));
            let workspace = Arc::new(tempfile::tempdir().expect("workspace"));
            let target = tempfile::tempdir().expect("link target");
            let scope = SessionScope::open(root.path(), workspace.path()).expect("scope");
            let record = root.path().join(scope.hex());
            match plant {
                "link" => symlink(target.path(), &record).expect("link"),
                "file" => std::fs::write(&record, b"x").expect("file"),
                _ => {
                    std::fs::create_dir(&record).expect("dir");
                    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o755))
                        .expect("mode");
                }
            }
            let before = std::fs::symlink_metadata(&record).expect("meta");
            let host = host_on(
                1,
                2,
                "a",
                selection(Some(&peer(2))),
                LocalStart::Off,
                workspace,
                Arc::clone(&root),
            )
            .await;
            assert!(host.listener.conversation.is_none(), "{plant}: refused");
            let after = std::fs::symlink_metadata(&record).expect("meta");
            assert_eq!(
                (before.mode(), before.ino()),
                (after.mode(), after.ino()),
                "{plant}"
            );
            assert_eq!(
                std::fs::read_dir(target.path()).expect("target").count(),
                0,
                "{plant}: nothing is written through the link"
            );
        }
    })
    .await
    .expect("bounded");
}

/// A data directory that tool commands of a write-capable session could write is refused:
/// a tool child could redirect the workspace's scope there. The same daemon with its
/// sandbox off, which confines nothing, composes as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_directory_inside_a_writable_root_leaves_paired_conversation_off() {
    tokio::time::timeout(BOUND, async {
        let base = host(1, 2, "a", selection(None)).await;
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path().join("data").join("conversation");
        let compose_with = |config: AppConfig| {
            let (server, _bus) = server_with(workspace.path(), config);
            let deps = ConversationDeps {
                server: server.clone(),
                selection: selection(Some(&peer(2))),
                attempts_dir: Some(root.clone()),
            };
            let composed = compose(
                &deps,
                workspace.path(),
                base.listener.transport.clone(),
                [1; 32],
            );
            (composed, server)
        };

        let (refused, server) = compose_with(AppConfig::default());
        assert!(
            refused.is_none(),
            "the sandbox's writable set holds the root"
        );
        assert!(!root.exists(), "nothing was created there");
        assert!(had_no_receiver(&server, workspace.path()));

        let (composed, _server) = compose_with(AppConfig {
            sandbox: crate::domain::models::SandboxConfig {
                adapter: "noop".to_owned(),
                ..Default::default()
            },
            ..AppConfig::default()
        });
        assert!(composed.is_some(), "no sandbox, nothing to protect it with");
    })
    .await
    .expect("bounded");
}

/// CE-263-01, the unconfirmed-barrier negative at the production ingress: while the durability
/// barrier of the receiver's pairing state cannot be confirmed (a failed directory sync), the
/// decision is unknown and the real listener gives the hello no offer; the barrier taken again
/// restores the one qualified pairing. (The content path asks the same decision; its refusal of
/// every unqualified state is `conformance_26_3_slice3_wire`'s matrix.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pairing_whose_durability_barrier_cannot_be_confirmed_opens_no_conversation_until_it_can()
{
    use crate::adapters::peer_authority::raw::p2p_config::dir_sync_fault;
    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host(2, 1, "hq", selection(Some(&peer(1)))).await;
        join(&hq, &srv).await;
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert!(
            link.negotiate(&srv.peer).await.is_ok(),
            "control: the qualified pairing is offered a conversation"
        );
        let rustain = srv._dir.path().join(".rustain");
        dir_sync_fault::inject(&rustain, None);
        assert_eq!(
            link.negotiate(&srv.peer).await.err(),
            Some(NotSentReason::Preflight),
            "no offer while the barrier is down"
        );
        dir_sync_fault::heal(&rustain);
        assert!(
            link.negotiate(&srv.peer).await.is_ok(),
            "the barrier taken again restores the qualified pairing"
        );
    })
    .await
    .expect("bounded");
}

/// Story 27.5, "Both on": local sessions and paired conversation are served by one
/// receiver, one wake meter and one scheduler. The receiver the local-sessions start-up
/// composed is the one the paired wire answers for (its offer names that very incarnation),
/// and a paired item and a local item spend the same session meter: with one session wake
/// per window, the second of the two is held by the session limit whichever kind it is.
///
/// A real daemon binary cannot inject a local item (no front door makes one before 27.1),
/// so this runs through the daemon's own composition and the receiver it composed.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_sessions_and_paired_conversation_share_one_receiver_and_one_wake_meter() {
    use crate::adapters::conversation::test_support::inject_local;
    use crate::domain::models::conversation_delivery::{
        DeliveryIntent as Intent, HeldReason, MessageId, PrincipalKey, QuotaScope,
        SessionIncarnation as Incarnation, ThreadId,
    };
    use crate::domain::services::conversation_mailbox::Boundary;

    struct Allow;
    #[async_trait]
    impl crate::adapters::conversation::receiver::SenderConsent for Allow {
        async fn conversation_consent(
            &self,
            _: &PeerId,
            _: &str,
        ) -> Result<VerifiedPeerConsent, String> {
            Ok(VerifiedPeerConsent::Accept)
        }
    }

    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host_with(
            2,
            1,
            "hq",
            selection_one_session_wake(&peer(1)),
            LocalStart::Normal,
        )
        .await;
        join(&hq, &srv).await;
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert!(
            srv.listener.conversation.is_some(),
            "srv composed its paired parts"
        );

        // One receiver: the session's, composed before the paired wire existed, is the
        // one the wire's offer names.
        let (receiver, scheduler) = srv
            .server
            .conversation_session(|| unreachable!("composed at start-up, never again"));
        let offered = link.negotiate(&srv.peer).await.expect("an offer");
        assert_eq!(offered.incarnation, receiver.incarnation());
        let (again, same_scheduler) = srv
            .server
            .conversation_session(|| unreachable!("composed at start-up, never again"));
        assert!(Arc::ptr_eq(&receiver, &again));
        assert!(Arc::ptr_eq(&scheduler, &same_scheduler));

        // Two items, one paired and one local, each good for a wake of its own at any
        // other time. With one session wake per window, the second is held.
        let grant = receiver.current_grant(&peer(1)).await.expect("qualified");
        let verdict = receiver
            .admit(
                &Allow,
                crate::adapters::conversation::receiver::VerifiedArrival {
                    peer: peer(1),
                    alias: grant.alias.clone(),
                    pair_generation: grant.generation,
                    intent: Intent::Text,
                    thread: ThreadId::parse("t").unwrap(),
                    message: MessageId::parse("p1").unwrap(),
                    mode: DeliveryMode::Queue,
                    source_incarnation: Incarnation::from_bytes([5; 16]),
                    destination_incarnation: receiver.incarnation(),
                    grant: grant.grant.clone(),
                    body: "from the paired peer".to_owned(),
                    valid_for_ms: 600_000,
                    arrived: std::time::Instant::now(),
                },
            )
            .await;
        assert!(
            matches!(
                verdict,
                crate::adapters::conversation::receiver::Admission::Decided(
                    crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
                )
            ),
            "{verdict:?}"
        );
        assert!(matches!(
            inject_local(
                &receiver,
                "laptop",
                "laptop-a",
                "l1",
                "from a local session",
                true
            ),
            crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
        ));

        let first = receiver.schedule(Boundary::Idle, None);
        assert!(
            first.staged,
            "the first wake is spent from the session meter"
        );
        let (first_kind, _) = receiver.staged_wake().expect("a wake is staged");
        receiver.unstage();
        let second = receiver.schedule(Boundary::Idle, None);
        assert!(!second.staged, "no second wake in the window");
        let held = second.held.first().expect("the other item is held");
        assert!(
            matches!(
                held.reason,
                HeldReason::WakeLimit {
                    scope: QuotaScope::Session,
                    limit: 1,
                    ..
                }
            ),
            "{:?}",
            held.reason
        );
        // The two items are of the two kinds: whichever went first, the other was held.
        assert_ne!(
            std::mem::discriminant(&first_kind),
            std::mem::discriminant(&held.key.principal),
            "a paired item and a local item shared the meter"
        );
        assert!(matches!(
            (&first_kind, &held.key.principal),
            (PrincipalKey::Peer(_), PrincipalKey::Local(_))
                | (PrincipalKey::Local(_), PrincipalKey::Peer(_))
        ));
    })
    .await
    .expect("bounded");
}

#[cfg(target_os = "linux")]
fn selection_from(conversation_table: &str) -> ProfileSelection {
    let mut selection = ProfileSelection::default();
    let config: toml::Value = toml::from_str(conversation_table).expect("toml");
    selection.dimensions.insert(
        PortDimension::Tools,
        AdapterRef {
            adapter: "builtin".to_owned(),
            _config: Some(config),
        },
    );
    selection
}

/// Local sessions alone: the receiver exists with the profile's wake limits (the
/// profile does not enable paired conversation), and the first-start marker is the paired
/// one. A local item and then another spend the same session meter; no sender record is
/// created. An invalid policy table composes nothing for any kind.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_sessions_alone_compose_a_receiver_with_the_profiles_wake_limits_and_an_invalid_table_composes_none()
 {
    use crate::adapters::conversation::test_support::inject_local;
    use crate::domain::models::conversation_delivery::{HeldReason, QuotaScope};
    use crate::domain::services::conversation_mailbox::Boundary;

    let dir = tempfile::tempdir().expect("workspace");
    let marker = tempfile::tempdir().expect("marker dir");
    let (srv, _bus) = server(dir.path());
    let limits = selection_from("[conversation]\nsession_wakes = 1\n");
    assert!(
        super::super::conversation_receiver::compose_for_local_sessions(
            &srv,
            &limits,
            dir.path(),
            Some(marker.path().to_path_buf()),
        )
    );
    let (receiver, _) =
        srv.conversation_session(|| unreachable!("the session was composed at start-up"));
    assert!(
        !receiver.policy().enabled(),
        "paired conversation is not enabled"
    );
    assert_eq!(receiver.policy().limits().session_wakes, 1);
    let entries: Vec<_> = std::fs::read_dir(marker.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["started"], "the marker, and no sender record");

    assert!(matches!(
        inject_local(&receiver, "one", "local-a", "m1", "first", true),
        crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
    ));
    assert!(matches!(
        inject_local(&receiver, "two", "local-b", "m2", "second", true),
        crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
    ));
    assert!(receiver.schedule(Boundary::Idle, None).staged);
    receiver.unstage();
    let second = receiver.schedule(Boundary::Idle, None);
    assert!(!second.staged);
    assert!(matches!(
        second.held.first().map(|held| &held.reason),
        Some(HeldReason::WakeLimit {
            scope: QuotaScope::Session,
            limit: 1,
            ..
        })
    ));

    // An invalid table: nothing, for any kind.
    let other_dir = tempfile::tempdir().expect("workspace");
    let (none, _bus) = server(other_dir.path());
    let invalid = selection_from("[conversation]\nbogus = 1\n");
    assert!(
        !super::super::conversation_receiver::compose_for_local_sessions(
            &none,
            &invalid,
            other_dir.path(),
            Some(marker.path().join("never")),
        )
    );
    assert!(!none.claim_paired_conversation(), "no session exists");
    assert!(!marker.path().join("never").exists());
}

/// Local sessions composed the receiver but could not write the first-start marker (its
/// directory was unusable), so the receiver is a continuation. When paired conversation then
/// joins it, with its sender record open, the marker is written for the next start, and the
/// running receiver is not made fresh: its first wake still holds for the cold-start window.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paired_composition_joining_a_receiver_writes_the_missing_marker_without_freshening_it() {
    use crate::adapters::conversation::test_support::inject_local;
    use crate::domain::models::conversation_delivery::HeldReason;
    use crate::domain::services::conversation_mailbox::Boundary;

    tokio::time::timeout(BOUND, async {
        let srv = host_with(
            2,
            1,
            "hq",
            selection(Some(&peer(1))),
            LocalStart::UnusableMarkerDir,
        )
        .await;
        assert!(
            srv.listener.conversation.is_some(),
            "the paired parts composed"
        );
        assert!(
            srv._attempts.path().join("started").exists(),
            "the marker exists for the next start"
        );
        let (receiver, _) = srv
            .server
            .conversation_session(|| unreachable!("composed at start-up"));
        assert!(matches!(
            inject_local(&receiver, "one", "local-a", "m1", "first", true),
            crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
        ));
        let scheduled = receiver.schedule(Boundary::Idle, None);
        assert!(!scheduled.staged, "still a continuation: no wake yet");
        assert!(matches!(
            scheduled.held.first().map(|held| &held.reason),
            Some(HeldReason::ColdStart)
        ));
    })
    .await
    .expect("bounded");
}
