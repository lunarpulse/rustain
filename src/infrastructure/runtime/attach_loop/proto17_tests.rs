//! D-106 / frame protocol 17: version negotiation against a v16 daemon, from every
//! attach client's handshake. The "daemon" here writes the exact bytes a v16 daemon
//! wrote for a v17 attach (the shape captured in the 23.9 plan, Task 0b); nothing is
//! decoded through this build's types on the daemon side.
use super::*;
use crate::adapters::daemon::protocol::PROTOCOL_VERSION;
use tokio::io::AsyncWriteExt as _;

/// What a v16 daemon wrote to a client that declared version 17.
const V16_DAEMON_REFUSAL: &[u8] = br#"{"error":{"versionMismatch":{"daemon":16,"client":17}}}"#;

/// A v16 daemon: challenge, read the client's `Attach`, refuse it by version, and
/// report what the client sent and whether it sent anything after.
async fn v16_daemon(mut socket: UnixStream) -> (u32, bool) {
    write_frame(
        &mut socket,
        &DaemonFrame::AttachChallenge { nonce: vec![7; 32] },
    )
    .await
    .unwrap();
    let declared = match read_frame::<_, ClientFrame>(&mut socket).await.unwrap() {
        Some(ClientFrame::Attach {
            protocol_version, ..
        }) => protocol_version,
        other => panic!("expected Attach, got {other:?}"),
    };
    socket
        .write_all(&(V16_DAEMON_REFUSAL.len() as u32).to_be_bytes())
        .await
        .unwrap();
    socket.write_all(V16_DAEMON_REFUSAL).await.unwrap();
    socket.flush().await.unwrap();
    // The client must not follow up with a turn, a steer or an approval: its next
    // read is EOF (it dropped the connection) rather than another frame.
    let followed_up = matches!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            read_frame::<_, ClientFrame>(&mut socket)
        )
        .await,
        Ok(Ok(Some(_)))
    );
    (declared, followed_up)
}

fn signer() -> AgentSigner {
    let dir = tempfile::tempdir().unwrap();
    IdentityKeyStore::new(dir.path())
        .load_or_generate()
        .unwrap()
}

/// A v17 client against a v16 daemon fails closed: the client names both versions,
/// asks for nothing further, and holds neither a grant nor a snapshot.
#[tokio::test]
async fn proto17_a_v17_rich_client_refuses_a_v16_daemon_with_both_versions() {
    let (client, server) = UnixStream::pair().unwrap();
    let daemon = tokio::spawn(v16_daemon(server));
    let (mut read_half, mut write_half) = client.into_split();
    let error = attach_handshake(&mut read_half, &mut write_half, false, &signer())
        .await
        .expect_err("a v16 daemon must not yield an attach");
    drop((read_half, write_half));
    assert_eq!(
        format!("{error:#}"),
        "daemon rejected attach: attach protocol version mismatch: daemon speaks v16, client speaks v17"
    );
    assert_eq!(daemon.await.unwrap(), (PROTOCOL_VERSION, false));
}

/// The same refusal reaches the one-shot command clients as a typed error that names
/// both versions, never as a generic I/O failure.
#[tokio::test]
async fn proto17_a_v17_one_shot_client_classifies_the_v16_refusal() {
    use crate::adapters::daemon::attach_client::{OneShotAttachError, attach_writer_over};
    let (client, server) = UnixStream::pair().unwrap();
    let daemon = tokio::spawn(v16_daemon(server));
    let (mut read_half, mut write_half) = client.into_split();
    let error = attach_writer_over(&mut read_half, &mut write_half, &signer())
        .await
        .expect_err("refused");
    assert!(
        matches!(
            error,
            OneShotAttachError::VersionMismatch {
                daemon: 16,
                client: 17
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "attach protocol version mismatch: daemon speaks v16, client speaks v17"
    );
    assert_eq!(daemon.await.unwrap(), (PROTOCOL_VERSION, false));
}

/// What a v16 daemon's refusal looks like on the wire is pinned byte for byte, and a
/// v17 build still decodes it (so the message above is a decode, not a guess).
#[test]
fn proto17_the_v16_refusal_bytes_decode_in_this_build() {
    let frame: DaemonFrame = serde_json::from_slice(V16_DAEMON_REFUSAL).unwrap();
    assert!(matches!(
        frame,
        DaemonFrame::Error(ProtocolError::VersionMismatch {
            daemon: 16,
            client: 17
        })
    ));
    assert_eq!(serde_json::to_vec(&frame).unwrap(), V16_DAEMON_REFUSAL);
    assert_eq!(
        crate::adapters::daemon::protocol::PROTOCOL_VERSION,
        30,
        "this build declares 30 in its Attach (26.7: the t answer at a pairing's words, shared with 26.5's roster frames; 28.6 was 29)"
    );
}

/// What an older build's daemon (v17: the owner IPC before it carried its authority tuple,
/// on the same version number; v18: before the pairing authority moved to the journal)
/// wrote to a client that declared this build's version.
fn older_daemon_refusal(daemon: u32) -> Vec<u8> {
    format!(
        r#"{{"error":{{"versionMismatch":{{"daemon":{daemon},"client":{PROTOCOL_VERSION}}}}}}}"#
    )
    .into_bytes()
}

/// A v17 candidate daemon: challenge, read the client's `Attach`, refuse it by version,
/// and report what the client declared and whether it sent anything after (an owner
/// request in the old shape or the new one).
async fn v17_candidate_daemon(mut socket: UnixStream, daemon: u32) -> (u32, bool) {
    let refusal = older_daemon_refusal(daemon);
    write_frame(
        &mut socket,
        &DaemonFrame::AttachChallenge { nonce: vec![7; 32] },
    )
    .await
    .unwrap();
    let declared = match read_frame::<_, ClientFrame>(&mut socket).await.unwrap() {
        Some(ClientFrame::Attach {
            protocol_version, ..
        }) => protocol_version,
        other => panic!("expected Attach, got {other:?}"),
    };
    socket
        .write_all(&(refusal.len() as u32).to_be_bytes())
        .await
        .unwrap();
    socket.write_all(&refusal).await.unwrap();
    socket.flush().await.unwrap();
    let followed_up = matches!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            read_frame::<_, ClientFrame>(&mut socket)
        )
        .await,
        Ok(Ok(Some(_)))
    );
    (declared, followed_up)
}

/// R4-262-07 / R7 / U262-07: this build's attach against an older build's daemon (v17, and
/// v18, the build before the route revision) fails at the handshake, naming both versions,
/// before it can send any owner request: from the rich client and from the one-shot client
/// the pairing handoff itself uses.
#[tokio::test]
async fn proto19_this_builds_clients_refuse_an_older_daemon_before_any_owner_request() {
    for older in [17_u32, 18] {
        refuses_an_older_daemon(older).await;
    }
}

async fn refuses_an_older_daemon(older: u32) {
    use crate::adapters::daemon::attach_client::{OneShotAttachError, attach_writer_over};
    let (client, server) = UnixStream::pair().unwrap();
    let daemon = tokio::spawn(v17_candidate_daemon(server, older));
    let (mut read_half, mut write_half) = client.into_split();
    let error = attach_handshake(&mut read_half, &mut write_half, false, &signer())
        .await
        .expect_err("an older daemon must not yield an attach");
    drop((read_half, write_half));
    assert_eq!(
        format!("{error:#}"),
        format!(
            "daemon rejected attach: attach protocol version mismatch: daemon speaks v{older}, client speaks v{PROTOCOL_VERSION}"
        )
    );
    assert_eq!(daemon.await.unwrap(), (PROTOCOL_VERSION, false));

    let (client, server) = UnixStream::pair().unwrap();
    let daemon = tokio::spawn(v17_candidate_daemon(server, older));
    let (mut read_half, mut write_half) = client.into_split();
    let error = attach_writer_over(&mut read_half, &mut write_half, &signer())
        .await
        .expect_err("refused");
    assert!(
        matches!(
            error,
            OneShotAttachError::VersionMismatch { daemon: refused, client }
                if refused == older && client == PROTOCOL_VERSION
        ),
        "{error:?}"
    );
    assert_eq!(daemon.await.unwrap(), (PROTOCOL_VERSION, false));
}

/// A request the room refused sends nothing and no provider frame follows: the error
/// notice is the end of the turn, and the status does not stay at "Streaming...".
/// A warning is not an end.
#[test]
fn a_daemon_error_notice_ends_a_turn_that_never_got_a_provider_frame() {
    let clock = SystemClock::default();
    for (level, status) in [
        (crate::domain::models::NoticeLevel::Error, StatusState::Idle),
        (
            crate::domain::models::NoticeLevel::Warning,
            StatusState::Streaming,
        ),
    ] {
        let mut conversation = Conversation::default();
        let mut streaming = StreamingState::default();
        let mut reducer = ReducerState::new(clock.wall_now_ms(), clock.now());
        let mut state = TuiState::new(80, 24);
        state.status = StatusState::Streaming;
        let mut mode = PermissionMode::Normal;
        apply_client_event(
            RawEvent {
                conversation_id: None,
                timestamp_ms: 0,
                kind: RawEventKind::SystemNotice {
                    level,
                    message: "The room budget is reached; nothing was sent.".into(),
                },
            },
            &mut conversation,
            &mut streaming,
            &mut reducer,
            &mut state,
            &mut mode,
            &clock,
        );
        assert_eq!(state.status, status, "{level:?}");
    }
}
