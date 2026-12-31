//! Protocol version refusals of the attach server (moved out of `server.rs`, which does not grow).

use super::tests::{mock_core, read_attach_challenge, test_signer};
use super::*;
use crate::infrastructure::runtime::event_bus::EventBus;

/// D-106 (protocol 17): a v16 client is refused before proof, registration or any
/// grant, with the exact bytes a v16 client's decoder reads as `VersionMismatch`,
/// and the daemon takes nothing further from that connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proto17_a_v16_client_is_refused_before_any_grant_with_both_versions() {
    use tokio::io::AsyncReadExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let (core, _storage) = mock_core(ws, vec![]);
    let conversation = Arc::new(Mutex::new(Conversation {
        id: "v".into(),
        ..Default::default()
    }));
    let (bus, domain_rx) = EventBus::new(16);
    let socket = ws.join("v16.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = AttachServer::new(core, conversation, bus.domain_tx.clone());
    let shutdown = CancellationToken::new();
    let srv = server.clone();
    let sd = shutdown.clone();
    let h = tokio::spawn(async move { srv.run(listener, domain_rx, None, None, sd).await });

    let mut stream = UnixStream::connect(&socket).await.unwrap();
    let signer = test_signer(1);
    let nonce = read_attach_challenge(&mut stream).await;
    // A real v16 client's proof: bound to version 16, correctly signed.
    let proof = signer.attach_proof(&nonce, 16, ConnectionTier::TrustedLocal.proof_tag(), false);
    write_frame(
        &mut stream,
        &ClientFrame::Attach {
            protocol_version: 16,
            read_only_ok: false,
            tier: ConnectionTier::TrustedLocal,
            challenge_nonce: nonce,
            identity: signer.identity().clone(),
            proof,
        },
    )
    .await
    .unwrap();
    // The refusal's exact bytes: what a v16 build's `DaemonFrame` decodes.
    let mut prefix = [0u8; 4];
    stream.read_exact(&mut prefix).await.unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(prefix) as usize];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(
        std::str::from_utf8(&body).unwrap(),
        format!(r#"{{"error":{{"versionMismatch":{{"daemon":{PROTOCOL_VERSION},"client":16}}}}}}"#)
    );
    // Then the daemon closes: nothing is granted, registered or read further.
    let mut rest = Vec::new();
    assert_eq!(stream.read_to_end(&mut rest).await.unwrap(), 0);
    assert!(server.registry.lock().await.conns.is_empty());
    assert_eq!(server.next_conn_id.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.last_writer_conn_id.load(Ordering::SeqCst),
        0,
        "no writer was granted"
    );
    shutdown.cancel();
    h.await.unwrap();
}

/// A client of another build, older than this one, is refused **before** any affected
/// operation: the owner is never asked, no pairing state is created, and the connection
/// is closed. The refusal names both versions, so neither side finds out after
/// persisting.
async fn an_older_build_is_refused_before_any_owner_operation_and_nothing_persists(
    client_version: u32,
) {
    use tokio::io::AsyncReadExt as _;
    struct CountingOwner(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait::async_trait]
    impl PeerOwnerPort for CountingOwner {
        async fn handle(&self, _request: PeerOwnerRequest) -> PeerOwnerOutcome {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            PeerOwnerOutcome::Done
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let (core, _storage) = mock_core(ws, vec![]);
    let conversation = Arc::new(Mutex::new(Conversation {
        id: "v".into(),
        ..Default::default()
    }));
    let (bus, domain_rx) = EventBus::new(16);
    let socket = ws.join("v17.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = AttachServer::new(core, conversation, bus.domain_tx.clone());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    assert!(server.set_peer_owner(Arc::new(CountingOwner(Arc::clone(&calls)))));
    let shutdown = CancellationToken::new();
    let srv = server.clone();
    let sd = shutdown.clone();
    let h = tokio::spawn(async move { srv.run(listener, domain_rx, None, None, sd).await });

    let mut stream = UnixStream::connect(&socket).await.unwrap();
    let signer = test_signer(1);
    let nonce = read_attach_challenge(&mut stream).await;
    // The older build's attach, correctly signed for its own version.
    let proof = signer.attach_proof(
        &nonce,
        client_version,
        ConnectionTier::TrustedLocal.proof_tag(),
        false,
    );
    write_frame(
        &mut stream,
        &ClientFrame::Attach {
            protocol_version: client_version,
            read_only_ok: false,
            tier: ConnectionTier::TrustedLocal,
            challenge_nonce: nonce,
            identity: signer.identity().clone(),
            proof,
        },
    )
    .await
    .unwrap();
    let mut prefix = [0u8; 4];
    stream.read_exact(&mut prefix).await.unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(prefix) as usize];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(
        std::str::from_utf8(&body).unwrap(),
        format!(
            r#"{{"error":{{"versionMismatch":{{"daemon":{PROTOCOL_VERSION},"client":{client_version}}}}}}}"#
        )
    );
    // What the older build would have sent next (its handoff) is never read.
    let _ = write_frame(
        &mut stream,
        &ClientFrame::PeerOwner {
            request: PeerOwnerRequest::StageRoute {
                alias: "agent-b".to_owned(),
            },
        },
    )
    .await;
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest).await;
    assert!(
        rest.is_empty(),
        "the daemon kept talking to a refused candidate"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the owner was asked by a refused connection"
    );
    assert!(
        !crate::infrastructure::paths::workspace_p2p_pairing_path(ws).exists()
            && !crate::infrastructure::paths::workspace_p2p_config_path(ws).exists(),
        "a refused candidate persisted pairing state"
    );
    shutdown.cancel();
    h.await.unwrap();
}

/// R4-262-07 / R7: a v17 candidate (built before the owner IPC carried its authority
/// tuple, on the same version number) is refused at the handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proto19_a_v17_candidate_is_refused_before_any_owner_operation_and_nothing_persists() {
    an_older_build_is_refused_before_any_owner_operation_and_nothing_persists(17).await;
}

/// U262-07, the real mixed-build direction (older client, this daemon): the build before
/// the route revision (v18, a pairing wrote its own roster pin) is refused at the
/// handshake by this build's real attach server, and never reaches the owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proto19_the_build_before_the_route_revision_is_refused_before_any_owner_operation() {
    an_older_build_is_refused_before_any_owner_operation_and_nothing_persists(18).await;
}

/// Story 26.5 (protocol 30): the build before `InstructChild` (v29) is refused at the handshake
/// by this build's real attach server. An old client could not name the new frame and an old
/// daemon would drop it unread, so the instruction path exists only between two builds that
/// both know it; the refusal comes before any owner operation, and nothing persists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proto30_the_build_before_the_instruct_frame_is_refused_at_the_handshake() {
    an_older_build_is_refused_before_any_owner_operation_and_nothing_persists(29).await;
}
