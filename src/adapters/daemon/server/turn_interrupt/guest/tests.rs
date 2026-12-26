//! Story 26.4 S3 — a guest's stop is bound to one turn and does nothing else.

use super::*;

fn server(workspace: &std::path::Path) -> Arc<AttachServer> {
    let (core, _) = super::super::super::tests::mock_core(workspace, vec![]);
    let conversation = Arc::new(Mutex::new(Conversation::default()));
    let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
    AttachServer::new(core, conversation, domain_tx)
}

fn refused(reason: InterruptRefusal) -> InterruptOutcome {
    InterruptOutcome::Refused { reason }
}

#[tokio::test]
async fn a_stale_confirmation_spares_the_blocked_successor() {
    let workspace = tempfile::tempdir().unwrap();
    let server = server(workspace.path());
    let first = CancellationToken::new();
    let first_turn = server.begin_turn_for_test(&first).await;
    server.end_turn_for_test(first_turn).await;
    // The successor is running, blocked on its provider.
    let successor = CancellationToken::new();
    let successor_turn = server.begin_turn_for_test(&successor).await;
    assert_ne!(first_turn, successor_turn);

    assert_eq!(
        server.interrupt_for_guest(first_turn).await,
        refused(InterruptRefusal::Stale),
        "the confirmation named a turn that is over"
    );
    assert!(!successor.is_cancelled() && !first.is_cancelled());

    assert_eq!(
        server.interrupt_for_guest(successor_turn).await,
        InterruptOutcome::Interrupted
    );
    assert!(successor.is_cancelled());
    assert_eq!(
        server.interrupt_for_guest(successor_turn).await,
        refused(InterruptRefusal::AlreadyInterrupted),
        "a second stop of the same turn is not a second effect"
    );
}

#[tokio::test]
async fn with_no_turn_running_nothing_is_stopped() {
    let workspace = tempfile::tempdir().unwrap();
    let server = server(workspace.path());
    assert_eq!(
        server.interrupt_for_guest(TurnGeneration(1)).await,
        refused(InterruptRefusal::NoActiveTurn)
    );
}

#[tokio::test]
async fn a_turn_whose_token_is_not_exposed_is_not_stopped() {
    let workspace = tempfile::tempdir().unwrap();
    let server = server(workspace.path());
    let generation = server.registry.lock().await.begin_turn(None);
    assert_eq!(
        server.interrupt_for_guest(generation).await,
        refused(InterruptRefusal::WrongOrigin)
    );
}
