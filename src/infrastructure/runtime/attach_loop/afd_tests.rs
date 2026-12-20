//! `25.attachframedesync`: a UI wake (input or tick) that wins the race against a
//! half-delivered daemon frame must not cost a byte. The reproduction goes through
//! the production arbitration seam [`next_wake`], with a stream that holds back
//! exactly the bytes the test releases.
use super::*;
use crate::adapters::daemon::protocol::{FrameError, MAX_FRAME_BYTES};
use crate::domain::models::SendActionId;
use futures::poll;
use std::future::pending;
use std::task::Poll;
use tokio::io::{AsyncWriteExt as _, DuplexStream};

fn first() -> DaemonFrame {
    DaemonFrame::TeamSendStarted {
        request: "send-1".into(),
        action: SendActionId::from_replay("sa_action"),
        recipients: Vec::new(),
    }
}

fn second() -> DaemonFrame {
    DaemonFrame::TeamSendSettled {
        request: "send-1".into(),
        index: 0,
        outcome: crate::adapters::daemon::protocol::TeamSendOutcome::Delivered,
    }
}

async fn encoded(frame: &DaemonFrame) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, frame).await.unwrap();
    bytes
}

/// The next frame through the production seam, with input and tick idle.
async fn next_frame(
    frames: &mut FrameReader,
    read_half: &mut DuplexStream,
) -> Result<Option<DaemonFrame>, FrameError> {
    // A desynchronized reader can wait forever for a body that never comes; the
    // bound turns that stall into a failure instead of a hang.
    let woke = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        next_wake(pending::<()>(), pending::<()>(), frames, read_half),
    )
    .await
    .expect("frame read stalled: the stream is out of sync");
    match woke {
        Wake::Frame(frame) => frame,
        _ => unreachable!("input and tick are pending"),
    }
}

fn kind(frame: &DaemonFrame) -> &'static str {
    match frame {
        DaemonFrame::TeamSendStarted { .. } => "started",
        DaemonFrame::TeamSendSettled { .. } => "settled",
        _ => "other",
    }
}

/// Deliver the first `cut` bytes, let the frame read consume them and pend, let one
/// UI event win, then release the rest plus a second frame.
async fn deliver_with_ui_yield(cut: usize, via_tick: bool) -> Vec<&'static str> {
    // Fresh cooperative-scheduling budget: one case must not starve the next.
    tokio::task::yield_now().await;
    let first = encoded(&first()).await;
    let second = encoded(&second()).await;
    let (mut client, mut server) = tokio::io::duplex(64 * 1024);
    let mut frames = FrameReader::new();
    server.write_all(&first[..cut]).await.unwrap();

    let (wake_input, input_gate) = tokio::sync::oneshot::channel::<()>();
    let (wake_tick, tick_gate) = tokio::sync::oneshot::channel::<()>();
    let input = async move {
        let _ = input_gate.await;
    };
    let tick = async move {
        let _ = tick_gate.await;
    };
    {
        let race = next_wake(input, tick, &mut frames, &mut client);
        tokio::pin!(race);
        assert!(
            poll!(&mut race).is_pending(),
            "the frame read must pend on the undelivered rest (cut {cut})"
        );
        if via_tick {
            wake_tick.send(()).unwrap()
        } else {
            wake_input.send(()).unwrap()
        }
        match poll!(&mut race) {
            Poll::Ready(Wake::Input(())) if !via_tick => {}
            Poll::Ready(Wake::Tick(())) if via_tick => {}
            Poll::Ready(Wake::Frame(f)) => panic!("frame won (cut {cut}): {f:?}"),
            other => panic!(
                "the UI event must win the race (cut {cut}): pending={}",
                other.is_pending()
            ),
        }
    }

    server.write_all(&first[cut..]).await.unwrap();
    server.write_all(&second).await.unwrap();
    let mut applied = Vec::new();
    for _ in 0..2 {
        let frame = next_frame(&mut frames, &mut client)
            .await
            .unwrap_or_else(|e| panic!("cut {cut}: {e}"))
            .expect("frame");
        applied.push(kind(&frame));
    }
    applied
}

#[tokio::test]
async fn afd_ui_yield_preserves_two_frames() {
    let len = encoded(&first()).await.len();
    // Control: the same bytes with no UI event decode twice.
    let (mut client, mut server) = tokio::io::duplex(64 * 1024);
    server.write_all(&encoded(&first()).await).await.unwrap();
    server.write_all(&encoded(&second()).await).await.unwrap();
    let mut frames = FrameReader::new();
    for expected in ["started", "settled"] {
        let frame = next_frame(&mut frames, &mut client).await.unwrap().unwrap();
        assert_eq!(kind(&frame), expected);
    }
    // Every split point: partial header (1..4), exactly the prefix (4), partial body.
    for via_tick in [false, true] {
        // Cut 4 (exactly the prefix) first: a per-iteration read fails there with
        // `TooLarge(2065855589, ..)`, `{"te` read as a length.
        for cut in std::iter::once(4).chain((1..len).filter(|cut| *cut != 4)) {
            assert_eq!(
                deliver_with_ui_yield(cut, via_tick).await,
                ["started", "settled"],
                "cut {cut}, tick {via_tick}"
            );
        }
    }
}

/// Framing loss: one applied frame, then the error, sticky, with nothing after it
/// consumed; a consumed-but-unknown body is skipped and the stream continues.
#[tokio::test]
async fn afd_framing_error_retires_session() {
    let (mut client, mut server) = tokio::io::duplex(64 * 1024);
    let sentinel = encoded(&second()).await;
    server.write_all(&encoded(&first()).await).await.unwrap();
    server
        .write_all(&(MAX_FRAME_BYTES + 1).to_be_bytes())
        .await
        .unwrap();
    server.write_all(&sentinel).await.unwrap();
    drop(server);
    let mut frames = FrameReader::new();
    let frame = next_frame(&mut frames, &mut client).await.unwrap().unwrap();
    assert_eq!(kind(&frame), "started");
    for _ in 0..2 {
        assert!(matches!(
            next_frame(&mut frames, &mut client).await,
            Err(FrameError::TooLarge(n, MAX_FRAME_BYTES)) if n == MAX_FRAME_BYTES + 1
        ));
    }
    let mut rest = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut client, &mut rest)
        .await
        .unwrap();
    assert_eq!(rest, sentinel, "bytes after the bad header stay unread");

    // EOF inside the header, inside the body, and a zero length.
    for (bytes, want_eof) in [
        (vec![0u8, 0], true),
        (
            {
                let mut b = encoded(&first()).await;
                b.truncate(10);
                b
            },
            true,
        ),
        (vec![0u8, 0, 0, 0], false),
    ] {
        let (mut client, mut server) = tokio::io::duplex(1024);
        server.write_all(&bytes).await.unwrap();
        drop(server);
        let mut frames = FrameReader::new();
        match next_frame(&mut frames, &mut client).await {
            Err(FrameError::Io(e)) if want_eof => {
                assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof)
            }
            Err(FrameError::Malformed(_)) if !want_eof => {}
            other => panic!("unexpected {other:?}"),
        }
    }

    // AC7: a complete body of unknown shape is consumed; the next frame decodes.
    let (mut client, mut server) = tokio::io::duplex(1024);
    let unknown = br#"{"someFutureFrame":{}}"#;
    server
        .write_all(&(unknown.len() as u32).to_be_bytes())
        .await
        .unwrap();
    server.write_all(unknown).await.unwrap();
    server.write_all(&sentinel).await.unwrap();
    let mut frames = FrameReader::new();
    assert!(matches!(
        next_frame(&mut frames, &mut client).await,
        Err(FrameError::Json(_))
    ));
    let frame = next_frame(&mut frames, &mut client).await.unwrap().unwrap();
    assert_eq!(kind(&frame), "settled");

    // The exit path: a lost socket sends nothing and reads nothing; an orderly
    // detach queues `Detach` and observes `Detached` through the same decoder.
    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<ClientFrame>();
    let (mut client, mut server) = tokio::io::duplex(1024);
    server
        .write_all(&encoded(&DaemonFrame::Detached).await)
        .await
        .unwrap();
    let mut frames = FrameReader::new();
    finish_session(true, &frame_tx, &mut frames, &mut client).await;
    assert!(frame_rx.try_recv().is_err(), "no cleanup send");
    finish_session(false, &frame_tx, &mut frames, &mut client).await;
    assert!(matches!(frame_rx.try_recv(), Ok(ClientFrame::Detach)));
    drop(server);
    assert!(
        matches!(next_frame(&mut frames, &mut client).await, Ok(None)),
        "Detached was consumed only by the orderly path"
    );
}
