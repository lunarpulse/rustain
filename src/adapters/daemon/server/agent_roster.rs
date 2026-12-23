//! Story 26.5 AC6 — the daemon's own agent roster on the existing attach surface.
//!
//! The roster is read from the daemon's registry (`AttachServer::node_tree`), never from the
//! attaching client's working directory or local registry. It is published, not polled: a
//! subagent capability event on the bus (a registration, a status or wait-reason change, a
//! deregistration) rebuilds it, and an unchanged roster is not sent again. The latest roster is
//! retained in the connection registry, so a trusted-local attachment registered later receives
//! it straight after its AttachAck, whatever else happens afterwards.
//!
//! Audience: trusted-local attachments only. The writer is sent the rows; a read-only mirror is
//! sent the counts and nothing it could act on or name (no row, id, label or reason). Peers get
//! nothing. No new frame variant: it is one more `DaemonFrame::Event` kind, like the channel
//! link state it follows.

use super::{AttachServer, ConnRegistry};
use crate::adapters::daemon::protocol::{AttachMode, ConnectionTier, DaemonFrame};
use crate::domain::events::{AppEvent, CapabilityEvent};
use crate::domain::models::subagent_view::{AgentRosterView, AgentRowView};
use crate::infrastructure::runtime::event_bus::{RawEvent, RawEventKind};

/// Whether `event` is a lifecycle or status change of a subagent node.
pub(super) fn is_roster_change(event: &AppEvent) -> bool {
    let AppEvent::CapabilityEvent(event) = event else {
        return false;
    };
    match event {
        CapabilityEvent::Registered { capability }
        | CapabilityEvent::Deregistered { capability } => capability.protocol == "subagent",
        CapabilityEvent::Updated { new, .. } => new.protocol == "subagent",
    }
}

/// The frame one attachment of `mode` is sent.
fn roster_frame(roster: &[AgentRowView], mode: AttachMode) -> DaemonFrame {
    let view = if mode == AttachMode::ReadWrite {
        AgentRosterView::for_writer(roster)
    } else {
        AgentRosterView::for_mirror(roster)
    };
    DaemonFrame::Event(RawEvent {
        conversation_id: None,
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        kind: RawEventKind::AgentRoster(view),
    })
}

impl ConnRegistry {
    /// Retain `roster` and send it to every trusted-local attachment, by mode. Returns the
    /// connections whose queue was full or closed (the caller drops them like any slow
    /// attachment). An unchanged roster sends nothing.
    pub(super) fn publish_agent_roster(&mut self, roster: Vec<AgentRowView>) -> Vec<u64> {
        if self.agent_roster == roster {
            return Vec::new();
        }
        let dead = self
            .conns
            .iter()
            .filter(|conn| conn.tier == ConnectionTier::TrustedLocal)
            .filter(|conn| conn.tx.try_send(roster_frame(&roster, conn.mode)).is_err())
            .map(|conn| conn.id)
            .collect();
        self.agent_roster = roster;
        dead
    }

    /// The late-attach snapshot: queue the retained roster to `conn_id` when it is a
    /// trusted-local attachment and the daemon supervises anything. Called under the registry
    /// lock that registered it, before its writer drains, so the frame lands right after the
    /// AttachAck and before any later fanout.
    pub(super) fn project_agent_roster_to(&self, conn_id: u64) {
        if self.agent_roster.is_empty() {
            return;
        }
        if let Some(conn) = self
            .conns
            .iter()
            .find(|conn| conn.id == conn_id && conn.tier == ConnectionTier::TrustedLocal)
        {
            // A fresh queue has room; a closed one is the reader's disconnect to handle.
            let _ = conn
                .tx
                .try_send(roster_frame(&self.agent_roster, conn.mode));
        }
    }
}

impl AttachServer {
    /// Rebuild the roster from the daemon's registry and publish it. The registry lock is held
    /// across the read, so two publications can never be retained out of order.
    pub(super) async fn publish_agent_roster(&self) {
        let dead = {
            let mut reg = self.registry.lock().await;
            let roster: Vec<AgentRowView> = self
                .node_tree
                .list()
                .await
                .iter()
                .map(|entry| entry.to_view())
                .collect();
            reg.publish_agent_roster(roster)
        };
        self.drop_dead(dead).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::Conn;
    use super::*;
    use crate::domain::models::subagent_view::OwnershipKind;
    use crate::domain::models::{AgentId, NodeState, WaitReason};
    use tokio::sync::{mpsc, watch};

    fn row(name: &str, status: NodeState) -> AgentRowView {
        AgentRowView {
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: name.to_owned(),
            spawned_at: 1,
            depth: 1,
            current_status: status,
            ownership: OwnershipKind::Owned,
            effective_model: String::new(),
            tools_summary: String::new(),
            tokens_in: 0,
            tokens_out: 0,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
            turns: 0,
            isolated: false,
            wait_reason: (status == NodeState::Waiting).then_some(WaitReason::AwaitingHumanInput),
        }
    }

    fn register(
        registry: &mut ConnRegistry,
        id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
    ) -> mpsc::Receiver<DaemonFrame> {
        let (tx, rx) = mpsc::channel(8);
        registry.conns.push(Conn {
            id,
            tx,
            terminal_tx: watch::channel(None).0,
            mode,
            tier,
            approval_ready: true,
        });
        rx
    }

    fn received(rx: &mut mpsc::Receiver<DaemonFrame>) -> Option<AgentRosterView> {
        match rx.try_recv().ok()? {
            DaemonFrame::Event(RawEvent {
                kind: RawEventKind::AgentRoster(view),
                ..
            }) => Some(view),
            other => panic!("unexpected frame {other:?}"),
        }
    }

    #[test]
    fn story26_5_the_writer_gets_rows_a_mirror_counts_and_a_peer_nothing() {
        let mut registry = ConnRegistry::default();
        let mut writer = register(
            &mut registry,
            1,
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
        );
        let mut mirror = register(
            &mut registry,
            2,
            AttachMode::ReadOnly,
            ConnectionTier::TrustedLocal,
        );
        let mut peer = register(&mut registry, 3, AttachMode::ReadOnly, ConnectionTier::Peer);
        let roster = vec![
            row("alpha", NodeState::Running),
            row("beta", NodeState::Waiting),
        ];
        assert!(registry.publish_agent_roster(roster.clone()).is_empty());
        let rows = received(&mut writer).expect("the writer is sent the roster");
        assert_eq!(
            rows.rows.expect("rows").len(),
            2,
            "the writer holds the rows"
        );
        let counts = received(&mut mirror).expect("the mirror is sent the counts");
        assert_eq!(
            (counts.counts.total, counts.counts.running, counts.rows),
            (2, 1, None),
            "a mirror holds counts and no row"
        );
        assert!(peer.try_recv().is_err(), "a peer is sent nothing");
    }

    #[test]
    fn story26_5_an_unchanged_roster_is_not_sent_again_and_a_change_is() {
        let mut registry = ConnRegistry::default();
        let mut writer = register(
            &mut registry,
            1,
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
        );
        let roster = vec![row("alpha", NodeState::Running)];
        registry.publish_agent_roster(roster.clone());
        assert!(received(&mut writer).is_some());
        registry.publish_agent_roster(roster.clone());
        assert!(writer.try_recv().is_err(), "coalesced: nothing changed");
        let mut changed = roster;
        changed[0].current_status = NodeState::Completed;
        registry.publish_agent_roster(changed);
        assert!(received(&mut writer).is_some());
        // Everyone leaves: the empty roster is a change too, so no row lingers on a client.
        registry.publish_agent_roster(Vec::new());
        let view = received(&mut writer).expect("the empty roster is sent");
        assert_eq!(view.counts.total, 0);
    }

    #[test]
    fn story26_5_a_late_attachment_is_sent_the_retained_roster_for_its_own_mode() {
        let mut registry = ConnRegistry::default();
        // Nothing supervised yet: a late attach is sent nothing.
        let mut early = register(
            &mut registry,
            1,
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
        );
        registry.project_agent_roster_to(1);
        assert!(early.try_recv().is_err());
        registry.publish_agent_roster(vec![row("alpha", NodeState::Running)]);
        let _ = received(&mut early);
        let mut late_mirror = register(
            &mut registry,
            2,
            AttachMode::ReadOnly,
            ConnectionTier::TrustedLocal,
        );
        let mut late_peer = register(&mut registry, 3, AttachMode::ReadOnly, ConnectionTier::Peer);
        registry.project_agent_roster_to(2);
        registry.project_agent_roster_to(3);
        let view = received(&mut late_mirror).expect("the retained roster");
        assert!(view.rows.is_none());
        assert_eq!(view.counts.total, 1);
        assert!(late_peer.try_recv().is_err());
    }

    #[test]
    fn story26_5_only_subagent_capability_events_rebuild_the_roster() {
        use crate::domain::models::TrustTier;
        use crate::domain::models::capability_id::CapabilityId;
        use crate::domain::models::capability_registry::RegisteredCapability;
        let capability = |protocol: &str| RegisteredCapability {
            trust: TrustTier::Verified,
            id: CapabilityId {
                protocol: protocol.into(),
                server: String::new(),
                tool: "x".into(),
            },
            protocol: protocol.into(),
            provider_id: protocol.into(),
            name: "x".into(),
            description: String::new(),
            input_schema: serde_json::Value::Null,
            parallel_safe: false,
        };
        let registered = |protocol: &str| {
            AppEvent::CapabilityEvent(CapabilityEvent::Registered {
                capability: capability(protocol),
            })
        };
        assert!(is_roster_change(&registered("subagent")));
        assert!(!is_roster_change(&registered("mcp")));
        assert!(is_roster_change(&AppEvent::CapabilityEvent(
            CapabilityEvent::Updated {
                id: capability("subagent").id,
                old: capability("subagent"),
                new: Box::new(capability("subagent")),
            }
        )));
        assert!(!is_roster_change(&AppEvent::SetPermissionMode(
            crate::domain::models::PermissionMode::Normal
        )));
    }
}
