//! Story 23.9 — mid-turn steering through the daemon writer, daemon vertical: real
//! authenticated sockets, the real turn driver and tool scheduler, a provider that records
//! every request it receives. Barriers only, never sleeps.
use super::*;
use crate::adapters::daemon::protocol::{SteerOutcome, SteerRefusal};

const SENTINEL: &str = "STEER-SENTINEL-7f3a";

fn steer(request: u32, generation: TurnGeneration, text: &str) -> ClientFrame {
    ClientFrame::Steer {
        request,
        generation,
        text: text.to_owned(),
    }
}

async fn outcome(stream: &mut UnixStream) -> (u32, SteerOutcome) {
    loop {
        if let DaemonFrame::SteerOutcome { request, outcome } = next(stream).await {
            return (request, outcome);
        }
    }
}

/// Consume frames, keeping both the turn's events and the steering answers, until `done`.
async fn run_until(
    stream: &mut UnixStream,
    done: impl Fn(&Seen, &[(u32, SteerOutcome)]) -> bool,
) -> (Seen, Vec<(u32, SteerOutcome)>) {
    let (mut seen, mut outcomes) = (Seen::default(), Vec::new());
    while !done(&seen, &outcomes) {
        match next(stream).await {
            DaemonFrame::SteerOutcome { request, outcome } => outcomes.push((request, outcome)),
            frame => seen.take(frame),
        }
    }
    (seen, outcomes)
}

fn refused(reason: SteerRefusal) -> SteerOutcome {
    SteerOutcome::Refused { reason }
}

/// How many times `needle` appears in the text of every request the provider got.
fn occurrences(rig: &Rig, needle: &str) -> Vec<usize> {
    rig.probes
        .requests
        .lock()
        .iter()
        .map(|messages| {
            messages
                .iter()
                .map(|message| {
                    message.content.matches(needle).count()
                        + message
                            .tool_results
                            .iter()
                            .map(|result| result.content.matches(needle).count())
                            .sum::<usize>()
                })
                .sum()
        })
        .collect()
}

async fn start_held_turn(writer: &mut UnixStream, rig: &Rig) -> TurnGeneration {
    send(
        writer,
        ClientFrame::UserMessage {
            text: "go".into(),
            images: vec![],
        },
    )
    .await;
    let generation = live_generation(writer).await;
    rig.probes.held_point_reached().await;
    generation
}

/// AC1: queued while the tool runs; after it, the literal text joins exactly the next
/// request of that producer, after the tool result; only then `Sent`. Later iterations
/// and turns never carry it, and an ordinary Send still starts a distinct turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story23_9_a_steer_joins_the_continuation_once_and_only_then_is_sent() {
    let rig = Rig::start(vec![Step::Tool, Step::Text("done"), Step::Text("again")]).await;
    let mut writer = rig.writer(1).await;
    let generation = start_held_turn(&mut writer, &rig).await;
    assert_eq!(occurrences(&rig, SENTINEL), [0]);

    send(&mut writer, steer(1, generation, SENTINEL)).await;
    assert_eq!(outcome(&mut writer).await, (1, SteerOutcome::Queued));
    assert_eq!(occurrences(&rig, SENTINEL), [0], "queued is not delivered");

    rig.probes.release.add_permits(1);
    assert_eq!(outcome(&mut writer).await, (1, SteerOutcome::Sent));
    collect(&mut writer, turn_over).await;
    assert_eq!(occurrences(&rig, SENTINEL), [0, 1]);
    {
        let requests = rig.probes.requests.lock();
        let tail = requests[1].last().expect("a continuation");
        assert_eq!(tail.role, MessageRole::User);
        assert!(!tail.tool_results.is_empty(), "after the tool result");
        assert!(tail.content.contains(SENTINEL));
    }
    send(
        &mut writer,
        ClientFrame::UserMessage {
            text: "ordinary".into(),
            images: vec![],
        },
    )
    .await;
    collect(&mut writer, |seen| {
        seen.terminals.len() == 1 && seen.text.contains("again")
    })
    .await;
    assert_eq!(
        occurrences(&rig, SENTINEL),
        [0, 1, 0],
        "no later request carries it"
    );
    let persisted = serde_json::to_string(&rig.persisted().await).unwrap();
    assert!(!persisted.contains(SENTINEL), "never in canonical history");
    rig.finish().await;
}

/// AC2: empty, over-limit, occupied and duplicate offers are refused without changing the
/// pending text; exactly 32 KiB (multibyte) fits; a reused request number never refills the
/// slot, before or after the first use was consumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story23_9_offers_are_bounded_once_only_and_never_replayed() {
    let rig = Rig::start(vec![Step::Tool, Step::Text("done")]).await;
    let mut writer = rig.writer(1).await;
    let generation = start_held_turn(&mut writer, &rig).await;

    send(&mut writer, steer(1, generation, "  \n")).await;
    assert_eq!(
        outcome(&mut writer).await,
        (1, refused(SteerRefusal::Empty))
    );
    let over = "é".repeat(16 * 1024) + "x";
    send(&mut writer, steer(2, generation, &over)).await;
    assert_eq!(
        outcome(&mut writer).await,
        (2, refused(SteerRefusal::TooLong))
    );
    let exact = "é".repeat(16 * 1024);
    assert_eq!(exact.len(), 32 * 1024);
    send(&mut writer, steer(3, generation, &exact)).await;
    assert_eq!(outcome(&mut writer).await, (3, SteerOutcome::Queued));
    send(&mut writer, steer(4, generation, SENTINEL)).await;
    assert_eq!(
        outcome(&mut writer).await,
        (4, refused(SteerRefusal::Occupied))
    );
    // The same number twice: refused, not a second offer.
    send(&mut writer, steer(3, generation, SENTINEL)).await;
    assert_eq!(
        outcome(&mut writer).await,
        (3, refused(SteerRefusal::DuplicateRequest))
    );

    rig.probes.release.add_permits(1);
    assert_eq!(outcome(&mut writer).await, (3, SteerOutcome::Sent));
    collect(&mut writer, turn_over).await;
    assert_eq!(occurrences(&rig, &exact), [0, 1]);
    assert_eq!(
        occurrences(&rig, SENTINEL),
        [0, 0],
        "the refused offers left no trace"
    );
    // After consumption the number is still spent.
    send(&mut writer, steer(3, generation, SENTINEL)).await;
    assert_eq!(
        outcome(&mut writer).await,
        (3, refused(SteerRefusal::DuplicateRequest))
    );
    send(&mut writer, steer(9, generation, SENTINEL)).await;
    assert_eq!(
        outcome(&mut writer).await,
        (9, refused(SteerRefusal::NoActiveTurn)),
        "the turn is over"
    );
    rig.finish().await;
}

/// AC3: a read-only attachment, a peer, a stale generation and a writer that did not start the
/// turn are refused and change nothing; the successor can steer its own next turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story23_9_only_the_connection_that_started_the_turn_can_steer_it() {
    let rig = Rig::start(vec![
        Step::Tool,
        Step::Text("done"),
        Step::Tool,
        Step::Text("end"),
    ])
    .await;
    let mut first = rig.writer(1).await;
    let (mut mirror, _) = rig.attach(2, true, ConnectionTier::TrustedLocal).await;
    let (mut peer, _) = rig.attach(3, false, ConnectionTier::Peer).await;
    let generation = start_held_turn(&mut first, &rig).await;

    send(&mut mirror, steer(1, generation, SENTINEL)).await;
    assert_eq!(
        outcome(&mut mirror).await,
        (1, refused(SteerRefusal::ReadOnly))
    );
    send(&mut peer, steer(1, generation, SENTINEL)).await;
    assert_eq!(
        outcome(&mut peer).await,
        (1, refused(SteerRefusal::PeerTier))
    );
    send(
        &mut first,
        steer(1, TurnGeneration(generation.0 + 50), SENTINEL),
    )
    .await;
    assert_eq!(outcome(&mut first).await, (1, refused(SteerRefusal::Stale)));

    // The predecessor detaches; a successor is granted the writer and is told the live
    // generation, but it did not start that turn.
    drop(first);
    let mut second = loop {
        let (stream, mode) = rig.attach(4, false, ConnectionTier::TrustedLocal).await;
        if mode == AttachMode::ReadWrite {
            break stream;
        }
    };
    let inherited = live_generation(&mut second).await;
    assert_eq!(inherited, generation);
    send(&mut second, steer(1, inherited, SENTINEL)).await;
    assert_eq!(
        outcome(&mut second).await,
        (1, refused(SteerRefusal::WrongOrigin))
    );
    rig.probes.release.add_permits(1);
    collect(&mut second, turn_over).await;
    assert_eq!(
        occurrences(&rig, SENTINEL),
        [0, 0],
        "nothing was queued anywhere"
    );

    // Control: the successor's own turn is its to steer.
    let own = start_held_turn(&mut second, &rig).await;
    send(&mut second, steer(2, own, SENTINEL)).await;
    assert_eq!(outcome(&mut second).await, (2, SteerOutcome::Queued));
    rig.probes.release.add_permits(1);
    assert_eq!(outcome(&mut second).await, (2, SteerOutcome::Sent));
    collect(&mut second, turn_over).await;
    assert_eq!(occurrences(&rig, SENTINEL).iter().sum::<usize>(), 1);
    rig.finish().await;
}

/// AC4: cancellation, a turn that settles first and the origin leaving discard the text; the
/// writer is told `NotSent` while connected and nothing is replayed to a later turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story23_9_unadmitted_text_is_discarded_never_inherited() {
    // Cancelled while queued.
    let rig = Rig::start(vec![Step::Tool, Step::Text("after")]).await;
    let mut writer = rig.writer(1).await;
    let generation = start_held_turn(&mut writer, &rig).await;
    send(&mut writer, steer(1, generation, SENTINEL)).await;
    assert_eq!(outcome(&mut writer).await, (1, SteerOutcome::Queued));
    send(&mut writer, ClientFrame::InterruptTurn { generation }).await;
    let (_, outcomes) = run_until(&mut writer, |seen, outcomes| {
        turn_over(seen) && !outcomes.is_empty()
    })
    .await;
    assert_eq!(outcomes, [(1, SteerOutcome::NotSent)]);
    send(&mut writer, steer(2, generation, SENTINEL)).await;
    assert!(matches!(
        outcome(&mut writer).await,
        (2, SteerOutcome::Refused { .. })
    ));
    send(
        &mut writer,
        ClientFrame::UserMessage {
            text: "next".into(),
            images: vec![],
        },
    )
    .await;
    collect(&mut writer, |seen| seen.text.contains("after")).await;
    assert_eq!(occurrences(&rig, SENTINEL).iter().sum::<usize>(), 0);
    rig.finish().await;

    // Settles before another provider request: queued on a streaming response with no tool
    // result to join.
    let rig = Rig::start(vec![Step::HeldStream]).await;
    let mut writer = rig.writer(1).await;
    send(
        &mut writer,
        ClientFrame::UserMessage {
            text: "go".into(),
            images: vec![],
        },
    )
    .await;
    let generation = live_generation(&mut writer).await;
    rig.probes.held_point_reached().await;
    send(&mut writer, steer(1, generation, SENTINEL)).await;
    assert_eq!(outcome(&mut writer).await, (1, SteerOutcome::Queued));
    rig.probes.release.add_permits(1);
    let (_, outcomes) = run_until(&mut writer, |seen, outcomes| {
        turn_over(seen) && !outcomes.is_empty()
    })
    .await;
    assert_eq!(outcomes, [(1, SteerOutcome::NotSent)]);
    assert_eq!(occurrences(&rig, SENTINEL), [0]);
    rig.finish().await;

    // The origin disconnects with text pending: it is never admitted.
    let rig = Rig::start(vec![Step::Tool, Step::Text("done")]).await;
    let mut writer = rig.writer(1).await;
    let generation = start_held_turn(&mut writer, &rig).await;
    send(&mut writer, steer(1, generation, SENTINEL)).await;
    assert_eq!(outcome(&mut writer).await, (1, SteerOutcome::Queued));
    drop(writer);
    // Wait until the daemon has removed the connection, then let the tool finish.
    while !rig.server.registry.lock().await.conns.is_empty() {
        tokio::task::yield_now().await;
    }
    rig.probes.release.add_permits(1);
    while rig.probes.stream_calls.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    assert_eq!(occurrences(&rig, SENTINEL), [0, 0]);
    rig.finish().await;
}

/// AC6: the text never reaches another attachment's frames, the saved conversation or the
/// outcome frames, which carry request numbers and typed outcomes only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn story23_9_the_text_reaches_the_provider_and_nowhere_else() {
    let rig = Rig::start(vec![Step::Tool, Step::Text("done")]).await;
    let mut writer = rig.writer(1).await;
    let (mut mirror, _) = rig.attach(2, true, ConnectionTier::TrustedLocal).await;
    let generation = start_held_turn(&mut writer, &rig).await;
    send(&mut writer, steer(1, generation, SENTINEL)).await;
    let (_, queued) = outcome(&mut writer).await;
    rig.probes.release.add_permits(1);
    let (_, sent) = outcome(&mut writer).await;
    collect(&mut writer, turn_over).await;
    for frame in [
        DaemonFrame::SteerOutcome {
            request: 1,
            outcome: queued,
        },
        DaemonFrame::SteerOutcome {
            request: 1,
            outcome: sent,
        },
    ] {
        assert!(!serde_json::to_string(&frame).unwrap().contains(SENTINEL));
    }
    // Everything the mirror was sent for this turn, to the end of it.
    let mut seen = Seen::default();
    while seen.terminals.is_empty() {
        let frame = next(&mut mirror).await;
        let wire = serde_json::to_string(&frame).unwrap();
        assert!(!wire.contains(SENTINEL), "{wire}");
        assert!(
            !matches!(frame, DaemonFrame::SteerOutcome { .. }),
            "outcomes are unicast"
        );
        seen.take(frame);
    }
    let persisted = serde_json::to_string(&rig.persisted().await).unwrap();
    assert!(!persisted.contains(SENTINEL));
    assert_eq!(
        occurrences(&rig, SENTINEL),
        [0, 1],
        "the positive control: it did reach the provider"
    );
    rig.finish().await;
}
