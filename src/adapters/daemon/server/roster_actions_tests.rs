//! Story 26.5 U4: who may act on the roster, and that an act is judged where it takes effect.
//!
//! The guest link control is a recorder: what it does has its own tests. What these prove is
//! that only the writer who holds the lease *at the moment of the effect*, naming a target the
//! roster still shows at the version it was seen at, is shown what the target is; and that
//! opening answers nothing.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::roster_projection::tests::{attach, bare_server, next_roster, offer};
use super::super::*;
use crate::adapters::daemon::protocol::{
    GuestDecisionRef, RosterDetail, RosterOutcome, RosterRequest, ShareOutcome,
};
use crate::adapters::share::{Decision, LinkText, PrivateText, Role};
use crate::domain::models::conversation_delivery::DeliveryMode;
use crate::domain::models::roster::{TargetKey, TargetRef};

#[derive(Default)]
struct Recorder {
    decided: parking_lot::Mutex<Vec<(GuestDecisionRef, Decision, u64)>>,
    other: AtomicUsize,
}

impl Recorder {
    fn decided(&self) -> Vec<(GuestDecisionRef, Decision, u64)> {
        self.decided.lock().clone()
    }
}

#[async_trait::async_trait]
impl super::super::share_surface::ShareControl for Recorder {
    async fn status(&self, _: u64) -> ShareOutcome {
        self.other.fetch_add(1, Ordering::SeqCst);
        ShareOutcome::Done
    }
    async fn enable(&self, _: bool, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn mint(&self, _: Role, _: bool, _: Option<String>, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn revoke(&self, _: &str, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn open(&self, _: &LinkText, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn resume(&self, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn retry(&self, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn close(&self, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn say(&self, _: &PrivateText, _: DeliveryMode, _: u32, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn stop(&self, _: u64, _: u64) -> ShareOutcome {
        ShareOutcome::Done
    }
    async fn decide(
        &self,
        decision: GuestDecisionRef,
        outcome: Decision,
        lease: u64,
    ) -> ShareOutcome {
        self.decided.lock().push((decision, outcome, lease));
        ShareOutcome::Done
    }
    async fn on_event(&self, _: &crate::infrastructure::runtime::event_bus::RawEvent) {}
    async fn on_turn(&self, _: Option<u64>) {}
}

struct World {
    server: Arc<AttachServer>,
    control: Arc<Recorder>,
    key: TargetKey,
    generation: u64,
    _dir: tempfile::TempDir,
}

/// A writer (connection 1, holding the lease), a mirror (2) and a peer (3); one real dialog
/// offered to the writer's reader; the control a recorder.
async fn world() -> (World, Vec<mpsc::Receiver<DaemonFrame>>) {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let control = Arc::new(Recorder::default());
    assert!(server.bind_share(control.clone()));
    let mut conns = vec![
        attach(
            &server,
            1,
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
        )
        .await,
        attach(
            &server,
            2,
            AttachMode::ReadOnly,
            ConnectionTier::TrustedLocal,
        )
        .await,
        attach(&server, 3, AttachMode::ReadOnly, ConnectionTier::Peer).await,
    ];
    server.hold_writer_lease_for_test(1);
    server.roster.note_reader_event(
        1,
        Some("p1".to_owned()),
        &offer("req-1", "off-1", "run: the exact call"),
    );
    server.refresh_roster().await;
    let view = next_roster(&mut conns[0]);
    let target = view.targets.expect("targets").remove(0);
    (
        World {
            server,
            control,
            key: target.key,
            generation: target.generation,
            _dir: dir,
        },
        conns,
    )
}

fn open(generation: u64) -> RosterRequest {
    RosterRequest::Open {
        target: TargetRef::Decision {
            request_id: "req-1".to_owned(),
            offer_id: "off-1".to_owned(),
        },
        generation: Some(generation),
    }
}

#[tokio::test]
async fn story26_5_opening_the_offer_shows_its_exact_call_and_answers_nothing() {
    let (world, _conns) = world().await;
    let opened = world.server.roster_action(1, open(world.generation)).await;
    assert_eq!(
        opened,
        RosterOutcome::Opened {
            target: world.key.clone(),
            detail: RosterDetail::Decision {
                text: "run: the exact call".to_owned(),
                choices: Vec::new()
            }
        }
    );
    assert!(
        world.control.decided().is_empty(),
        "opening a dialog never answers it"
    );
}

#[tokio::test]
async fn story26_5_a_mirror_a_peer_and_a_stale_version_are_shown_nothing() {
    let (world, _conns) = world().await;
    for conn in [2, 3] {
        let outcome = world
            .server
            .roster_action(conn, open(world.generation))
            .await;
        assert!(
            matches!(outcome, RosterOutcome::Refused { .. }),
            "connection {conn}: {outcome:?}"
        );
    }
    let stale = world
        .server
        .roster_action(1, open(world.generation + 1))
        .await;
    assert_eq!(stale, RosterOutcome::Stale);
    assert!(world.control.decided().is_empty());
}

#[tokio::test]
async fn story26_5_a_request_held_before_its_effect_is_refused_when_the_lease_moved_meanwhile() {
    let (world, _conns) = world().await;
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    *world.server.roster.gate.lock() = Some(Arc::clone(&gate));
    let held = {
        let server = Arc::clone(&world.server);
        let request = open(world.generation);
        tokio::spawn(async move { server.roster_action(1, request).await })
    };
    // The request passed its first check and is held; the writer leaves.
    gate.wait().await;
    world.server.lose_writer_lease_for_test(1);
    gate.wait().await;
    let outcome = held.await.expect("the held request ran");
    assert!(
        matches!(outcome, RosterOutcome::Refused { .. }),
        "{outcome:?}"
    );
    assert!(
        world.control.decided().is_empty(),
        "an answer left after the lease was gone"
    );
    assert!(
        !matches!(outcome, RosterOutcome::Opened { .. }),
        "the exact call is not shown to a writer that lost the lease meanwhile"
    );
}

#[tokio::test]
async fn story26_5_an_offer_that_closed_meanwhile_is_stale_and_answers_nothing() {
    let (world, _conns) = world().await;
    world.server.roster.note_reader_event(
        1,
        None,
        &crate::adapters::daemon::protocol::ReaderEvent::OfferClosed {
            decision: GuestDecisionRef {
                request_id: "req-1".to_owned(),
                offer_id: "off-1".to_owned(),
            },
        },
    );
    let outcome = world.server.roster_action(1, open(world.generation)).await;
    assert_eq!(outcome, RosterOutcome::Stale);
    assert!(world.control.decided().is_empty());
}

fn handle(id: &AgentId) -> crate::infrastructure::subagent::AgentHandle {
    let (commands, _receiver) = mpsc::channel(1);
    let (status, _) = tokio::sync::watch::channel(NodeState::Created);
    let (_, metrics) = tokio::sync::watch::channel(crate::domain::models::AgentMetrics::default());
    crate::infrastructure::subagent::AgentHandle {
        agent_id: id.clone(),
        token: crate::domain::models::CapabilityTokenId::nil(),
        command_tx: commands,
        cancel_token: tokio_util::sync::CancellationToken::new(),
        depth: 1,
        subagent_type: "worker".into(),
        spawned_at: 0,
        status,
        metrics,
        isolated: false,
        mailbox_budget: crate::infrastructure::subagent::MailboxBudget::new(),
    }
}

#[tokio::test]
async fn story26_5_a_failed_attempts_page_is_that_attempts_and_settles_only_it() {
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
    let child = AgentId::new();
    let tree = &server.node_tree;
    // Attempt 1 fails and its node goes; the same agent is attached again and runs.
    tree.register(child.clone(), AgentId::root(), handle(&child))
        .await
        .unwrap();
    tree.try_set_state(&child, NodeState::Running)
        .await
        .unwrap();
    tree.try_set_state(&child, NodeState::Failed).await.unwrap();
    tree.deregister(&child).await;
    let first = tree.terminal_attempts().await.remove(0).key;
    tree.register(child.clone(), AgentId::root(), handle(&child))
        .await
        .unwrap();
    tree.try_set_state(&child, NodeState::Running)
        .await
        .unwrap();
    let attempt = |ordinal: &str| RosterRequest::Open {
        target: TargetRef::Child {
            agent_id: child.clone(),
            attempt: Some(ordinal.to_owned()),
        },
        generation: None,
    };
    server.refresh_roster().await;
    let _ = next_roster(&mut writer);

    // The page of attempt 1 says it failed, though a live node now holds the same id.
    let text = first.ordinal().to_string();
    let RosterOutcome::Opened {
        detail: RosterDetail::Child { page },
        ..
    } = server.roster_action(1, attempt(&text)).await
    else {
        panic!("the kept attempt opens");
    };
    assert!(page.contains("Failed"), "{page}");
    assert!(!page.contains("Running"), "{page}");
    // An attempt the tree does not keep has no page, and shows no other attempt's.
    let missing = (first.ordinal() + 50).to_string();
    assert_eq!(
        server.roster_action(1, attempt(&missing)).await,
        RosterOutcome::Stale
    );
}

use crate::domain::models::roster::{RoomItemFact, RoomRosterFacts, RoomTargetKind};

fn room_item(kind: RoomTargetKind, entry: &str) -> RoomItemFact {
    RoomItemFact {
        room: "room-1".to_owned(),
        room_name: "docs".to_owned(),
        kind,
        entry: entry.to_owned(),
        label: "an item".to_owned(),
        since: None,
        generation: 1,
    }
}

fn room_ref(kind: RoomTargetKind, entry: &str) -> TargetRef {
    TargetRef::Room {
        room: "room-1".to_owned(),
        entry: entry.to_owned(),
        kind,
    }
}

fn open_room(kind: RoomTargetKind, entry: &str, generation: Option<u64>) -> RosterRequest {
    RosterRequest::Open {
        target: room_ref(kind, entry),
        generation,
    }
}

/// Story 28.6 unit 7: a room item is judged where it takes effect. Only the lease holder is shown
/// it; a replaced or answered item is stale and nothing opens in its place; a mirror is told the
/// count and no key, label or target.
#[tokio::test]
async fn story28_6_a_room_item_opens_only_for_the_writer_and_only_while_it_still_waits() {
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
    let waits = |items: Vec<RoomItemFact>| {
        *server.roster.rooms_in_test.lock() = Some(RoomRosterFacts {
            items,
            mates: Vec::new(),
        });
    };
    // Bundle 1 and an invite wait, given in the wrong order on purpose.
    waits(vec![
        room_item(RoomTargetKind::Invite, "inv"),
        room_item(RoomTargetKind::Bundle, "b1"),
    ]);
    server.refresh_roster().await;
    let view = next_roster(&mut writer);
    let targets = view.targets.expect("a writer is sent targets");
    assert_eq!(
        targets
            .iter()
            .map(|target| target.target.clone())
            .collect::<Vec<_>>(),
        [
            room_ref(RoomTargetKind::Bundle, "b1"),
            room_ref(RoomTargetKind::Invite, "inv")
        ],
        "the bundle comes before the invite whatever order they were gathered in"
    );
    assert_eq!(view.tally.needs_you, 2);
    let told = next_roster(&mut mirror);
    assert_eq!(told.tally.needs_you, 2);
    assert!(
        told.rows.is_none() && told.targets.is_none(),
        "a mirror is told the count only"
    );
    assert!(matches!(
        peer.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let generation = targets[0].generation;
    let opened = server
        .roster_action(1, open_room(RoomTargetKind::Bundle, "b1", Some(generation)))
        .await;
    assert_eq!(
        opened,
        RosterOutcome::Opened {
            target: room_ref(RoomTargetKind::Bundle, "b1").key(),
            detail: RosterDetail::Room {
                room_name: "docs".to_owned()
            }
        }
    );
    // A mirror and a peer are refused, whatever they name.
    for conn in [2, 3] {
        let outcome = server
            .roster_action(
                conn,
                open_room(RoomTargetKind::Bundle, "b1", Some(generation)),
            )
            .await;
        assert!(
            matches!(outcome, RosterOutcome::Refused { .. }),
            "connection {conn}: {outcome:?}"
        );
    }
    // The bundle is replaced by a revision: the old one names nothing, and the new one is its
    // own target, never reached by the old selection.
    waits(vec![room_item(RoomTargetKind::Bundle, "b2")]);
    assert_eq!(
        server
            .roster_action(1, open_room(RoomTargetKind::Bundle, "b1", Some(generation)))
            .await,
        RosterOutcome::Stale
    );
    assert!(matches!(
        server
            .roster_action(1, open_room(RoomTargetKind::Bundle, "b2", None))
            .await,
        RosterOutcome::Opened { .. }
    ));
    // The right entry under another kind is not that item.
    assert_eq!(
        server
            .roster_action(1, open_room(RoomTargetKind::Conflict, "b2", None))
            .await,
        RosterOutcome::Stale
    );
    // The writer lease moves: nothing opens.
    server.lose_writer_lease_for_test(1);
    assert!(matches!(
        server
            .roster_action(1, open_room(RoomTargetKind::Bundle, "b2", None))
            .await,
        RosterOutcome::Refused { .. }
    ));
}

/// The room's record is read once more where the item opens: an item that was replaced after the
/// roster agreed (the request is held between the two reads) is stale, and the replacement is
/// not opened in its place.
#[tokio::test]
async fn story28_6_a_room_item_replaced_while_the_request_was_held_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let server = Arc::new(bare_server(dir.path()));
    let _writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.hold_writer_lease_for_test(1);
    let waits = |items: Vec<RoomItemFact>| {
        *server.roster.rooms_in_test.lock() = Some(RoomRosterFacts {
            items,
            mates: Vec::new(),
        });
    };
    waits(vec![room_item(RoomTargetKind::Bundle, "b1")]);
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    *server.roster.gate.lock() = Some(Arc::clone(&gate));
    let held = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            server
                .roster_action(1, open_room(RoomTargetKind::Bundle, "b1", None))
                .await
        })
    };
    // The request has passed the roster's own agreement and waits.
    gate.wait().await;
    waits(vec![room_item(RoomTargetKind::Bundle, "b2")]);
    gate.wait().await;
    assert_eq!(
        held.await.expect("the held request ran"),
        RosterOutcome::Stale
    );
}
