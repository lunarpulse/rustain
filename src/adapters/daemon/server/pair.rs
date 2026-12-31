//! The daemon's pairing front door for an attached writer (Story 26.2,
//! ADR-26-2-01 §5): "interactive votes require a writer-authorized decision context
//! at daemon dispatch".
//!
//! Every pairing frame is judged **here, at dispatch, on every frame**: the
//! connection must be same-host trusted-local *and* the current writer. A frame
//! from an observer, from a peer-tier connection, or from a connection that does
//! not hold the lease is refused before it reaches the pairing, so an observer
//! cannot vote by fabricating a frame and a queued command of a writer that has
//! since lost the lease finds the door shut (a lease is the connection; there is no
//! in-place demotion).
//!
//! The writer must also be **this host**: attach verifies possession of the key a
//! connection presented, not that it is this host's key, so dispatch and the words
//! compare the attached principal with the host's own identity (a same-user local
//! client that presented some other key is an observer here).
//!
//! The words go to the writer only. Observers learn a single bit, *a pairing waits
//! for the writer* (`DaemonFrame::PairNotice`), and a peer-tier connection learns
//! nothing. A pairing outlives the surface that opened it: Esc is *Later*, and a
//! writer that attaches afterwards is shown the state again.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};

use super::{AttachServer, ConnRegistry};
use crate::adapters::daemon::protocol::{
    AttachMode, ConnectionTier, DaemonFrame, PairAction, ProtocolError,
};
use crate::domain::models::{PairEnding, PairStage, PairView, PeerId};

/// How long a finished pairing stays the snapshot a late attach is shown.
const FINAL_VIEW_KEPT: Duration = Duration::from_secs(120);

/// The daemon's view of the pairing of its host.
pub trait PairPort: Send + Sync {
    /// Read a pasted link; start presenting it.
    fn open(&self, token: &str, talk: bool) -> Result<(), PairEnding>;
    /// The person's answer. `decision` is the token of the comparison it answers.
    /// `false` when there is nothing to answer.
    fn command(&self, yes: bool, decision: u64) -> bool;
    /// *The words match, and allow conversation with this peer*: a yes that is also the
    /// writer's explicit opt-in. A port that cannot record one answers as a plain yes would
    /// not: it refuses, so a talk-yes is never silently taken for a plain one.
    fn command_talk(&self, _decision: u64) -> bool {
        false
    }
    /// The identity of the current pairing: a timer or queued act of an earlier one
    /// can tell it is not talking about this one.
    fn generation(&self) -> Option<u64>;
    /// The current view.
    fn view(&self) -> Option<PairView>;
    /// A receiver for changes.
    fn subscribe(&self) -> Option<watch::Receiver<PairView>>;
    /// Forget the pairing `generation` if it is finished and still the current one.
    /// Whether anything was forgotten.
    fn clear_if_final(&self, generation: u64) -> bool;
    /// This host's own identity: the one principal that may drive a pairing or be
    /// shown its words. `None` (the identity cannot be loaded) denies everyone: an
    /// unknown host is never "any".
    fn principal(&self) -> Option<PeerId>;
}

/// The notice an observer is given: whether a pairing is waiting, nothing else.
fn waiting(view: Option<&PairView>) -> bool {
    view.is_some_and(|view| !view.is_final())
}

impl ConnRegistry {
    /// Remember `view` as the late-attach snapshot and send it: the writer gets the
    /// view, every other same-host attachment gets the single-bit notice, a
    /// peer-tier attachment gets nothing.
    pub(super) fn fanout_pair(
        &mut self,
        view: Option<&PairView>,
        host: Option<&PeerId>,
    ) -> Vec<u64> {
        self.pair = view.cloned();
        let mut dead = Vec::new();
        for conn in self
            .conns
            .iter()
            .filter(|conn| conn.tier == ConnectionTier::TrustedLocal)
        {
            let frame = if self.is_host_writer(conn, host) {
                DaemonFrame::PairState {
                    view: view.cloned(),
                }
            } else {
                DaemonFrame::PairNotice {
                    waiting: waiting(view),
                }
            };
            if conn.tx.try_send(frame).is_err() {
                dead.push(conn.id);
            }
        }
        dead
    }

    /// The late-attach snapshot for one new connection (called under the lock that
    /// registered it, so it lands right after the `AttachAck`).
    pub(super) fn project_pair_to(&self, conn_id: u64, host: Option<&PeerId>) {
        let Some(view) = &self.pair else { return };
        if let Some(conn) = self
            .conns
            .iter()
            .find(|conn| conn.id == conn_id && conn.tier == ConnectionTier::TrustedLocal)
        {
            let _ = conn.tx.try_send(if self.is_host_writer(conn, host) {
                DaemonFrame::PairState {
                    view: Some(view.clone()),
                }
            } else {
                DaemonFrame::PairNotice {
                    waiting: waiting(Some(view)),
                }
            });
        }
    }

    /// Whether `conn` is the registered writer **and** proved this host's own key.
    fn is_host_writer(&self, conn: &super::Conn, host: Option<&PeerId>) -> bool {
        conn.mode == AttachMode::ReadWrite
            && conn.tier == ConnectionTier::TrustedLocal
            && host.is_some()
            && self.principals.get(&conn.id) == host
    }
}

fn refused_view(ending: PairEnding) -> PairView {
    PairView {
        issuer: false,
        relay: String::new(),
        peer: None,
        stage: PairStage::Ended(ending),
    }
}

/// Fan `view` out and drop the connections whose queue could not take it.
async fn publish(registry: &Mutex<ConnRegistry>, view: Option<&PairView>, host: Option<&PeerId>) {
    let mut registry = registry.lock().await;
    for id in registry.fanout_pair(view, host) {
        registry.remove(id);
    }
}

impl AttachServer {
    /// Hand the daemon the pairing of its host. Once.
    pub fn set_pair_port(&self, port: Arc<dyn PairPort>) -> bool {
        self.pair_port.set(port).is_ok()
    }

    /// Answer the connection that asked: straight onto its own queue.
    async fn pair_reply(&self, conn_id: u64, frame: DaemonFrame) {
        let registry = self.registry.lock().await;
        if let Some(conn) = registry.conns.iter().find(|conn| conn.id == conn_id) {
            let _ = conn.tx.try_send(frame);
        }
    }

    /// Serve one pairing frame. The authority is decided first and every time.
    pub(super) async fn pair_frame(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: PairAction,
    ) {
        if tier != ConnectionTier::TrustedLocal {
            self.pair_reply(
                conn_id,
                DaemonFrame::Error(ProtocolError::PeerVerification(
                    "pairing is same-host trusted-local only".to_owned(),
                )),
            )
            .await;
            return;
        }
        if mode != AttachMode::ReadWrite {
            self.pair_reply(conn_id, DaemonFrame::Error(ProtocolError::ReadOnly))
                .await;
            return;
        }
        // The connection must still be the registered writer **now** (a former writer
        // whose registration was dropped keeps the mode it attached with, and that is
        // not authority) and, once a pairing exists to serve, must have proved this
        // host's own identity.
        let host = self.pair_port.get().and_then(|port| port.principal());
        let (registered, is_host) = {
            let registry = self.registry.lock().await;
            let conn = registry.conns.iter().find(|conn| {
                conn.id == conn_id
                    && conn.mode == AttachMode::ReadWrite
                    && conn.tier == ConnectionTier::TrustedLocal
            });
            (
                conn.is_some(),
                conn.is_some_and(|conn| registry.is_host_writer(conn, host.as_ref())),
            )
        };
        if !registered {
            self.pair_reply(conn_id, DaemonFrame::Error(ProtocolError::ReadOnly))
                .await;
            return;
        }
        if self.pair_port.get().is_some() && !is_host {
            self.pair_reply(
                conn_id,
                DaemonFrame::Error(ProtocolError::PeerVerification(
                    "pairing is for this host's own identity only. Nothing was done.".to_owned(),
                )),
            )
            .await;
            return;
        }
        let Some(port) = self.pair_port.get() else {
            let view = refused_view(PairEnding::Failed {
                detail: "This build cannot pair: it needs Linux and the relay-server and p2p \
                         features."
                    .to_owned(),
            });
            self.pair_reply(conn_id, DaemonFrame::PairState { view: Some(view) })
                .await;
            return;
        };
        match action {
            PairAction::Open { link, talk } => match port.open(link.expose(), talk) {
                Ok(()) => self.spawn_pair_pump(port),
                Err(ending) => {
                    self.pair_reply(
                        conn_id,
                        DaemonFrame::PairState {
                            view: Some(refused_view(ending)),
                        },
                    )
                    .await;
                }
            },
            PairAction::Vote { yes, decision } => {
                if !port.command(yes, decision) {
                    self.pair_reply(conn_id, DaemonFrame::PairState { view: port.view() })
                        .await;
                }
            }
            PairAction::VoteTalk { decision } => {
                if !port.command_talk(decision) {
                    self.pair_reply(conn_id, DaemonFrame::PairState { view: port.view() })
                        .await;
                }
            }
            PairAction::Sync => {
                self.pair_reply(conn_id, DaemonFrame::PairState { view: port.view() })
                    .await;
            }
        }
    }

    /// Publish the pairing's changes until it is final, then keep the last view for a
    /// while and forget it.
    pub(in crate::adapters::daemon) fn spawn_pair_pump(&self, port: &Arc<dyn PairPort>) {
        let (Some(mut changes), Some(generation)) = (port.subscribe(), port.generation()) else {
            return;
        };
        let registry = Arc::clone(&self.registry);
        let port = Arc::clone(port);
        tokio::spawn(async move {
            loop {
                let view = changes.borrow_and_update().clone();
                publish(&registry, Some(&view), port.principal().as_ref()).await;
                if view.is_final() {
                    break;
                }
                if changes.changed().await.is_err() {
                    break;
                }
            }
            tokio::time::sleep(FINAL_VIEW_KEPT).await;
            // Only the pairing this pump belongs to is retired: a newer pairing
            // started meanwhile keeps its card, its observer bit and its receipt.
            if port.clear_if_final(generation) {
                publish(&registry, None, port.principal().as_ref()).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::daemon::protocol::{ClientFrame, PairSecret};
    use crate::domain::models::PairReceipt;
    use tokio::sync::mpsc;

    fn conn(
        id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
    ) -> (super::super::Conn, mpsc::Receiver<DaemonFrame>) {
        let (tx, rx) = mpsc::channel(8);
        let (terminal_tx, _) = watch::channel(None);
        (
            super::super::Conn {
                id,
                tx,
                terminal_tx,
                mode,
                tier,
                approval_ready: false,
            },
            rx,
        )
    }

    fn host_id(seed: u8) -> PeerId {
        PeerId::from_public_key(
            &ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .to_bytes(),
        )
        .expect("peer id")
    }

    fn comparing() -> PairView {
        PairView {
            issuer: false,
            relay: "relay.example".into(),
            peer: Some("agent-1a2b3c4d".into()),
            stage: PairStage::Comparing {
                words: ["amber".into(), "fox".into(), "river".into()],
                expires_in_secs: Some(500),
                voted: false,
                decision: 7,
            },
        }
    }

    /// The words go to the writer only; an observer is told one bit and a peer-tier
    /// connection nothing; a late writer is shown the state after its attach.
    #[test]
    fn the_words_reach_the_writer_and_an_observer_learns_one_bit() {
        let mut registry = ConnRegistry::default();
        let (writer, mut writer_rx) = conn(1, AttachMode::ReadWrite, ConnectionTier::TrustedLocal);
        let (observer, mut observer_rx) =
            conn(2, AttachMode::ReadOnly, ConnectionTier::TrustedLocal);
        let (stranger, mut stranger_rx) = conn(3, AttachMode::ReadOnly, ConnectionTier::Peer);
        registry.conns = vec![writer, observer, stranger];
        let host = host_id(9);
        registry.principals.insert(1, host.clone());
        assert!(
            registry
                .fanout_pair(Some(&comparing()), Some(&host))
                .is_empty()
        );
        match writer_rx.try_recv() {
            Ok(DaemonFrame::PairState { view: Some(view) }) => {
                assert!(matches!(view.stage, PairStage::Comparing { .. }));
            }
            other => panic!("the writer sees the view: {other:?}"),
        }
        assert!(matches!(
            observer_rx.try_recv(),
            Ok(DaemonFrame::PairNotice { waiting: true })
        ));
        let notice =
            serde_json::to_string(&DaemonFrame::PairNotice { waiting: true }).expect("json");
        assert!(
            !notice.contains("amber") && !notice.contains("agent-"),
            "{notice}"
        );
        assert!(
            stranger_rx.try_recv().is_err(),
            "a peer-tier connection learns nothing"
        );

        // A finished pairing is no longer "waiting".
        let done = PairView {
            stage: PairStage::Paired(PairReceipt {
                alias: "agent-1a2b3c4d".into(),
                relay: "relay.example".into(),
                rtt_ms: 5,
                words: ["amber".into(), "fox".into(), "river".into()],
                peer_key: "peer-key".into(),
                proved_relay: "https://relay.example/".into(),
                generation: 1,
                conversation: None,
            }),
            ..comparing()
        };
        registry.fanout_pair(Some(&done), Some(&host));
        let _ = writer_rx.try_recv();
        assert!(matches!(
            observer_rx.try_recv(),
            Ok(DaemonFrame::PairNotice { waiting: false })
        ));

        // The late attach snapshot follows the same audience rule.
        registry.fanout_pair(Some(&comparing()), Some(&host));
        let (late, mut late_rx) = conn(4, AttachMode::ReadWrite, ConnectionTier::TrustedLocal);
        registry.conns.push(late);
        registry.principals.insert(4, host.clone());
        registry.project_pair_to(4, Some(&host));
        assert!(matches!(
            late_rx.try_recv(),
            Ok(DaemonFrame::PairState { view: Some(_) })
        ));
    }

    /// RR-262-35: attach verifies possession of the key a connection *presented*, not
    /// that it is this host's key. A writer that presented another key is not shown
    /// the words (it gets the one-bit notice), live or by the late-attach snapshot,
    /// and a connection with no recorded principal is not the host either.
    #[test]
    fn the_words_go_only_to_the_writer_that_proved_the_hosts_own_key() {
        let mut registry = ConnRegistry::default();
        let (host_writer, mut host_rx) =
            conn(1, AttachMode::ReadWrite, ConnectionTier::TrustedLocal);
        registry.conns = vec![host_writer];
        let host = host_id(9);
        registry.principals.insert(1, host.clone());
        registry.fanout_pair(Some(&comparing()), Some(&host));
        assert!(
            matches!(
                host_rx.try_recv(),
                Ok(DaemonFrame::PairState { view: Some(_) })
            ),
            "control: the host's own writer sees the words"
        );
        // A same-user client that presented another key and holds the lease.
        let (other, mut other_rx) = conn(2, AttachMode::ReadWrite, ConnectionTier::TrustedLocal);
        let (unknown, mut unknown_rx) =
            conn(3, AttachMode::ReadWrite, ConnectionTier::TrustedLocal);
        registry.conns.extend([other, unknown]);
        registry.principals.insert(2, host_id(4));
        registry.fanout_pair(Some(&comparing()), Some(&host));
        for rx in [&mut other_rx, &mut unknown_rx] {
            assert!(
                matches!(rx.try_recv(), Ok(DaemonFrame::PairNotice { waiting: true })),
                "a writer that is not this host gets one bit, never the words"
            );
        }
        registry.project_pair_to(2, Some(&host));
        assert!(matches!(
            other_rx.try_recv(),
            Ok(DaemonFrame::PairNotice { waiting: true })
        ));
        // An unknown host identity serves nobody.
        registry.fanout_pair(Some(&comparing()), None);
        assert!(matches!(
            host_rx.try_recv(),
            Ok(DaemonFrame::PairState { .. })
        ));
        assert!(matches!(
            host_rx.try_recv(),
            Ok(DaemonFrame::PairNotice { waiting: true })
        ));
    }

    /// The link is a bearer secret: no `Debug` of a frame, a panic message or a log
    /// line can carry it.
    #[test]
    fn a_pasted_link_never_shows_in_a_frames_debug_output() {
        let frame = ClientFrame::Pair {
            action: PairAction::Open {
                link: PairSecret::new("rustain-pair-v1.SECRETSENTINEL".to_owned()),
                talk: false,
            },
        };
        let text = format!("{frame:?}");
        assert!(!text.contains("SECRETSENTINEL"), "{text}");
        assert!(text.contains("********"));
    }
}
