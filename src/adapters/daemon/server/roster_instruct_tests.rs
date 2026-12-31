//! Story 26.5 (protocol 30): who may instruct a local child of the daemon, and that nothing is
//! handed to a child unless every check held at the moment of the effect.
//!
//! The children here are real registry nodes whose command channel the test reads: what the
//! child would receive is what arrives on it, never a recorder behind the handler.

use super::super::roster_projection::tests::{attach, bare_server};
use super::super::*;
use super::*;
use crate::domain::models::{CapabilityTokenId, Op};
use crate::infrastructure::subagent::{AgentHandle, MailboxBudget};

struct Child {
    id: AgentId,
    inbox: mpsc::Receiver<Op>,
}

fn handle(id: &AgentId) -> (AgentHandle, mpsc::Receiver<Op>) {
    let (commands, inbox) = mpsc::channel(4);
    let (status, _) = tokio::sync::watch::channel(NodeState::Created);
    let (_, metrics) = tokio::sync::watch::channel(crate::domain::models::AgentMetrics::default());
    (
        AgentHandle {
            agent_id: id.clone(),
            token: CapabilityTokenId::nil(),
            command_tx: commands,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            depth: 1,
            subagent_type: "worker".into(),
            spawned_at: 0,
            status,
            metrics,
            isolated: false,
            mailbox_budget: MailboxBudget::new(),
        },
        inbox,
    )
}

/// An owned child of the daemon, running.
async fn running_child(server: &AttachServer) -> Child {
    let id = AgentId::new();
    let (handle, inbox) = handle(&id);
    server
        .node_tree
        .register(id.clone(), AgentId::root(), handle)
        .await
        .unwrap();
    server
        .node_tree
        .try_set_state(&id, NodeState::Running)
        .await
        .unwrap();
    Child { id, inbox }
}

struct World {
    server: Arc<AttachServer>,
    conns: Vec<mpsc::Receiver<DaemonFrame>>,
    _dir: tempfile::TempDir,
}

/// A writer (connection 1, holding the lease), a mirror (2) and a peer (3).
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let conns = vec![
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
    World {
        server,
        conns,
        _dir: dir,
    }
}

fn say(text: &str) -> PrivateText {
    PrivateText::new(text)
}

fn refusal(outcome: InstructOutcome) -> String {
    match outcome {
        InstructOutcome::Refused { reason } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn story26_5_the_writers_instruction_reaches_that_child_and_only_it() {
    let world = world().await;
    let mut child = running_child(&world.server).await;
    let mut other = running_child(&world.server).await;
    let outcome = world
        .server
        .instruct_child(1, "c-1", &child.id, &say("check the cache first"))
        .await;
    assert_eq!(outcome, InstructOutcome::Accepted);
    let Some(Op::Deliver(delivery)) = child.inbox.try_recv().ok() else {
        panic!("the child's mailbox holds the instruction");
    };
    let header = &delivery.envelope.header;
    assert_eq!(delivery.envelope.body.content, "check the cache first");
    assert_eq!(header.sender, AgentId::local_operator());
    assert_eq!(header.recipient, child.id);
    assert_eq!(header.correlation_id.0, "c-1");
    assert!(header.verified_peer_id.is_none(), "never a peer's word");
    assert!(
        other.inbox.try_recv().is_err(),
        "a sibling was sent something"
    );
}

#[tokio::test]
async fn story26_5_a_mirror_a_peer_and_a_writer_that_lost_the_lease_send_nothing() {
    let world = world().await;
    let mut child = running_child(&world.server).await;
    for (conn, why) in [(2, NOT_WRITER_WORDS), (3, PEER_WORDS)] {
        let outcome = world
            .server
            .instruct_child(conn, "c-1", &child.id, &say("do it"))
            .await;
        assert_eq!(refusal(outcome), why, "connection {conn}");
    }
    // A connection nobody registered is refused the same way as a lost lease.
    let gone = world
        .server
        .instruct_child(9, "c-1", &child.id, &say("do it"))
        .await;
    assert_eq!(refusal(gone), NOT_WRITER_WORDS);
    world.server.lose_writer_lease_for_test(1);
    let lost = world
        .server
        .instruct_child(1, "c-2", &child.id, &say("do it"))
        .await;
    assert_eq!(refusal(lost), NOT_WRITER_WORDS);
    assert!(child.inbox.try_recv().is_err(), "an instruction was sent");
}

#[tokio::test]
async fn story26_5_an_unknown_settled_peer_or_idle_child_is_refused_in_words_and_sent_nothing() {
    let world = world().await;
    let tree = &world.server.node_tree;
    let unknown = AgentId::new();
    assert_eq!(
        refusal(
            world
                .server
                .instruct_child(1, "c", &unknown, &say("go"))
                .await
        ),
        UNKNOWN_WORDS
    );
    // A child that finished.
    let mut done = running_child(&world.server).await;
    tree.try_set_state(&done.id, NodeState::Completed)
        .await
        .unwrap();
    assert_eq!(
        refusal(
            world
                .server
                .instruct_child(1, "c", &done.id, &say("go"))
                .await
        ),
        SETTLED_WORDS
    );
    // A child that is alive but parked.
    let mut waiting = running_child(&world.server).await;
    tree.try_set_state(&waiting.id, NodeState::Waiting)
        .await
        .unwrap();
    assert_eq!(
        refusal(
            world
                .server
                .instruct_child(1, "c", &waiting.id, &say("go"))
                .await
        ),
        NOT_RUNNING_WORDS
    );
    // A paired peer's node, running: not this daemon's own.
    let peer = AgentId::new();
    let (peer_handle, mut peer_inbox) = handle(&peer);
    tree.register_peer(peer.clone(), peer_handle).await.unwrap();
    tree.try_set_state(&peer, NodeState::Running).await.unwrap();
    assert_eq!(
        refusal(world.server.instruct_child(1, "c", &peer, &say("go")).await),
        NOT_OWNED_WORDS
    );
    assert!(done.inbox.try_recv().is_err());
    assert!(waiting.inbox.try_recv().is_err());
    assert!(peer_inbox.try_recv().is_err());
}

#[tokio::test]
async fn story26_5_a_paired_peers_node_is_no_local_row_of_the_roster() {
    let world = world().await;
    let child = running_child(&world.server).await;
    let peer = AgentId::new();
    let (peer_handle, _peer_inbox) = handle(&peer);
    let tree = &world.server.node_tree;
    tree.register_peer(peer.clone(), peer_handle).await.unwrap();
    tree.try_set_state(&peer, NodeState::Running).await.unwrap();
    let facts = world.server.roster_children().await;
    let local: Vec<&AgentId> = facts
        .iter()
        .filter(|fact| fact.peer.is_none())
        .map(|fact| &fact.agent_id)
        .collect();
    assert_eq!(
        local,
        vec![&child.id],
        "only the owned child is a local fact"
    );
    let node = facts
        .iter()
        .find(|fact| fact.agent_id == peer)
        .expect("the node");
    assert!(node.peer.is_some(), "the peer's node is named as a peer's");
}

#[tokio::test]
async fn story26_5_an_empty_or_oversized_instruction_and_a_missing_correlation_are_refused() {
    let world = world().await;
    let mut child = running_child(&world.server).await;
    let long = "x".repeat(INSTRUCT_MAX_BYTES + 1);
    let fits = "x".repeat(INSTRUCT_MAX_BYTES);
    for (correlation, text) in [("c", "  \n\t"), ("c", long.as_str()), ("", "go")] {
        let outcome = world
            .server
            .instruct_child(1, correlation, &child.id, &say(text))
            .await;
        assert_eq!(refusal(outcome), BAD_TEXT_WORDS);
    }
    assert!(child.inbox.try_recv().is_err());
    // The bound is inclusive: the longest instruction is sent whole.
    let outcome = world
        .server
        .instruct_child(1, "c", &child.id, &say(&fits))
        .await;
    assert_eq!(outcome, InstructOutcome::Accepted);
    assert!(child.inbox.try_recv().is_ok());
}

#[tokio::test]
async fn story26_5_a_child_whose_mailbox_is_closed_is_told_it_did_not_take_it() {
    let world = world().await;
    let child = running_child(&world.server).await;
    drop(child.inbox);
    let outcome = world
        .server
        .instruct_child(1, "c", &child.id, &say("go"))
        .await;
    assert!(
        matches!(outcome, InstructOutcome::Refused { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn story26_5_the_frame_is_answered_to_its_own_connection_with_its_request_and_correlation() {
    let mut world = world().await;
    let mut child = running_child(&world.server).await;
    let frame = ClientFrame::InstructChild {
        request: 7,
        correlation: "c-7".to_owned(),
        agent_id: child.id.clone(),
        text: say("ship it"),
    };
    world
        .server
        .handle_client_frame_tiered(
            frame,
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
            1,
        )
        .await;
    let mut answer = None;
    while let Ok(frame) = world.conns[0].try_recv() {
        if let DaemonFrame::InstructResult {
            request,
            correlation,
            outcome,
        } = frame
        {
            answer = Some((request, correlation, outcome));
        }
    }
    assert_eq!(
        answer,
        Some((7, "c-7".to_owned(), InstructOutcome::Accepted)),
        "the answer names its request and correlation"
    );
    assert!(child.inbox.try_recv().is_ok());
    // The same frame from the mirror is answered to the mirror alone and sends nothing.
    let frame = ClientFrame::InstructChild {
        request: 8,
        correlation: "c-8".to_owned(),
        agent_id: child.id.clone(),
        text: say("ship it again"),
    };
    world
        .server
        .handle_client_frame_tiered(frame, AttachMode::ReadOnly, ConnectionTier::TrustedLocal, 2)
        .await;
    let mut answered = false;
    while let Ok(frame) = world.conns[1].try_recv() {
        if let DaemonFrame::InstructResult { outcome, .. } = frame {
            assert_eq!(refusal(outcome), NOT_WRITER_WORDS);
            answered = true;
        }
    }
    assert!(answered, "the mirror was told");
    assert!(child.inbox.try_recv().is_err(), "the mirror sent something");
    while let Ok(frame) = world.conns[0].try_recv() {
        assert!(
            !matches!(frame, DaemonFrame::InstructResult { .. }),
            "another connection's answer reached the writer"
        );
    }
}
