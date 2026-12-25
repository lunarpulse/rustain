//! Story 26.7 slice 3: the run's closed relay, cut and restored.
//!
//! A real launcher (`try-run-harness`) hosts an `OwnedRun` of two actors whose daemons bind
//! their peer endpoints at start. This test admits the actors' own identities through the
//! run's real registrar and publisher (the ceremony of story 26.2, signed with the keys the
//! daemons hold), then drives the relay through the launcher's stdin: `CUT` and `RESTORE`.
//! Everything is observed from outside the daemons, in `/proc` and on the wire:
//!
//! * once admitted, each daemon holds an established session with the relay; a third key is
//!   refused and the run's refusal sink names it;
//! * the actors' daemons hold only loopback sockets, none aimed at a default discovery
//!   port (the actor half of the witness slice 2 could not make), while served, while cut
//!   (when a daemon that could reach another relay, or a direct path, would try) and after
//!   a restore;
//! * while the relay is cut its port is closed, both sessions end, the daemons keep running
//!   and the admission file is unchanged;
//! * a restore on a port someone else took refuses with one sentence and moves nothing;
//! * after a restore both daemons hold the same established session for two seconds with no
//!   refusal line naming either of them (so the restored relay admits the pair, not merely
//!   accepts a connection), the admission file is unchanged, and a third key is refused
//!   again, with a sink line naming it.
//!
//! An actor holds no UDP socket: a joined endpoint has no IP transport, and `/proc/net/udp`
//! shows no peer for an unconnected socket, so a datagram to a default port could not be
//! seen any other way.
//!
//! What this cannot show yet is a message between the two daemons: that needs the pairing
//! hand-off and the conversation path (slices 4a to 4d). Plan mutant M1 (keep the IP
//! transport on a forced bind) shows as a UDP or non-loopback socket of an actor; M2
//! (default relay on reconnect) is owed to that message witness. A restore on other ports
//! fails the carried-on-the-same-port samples; one that widens admission fails the file and
//! third-key checks.

#[cfg(all(
    target_os = "linux",
    feature = "relay-server",
    feature = "p2p",
    feature = "p2p-test-utils"
))]
mod route {
    use std::collections::HashMap;
    use std::os::fd::IntoRawFd as _;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use ed25519_dalek::SigningKey;
    use ed25519_dalek::pkcs8::DecodePrivateKey as _;
    use rustain::adapters::cli::relay::pair_local::activate;
    use rustain::adapters::iroh::{IrohPeerTransport, RunScope};
    use rustain::adapters::pair_client::{PairApi, derive, fresh_contribution, public_key};
    use rustain::adapters::pair_rendezvous::Rendezvous;
    use rustain::adapters::pair_wire::Publication;
    use rustain::domain::models::{PeerId, RelayMode};
    use rustain::domain::services::pairing::Role;

    use crate::data_root_parent;
    use crate::try_run_support::{Launcher, RUSTAIN, alive, inet_sockets, wait_until};

    /// The discovery ports every relay client built from a URL probes by default.
    const DEFAULT_DISCOVERY_PORTS: [u16; 2] = [7842, 3478];

    /// The launcher for this test: a minimal environment, and both daemons binding their
    /// peer endpoints at start.
    fn launch(root: &Path) -> Launcher {
        let env = [
            ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
            ("TRY_HARNESS_LISTEN".to_owned(), "1".to_owned()),
        ];
        Launcher::spawn_with(&env, root, RUSTAIN, &["hq", "srv"], "srv", 120)
    }

    // ─── observing ──────────────────────────────────────────────────────────

    /// Whether the process holds an established TCP session with the relay's port.
    fn carried(pid: u32, relay_port: u16) -> bool {
        inet_sockets(pid)
            .iter()
            .any(|socket| socket.tcp && socket.established && socket.remote_port == relay_port)
    }

    /// The local port of the established session a process holds with the relay.
    fn session(pid: u32, relay_port: u16) -> Option<u16> {
        inet_sockets(pid)
            .iter()
            .find(|socket| socket.tcp && socket.established && socket.remote_port == relay_port)
            .map(|socket| socket.local_port)
    }

    /// Every socket of every process is on loopback and none is aimed at (or bound on) a
    /// default discovery port.
    fn assert_confined(pids: &[u32], when: &str) {
        for pid in pids {
            for socket in inet_sockets(*pid) {
                assert!(
                    socket.local_loopback && socket.remote_loopback,
                    "{when}: pid {pid} holds a socket that is not on loopback"
                );
                assert!(socket.tcp, "{when}: pid {pid} holds a UDP socket");
                assert!(
                    !DEFAULT_DISCOVERY_PORTS.contains(&socket.local_port)
                        && !DEFAULT_DISCOVERY_PORTS.contains(&socket.remote_port),
                    "{when}: pid {pid} uses a default discovery port"
                );
            }
        }
    }

    // ─── the actors' identities and the ceremony ────────────────────────────

    fn key_of(data_dir: &Path) -> SigningKey {
        let file = data_dir.join("peer-identity.pkcs8.der");
        wait_until("an actor's identity key", || file.exists());
        SigningKey::from_pkcs8_der(&std::fs::read(&file).expect("key")).expect("a PKCS#8 key")
    }

    /// Mint, claim, commit, reveal, derive and vote with both sides, then wait until the
    /// publisher says the pair is published: the 26.2 ceremony, against the run's own
    /// registrar and publisher.
    fn pair(api: &PairApi, issuer: &SigningKey, presenter: &SigningKey) {
        let link = api.mint(issuer).expect("mint");
        api.claim(&link, presenter).expect("claim");
        let id = link.ceremony;
        let (a, b) = (
            fresh_contribution().expect("entropy"),
            fresh_contribution().expect("entropy"),
        );
        api.commit(&id, Role::Issuer, issuer, &a).expect("commit");
        api.commit(&id, Role::Presenter, presenter, &b)
            .expect("commit");
        api.reveal(&id, Role::Issuer, &a).expect("reveal");
        api.reveal(&id, Role::Presenter, &b).expect("reveal");
        let view = derive(&id, &api.status(&id).expect("status")).expect("both sides derive");
        api.vote(&id, Role::Issuer, issuer, &view.transcript)
            .expect("vote");
        api.vote(&id, Role::Presenter, presenter, &view.transcript)
            .expect("vote");
        wait_until("the pair to be published", || {
            api.status(&id)
                .is_ok_and(|status| status.publication == Publication::Published)
        });
    }

    async fn endpoint(key: &SigningKey, scope: &RunScope) -> IrohPeerTransport {
        IrohPeerTransport::bind_in_run(
            key.to_bytes(),
            HashMap::new(),
            &RelayMode::Configured {
                urls: vec![scope.relay_url.clone()],
            },
            scope,
        )
        .await
        .expect("an endpoint confined to the run binds")
    }

    async fn eventually(wait: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        done()
    }

    fn port_of(url: &str) -> u16 {
        url.trim_end_matches('/')
            .rsplit(':')
            .next()
            .and_then(|port| port.parse().ok())
            .expect("a port in the relay URL")
    }

    // ─── the witness ────────────────────────────────────────────────────────

    #[test]
    fn the_relay_carries_exactly_the_pair_and_a_cut_ends_it_and_a_restore_resumes_it() {
        let root = tempfile::Builder::new()
            .prefix(".rtry")
            .tempdir_in(data_root_parent::data_root_parent())
            .expect("runtime root");
        let mut launcher = launch(root.path());
        let ready = launcher.ready();
        let data_of = |name: &str| {
            ready
                .actors
                .iter()
                .find(|actor| actor.name == name)
                .map(|actor| actor.data.clone())
                .expect("an actor of the run")
        };
        let pids = ready.pids();
        let port = port_of(&ready.relay);
        let (srv, hq) = (key_of(&data_of("srv")), key_of(&data_of("hq")));
        let stranger = SigningKey::from_bytes(&[77; 32]);
        let stranger_peer = PeerId::from_public_key(&public_key(&stranger).0).expect("peer id");
        let srv_peer = PeerId::from_public_key(&public_key(&srv).0).expect("peer id");
        let hq_peer = PeerId::from_public_key(&public_key(&hq).0).expect("peer id");

        // Admission: the ceremony of the run, with the keys the two daemons hold.
        let join_dir = ready.run_dir.join("relay");
        let ca = std::fs::File::open(join_dir.join("ca.pem"))
            .expect("the public CA")
            .into_raw_fd();
        let scope = activate(&join_dir, ca).expect("joins the live run");
        let confined = scope.run_scope();
        let api = PairApi::new(
            Rendezvous::new(&scope.registrar_origin, scope.tls.clone(), true).expect("origin"),
        );
        pair(&api, &srv, &hq);
        let roster = join_dir.join("workspace/.rustain/p2p.json");
        let admitted = std::fs::read(&roster).expect("the admission file");
        let agents = serde_json::from_slice::<serde_json::Value>(&admitted)
            .expect("the admission file is JSON")["agents"]
            .as_object()
            .map(serde_json::Map::len);
        assert_eq!(agents, Some(2), "the admission file holds exactly the pair");

        // Served: both daemons are carried, on loopback only; a third key is refused and
        // the run's refusal sink names it.
        wait_until("both daemons to be carried by the relay", || {
            pids.iter().all(|pid| carried(*pid, port))
        });
        assert_confined(&pids, "served");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let third = endpoint(&stranger, &confined).await;
            assert!(
                !eventually(Duration::from_secs(5), || third
                    .connected_home_relay()
                    .is_some())
                .await,
                "a third key is not carried"
            );
            assert!(
                eventually(Duration::from_secs(10), || launcher
                    .refusal_naming(stranger_peer.as_str()))
                .await,
                "the refusal sink names the third key: {:?}",
                launcher.transcript
            );
        });

        // Cut: the port closes, both sessions end, the daemons run on, nothing reaches
        // anywhere else while they look for a way out, and admission is untouched.
        launcher.command("CUT");
        launcher.until_where(|line| line == "CUT");
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "the relay's port is closed while it is cut"
        );
        wait_until("both sessions through the relay to end", || {
            pids.iter().all(|pid| !carried(*pid, port))
        });
        let watched = Instant::now() + Duration::from_secs(6);
        while Instant::now() < watched {
            assert_confined(&pids, "cut");
            assert!(pids.iter().all(|pid| alive(*pid)), "a cut ends no daemon");
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(std::fs::read(&roster).expect("roster"), admitted);

        // A restore on a port someone else took refuses once and moves nothing.
        let holder = std::net::TcpListener::bind(("127.0.0.1", port)).expect("the freed port");
        launcher.command("RESTORE");
        let refused = launcher.until_where(|line| line.starts_with("NOT_RESTORED\t"));
        assert!(
            refused.contains("never moves its relay to other ports"),
            "{refused}"
        );
        drop(holder);

        // Restore: the same URL, both daemons carried again, no new pairing, admission
        // unchanged, the third key still refused.
        launcher.command("RESTORE");
        let restored = launcher.until_where(|line| line.starts_with("RESTORED\t"));
        assert_eq!(restored, format!("RESTORED\t{}", ready.relay));
        let mark = launcher.transcript.len();
        wait_until("both daemons to be carried again", || {
            pids.iter().all(|pid| session(*pid, port).is_some())
        });
        // A refused daemon also holds a TCP connection for a moment. Admitted ones hold the
        // same session, undisturbed, and the relay's sink names neither of them.
        let first: Vec<Option<u16>> = pids.iter().map(|pid| session(*pid, port)).collect();
        let steady = Instant::now() + Duration::from_secs(2);
        while Instant::now() < steady {
            let now: Vec<Option<u16>> = pids.iter().map(|pid| session(*pid, port)).collect();
            assert_eq!(now, first, "the restored relay keeps the pair's sessions");
            std::thread::sleep(Duration::from_millis(100));
        }
        for peer in [&srv_peer, &hq_peer] {
            assert!(
                !launcher.refusal_naming_after(peer.as_str(), mark),
                "the restored relay refused an actor of the run: {:?}",
                launcher.transcript
            );
        }
        assert_confined(&pids, "restored");
        assert_eq!(
            std::fs::read(&roster).expect("roster"),
            admitted,
            "a cut and a restore never change who is admitted"
        );
        runtime.block_on(async {
            let third = endpoint(&stranger, &confined).await;
            assert!(
                !eventually(Duration::from_secs(5), || third
                    .connected_home_relay()
                    .is_some())
                .await,
                "the restored relay is as closed as before"
            );
            assert!(
                eventually(Duration::from_secs(10), || launcher
                    .refusal_naming_after(stranger_peer.as_str(), mark))
                .await,
                "the refusal sink names the third key again: {:?}",
                launcher.transcript
            );
        });

        launcher.signal(libc::SIGINT);
        launcher.until_where(|line| line == "DONE");
        wait_until("the run to be gone", || {
            pids.iter().all(|pid| !alive(*pid)) && !ready.run_dir.exists()
        });
    }
}
