//! A running local child for the native terminal witnesses of Story 26.5 (protocol 30).
//!
//! The daemon launches no child agents of its own, so a witness of "the operator instructs a
//! child of the daemon" has no child to instruct. `RUSTAIN_TEST_ARM_ROSTER_CHILD=<file>` (a
//! test build only: `test-instrumentation`) registers one real owned, running node in the
//! daemon's own registry and serves its mailbox: every operator instruction that reaches it is
//! appended to `<file>` as one line, which is the child seeing it; an instruction that is exactly
//! `finish` also ends the child (completed), so a witness can see a settled child. Nothing else is simulated: the
//! roster row, the open page, the authority checks and the hand-over are the production ones.
//! `RUSTAIN_TEST_ARM_ROSTER_CHILD_PEER=<name>` registers a second, running node that is a paired
//! peer's, so a witness can show it is refused.

use std::io::Write as _;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::adapters::daemon::server::AttachServer;
use crate::domain::models::{AgentId, AgentMetrics, CapabilityTokenId, NodeState, Op};
use crate::infrastructure::subagent::{AgentHandle, MailboxBudget};

fn handle(
    id: &AgentId,
    name: &str,
) -> (
    AgentHandle,
    mpsc::Receiver<Op>,
    CancellationToken,
    MailboxBudget,
) {
    let (command_tx, command_rx) = mpsc::channel(8);
    let (status, _) = watch::channel(NodeState::Created);
    let (_, metrics) = watch::channel(AgentMetrics::default());
    let cancel = CancellationToken::new();
    let budget = MailboxBudget::new();
    (
        AgentHandle {
            isolated: false,
            agent_id: id.clone(),
            token: CapabilityTokenId::nil(),
            command_tx,
            cancel_token: cancel.clone(),
            depth: 1,
            subagent_type: name.into(),
            spawned_at: chrono::Utc::now().timestamp_millis(),
            status,
            metrics,
            mailbox_budget: budget.clone(),
        },
        command_rx,
        cancel,
        budget,
    )
}

/// Register what the environment names, if anything.
pub(super) async fn arm(server: &Arc<AttachServer>) -> Result<()> {
    let tree = server.node_tree();
    if let Some(name) =
        crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_ARM_ROSTER_CHILD_PEER")
    {
        let id = AgentId::new();
        let (handle, mut rx, cancel, _) = handle(&id, &name);
        tree.register_peer(id.clone(), handle)
            .await
            .map_err(|error| anyhow::anyhow!("registering the peer test node: {error}"))?;
        tree.set_state(&id, NodeState::Running).await;
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = async { while rx.recv().await.is_some() {} } => {}
            }
        });
    }
    let Some(file) = crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_ARM_ROSTER_CHILD")
    else {
        return Ok(());
    };
    let id = AgentId::new();
    let (handle, mut rx, cancel, budget) = handle(&id, "test-worker");
    tree.register(id.clone(), AgentId::root(), handle)
        .await
        .map_err(|error| anyhow::anyhow!("registering the test child: {error}"))?;
    tree.set_state(&id, NodeState::Running).await;
    let node = id.clone();
    tokio::spawn(async move {
        loop {
            let op = tokio::select! {
                () = cancel.cancelled() => return,
                op = rx.recv() => op,
            };
            match op {
                Some(Op::Deliver(delivery)) => {
                    budget.release();
                    let line = delivery.envelope.body.content.replace('\n', "\\n");
                    if let Ok(mut out) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&file)
                    {
                        let _ = writeln!(out, "instruction: {line}");
                    }
                    if line == "finish" {
                        tree.set_state(&node, NodeState::Completed).await;
                        return;
                    }
                }
                Some(_) => {}
                None => return,
            }
        }
    });
    Ok(())
}
