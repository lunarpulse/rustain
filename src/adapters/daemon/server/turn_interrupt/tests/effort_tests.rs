//! Story 22.5 — the attached effort capability, daemon vertical: real authenticated
//! sockets, the real turn driver, a provider that records the effort each request carried.
use super::*;
use crate::adapters::daemon::protocol::{EffortOutcome, EffortRefusal};
use crate::domain::models::reasoning::{Effort, Reasoning};

const HIGH: Reasoning = Reasoning::Effort(Effort::High);

async fn effort_answer(stream: &mut UnixStream) -> (u32, EffortOutcome) {
    loop {
        if let DaemonFrame::EffortResult { request, outcome } = next(stream).await {
            return (request, outcome);
        }
    }
}

async fn run_turn(stream: &mut UnixStream, text: &str) {
    send(
        stream,
        ClientFrame::UserMessage {
            text: text.into(),
            images: vec![],
        },
    )
    .await;
    collect(stream, turn_over).await;
}

fn reasonings(rig: &Rig) -> Vec<Reasoning> {
    rig.probes.reasonings.lock().clone()
}

/// The writer's change is committed, acknowledged to it alone, saved, and applies from
/// the next interactive turn; the daemon holds no runtime until a turn needs one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story22_5_the_writer_sets_the_effort_and_the_next_turn_carries_it() {
    let rig = Rig::start(vec![Step::Text("done")]).await;
    let mut writer = rig.writer(1).await;
    let (mut mirror, mode) = rig.attach(2, true, ConnectionTier::TrustedLocal).await;
    assert_eq!(mode, AttachMode::ReadOnly);

    send(
        &mut writer,
        ClientFrame::SetEffort {
            request: 7,
            effort: HIGH,
        },
    )
    .await;
    let (request, outcome) = effort_answer(&mut writer).await;
    assert_eq!(request, 7);
    let EffortOutcome::Applied { view } = outcome else {
        panic!("expected Applied, got {outcome:?}");
    };
    assert_eq!((view.requested, view.own), (HIGH, true));
    assert!(view.effective.is_none(), "no runtime was built to answer");
    assert!(!rig.server.core.is_runtime_initialized());
    assert_eq!(
        rig.persisted_effort().await,
        Some(HIGH),
        "saved with the conversation"
    );

    run_turn(&mut writer, "go").await;
    assert_eq!(reasonings(&rig), [HIGH]);

    // The mirror reads it (and now sees the resolution) but is never sent a result it did not ask for.
    send(&mut mirror, ClientFrame::InspectEffort { request: 1 }).await;
    let (request, outcome) = effort_answer(&mut mirror).await;
    let EffortOutcome::Current { view } = outcome else {
        panic!("expected Current, got {outcome:?}");
    };
    assert_eq!(
        (request, view.requested, view.effective),
        (1, HIGH, Some(HIGH))
    );
    rig.finish().await;
}

/// A read-only, peer or no-longer-writer attachment can never change effort; the refusal
/// is typed, unicast, and nothing changes. A peer cannot even read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story22_5_read_only_and_peer_attachments_can_never_set_the_effort() {
    let rig = Rig::start(vec![Step::Text("done")]).await;
    let mut writer = rig.writer(1).await;
    let (mut mirror, _) = rig.attach(2, true, ConnectionTier::TrustedLocal).await;
    let (mut peer, mode) = rig.attach(3, false, ConnectionTier::Peer).await;
    assert_eq!(mode, AttachMode::ReadOnly);

    for stream in [&mut mirror, &mut peer] {
        send(
            stream,
            ClientFrame::SetEffort {
                request: 1,
                effort: HIGH,
            },
        )
        .await;
    }
    let (_, outcome) = effort_answer(&mut mirror).await;
    assert_eq!(
        outcome,
        EffortOutcome::Refused {
            reason: EffortRefusal::ReadOnly
        }
    );
    let (_, outcome) = effort_answer(&mut peer).await;
    assert_eq!(
        outcome,
        EffortOutcome::Refused {
            reason: EffortRefusal::PeerTier
        }
    );
    send(&mut peer, ClientFrame::InspectEffort { request: 2 }).await;
    let (_, outcome) = effort_answer(&mut peer).await;
    assert_eq!(
        outcome,
        EffortOutcome::Refused {
            reason: EffortRefusal::PeerTier
        }
    );
    assert_eq!(rig.server.conversation.lock().await.effort, None);

    // The writer never saw those refusals and a later turn carries no effort.
    run_turn(&mut writer, "go").await;
    assert_eq!(reasonings(&rig), [Reasoning::ModelDefault]);
    rig.finish().await;
}

/// The conversation's effort is the operator's terminal session's: a channel turn keeps
/// resolving from configuration (cost and the unattended-effort rule).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story22_5_unattended_turns_ignore_the_conversation_effort() {
    let rig = Rig::start(vec![Step::Text("done")]).await;
    let mut writer = rig.writer(1).await;
    send(
        &mut writer,
        ClientFrame::SetEffort {
            request: 1,
            effort: HIGH,
        },
    )
    .await;
    effort_answer(&mut writer).await;

    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    rig.channel_tx
        .send(ChannelTurnRequest {
            text: "from a chat".into(),
            origin: ChannelKind::Telegram,
            response_tx,
        })
        .unwrap();
    tokio::time::timeout(DEADLINE, response_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reasonings(&rig), [Reasoning::ModelDefault], "channel turn");

    // The writer also saw the channel turn's own terminal event first.
    send(
        &mut writer,
        ClientFrame::UserMessage {
            text: "terminal".into(),
            images: vec![],
        },
    )
    .await;
    collect(&mut writer, |seen| {
        seen.terminals.len() >= 2 && seen.projections.last() == Some(&None)
    })
    .await;
    assert_eq!(
        reasonings(&rig),
        [Reasoning::ModelDefault, HIGH],
        "terminal turn"
    );
    rig.finish().await;
}

/// A turn already running keeps the effort it started with (one value per turn).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story22_5_a_change_mid_turn_applies_to_the_next_turn_only() {
    let rig = Rig::start(vec![Step::Tool, Step::Text("done"), Step::Text("again")]).await;
    let mut writer = rig.writer(1).await;
    send(
        &mut writer,
        ClientFrame::UserMessage {
            text: "go".into(),
            images: vec![],
        },
    )
    .await;
    rig.probes.held_point_reached().await;
    send(
        &mut writer,
        ClientFrame::SetEffort {
            request: 1,
            effort: HIGH,
        },
    )
    .await;
    // The set rides the FIFO behind the running turn; release the tool, let the turn end.
    rig.probes.release.add_permits(1);
    effort_answer(&mut writer).await;
    assert_eq!(
        reasonings(&rig),
        [Reasoning::ModelDefault, Reasoning::ModelDefault]
    );
    run_turn(&mut writer, "next").await;
    assert_eq!(reasonings(&rig).last(), Some(&HIGH));
    rig.finish().await;
}
