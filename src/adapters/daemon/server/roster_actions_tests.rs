//! Story 26.5 U4: who may act on the roster, and that an act is judged where it takes effect.
//!
//! The guest link control is a recorder: what it does has its own tests. What these prove is
//! that only the writer who holds the lease *at the moment of the effect*, naming a target the
//! roster still shows at the version it was seen at, reaches it.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::roster_projection::tests::{attach, bare_server, next_roster, offer};
use super::super::*;
use crate::adapters::daemon::protocol::{
    GuestDecisionRef, RosterAnswer, RosterDetail, RosterOutcome, RosterRequest, ShareOutcome,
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

fn decide(world: &World, generation: u64, answer: RosterAnswer) -> RosterRequest {
    RosterRequest::Decide {
        target: world.key.clone(),
        generation,
        answer,
    }
}

#[tokio::test]
async fn story26_5_opening_the_offer_shows_its_exact_call_and_the_same_writer_answers_it_once() {
    let (world, _conns) = world().await;
    let opened = world
        .server
        .roster_action(
            1,
            RosterRequest::Open {
                target: TargetRef::Decision {
                    request_id: "req-1".to_owned(),
                    offer_id: "off-1".to_owned(),
                },
                generation: Some(world.generation),
            },
        )
        .await;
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
    let done = world
        .server
        .roster_action(1, decide(&world, world.generation, RosterAnswer::Allow))
        .await;
    assert_eq!(
        done,
        RosterOutcome::Done {
            target: world.key.clone()
        }
    );
    assert_eq!(
        world.control.decided(),
        vec![(
            GuestDecisionRef {
                request_id: "req-1".to_owned(),
                offer_id: "off-1".to_owned()
            },
            Decision::AllowOnce,
            1
        )]
    );
}

#[tokio::test]
async fn story26_5_a_mirror_a_peer_and_a_stale_version_reach_nothing() {
    let (world, _conns) = world().await;
    for conn in [2, 3] {
        let outcome = world
            .server
            .roster_action(conn, decide(&world, world.generation, RosterAnswer::Allow))
            .await;
        assert!(
            matches!(outcome, RosterOutcome::Refused { .. }),
            "connection {conn}: {outcome:?}"
        );
    }
    let stale = world
        .server
        .roster_action(1, decide(&world, world.generation + 1, RosterAnswer::Allow))
        .await;
    assert_eq!(stale, RosterOutcome::Stale);
    let wrong = world
        .server
        .roster_action(1, decide(&world, world.generation, RosterAnswer::Release))
        .await;
    assert!(matches!(wrong, RosterOutcome::Refused { .. }));
    assert!(
        world.control.decided().is_empty(),
        "no answer left the daemon"
    );
}

#[tokio::test]
async fn story26_5_a_request_held_before_its_effect_is_refused_when_the_lease_moved_meanwhile() {
    let (world, _conns) = world().await;
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    *world.server.roster.gate.lock() = Some(Arc::clone(&gate));
    let held = {
        let server = Arc::clone(&world.server);
        let request = decide(&world, world.generation, RosterAnswer::Allow);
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
    let outcome = world
        .server
        .roster_action(1, decide(&world, world.generation, RosterAnswer::Allow))
        .await;
    assert_eq!(outcome, RosterOutcome::Stale);
    assert!(world.control.decided().is_empty());
}
