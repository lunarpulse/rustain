//! Story 26.5 U3/U4: what the daemon's roster joins and who is sent it, through the real
//! registry and real frames. Child module of `roster_projection`, so it reaches the private
//! registry of `server.rs`.

use super::super::*;
use super::RosterHub;
use super::session_spend_micros;
use crate::adapters::daemon::protocol::{GuestDecisionRef, ReaderEvent, ReaderOffer};
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::share::clock::BoottimeClock;
use crate::adapters::share::{OfferKind, PrivateText};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::roster::{AskFact, PairFact, RosterView, TargetRef};
use crate::domain::models::{AppConfig, PortDimension};
use arc_swap::ArcSwap;

pub(in crate::adapters::daemon::server) fn bare_server(dir: &std::path::Path) -> Arc<AttachServer> {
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
                name: "no runtime in a roster test".into(),
                available: vec![],
            })
        }),
    ));
    let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
    let server = AttachServer::new(
        core,
        Arc::new(Mutex::new(crate::domain::models::Conversation::default())),
        domain_tx,
    );
    assert!(server.bind_roster(dir.to_path_buf(), None, Arc::new(BoottimeClock)));
    server.roster.set_pairs_for_test(vec![PairFact {
        peer: "p1".to_owned(),
        label: "srv".to_owned(),
    }]);
    server
}

pub(in crate::adapters::daemon::server) async fn attach(
    server: &AttachServer,
    id: u64,
    mode: AttachMode,
    tier: ConnectionTier,
) -> mpsc::Receiver<DaemonFrame> {
    server.attach_for_test(id, mode, tier).await
}

pub(in crate::adapters::daemon::server) fn offer(
    request: &str,
    offer: &str,
    call: &str,
) -> ReaderEvent {
    ReaderEvent::Offer(ReaderOffer {
        decision: GuestDecisionRef {
            request_id: request.to_owned(),
            offer_id: offer.to_owned(),
        },
        kind: OfferKind::Tool,
        text: PrivateText::new(call),
        choices: Vec::new(),
    })
}

/// Read the roster every trusted-local attachment is sent straight after its acknowledgement.
pub(in crate::adapters::daemon::server) async fn skip_roster<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
) {
    let frame = read_frame::<_, DaemonFrame>(stream).await.unwrap();
    assert!(
        matches!(frame, Some(DaemonFrame::Roster { .. })),
        "{frame:?}"
    );
}

/// The next roster frame queued to a connection.
pub(in crate::adapters::daemon::server) fn next_roster(
    rx: &mut mpsc::Receiver<DaemonFrame>,
) -> RosterView {
    match rx.try_recv().expect("a roster frame was queued") {
        DaemonFrame::Roster { view } => view,
        other => panic!("expected a roster frame, got {other:?}"),
    }
}

#[tokio::test]
async fn story26_5_a_real_offer_is_a_card_for_the_writer_a_count_for_the_mirror_and_nothing_for_a_peer()
 {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut mirror = attach(
        &server,
        2,
        AttachMode::ReadOnly,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut peer = attach(&server, 3, AttachMode::ReadOnly, ConnectionTier::Peer).await;
    server.hold_writer_lease_for_test(1);

    // Nothing offered: the host is paired and shown, asks for nothing, and the first view
    // (empty of targets) still reaches both trusted-local attachments.
    server.refresh_roster().await;
    let first = next_roster(&mut writer);
    assert_eq!(first.tally.needs_you, 0);
    assert!(first.targets.expect("targets").is_empty());
    let _ = next_roster(&mut mirror);

    // A dialog really offered to the writer's reader.
    assert!(server.roster.note_reader_event(
        1,
        Some("p1".to_owned()),
        &offer("req-1", "off-1", "run: rm -rf /secret/path"),
    ));
    server.refresh_roster().await;
    let card = next_roster(&mut writer);
    assert_eq!(card.tally.needs_you, 1);
    let targets = card.targets.clone().expect("the writer holds the targets");
    assert_eq!(
        targets[0].target,
        TargetRef::Decision {
            request_id: "req-1".to_owned(),
            offer_id: "off-1".to_owned()
        }
    );
    // The mirror is told a count and nothing it could name; the peer nothing at all.
    let counted = next_roster(&mut mirror);
    assert_eq!(counted.tally.needs_you, 1);
    assert!(counted.rows.is_none() && counted.targets.is_none());
    let wire = serde_json::to_string(&DaemonFrame::Roster { view: counted }).unwrap();
    for canary in ["req-1", "off-1", "srv", "p1", "rm -rf"] {
        assert!(
            !wire.contains(canary),
            "the mirror's frame carries {canary}"
        );
    }
    let whole = serde_json::to_string(&DaemonFrame::Roster { view: card }).unwrap();
    assert!(
        !whole.contains("rm -rf"),
        "the roster never carries the exact call; opening the card does"
    );
    assert!(peer.try_recv().is_err(), "a peer is sent nothing");
}

#[tokio::test]
async fn story26_5_a_closed_offer_and_a_lost_lease_take_their_cards_away_and_an_attach_gets_the_roster_even_empty()
 {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.hold_writer_lease_for_test(1);
    server
        .roster
        .note_reader_event(1, Some("p1".to_owned()), &offer("req-1", "off-1", "call"));
    server.refresh_roster().await;
    assert_eq!(next_roster(&mut writer).tally.needs_you, 1);

    server.roster.note_reader_event(
        1,
        None,
        &ReaderEvent::OfferClosed {
            decision: GuestDecisionRef {
                request_id: "req-1".to_owned(),
                offer_id: "off-1".to_owned(),
            },
        },
    );
    server.refresh_roster().await;
    let closed = next_roster(&mut writer);
    assert_eq!(closed.tally.needs_you, 0);
    assert!(closed.seq > 1, "a change is a new sequence number");

    server
        .roster
        .note_reader_event(1, Some("p1".to_owned()), &offer("req-2", "off-2", "call"));
    server.refresh_roster().await;
    assert_eq!(next_roster(&mut writer).tally.needs_you, 1);
    server.lose_writer_lease_for_test(1);
    server.refresh_roster().await;
    assert_eq!(
        next_roster(&mut writer).tally.needs_you,
        0,
        "a reader whose writer is gone offers nobody anything"
    );

    // A later attachment is sent the retained roster straight away.
    let _late = attach(
        &server,
        2,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let snapshot = server.registry.lock().await.roster_snapshot_for(2);
    let Some(DaemonFrame::Roster { view }) = snapshot else {
        panic!("a trusted-local attachment is sent the retained roster");
    };
    // The paired host that has reported nothing is listed, below the groups, and counted in none.
    assert_eq!(view.tally.total, 0);
    assert_eq!(view.rows.expect("rows").len(), 1);
}

#[tokio::test]
async fn story26_5_closing_the_reader_takes_its_offers_off_the_roster() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.hold_writer_lease_for_test(1);
    server
        .roster
        .note_reader_event(1, Some("p1".to_owned()), &offer("req-1", "off-1", "call"));
    server.refresh_roster().await;
    assert_eq!(next_roster(&mut writer).tally.needs_you, 1);
    // The writer closes the reader: its grant ends, so nothing it offered can be answered and
    // nothing of it may keep counting as something that needs the operator.
    server.roster_reader_closed(1).await;
    assert_eq!(next_roster(&mut writer).tally.needs_you, 0);
    assert!(server.roster.offer("req-1", "off-1", 1).is_none());
}

#[tokio::test]
async fn story26_5_a_roster_with_no_agent_is_still_sent_on_attach() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    server.roster.set_pairs_for_test(Vec::new());
    server.refresh_roster().await;
    let _late = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let snapshot = server.registry.lock().await.roster_snapshot_for(1);
    let Some(DaemonFrame::Roster { view }) = snapshot else {
        panic!("a trusted-local attachment is sent the roster, empty included");
    };
    assert_eq!((view.tally.total, view.rows.expect("rows").len()), (0, 0));
}

#[tokio::test]
async fn story26_5_a_row_control_goes_to_the_writer_only() {
    use crate::domain::models::{
        ChatMessage, PeerRowControl, PeerRowOperation, PeerRowStage, SemanticMessageType,
    };
    let mut registry = ConnRegistry::default();
    let mut conns = Vec::new();
    for (id, mode, tier) in [
        (1, AttachMode::ReadWrite, ConnectionTier::TrustedLocal),
        (2, AttachMode::ReadOnly, ConnectionTier::TrustedLocal),
        (3, AttachMode::ReadOnly, ConnectionTier::Peer),
    ] {
        let (tx, rx) = mpsc::channel(8);
        registry.conns.push(Conn {
            id,
            tx,
            terminal_tx: watch::channel(None).0,
            mode,
            tier,
            approval_ready: true,
        });
        conns.push(rx);
    }
    let message = ChatMessage {
        content: "a peer row".to_owned(),
        ..Default::default()
    };
    let frame = DaemonFrame::PeerRowOperation(Arc::new(PeerRowOperation::Upsert {
        revision: 1,
        message,
        control: Some(PeerRowControl {
            node_id: "CANARY-NODE".to_owned(),
            item_address: None,
            stories: None,
            status: None,
            retro: None,
            selected_for: None,
            message_type: SemanticMessageType::Consultation,
            sender_label: "srv".to_owned(),
            stage: PeerRowStage::AwaitingOperator,
            node_resolvable: true,
        }),
    }));
    assert!(registry.fanout_peer_row(&frame).is_empty());
    let [writer, mirror, peer] = &mut conns[..] else {
        unreachable!()
    };
    let written = serde_json::to_string(&writer.try_recv().expect("the writer")).unwrap();
    assert!(
        written.contains("CANARY-NODE"),
        "the writer holds the control"
    );
    let mirrored = serde_json::to_string(&mirror.try_recv().expect("the mirror")).unwrap();
    assert!(
        !mirrored.contains("CANARY-NODE") && mirrored.contains("a peer row"),
        "the mirror holds the row and not its control: {mirrored}"
    );
    assert!(peer.try_recv().is_err(), "a peer is sent no row");
}

fn ledger_row(
    model: &str,
    tokens_in: u32,
    tokens_out: u32,
) -> crate::domain::models::UsageLedgerEntry {
    use crate::domain::models::{EscalationReason, ModelTier, TokenUsage};
    crate::domain::models::UsageLedgerEntry {
        child: None,
        timestamp_ms: 0,
        session_id: "s".into(),
        conversation_id: "c".into(),
        provider_id: "p".into(),
        model: model.to_owned(),
        tier: ModelTier::Flagship,
        step_kind: None,
        escalation_reason: EscalationReason::None,
        usage: TokenUsage {
            tokens_in,
            tokens_out,
            parent_ctx: 0,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
        },
        provenance: None,
    }
}

#[test]
fn story26_5_a_sessions_reported_spend_is_its_measured_priced_rows_and_never_a_lower_bound() {
    use crate::domain::models::pricing::PricingConfig;
    let pricing = std::collections::HashMap::from([(
        "priced".to_owned(),
        PricingConfig {
            input_per_million: 1.0,
            output_per_million: 2.0,
            cache_creation_per_million: None,
            cache_read_per_million: None,
            reasoning_per_million: None,
        },
    )]);
    // 1M in at $1 and 0.5M out at $2: $2.00 exactly, in micro-dollars.
    let rows = [
        ledger_row("priced", 1_000_000, 0),
        ledger_row("priced", 0, 500_000),
    ];
    assert_eq!(session_spend_micros(&rows, &pricing), Some(2_000_000));
    // A session that has not spent yet knows its zero.
    assert_eq!(session_spend_micros(&[], &pricing), Some(0));
    // One unpriced row makes the total a lower bound: not reported at all.
    let mixed = [
        ledger_row("priced", 1_000_000, 0),
        ledger_row("unknown", 5, 5),
    ];
    assert_eq!(session_spend_micros(&mixed, &pricing), None);
}

#[test]
fn story26_5_an_older_gather_never_moves_the_start_of_a_wait() {
    let hub = RosterHub::default();
    let pair = || {
        vec![PairFact {
            peer: "p1".to_owned(),
            label: "srv".to_owned(),
        }]
    };
    let ask = || {
        vec![AskFact {
            peer: "p1".to_owned(),
            ask: "t/a1".to_owned(),
            since: None,
            generation: 1,
        }]
    };
    let gather = |watermark, asks, now| {
        hub.apply_all(
            watermark,
            pair(),
            Vec::new(),
            Vec::new(),
            asks,
            Vec::new(),
            crate::domain::models::roster::RoomRosterFacts::default(),
            |_| true,
            now,
        )
    };
    let since = |view: Option<RosterView>| {
        view.expect("a view")
            .targets
            .expect("targets")
            .first()
            .and_then(|target| target.since)
    };
    // The newer gather (watermark 5) sees the ask first, at 100.
    assert_eq!(since(gather(5, ask(), 100)), Some(100));
    // An older gather (4), started before the ask and applied after, is dropped whole.
    assert!(gather(4, Vec::new(), 200).is_none());
    // The next gather sees the ask again: its wait still began at 100.
    // (Nothing shown changed, so no new view is sent; the held roster is what is read.)
    assert!(gather(6, ask(), 300).is_none());
    assert_eq!(
        since(Some(hub.inner.lock().projection.view(0, 0))),
        Some(100)
    );
}
