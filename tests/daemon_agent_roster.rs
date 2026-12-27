//! Story 26.5 AC6 — the daemon's own agent roster through a real daemon attach: production
//! `AttachServer::run` on a Unix socket over a registry the daemon owns, signed attach
//! handshakes at the TrustedLocal (writer and read-only mirror) and Peer tiers. The roster a
//! client sees is the daemon's, whatever the client's working directory: the attach handshake
//! carries none. Absence is proven against a positive witness event, never by sleeping.
//! Timeouts are hang guards only.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use rustain::adapters::daemon::protocol::{
    AttachMode, ConnectionTier, DaemonFrame, answer_attach_challenge, read_frame,
};
use rustain::adapters::daemon::runtime::DaemonCore;
use rustain::adapters::daemon::server::AttachServer;
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity};
use rustain::adapters::rap::AgentSigner;
use rustain::domain::events::AppEvent;
use rustain::domain::models::subagent_view::AgentRosterView;
use rustain::domain::models::{
    AgentId, AgentMetrics, AppConfig, CapabilityTokenId, Conversation, NodeState, NoticeLevel,
    WaitReason,
};
use rustain::domain::ports::StoragePort;
use rustain::infrastructure::paths::sessions_dir;
use rustain::infrastructure::runtime::event_bus::{RawEvent, RawEventKind};
use rustain::infrastructure::subagent::{AgentHandle, MailboxBudget, NodeTree};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(20);
const WITNESS: &str = "S265-ROSTER-WITNESS";

struct Daemon {
    server: Arc<AttachServer>,
    tree: NodeTree,
    domain_tx: mpsc::UnboundedSender<AppEvent>,
    path: PathBuf,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
    _workspace: tempfile::TempDir,
}

impl Daemon {
    async fn start() -> Self {
        let workspace = tempfile::tempdir().expect("daemon workspace");
        let ws = workspace.path().to_path_buf();
        let storage: Arc<dyn StoragePort> = Arc::new(FileSystemStorage::with_workspace_root(
            sessions_dir(&ws),
            ws.clone(),
        ));
        let core = Arc::new(DaemonCore::new(
            ws.clone(),
            Arc::new(ArcSwap::from_pointee(AppConfig::default())),
            Arc::new(NoOpMemory),
            storage,
            Arc::new(NoOpSecurity),
            Arc::new(NoOpPersona),
            Arc::new(rustain::adapters::rap::PeerTopicStore::new()),
            Box::new(|| panic!("roster attach never builds a turn runtime")),
        ));
        let (domain_tx, domain_rx) = mpsc::unbounded_channel();
        // The production shape: a journal-backed tree, which also emits durable-room events.
        let journal = Arc::new(
            rustain::infrastructure::subagent::NodeJournal::open_workspace(&ws)
                .await
                .expect("node journal"),
        );
        let tree = NodeTree::with_event_tx(domain_tx.clone(), Arc::new(|| 1_700_000_000_000))
            .with_journal(journal);
        let server = AttachServer::new_with_node_tree(
            core,
            Arc::new(tokio::sync::Mutex::new(Conversation {
                id: "s265-conv".into(),
                ..Default::default()
            })),
            domain_tx.clone(),
            tree.clone(),
        );
        let path = ws.join("daemon.sock");
        let listener = UnixListener::bind(&path).expect("bind attach socket");
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(server.clone().run(
            listener,
            domain_rx,
            None,
            None,
            shutdown.child_token(),
        ));
        Self {
            server,
            tree,
            domain_tx,
            path,
            shutdown,
            task,
            _workspace: workspace,
        }
    }

    /// Register an owned child of the daemon in `status` (a waiting one asks the operator).
    async fn spawn(&self, name: &str, status: NodeState) -> AgentId {
        let id = AgentId::new();
        let (command_tx, _rx) = mpsc::channel(8);
        let (status_tx, _status_rx) = tokio::sync::watch::channel(NodeState::Created);
        let (_metrics_tx, metrics_rx) = tokio::sync::watch::channel(AgentMetrics::default());
        let handle = AgentHandle {
            agent_id: id.clone(),
            token: CapabilityTokenId::nil(),
            command_tx,
            cancel_token: CancellationToken::new(),
            depth: 1,
            subagent_type: name.to_owned(),
            spawned_at: 1_700_000_000_000,
            status: status_tx,
            metrics: metrics_rx,
            isolated: false,
            mailbox_budget: MailboxBudget::new(),
        };
        self.tree
            .register(id.clone(), AgentId::root(), handle)
            .await
            .expect("register");
        self.tree.set_state(&id, NodeState::Running).await;
        if status == NodeState::Waiting {
            self.tree.set_state(&id, NodeState::Waiting).await;
            self.tree
                .stamp_wait_reason(&id, Some(WaitReason::AwaitingHumanInput))
                .await
                .expect("stamp");
        }
        id
    }

    /// A bus event every attachment of both tiers receives, after everything sent before it.
    fn witness(&self) {
        self.domain_tx
            .send(AppEvent::SystemNotice {
                conversation_id: None,
                level: NoticeLevel::Info,
                message: WITNESS.to_owned(),
            })
            .expect("forwarder running");
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(DEADLINE, self.task)
            .await
            .expect("attach server stops")
            .expect("attach server task");
    }
}

async fn next_frame(stream: &mut UnixStream) -> DaemonFrame {
    tokio::time::timeout(DEADLINE, read_frame::<_, DaemonFrame>(stream))
        .await
        .expect("frame deadline")
        .expect("decode daemon frame")
        .expect("connection open")
}

/// Signed attach; returns the stream positioned right after the AttachAck.
async fn attach(path: &Path, tier: ConnectionTier, read_only_ok: bool, seed: u8) -> UnixStream {
    let mut stream = tokio::time::timeout(DEADLINE, UnixStream::connect(path))
        .await
        .expect("connect deadline")
        .expect("connect daemon");
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]));
    {
        let (mut read, mut write) = stream.split();
        answer_attach_challenge(&mut read, &mut write, read_only_ok, tier, &signer)
            .await
            .expect("signed attach");
    }
    match next_frame(&mut stream).await {
        DaemonFrame::AttachAck { granted_mode, .. } => {
            let expected = if tier == ConnectionTier::TrustedLocal && !read_only_ok {
                AttachMode::ReadWrite
            } else {
                AttachMode::ReadOnly
            };
            assert_eq!(granted_mode, expected);
        }
        other => panic!("AttachAck expected, got {other:?}"),
    }
    stream
}

/// The roster a frame carries, with the frame's own bytes for the leak checks.
fn roster_of(frame: &DaemonFrame) -> Option<(AgentRosterView, String)> {
    match frame {
        DaemonFrame::Event(RawEvent {
            kind: RawEventKind::AgentRoster(view),
            ..
        }) => Some((
            view.clone(),
            serde_json::to_string(frame).expect("encode frame"),
        )),
        _ => None,
    }
}

async fn next_roster(stream: &mut UnixStream) -> (AgentRosterView, String) {
    loop {
        if let Some(roster) = roster_of(&next_frame(stream).await) {
            return roster;
        }
    }
}

/// Every roster received before the witness.
async fn rosters_until_witness(stream: &mut UnixStream) -> Vec<AgentRosterView> {
    let mut rosters = Vec::new();
    loop {
        let frame = next_frame(stream).await;
        if let DaemonFrame::Event(RawEvent {
            kind: RawEventKind::SystemNotice { message, .. },
            ..
        }) = &frame
            && message == WITNESS
        {
            return rosters;
        }
        rosters.extend(roster_of(&frame).map(|(view, _)| view));
    }
}

fn labels(view: &AgentRosterView) -> Vec<(String, NodeState)> {
    let mut rows: Vec<_> = view
        .rows
        .as_ref()
        .expect("rows")
        .iter()
        .map(|row| (row.subagent_type.clone(), row.status))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

#[tokio::test]
async fn an_attach_is_sent_the_daemons_roster_the_writer_rows_the_mirror_counts_and_peers_nothing()
{
    let daemon = Daemon::start().await;
    let worker = daemon.spawn("worker", NodeState::Running).await;
    let asker = daemon.spawn("asker", NodeState::Waiting).await;

    // The daemon already supervises both: the first roster after the AttachAck is the initial
    // state, with no other event needed to produce it.
    let mut writer = attach(&daemon.path, ConnectionTier::TrustedLocal, false, 71).await;
    let (view, _) = next_roster(&mut writer).await;
    assert_eq!(
        labels(&view),
        [
            ("asker".to_owned(), NodeState::Waiting),
            ("worker".to_owned(), NodeState::Running)
        ]
    );
    let asking = view
        .rows
        .as_ref()
        .and_then(|rows| rows.iter().find(|row| row.subagent_type == "asker"))
        .expect("the asker row");
    assert_eq!(asking.wait_reason, Some(WaitReason::AwaitingHumanInput));

    // A simultaneous read-only mirror is told the counts and holds nothing it could act on:
    // the bytes it was sent carry neither a label nor an id.
    let mut mirror = attach(&daemon.path, ConnectionTier::TrustedLocal, true, 72).await;
    let (counts, bytes) = next_roster(&mut mirror).await;
    assert_eq!(
        (counts.counts.total, counts.counts.running, counts.rows),
        (2, 1, None)
    );
    for secret in ["worker", "asker", worker.as_str(), asker.as_str()] {
        assert!(
            !bytes.contains(secret),
            "{secret} reached a mirror: {bytes}"
        );
    }

    // A peer is a remote session viewer, not a trusted-local attach client.
    let mut peer = attach(&daemon.path, ConnectionTier::Peer, true, 73).await;

    // Live: a child leaves the daemon's registry, each trusted client is sent the new roster.
    daemon.tree.deregister(&worker).await;
    let (view, _) = next_roster(&mut writer).await;
    assert_eq!(labels(&view), [("asker".to_owned(), NodeState::Waiting)]);
    let (counts, _) = next_roster(&mut mirror).await;
    assert_eq!((counts.counts.total, counts.counts.running), (1, 0));

    // A later attach (the writer slot is taken, so it is a mirror) gets the latest counts, not
    // a stale roster.
    let mut late = attach(&daemon.path, ConnectionTier::TrustedLocal, true, 74).await;
    let (counts, _) = next_roster(&mut late).await;
    assert_eq!(
        (counts.counts.total, counts.counts.running, counts.rows),
        (1, 0, None)
    );

    // The peer stream is drained up to a witness every tier receives: no roster in it.
    daemon.witness();
    assert!(rosters_until_witness(&mut peer).await.is_empty(), "peer");
    daemon.stop().await;
}

#[tokio::test]
async fn an_unchanged_roster_is_not_sent_again() {
    let daemon = Daemon::start().await;
    daemon.spawn("worker", NodeState::Running).await;
    let mut writer = attach(&daemon.path, ConnectionTier::TrustedLocal, false, 81).await;
    let _ = next_roster(&mut writer).await;
    // A second attach re-reads the registry, finds it unchanged and tells the first nothing.
    let _second = attach(&daemon.path, ConnectionTier::TrustedLocal, true, 82).await;
    daemon.witness();
    assert!(
        rosters_until_witness(&mut writer).await.is_empty(),
        "coalesced"
    );
    daemon.stop().await;
}

/// The `Event` frames received before the witness, decoded.
async fn events_until_witness(stream: &mut UnixStream) -> Vec<DaemonFrame> {
    let mut frames = Vec::new();
    loop {
        let frame = next_frame(stream).await;
        if let DaemonFrame::Event(RawEvent {
            kind: RawEventKind::SystemNotice { message, .. },
            ..
        }) = &frame
            && message == WITNESS
        {
            return frames;
        }
        if matches!(frame, DaemonFrame::Event(_)) {
            frames.push(frame);
        }
    }
}

/// Every byte (as the frames' own JSON) of the `Event` frames received before the witness.
/// Other frame kinds (peer row operations) have their own audience rules and are not read here.
async fn event_bytes_until_witness(stream: &mut UnixStream) -> String {
    let mut bytes = String::new();
    loop {
        let frame = next_frame(stream).await;
        if let DaemonFrame::Event(RawEvent {
            kind: RawEventKind::SystemNotice { message, .. },
            ..
        }) = &frame
            && message == WITNESS
        {
            return bytes;
        }
        if matches!(frame, DaemonFrame::Event(_)) {
            bytes.push_str(&serde_json::to_string(&frame).expect("encode frame"));
        }
    }
}

/// Every byte (as the frames' own JSON) received before the witness.
async fn bytes_until_witness(stream: &mut UnixStream) -> String {
    let mut bytes = String::new();
    loop {
        let frame = next_frame(stream).await;
        if let DaemonFrame::Event(RawEvent {
            kind: RawEventKind::SystemNotice { message, .. },
            ..
        }) = &frame
            && message == WITNESS
        {
            return bytes;
        }
        bytes.push_str(&serde_json::to_string(&frame).expect("encode frame"));
    }
}

#[tokio::test]
async fn live_changes_never_carry_a_label_or_id_to_a_mirror_or_a_peer() {
    let daemon = Daemon::start().await;
    let mut writer = attach(&daemon.path, ConnectionTier::TrustedLocal, false, 91).await;
    let mut mirror = attach(&daemon.path, ConnectionTier::TrustedLocal, true, 92).await;
    let mut peer = attach(&daemon.path, ConnectionTier::Peer, true, 93).await;
    // Registration, status changes and removal all publish capability events on the bus.
    let secret = daemon.spawn("secret-label-s265", NodeState::Waiting).await;
    daemon.tree.deregister(&secret).await;
    daemon.witness();
    let writer_bytes = bytes_until_witness(&mut writer).await;
    assert!(
        writer_bytes.contains("secret-label-s265"),
        "control: the writer is told: {writer_bytes}"
    );
    assert!(
        writer_bytes.contains("node_registered"),
        "control: the journal-backed tree emitted durable-room events: {writer_bytes}"
    );
    for (who, stream) in [("mirror", &mut mirror), ("peer", &mut peer)] {
        let bytes = bytes_until_witness(stream).await;
        for secret_text in [
            "secret-label-s265",
            secret.as_str(),
            "NodeRegistered",
            "NodeStateChanged",
        ] {
            assert!(
                !bytes.contains(secret_text),
                "{who} was sent {secret_text}: {bytes}"
            );
        }
    }
    daemon.stop().await;
}

struct AcceptingRecorder;

#[async_trait::async_trait]
impl rustain::domain::ports::PeerInteractionRecorder for AcceptingRecorder {
    async fn record_peer_delivery(
        &self,
        _record: rustain::domain::ports::PeerDeliveryRecord,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn record_transport_refusal(
        &self,
        _record: rustain::domain::ports::TransportRefusalRecord,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// The production peer front door (`configure_peer_recorder` / `verified_peer_handler`) takes
/// one verified frame; the delivery receipt it emits names the sender and recipient agent ids.
/// The writer is told (positive control); a read-only mirror and a Peer are not, over the
/// whole stream.
#[tokio::test]
async fn a_peer_delivery_receipt_from_the_production_handler_reaches_the_writer_and_its_own_sender_only()
 {
    use rustain::domain::models::{CorrelationId, MessageKind};
    let daemon = Daemon::start().await;
    daemon
        .server
        .configure_peer_recorder(
            Arc::new(AcceptingRecorder),
            Arc::new(rustain::adapters::rap::PeerTopicStore::new()),
        )
        .await;
    let handler = daemon
        .server
        .verified_peer_handler()
        .await
        .expect("the peer front door is configured");
    let mut writer = attach(&daemon.path, ConnectionTier::TrustedLocal, false, 101).await;
    let mut mirror = attach(&daemon.path, ConnectionTier::TrustedLocal, true, 102).await;
    let mut peer = attach(&daemon.path, ConnectionTier::Peer, true, 103).await;
    // The sender itself, attached as a Peer under its own key.
    let mut sender_peer = attach(&daemon.path, ConnectionTier::Peer, true, 104).await;

    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[104; 32]));
    let peer_id = signer.identity().peer_id.clone();
    let sender = AgentId::from_peer_path(&format!("{}/peer-transport", peer_id.as_str()))
        .expect("peer-rooted sender");
    let recipient_label = "receipt-recipient-s265";
    let recipient =
        AgentId::parse(&format!("{}/{recipient_label}", peer_id.as_str())).expect("recipient");
    let frame = signer
        .sign(
            sender,
            recipient,
            CorrelationId::new("s265-corr"),
            MessageKind::PeerMessage,
            String::new(),
            1,
            i64::MAX,
            "s265-nonce".to_owned(),
            Vec::new(),
            serde_json::json!("hello"),
        )
        .expect("sign frame");
    let outcome = handler
        .handle_verified_peer_frame(frame, peer_id.clone())
        .await;
    assert!(
        outcome.is_ok(),
        "the production handler accepts the frame: {outcome:?}"
    );
    daemon.witness();

    // Positive control: exactly one decoded delivery receipt, for this recipient and this
    // correlation id, reaches the writer.
    let receipts: Vec<_> = events_until_witness(&mut writer)
        .await
        .into_iter()
        .filter_map(|frame| match frame {
            DaemonFrame::Event(RawEvent {
                kind: RawEventKind::Subagent(envelope),
                ..
            }) => Some(envelope),
            _ => None,
        })
        .collect();
    assert_eq!(receipts.len(), 1, "one receipt: {receipts:?}");
    assert_eq!(
        receipts[0].agent_id.as_str().rsplit('/').next(),
        Some(recipient_label)
    );
    assert!(
        matches!(
            &receipts[0].event,
            rustain::domain::models::SubagentEvent::MessageDelivered { correlation_id }
                if correlation_id.0 == "s265-corr"
        ),
        "{receipts:?}"
    );
    // The sending peer is sent the receipt of its own envelope, once; no one else is.
    let own = events_until_witness(&mut sender_peer)
        .await
        .into_iter()
        .filter(|frame| {
            matches!(
                frame,
                DaemonFrame::Event(RawEvent {
                    kind: RawEventKind::Subagent(_),
                    ..
                })
            )
        })
        .count();
    assert_eq!(own, 1, "the sender's own receipt, once");
    for (who, stream) in [("mirror", &mut mirror), ("other peer", &mut peer)] {
        let bytes = event_bytes_until_witness(stream).await;
        for secret in [
            recipient_label,
            "s265-corr",
            "peer-transport",
            "MessageDelivered",
        ] {
            assert!(!bytes.contains(secret), "{who} was sent {secret}: {bytes}");
        }
    }
    daemon.stop().await;
}

/// The next joined roster (Story 26.5 U4) on a stream, with the frame's own bytes.
async fn next_joined_roster(
    stream: &mut UnixStream,
) -> (rustain::domain::models::roster::RosterView, String) {
    loop {
        let frame = next_frame(stream).await;
        if let DaemonFrame::Roster { view } = &frame {
            return (
                view.clone(),
                serde_json::to_string(&frame).expect("encode frame"),
            );
        }
    }
}

#[tokio::test]
async fn an_attach_is_sent_the_joined_roster_even_empty_the_writer_rows_the_mirror_a_tally_and_peers_nothing()
 {
    let daemon = Daemon::start().await;
    // Nothing exists yet: the writer is still sent a roster, and it is empty.
    let mut early = attach(&daemon.path, ConnectionTier::TrustedLocal, false, 101).await;
    let (empty, _) = next_joined_roster(&mut early).await;
    assert_eq!(empty.tally.total, 0);
    assert!(empty.rows.expect("the writer holds rows").is_empty());

    let asker = daemon.spawn("asker-s265", NodeState::Waiting).await;
    // The live change reaches the attached writer without any request.
    let (live, _) = next_joined_roster(&mut early).await;
    assert_eq!(live.tally.needs_you, 1);
    let rows = live.rows.expect("rows");
    assert_eq!(rows[0].label, "asker-s265");
    assert_eq!(rows[0].targets.len(), 1);

    // A mirror attached now, and again after a reconnect, is told a count and nothing else.
    let mut peer = attach(&daemon.path, ConnectionTier::Peer, true, 103).await;
    for seed in [102, 104] {
        let mut mirror = attach(&daemon.path, ConnectionTier::TrustedLocal, true, seed).await;
        let (view, bytes) = next_joined_roster(&mut mirror).await;
        assert_eq!(view.tally.needs_you, 1);
        assert!(view.rows.is_none() && view.targets.is_none());
        for canary in ["asker-s265", asker.as_str()] {
            assert!(
                !bytes.contains(canary),
                "the mirror was sent {canary}: {bytes}"
            );
        }
    }
    daemon.witness();
    let peer_bytes = bytes_until_witness(&mut peer).await;
    assert!(
        !peer_bytes.contains("asker-s265") && !peer_bytes.contains("needsYou"),
        "the peer was sent roster bytes: {peer_bytes}"
    );
    daemon.stop().await;
}
