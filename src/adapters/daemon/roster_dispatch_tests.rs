//! One peer that does not answer must not hold up another: each peer's frames go out in its
//! own task, and a silent peer is left alone for a while. Time is tokio's paused clock; the
//! host's own reading is a `Tick` the test moves.

use std::os::unix::fs::PermissionsExt as _;

use super::*;
use crate::adapters::daemon::roster_status::ConfigGround;
use crate::adapters::rap::{StatusRefusal, StatusSession};
use crate::adapters::share::clock::Tick;

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&[seed; 32]).unwrap()
}

fn at(seconds: u64) -> Tick {
    Tick::at([9; 16], seconds * 1_000_000_000)
}

struct Clock;

impl ShareClock for Clock {
    fn now(&self) -> Tick {
        at(0)
    }
}

/// Answers every peer except `silent`, which never answers.
struct Wire {
    silent: PeerId,
    sent: Mutex<Vec<PeerId>>,
}

impl Wire {
    fn sent_to(&self, peer: &PeerId) -> usize {
        self.sent.lock().iter().filter(|to| *to == peer).count()
    }
}

#[async_trait]
impl StatusWire for Wire {
    async fn send(&self, to: &PeerId, _op: StatusOp) -> Option<StatusReply> {
        self.sent.lock().push(to.clone());
        if *to == self.silent {
            std::future::pending::<()>().await;
        }
        Some(StatusReply::Refused(StatusRefusal::Off))
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_does_not_answer_holds_up_no_other_peer_and_is_left_alone_for_a_while() {
    let (slow, fast) = (peer(1), peer(2));
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[[roster_status.collect]]\npeer = \"{}\"\nsession = \"srv\"\n\
             [[roster_status.collect]]\npeer = \"{}\"\nsession = \"srv\"\n",
            slow.as_str(),
            fast.as_str()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
    let paired = [slow.clone(), fast.clone()];
    let host = Arc::new(StatusHost::new(Arc::new(ConfigGround::new(
        config,
        move |peer: &PeerId| paired.contains(peer),
    ))));
    let wire = Arc::new(Wire {
        silent: slow.clone(),
        sent: Mutex::new(Vec::new()),
    });
    let dispatcher = Dispatcher::new(
        Arc::clone(&host),
        wire.clone(),
        Arc::new(Clock),
        tokio_util::sync::CancellationToken::new(),
    );
    let _ = StatusSession::parse("srv").unwrap();

    // One pass: both peers are owed a subscription. The slow peer is first in the list.
    let started = tokio::time::Instant::now();
    dispatcher.dispatch(host.due(at(1)));
    // The fast peer's delivery ends (its snapshot is stored on a blocking thread) while the
    // slow one is still being waited for.
    dispatcher.quiet(&fast).await;
    assert_eq!(
        wire.sent_to(&fast),
        1,
        "the fast peer was served while the slow one is still being waited for"
    );
    assert_eq!(wire.sent_to(&slow), 1);
    assert!(
        started.elapsed() < DELIVER_WITHIN,
        "the pass did not wait on the silent peer"
    );

    // The slow peer's delivery times out; it is then left alone while the fast one is renewed.
    tokio::time::advance(DELIVER_WITHIN + Duration::from_secs(1)).await;
    dispatcher.quiet(&slow).await;
    dispatcher.dispatch(host.due(at(12)));
    dispatcher.quiet(&fast).await;
    assert_eq!(wire.sent_to(&fast), 2, "the fast peer is renewed on time");
    assert_eq!(
        wire.sent_to(&slow),
        1,
        "a peer that did not answer is not asked again at once"
    );

    // Once its quiet time has passed it is tried again.
    tokio::time::advance(SILENT_FOR).await;
    dispatcher.dispatch(host.due(at(45)));
    // Bounded, so a second frame that never comes fails below instead of hanging.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while wire.sent_to(&slow) < 2 && std::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert_eq!(wire.sent_to(&slow), 2);
}

// ---- two hosts over real iroh ----------------------------------------------------------------

mod over_iroh {
    use std::collections::HashMap;

    use arc_swap::ArcSwap;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;
    use crate::adapters::daemon::roster_status::{Standing, StatusService};
    use crate::adapters::iroh::{IrohPeerIngress, IrohPeerTransport};
    use crate::adapters::rap::{
        AgentSigner, FeedLanes, StatusDoor, StatusLane, StatusReason, StatusState, StatusSummary,
        VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler,
    };
    use crate::adapters::share::clock::BoottimeClock;
    use crate::domain::models::{AgentId, AgentMessage, RelayMode};
    use crate::domain::ports::PeerTransport as _;
    use crate::domain::ports::{
        AgentMessageBus, PeerDeliveryRecord, PeerInteractionRecorder, RelationshipDeliveryPolicy,
        TransportRefusalRecord,
    };
    use crate::infrastructure::subagent::{LocalMessageBus, NodeTree};

    struct Consumer;

    #[async_trait]
    impl VerifiedPeerConsumer for Consumer {
        async fn consent(
            &self,
            _: &AgentId,
            _: &AgentMessage,
            _: &PeerId,
        ) -> Result<VerifiedPeerConsent, String> {
            Ok(VerifiedPeerConsent::Accept)
        }

        async fn ingest(&self, _: &AgentId, _: AgentMessage, _: &PeerId) -> Result<(), String> {
            Ok(())
        }
    }

    struct Recorder;

    #[async_trait]
    impl PeerInteractionRecorder for Recorder {
        async fn record_peer_delivery(&self, _: PeerDeliveryRecord) -> Result<(), String> {
            Ok(())
        }

        async fn record_transport_refusal(&self, _: TransportRefusalRecord) -> Result<(), String> {
            Ok(())
        }
    }

    fn key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    /// One running daemon-side host: a transport, an ingress that serves status, and the
    /// dispatcher that sends what the status host owes.
    struct Host {
        id: PeerId,
        transport: Arc<IrohPeerTransport>,
        status: Arc<StatusHost>,
        dispatcher: Dispatcher,
        shutdown: tokio_util::sync::CancellationToken,
        _dir: tempfile::TempDir,
        _domain: tokio::sync::mpsc::UnboundedReceiver<crate::domain::events::AppEvent>,
    }

    async fn boot(seed: u8, other: u8, grant: &str) -> Host {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_path_buf();
        // The ingress admits only the other host (its pinned key).
        let x = URL_SAFE_NO_PAD.encode(key(other).verifying_key().to_bytes());
        let allowlist = crate::infrastructure::paths::workspace_p2p_config_path(&workspace);
        std::fs::create_dir_all(allowlist.parent().unwrap()).unwrap();
        std::fs::write(
            allowlist,
            format!(
                r#"{{"listen":true,"agents":{{"peer":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}}}}}"#
            ),
        )
        .unwrap();
        let signer = AgentSigner::from_signing_key(key(seed));
        let id = signer.identity().peer_id.clone();
        let other_id = AgentSigner::from_signing_key(key(other))
            .identity()
            .peer_id
            .clone();
        let config = workspace.join("config.toml");
        std::fs::write(&config, grant.replace("{peer}", other_id.as_str())).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        let paired = other_id.clone();
        let status = Arc::new(StatusHost::new(Arc::new(ConfigGround::new(
            config,
            move |peer: &PeerId| *peer == paired,
        ))));
        let transport = Arc::new(
            IrohPeerTransport::bind(key(seed).to_bytes(), HashMap::new(), &RelayMode::Disabled)
                .await
                .expect("bind"),
        );
        let (domain_tx, domain) = tokio::sync::mpsc::unbounded_channel();
        let node_tree = NodeTree::new();
        let bus = Arc::new(LocalMessageBus::new(
            node_tree.clone(),
            Arc::new(RelationshipDeliveryPolicy),
        )) as Arc<dyn AgentMessageBus>;
        let handler = Arc::new(VerifiedPeerFrameHandler::new(
            node_tree,
            Arc::new(ArcSwap::from_pointee(bus)),
            domain_tx,
            Arc::new(Consumer),
            Arc::new(Recorder),
        ));
        let ingress = Arc::new(
            IrohPeerIngress::new(Arc::clone(&transport), handler, workspace).expect("ingress"),
        );
        let clock: Arc<dyn ShareClock> = Arc::new(BoottimeClock);
        let door: Arc<dyn StatusDoor> =
            Arc::new(StatusService::new(Arc::clone(&status), Arc::clone(&clock)));
        assert!(ingress.bind_status(id.clone(), door));
        let shutdown = tokio_util::sync::CancellationToken::new();
        tokio::spawn(Arc::clone(&ingress).run(shutdown.clone()));
        let lane = StatusLane::new(
            signer,
            Arc::clone(&transport) as Arc<dyn crate::domain::ports::PeerTransport>,
            Arc::new(|| {
                crate::domain::clock::Clock::wall_now_ms(
                    &crate::domain::clock::SystemClock::default(),
                )
            }),
            Arc::new(FeedLanes::default()),
        );
        let dispatcher =
            Dispatcher::new(Arc::clone(&status), Arc::new(lane), clock, shutdown.clone());
        Host {
            id,
            transport,
            status,
            dispatcher,
            shutdown,
            _dir: dir,
            _domain: domain,
        }
    }

    fn now() -> Tick {
        BoottimeClock.now()
    }

    #[tokio::test]
    async fn two_hosts_follow_a_session_and_its_price_over_real_iroh_when_both_allow_it() {
        let session = StatusSession::parse("srv").unwrap();
        let reporter = boot(
            7,
            9,
            "[[roster_status.report]]\npeer = \"{peer}\"\nsession = \"srv\"\ncost = true\n",
        )
        .await;
        let collector = boot(
            9,
            7,
            "[[roster_status.collect]]\npeer = \"{peer}\"\nsession = \"srv\"\ncost = true\n",
        )
        .await;
        for (from, to) in [(&reporter, &collector), (&collector, &reporter)] {
            let address = to.transport.local_address().expect("an address");
            from.transport
                .stage_route(&to.id, &address)
                .await
                .expect("route");
        }
        let summary = |state, reason, spend| StatusSummary {
            state,
            reason,
            spend,
            allowance: None,
        };
        let rows = |host: &Host| host.status.rows(now());

        // The collector subscribes; the reporter answers with its current state and price.
        reporter.status.publish(
            session.clone(),
            1,
            summary(StatusState::Working, None, Some(420_000)),
        );
        collector.dispatcher.dispatch(collector.status.due(now()));
        collector.dispatcher.idle().await;
        let held = rows(&collector);
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(
            held[0].standing,
            Standing::Live(summary(StatusState::Working, None, Some(420_000)))
        );

        // The session blocks; the reporter's report crosses back to the collector.
        reporter.status.publish(
            session.clone(),
            1,
            summary(
                StatusState::Blocked,
                Some(StatusReason::Permission),
                Some(500_000),
            ),
        );
        reporter.dispatcher.dispatch(reporter.status.due(now()));
        reporter.dispatcher.idle().await;
        assert_eq!(
            rows(&collector)[0].standing,
            Standing::Live(summary(
                StatusState::Blocked,
                Some(StatusReason::Permission),
                Some(500_000)
            ))
        );

        reporter.shutdown.cancel();
        collector.shutdown.cancel();
        let _ = reporter.transport.shutdown().await;
        let _ = collector.transport.shutdown().await;
    }
}
