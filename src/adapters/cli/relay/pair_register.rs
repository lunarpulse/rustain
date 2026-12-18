//! `relay pair-register` — the pairing registrar (Story 26.2, ADR-26-2-01 §§1–3).
//!
//! An unprivileged service behind the operator's existing TLS origin. It holds
//! the ceremony state machine ([`Registry`]) and nothing that can change who the
//! relay carries: it cannot write the roster, choose its path, or turn on
//! forwarding. Its whole outward surface is the eight fixed routes of
//! [`crate::adapters::pair_wire`], and the only thing it can ask the publisher is
//! to *decide a ceremony it registered*, with the evidence.
//!
//! # What it enforces itself
//!
//! * **Delegation.** Only the configured issuer may mint, and only by signing a
//!   fresh registrar nonce.
//! * **One presenter per link.** The claim carries the presenter's proof of key
//!   possession; the first valid one consumes the link.
//! * **Expiry** on the registrar's own `CLOCK_BOOTTIME`, at claim and at decision.
//! * **Budgets**: six mints per issuer per rolling 600 s, charged before a link
//!   exists, restart-safe; one live ceremony per issuer; 64 in total.
//! * **Durable order.** The registry is saved after a mint (before the link is
//!   returned) and after the decision **before** the publisher is asked to
//!   publish, so a crash can never leave a published pair the registry forgot.
//!
//! The registrar's `committed` is *not* admission. Status reports the publisher's
//! own answer; a decision the publisher refused is `refused`, never `committed`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand_core::RngCore as _;
use serde::Serialize;
use serde::de::DeserializeOwned;
use zeroize::Zeroizing;

use crate::adapters::cli::relay::pair_publish::{
    self, Evidence, PublishRefusal, Registration, Reply, Request,
};
use crate::adapters::pair_journal::RegistrarStore;
use crate::adapters::pair_rendezvous::Handler;
use crate::adapters::pair_wire::{
    CancelRequest, ClaimRequest, CommitRequest, ErrorCode, ErrorReply, MintChallengeReply,
    MintReply, MintRequest, Publication, RevealRequest, Route, StatusReply, StatusRequest,
    VoteRequest,
};
use crate::domain::services::pairing::{
    Ceremony, CeremonyId, Decision, Hex, MintRefusal, Phase, PublicKey, Refusal, RegistrarClock,
    Registry, Role, cancel_message, claim_message, link_digest, mint_message, verify,
};

/// How long an issued nonce can be signed.
const NONCE_LIFETIME: Duration = Duration::from_secs(10);
/// Outstanding nonces (a flood of challenges evicts the oldest, never grows).
const MAX_NONCES: usize = 32;
/// A claimed ceremony with no request for this long is abandoned.
pub const LOST_SESSION: Duration = Duration::from_secs(120);

/// How the registrar reaches its publisher.
pub trait PublisherLink: Send + Sync + 'static {
    /// One exchange.
    fn call(&self, request: &Request) -> Result<Reply, String>;
}

/// The publisher on a Unix socket.
pub struct SocketLink(pub PathBuf);

impl PublisherLink for SocketLink {
    fn call(&self, request: &Request) -> Result<Reply, String> {
        pair_publish::call(&self.0, request)
    }
}

/// The registrar's deployment.
#[derive(Clone, Debug)]
pub struct RegistrarConfig {
    /// The origin links name: `https://host[:port]`, canonical.
    pub origin: String,
    /// The one delegated issuer.
    pub issuer: PublicKey,
}

struct State {
    registry: Registry,
    nonces: VecDeque<([u8; 32], Instant)>,
    secrets: HashMap<String, Zeroizing<[u8; 32]>>,
    activity: HashMap<String, Instant>,
    publication: HashMap<String, Publication>,
}

/// The registrar.
pub struct Registrar {
    config: RegistrarConfig,
    clock: Arc<dyn RegistrarClock + Send + Sync>,
    store: RegistrarStore,
    link: Box<dyn PublisherLink>,
    state: parking_lot::Mutex<State>,
}

type Reply4 = (u16, Vec<u8>);

fn ok<T: Serialize>(value: &T) -> Reply4 {
    serde_json::to_vec(value).map_or_else(|_| fail(503, ErrorCode::Unavailable), |body| (200, body))
}

fn fail(status: u16, error: ErrorCode) -> Reply4 {
    refuse(status, error, None)
}

fn refuse(status: u16, error: ErrorCode, retry_after_secs: Option<u64>) -> Reply4 {
    (
        status,
        serde_json::to_vec(&ErrorReply {
            error,
            retry_after_secs,
        })
        .unwrap_or_default(),
    )
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, Reply4> {
    serde_json::from_slice(body).map_err(|_| fail(400, ErrorCode::BadRequest))
}

fn of_refusal(refusal: Refusal) -> Reply4 {
    match refusal {
        Refusal::Expired => fail(410, ErrorCode::Expired),
        Refusal::AlreadyUsed => fail(409, ErrorCode::AlreadyUsed),
        Refusal::BadLink => fail(403, ErrorCode::BadLink),
        Refusal::WrongPhase | Refusal::OutOfOrder | Refusal::Duplicate => {
            fail(409, ErrorCode::WrongPhase)
        }
        Refusal::Unconfirmed => fail(409, ErrorCode::Unconfirmed),
        Refusal::SelfPairing
        | Refusal::BadSignature
        | Refusal::BadOpening
        | Refusal::ReflectedRole
        | Refusal::TranscriptMismatch => fail(403, ErrorCode::BadProof),
        Refusal::BudgetSpent | Refusal::Terminal(_) => fail(410, ErrorCode::Ended),
    }
}

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0_u8; N];
    rand_core::OsRng.try_fill_bytes(&mut bytes).ok()?;
    Some(bytes)
}

fn evidence_of(ceremony: &Ceremony, secret: &[u8; 32]) -> Option<Evidence> {
    let [Some(issuer_commit), Some(presenter_commit)] = ceremony.commitments() else {
        return None;
    };
    let [Some(issuer_open), Some(presenter_open)] = ceremony.openings() else {
        return None;
    };
    let [Some(issuer_vote), Some(presenter_vote)] = ceremony.votes() else {
        return None;
    };
    Some(Evidence {
        ceremony: *ceremony.id(),
        secret: Hex(*secret),
        presenter: *ceremony.presenter()?,
        commitments: [issuer_commit, presenter_commit],
        contributions: [issuer_open, presenter_open],
        votes: [issuer_vote, presenter_vote],
    })
}

impl Registrar {
    /// Start a registrar over the previous run's state. Every undecided ceremony
    /// is burnt, a committed one stays as status, and the mint budget carries over
    /// on the same boot (a new boot or unreadable state means a quiet window).
    pub fn open(
        config: RegistrarConfig,
        clock: Arc<dyn RegistrarClock + Send + Sync>,
        store: RegistrarStore,
        link: Box<dyn PublisherLink>,
    ) -> Result<Self, String> {
        let registry = Registry::recover(store.load(), &clock.now());
        store.save(&registry)?;
        Ok(Self {
            config,
            clock,
            store,
            link,
            state: parking_lot::Mutex::new(State {
                registry,
                nonces: VecDeque::new(),
                secrets: HashMap::new(),
                activity: HashMap::new(),
                publication: HashMap::new(),
            }),
        })
    }

    fn sweep(&self, state: &mut State) {
        let stale: Vec<String> = state
            .activity
            .iter()
            .filter(|(_, at)| at.elapsed() >= LOST_SESSION)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            state.activity.remove(&id);
            if let Some(id) = id_of(&id) {
                if let Some(ceremony) = state.registry.get_mut(&id) {
                    ceremony.abandon();
                }
                self.release(&id);
            }
        }
    }

    /// Tell the publisher a ceremony ended undecided, so its one live slot for the
    /// issuer is free. Best effort: an unreachable publisher keeps the slot until the
    /// registration expires, which only delays the next invitation.
    fn release(&self, id: &CeremonyId) {
        let _ = self.link.call(&Request::Release { ceremony: *id });
    }

    fn mint_challenge(&self) -> Reply4 {
        let Some(nonce) = random::<32>() else {
            return fail(503, ErrorCode::Unavailable);
        };
        let mut state = self.state.lock();
        state.nonces.retain(|(_, at)| at.elapsed() < NONCE_LIFETIME);
        while state.nonces.len() >= MAX_NONCES {
            state.nonces.pop_front();
        }
        state.nonces.push_back((nonce, Instant::now()));
        ok(&MintChallengeReply { nonce: Hex(nonce) })
    }

    fn mint(&self, request: &MintRequest) -> Reply4 {
        if request.issuer != self.config.issuer {
            return fail(403, ErrorCode::NotDelegated);
        }
        let message = mint_message(&self.config.origin, &request.nonce.0);
        if !verify(&request.issuer, &message, &request.signature) {
            return fail(403, ErrorCode::BadProof);
        }
        let (Some(id), Some(secret)) = (random::<16>(), random::<32>()) else {
            return fail(503, ErrorCode::Unavailable);
        };
        let secret = Zeroizing::new(secret);
        let now = self.clock.now();
        let registration;
        let remaining;
        {
            let mut state = self.state.lock();
            // The nonce is consumed by the attempt, whatever its outcome.
            let Some(position) = state
                .nonces
                .iter()
                .position(|(nonce, at)| *nonce == request.nonce.0 && at.elapsed() < NONCE_LIFETIME)
            else {
                return fail(403, ErrorCode::BadProof);
            };
            state.nonces.remove(position);
            let id = Hex(id);
            let minted = state.registry.mint(
                id,
                self.config.origin.clone(),
                request.issuer,
                &secret,
                &now,
            );
            let ceremony = match minted {
                Ok(ceremony) => ceremony,
                Err(
                    MintRefusal::RateLimited { retry_after } | MintRefusal::Quiet { retry_after },
                ) => {
                    return refuse(429, ErrorCode::RateLimited, Some(retry_after.as_secs() + 1));
                }
                Err(MintRefusal::IssuerBusy) => return fail(409, ErrorCode::Busy),
                Err(MintRefusal::AtCapacity) => return fail(503, ErrorCode::Capacity),
                // A 128-bit random ID colliding is not a state to recover from.
                Err(_) => return fail(503, ErrorCode::Unavailable),
            };
            remaining = ceremony.deadline().remaining(&now).unwrap_or_default();
            registration = Registration {
                ceremony: id,
                origin: self.config.origin.clone(),
                issuer: request.issuer,
                deadline: ceremony.deadline(),
                link: Hex(link_digest(&secret)),
            };
            // Saved before the link leaves: the budget charge survives a crash.
            if self.store.save(&state.registry).is_err() {
                if let Some(ceremony) = state.registry.get_mut(&id) {
                    ceremony.restarted();
                }
                return fail(503, ErrorCode::Unavailable);
            }
        }
        let registered = self.link.call(&Request::Register(registration.clone()));
        if !matches!(registered, Ok(Reply::Registered)) {
            // No publisher, no link: nothing this ceremony could ever publish.
            let mut state = self.state.lock();
            if let Some(ceremony) = state.registry.get_mut(&registration.ceremony) {
                ceremony.restarted();
            }
            drop(state);
            self.release(&registration.ceremony);
            return fail(503, ErrorCode::Unavailable);
        }
        ok(&MintReply {
            ceremony: registration.ceremony,
            secret: Hex(*secret),
            expires_in_secs: remaining.as_secs(),
        })
    }

    fn claim(&self, request: &ClaimRequest) -> Reply4 {
        // Proof of the presented key comes first and burns nothing.
        let message = claim_message(
            &request.ceremony,
            &link_digest(&request.secret.0),
            &request.presenter,
        );
        if !verify(&request.presenter, &message, &request.signature) {
            return fail(403, ErrorCode::BadProof);
        }
        let now = self.clock.now();
        let mut state = self.state.lock();
        self.sweep(&mut state);
        // An unknown ceremony answers like a wrong secret: the ID is not an oracle.
        let Some(ceremony) = state.registry.get_mut(&request.ceremony) else {
            return fail(403, ErrorCode::BadLink);
        };
        match ceremony.claim(&request.secret.0, request.presenter, &now) {
            Ok(()) => {
                let id = hex::encode(request.ceremony.0);
                state
                    .secrets
                    .insert(id.clone(), Zeroizing::new(request.secret.0));
                state.activity.insert(id, Instant::now());
                ok(&serde_json::json!({}))
            }
            Err(refusal) => of_refusal(refusal),
        }
    }

    /// Run `step` on a claimed ceremony, then decide and publish if both votes
    /// are in. Refreshes the lost-session timer.
    fn participate(
        &self,
        id: &CeremonyId,
        step: impl FnOnce(&mut Ceremony) -> Result<(), Refusal>,
    ) -> Reply4 {
        let now = self.clock.now();
        let decided = {
            let mut state = self.state.lock();
            self.sweep(&mut state);
            let Some(ceremony) = state.registry.get_mut(id) else {
                return fail(404, ErrorCode::Unknown);
            };
            if let Err(refusal) = step(ceremony) {
                return of_refusal(refusal);
            }
            let both_voted = ceremony.votes().iter().all(Option::is_some);
            let commit = if both_voted && ceremony.phase() == Phase::Comparing {
                match ceremony.decide(&now) {
                    Ok(Decision::Commit(_)) => true,
                    Ok(Decision::AlreadyCommitted) => false,
                    Err(refusal) => return of_refusal(refusal),
                }
            } else {
                false
            };
            state.activity.insert(hex::encode(id.0), Instant::now());
            if commit {
                // Persist the decision BEFORE the publisher is asked to act.
                if self.store.save(&state.registry).is_err() {
                    return fail(503, ErrorCode::Unavailable);
                }
                state
                    .publication
                    .insert(hex::encode(id.0), Publication::Pending);
            }
            commit
        };
        if decided {
            self.publish(id);
        }
        ok(&serde_json::json!({}))
    }

    /// Ask the publisher to decide this ceremony from the evidence.
    fn publish(&self, id: &CeremonyId) {
        let key = hex::encode(id.0);
        let evidence = {
            let state = self.state.lock();
            let secret = state.secrets.get(&key);
            let ceremony = state.registry.peek(id);
            ceremony
                .zip(secret)
                .and_then(|(ceremony, secret)| evidence_of(ceremony, secret))
        };
        let outcome = match evidence {
            Some(evidence) => match self.link.call(&Request::Decide(evidence)) {
                Ok(Reply::State { publication }) => publication,
                Ok(Reply::Refused { reason }) => match reason {
                    PublishRefusal::Unavailable | PublishRefusal::Roster => Publication::Pending,
                    _ => Publication::Refused,
                },
                _ => Publication::Pending,
            },
            // The evidence did not survive a restart: only the publisher knows.
            None => match self.link.call(&Request::Status { ceremony: *id }) {
                Ok(Reply::State {
                    publication: Publication::Published,
                }) => Publication::Published,
                Ok(Reply::State {
                    publication: Publication::Pending,
                }) => Publication::Pending,
                _ => Publication::Refused,
            },
        };
        let mut state = self.state.lock();
        state.publication.insert(key.clone(), outcome);
        if outcome != Publication::Pending {
            state.secrets.remove(&key);
            state.activity.remove(&key);
        }
    }

    fn status(&self, request: &StatusRequest) -> Reply4 {
        let committed = {
            let mut state = self.state.lock();
            self.sweep(&mut state);
            let Some(ceremony) = state.registry.peek(&request.ceremony) else {
                return fail(404, ErrorCode::Unknown);
            };
            ceremony.phase() == Phase::Committed
        };
        if committed {
            let key = hex::encode(request.ceremony.0);
            let settled = self
                .state
                .lock()
                .publication
                .get(&key)
                .is_some_and(|p| matches!(p, Publication::Published | Publication::Refused));
            if !settled {
                self.publish(&request.ceremony);
            }
        }
        let state = self.state.lock();
        let Some(ceremony) = state.registry.peek(&request.ceremony) else {
            return fail(404, ErrorCode::Unknown);
        };
        let publication = if ceremony.phase() == Phase::Committed {
            state
                .publication
                .get(&hex::encode(request.ceremony.0))
                .copied()
                .unwrap_or(Publication::Pending)
        } else {
            Publication::NotDecided
        };
        let votes = ceremony.votes();
        ok(&StatusReply {
            phase: ceremony.phase(),
            origin: ceremony.origin().to_owned(),
            issuer: *ceremony.issuer(),
            presenter: ceremony.presenter().copied(),
            deadline: ceremony.deadline(),
            commitments: ceremony.commitments(),
            openings: ceremony.openings(),
            transcript: ceremony.transcript().copied(),
            voted: [votes[0].is_some(), votes[1].is_some()],
            publication,
        })
    }

    fn cancel(&self, request: &CancelRequest) -> Reply4 {
        let mut state = self.state.lock();
        let Some(ceremony) = state.registry.get_mut(&request.ceremony) else {
            return fail(404, ErrorCode::Unknown);
        };
        let key = match request.role {
            Role::Issuer => Some(*ceremony.issuer()),
            Role::Presenter => ceremony.presenter().copied(),
        };
        let Some(key) = key else {
            // Before a claim there is nothing to end: the link stays usable.
            return ok(&serde_json::json!({}));
        };
        if !verify(
            &key,
            &cancel_message(&request.ceremony, request.role),
            &request.signature,
        ) {
            return fail(403, ErrorCode::BadProof);
        }
        ceremony.reject(request.role);
        let id = hex::encode(request.ceremony.0);
        state.secrets.remove(&id);
        state.activity.remove(&id);
        drop(state);
        self.release(&request.ceremony);
        ok(&serde_json::json!({}))
    }
}

fn id_of(text: &str) -> Option<CeremonyId> {
    hex::decode(text).ok()?.try_into().ok().map(Hex)
}

impl Handler for Registrar {
    fn handle(&self, route: Route, body: &[u8]) -> (u16, Vec<u8>) {
        let outcome = (|| -> Result<Reply4, Reply4> {
            Ok(match route {
                Route::MintChallenge => self.mint_challenge(),
                Route::Mint => self.mint(&parse::<MintRequest>(body)?),
                Route::Claim => self.claim(&parse::<ClaimRequest>(body)?),
                Route::Commit => {
                    let request = parse::<CommitRequest>(body)?;
                    let now = self.clock.now();
                    self.participate(&request.ceremony, |ceremony| {
                        ceremony.commit(request.role, request.commitment, &now)
                    })
                }
                Route::Reveal => {
                    let request = parse::<RevealRequest>(body)?;
                    let now = self.clock.now();
                    self.participate(&request.ceremony, |ceremony| {
                        ceremony.reveal(request.role, request.contribution.0, &now)
                    })
                }
                Route::Vote => {
                    let request = parse::<VoteRequest>(body)?;
                    let now = self.clock.now();
                    self.participate(&request.ceremony, |ceremony| {
                        ceremony.vote(request.role, request.vote, &now)
                    })
                }
                Route::Status => self.status(&parse::<StatusRequest>(body)?),
                Route::Cancel => self.cancel(&parse::<CancelRequest>(body)?),
            })
        })();
        outcome.unwrap_or_else(|reply| reply)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::adapters::cli::relay::pair_publish::{
        Publisher, PublisherConfig, RosterPolicy, SocketHandle, bind_socket, serve_socket,
    };
    use crate::adapters::pair_client::{PairApi, derive, public_key, testing::drive};
    use crate::adapters::pair_rendezvous::{CallError, Rendezvous, ServerHandle, serve};
    use crate::adapters::pair_tls::{RunAuthority, TlsScope};
    use crate::domain::services::pairing::ClockReading;

    struct Clock(AtomicU64);

    impl RegistrarClock for Clock {
        fn now(&self) -> ClockReading {
            ClockReading {
                boot: Hex([3; 16]),
                nanos: self.0.load(Ordering::SeqCst),
            }
        }
    }

    fn issuer_key() -> SigningKey {
        SigningKey::from_bytes(&[11; 32])
    }

    fn presenter_key() -> SigningKey {
        SigningKey::from_bytes(&[22; 32])
    }

    /// A publisher, a registrar and a TLS listener over one temp directory, the
    /// same composition `relay pair-local` runs.
    struct Fixture {
        dir: tempfile::TempDir,
        clock: Arc<Clock>,
        authority: RunAuthority,
        registrar: Arc<Registrar>,
        _server: ServerHandle,
        _socket: SocketHandle,
        origin: String,
    }

    /// Records what the registrar had persisted at the moment it was asked to
    /// publish.
    struct Recording {
        inner: SocketLink,
        store: RegistrarStore,
        committed_when_asked: Arc<parking_lot::Mutex<Vec<bool>>>,
    }

    impl PublisherLink for Recording {
        fn call(&self, request: &Request) -> Result<Reply, String> {
            if let Request::Decide(evidence) = request {
                let committed = match self.store.load() {
                    crate::domain::services::pairing::PreviousState::Loaded(registry) => registry
                        .peek(&evidence.ceremony)
                        .is_some_and(|c| c.phase() == Phase::Committed),
                    _ => false,
                };
                self.committed_when_asked.lock().push(committed);
            }
            self.inner.call(request)
        }
    }

    fn private(path: &Path) {
        std::fs::create_dir_all(path).expect("dir");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("mode");
    }

    fn fixture_in(
        dir: tempfile::TempDir,
        secs: u64,
        spy: Option<Arc<parking_lot::Mutex<Vec<bool>>>>,
    ) -> Fixture {
        let root = dir.path().join("ws");
        let state = dir.path().join("state");
        private(&root.join(".rustain"));
        private(&root);
        private(&state.join("publisher"));
        private(&state);
        let roster = root.join(".rustain/p2p.json");
        if !roster.exists() {
            std::fs::write(&roster, "{\"agents\":{}}\n").expect("roster");
            std::fs::set_permissions(&roster, std::fs::Permissions::from_mode(0o600))
                .expect("mode");
        }
        let clock = Arc::new(Clock(AtomicU64::new(secs * 1_000_000_000)));
        let me = unsafe { libc::geteuid() };
        let publisher = Arc::new(
            Publisher::open(
                PublisherConfig {
                    root,
                    issuer: public_key(&issuer_key()),
                    state_dir: state.join("publisher"),
                    policy: RosterPolicy::Run { uid: me },
                },
                clock.clone(),
            )
            .expect("publisher"),
        );
        let socket_path = dir.path().join("publish.sock");
        let listener = bind_socket(&socket_path, 0o600).expect("socket");
        let socket = serve_socket(publisher, listener, socket_path.clone(), me);
        let authority = RunAuthority::generate().expect("ca");
        let identity = authority.issue(Ipv4Addr::LOCALHOST.into()).expect("leaf");
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let origin = format!(
            "https://127.0.0.1:{}",
            tcp.local_addr().expect("addr").port()
        );
        let store = RegistrarStore::new(state.join("registrar.json"));
        let link: Box<dyn PublisherLink> = match spy {
            Some(committed_when_asked) => Box::new(Recording {
                inner: SocketLink(socket_path),
                store: store.clone(),
                committed_when_asked,
            }),
            None => Box::new(SocketLink(socket_path)),
        };
        let registrar = Arc::new(
            Registrar::open(
                RegistrarConfig {
                    origin: origin.clone(),
                    issuer: public_key(&issuer_key()),
                },
                clock.clone(),
                store,
                link,
            )
            .expect("registrar"),
        );
        let server = serve(
            tcp,
            Some(identity.server_config().expect("config")),
            registrar.clone(),
        )
        .expect("serve");
        Fixture {
            dir,
            clock,
            authority,
            registrar,
            _server: server,
            _socket: socket,
            origin,
        }
    }

    fn fixture(secs: u64) -> Fixture {
        fixture_in(tempfile::tempdir().expect("dir"), secs, None)
    }

    impl Fixture {
        fn api(&self) -> PairApi {
            PairApi::new(
                Rendezvous::new(
                    &self.origin,
                    TlsScope::Local {
                        ca_der: self.authority.der().to_vec(),
                    },
                    true,
                )
                .expect("origin"),
            )
        }

        fn roster(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("ws/.rustain/p2p.json")).expect("roster")
        }

        fn set_clock(&self, secs: f64) {
            self.clock.0.store((secs * 1e9) as u64, Ordering::SeqCst);
        }
    }

    fn refused(error: CallError) -> (u16, ErrorCode) {
        match error {
            CallError::Refused { status, reply } => (status, reply.error),
            other => panic!("expected a typed refusal, got {other:?}"),
        }
    }

    const EMPTY: &str = "{\"agents\":{}}\n";

    #[test]
    fn a_full_ceremony_over_verified_tls_publishes_both_keys_and_the_words_agree() {
        let f = fixture(1);
        let api = f.api();
        assert_eq!(f.roster(), EMPTY);
        let outcome = drive(
            &api,
            &api,
            &issuer_key(),
            &presenter_key(),
            &[Role::Issuer, Role::Presenter],
        )
        .expect("ceremony");
        assert_eq!(outcome.issuer_words, outcome.presenter_words);
        assert_eq!(outcome.status.phase, Phase::Committed);
        assert_eq!(outcome.status.publication, Publication::Published);
        let roster = f.roster();
        for key in [issuer_key(), presenter_key()] {
            assert!(
                roster.contains(&format!("pair-{}", &hex::encode(public_key(&key).0)[..16])),
                "{roster}"
            );
        }
        // Both keys are admitted by the very check the relay applies; a third is not.
        let root = f.dir.path().join("ws");
        for key in [issuer_key(), presenter_key()] {
            let id =
                crate::domain::models::PeerId::from_public_key(&public_key(&key).0).expect("id");
            assert!(crate::adapters::relay_admission::decide(&root, &id).is_ok());
        }
        let stranger = crate::domain::models::PeerId::from_public_key(
            &public_key(&SigningKey::from_bytes(&[33; 32])).0,
        )
        .expect("id");
        assert!(crate::adapters::relay_admission::decide(&root, &stranger).is_err());
    }

    #[test]
    fn one_confirmation_never_grants_and_the_link_dies_at_the_deadline() {
        let f = fixture(1);
        let api = f.api();
        let outcome =
            drive(&api, &api, &issuer_key(), &presenter_key(), &[Role::Issuer]).expect("drive");
        assert_eq!(outcome.status.phase, Phase::Comparing);
        assert_eq!(outcome.status.publication, Publication::NotDecided);
        assert_eq!(outcome.status.voted, [true, false]);
        assert_eq!(f.roster(), EMPTY);
        // The second yes arrives exactly at issuance + 600 s: refused, nothing granted.
        let id = outcome.link.ceremony;
        let derived = derive(&id, &outcome.status).expect("derive");
        f.set_clock(1.0 + 600.0);
        let late = api
            .vote(&id, Role::Presenter, &presenter_key(), &derived.transcript)
            .expect_err("at the deadline");
        assert_eq!(refused(late), (410, ErrorCode::Expired));
        assert_eq!(f.roster(), EMPTY);
    }

    #[test]
    fn the_final_vote_just_before_the_deadline_commits_and_the_claim_at_it_does_not() {
        // M2a/M2b boundaries through the shipped route, with the registrar's clock.
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        f.set_clock(1.0 + 599.9);
        api.claim(&link, &presenter_key())
            .expect("just before the deadline");
        let id = link.ceremony;
        let (a, b) = ([1_u8; 32], [2_u8; 32]);
        api.commit(&id, Role::Issuer, &issuer_key(), &a)
            .expect("commit");
        api.commit(&id, Role::Presenter, &presenter_key(), &b)
            .expect("commit");
        api.reveal(&id, Role::Issuer, &a).expect("reveal");
        api.reveal(&id, Role::Presenter, &b).expect("reveal");
        let derived = derive(&id, &api.status(&id).expect("status")).expect("derive");
        api.vote(&id, Role::Issuer, &issuer_key(), &derived.transcript)
            .expect("vote");
        api.vote(&id, Role::Presenter, &presenter_key(), &derived.transcript)
            .expect("vote");
        let settled = api.status(&id).expect("status");
        assert_eq!(settled.publication, Publication::Published);

        let g = fixture(1);
        let link = g.api().mint(&issuer_key()).expect("mint");
        g.set_clock(1.0 + 600.0);
        let late = g
            .api()
            .claim(&link, &presenter_key())
            .expect_err("at the deadline");
        assert_eq!(refused(late), (410, ErrorCode::Expired));
    }

    #[test]
    fn only_the_first_presenter_proceeds_and_the_loser_and_the_winner_cannot_restart() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        api.claim(&link, &presenter_key()).expect("winner");
        let loser = SigningKey::from_bytes(&[44; 32]);
        assert_eq!(
            refused(api.claim(&link, &loser).expect_err("loser")),
            (409, ErrorCode::AlreadyUsed)
        );
        assert_eq!(
            refused(api.claim(&link, &presenter_key()).expect_err("again")),
            (409, ErrorCode::AlreadyUsed)
        );
        // The loser cannot act in the ceremony the winner holds.
        let id = link.ceremony;
        let denied = api
            .commit(&id, Role::Presenter, &loser, &[5; 32])
            .expect_err("a key that is not the bound presenter");
        assert_eq!(refused(denied).1, ErrorCode::BadProof);
    }

    #[test]
    fn a_claim_without_proof_of_the_key_or_with_a_wrong_secret_consumes_nothing() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        let mut wrong = link.clone();
        wrong.secret = Hex([1; 32]);
        assert_eq!(
            refused(
                api.claim(&wrong, &presenter_key())
                    .expect_err("wrong secret")
            ),
            (403, ErrorCode::BadLink)
        );
        // A presenter claiming under a key it cannot sign for.
        let rendezvous = Rendezvous::new(
            &f.origin,
            TlsScope::Local {
                ca_der: f.authority.der().to_vec(),
            },
            true,
        )
        .expect("origin");
        let bad: Result<serde_json::Value, _> = rendezvous.call(
            crate::adapters::pair_wire::Route::Claim,
            &crate::adapters::pair_wire::ClaimRequest {
                ceremony: link.ceremony,
                secret: link.secret,
                presenter: public_key(&presenter_key()),
                signature: Hex([0; 64]),
            },
        );
        assert_eq!(refused(bad.expect_err("no proof")).1, ErrorCode::BadProof);
        // The link is still the winner's to take.
        api.claim(&link, &presenter_key()).expect("still unused");
    }

    #[test]
    fn only_the_delegated_issuer_mints_with_a_fresh_nonce_and_a_replayed_one_fails() {
        let f = fixture(1);
        let api = f.api();
        let stranger = SigningKey::from_bytes(&[55; 32]);
        assert_eq!(
            refused(api.mint(&stranger).expect_err("not delegated")),
            (403, ErrorCode::NotDelegated)
        );
        let rendezvous = Rendezvous::new(
            &f.origin,
            TlsScope::Local {
                ca_der: f.authority.der().to_vec(),
            },
            true,
        )
        .expect("origin");
        let challenge: crate::adapters::pair_wire::MintChallengeReply = rendezvous
            .call(
                crate::adapters::pair_wire::Route::MintChallenge,
                &serde_json::json!({}),
            )
            .expect("challenge");
        let signed = crate::adapters::pair_wire::MintRequest {
            issuer: public_key(&issuer_key()),
            nonce: challenge.nonce,
            signature: Hex(ed25519_dalek::Signer::sign(
                &issuer_key(),
                &mint_message(&f.origin, &challenge.nonce.0),
            )
            .to_bytes()),
        };
        let first: Result<crate::adapters::pair_wire::MintReply, _> =
            rendezvous.call(crate::adapters::pair_wire::Route::Mint, &signed);
        assert!(first.is_ok());
        // The same signed request again: the nonce is spent.
        let replay: Result<crate::adapters::pair_wire::MintReply, _> =
            rendezvous.call(crate::adapters::pair_wire::Route::Mint, &signed);
        assert_eq!(refused(replay.expect_err("replay")).1, ErrorCode::BadProof);
    }

    #[test]
    fn six_mints_per_window_then_rate_limited_and_a_restart_does_not_refill_the_budget() {
        let f = fixture(1);
        let api = f.api();
        for _ in 0..6 {
            let link = api.mint(&issuer_key()).expect("within budget");
            // End the ceremony so the issuer may hold another.
            api.claim(&link, &presenter_key()).expect("claim");
            api.cancel(&link.ceremony, Role::Issuer, &issuer_key())
                .expect("cancel");
        }
        let seventh = api.mint(&issuer_key()).expect_err("over budget");
        let (status, code) = refused(seventh);
        assert_eq!((status, code), (429, ErrorCode::RateLimited));

        // Same boot, new registrar process over the same state.
        let dir = f.dir;
        let restarted = Registrar::open(
            RegistrarConfig {
                origin: f.origin.clone(),
                issuer: public_key(&issuer_key()),
            },
            f.clock.clone(),
            RegistrarStore::new(dir.path().join("state/registrar.json")),
            Box::new(SocketLink(dir.path().join("publish.sock"))),
        )
        .expect("restart");
        let nonce = {
            let (_, body) = restarted.handle(Route::MintChallenge, b"{}");
            serde_json::from_slice::<MintChallengeReply>(&body)
                .expect("nonce")
                .nonce
        };
        let request = MintRequest {
            issuer: public_key(&issuer_key()),
            nonce,
            signature: Hex(ed25519_dalek::Signer::sign(
                &issuer_key(),
                &mint_message(&f.origin, &nonce.0),
            )
            .to_bytes()),
        };
        let (status, body) =
            restarted.handle(Route::Mint, &serde_json::to_vec(&request).expect("json"));
        assert_eq!(status, 429, "{}", String::from_utf8_lossy(&body));
    }

    #[test]
    fn an_unused_link_cannot_revive_after_a_restart_and_a_committed_one_stays_status() {
        let f = fixture(1);
        let api = f.api();
        let unused = api.mint(&issuer_key()).expect("mint");
        let restarted = Registrar::open(
            RegistrarConfig {
                origin: f.origin.clone(),
                issuer: public_key(&issuer_key()),
            },
            f.clock.clone(),
            RegistrarStore::new(f.dir.path().join("state/registrar.json")),
            Box::new(SocketLink(f.dir.path().join("publish.sock"))),
        )
        .expect("restart");
        let claim = ClaimRequest {
            ceremony: unused.ceremony,
            secret: unused.secret,
            presenter: public_key(&presenter_key()),
            signature: Hex(ed25519_dalek::Signer::sign(
                &presenter_key(),
                &claim_message(
                    &unused.ceremony,
                    &link_digest(&unused.secret.0),
                    &public_key(&presenter_key()),
                ),
            )
            .to_bytes()),
        };
        let (status, body) =
            restarted.handle(Route::Claim, &serde_json::to_vec(&claim).expect("json"));
        // A revived link would answer 200; a restart burns it (the dropped ID is
        // unknown, which answers like a wrong secret).
        assert_ne!(status, 200, "{}", String::from_utf8_lossy(&body));

        let g = fixture(1);
        let api = g.api();
        let outcome = drive(
            &api,
            &api,
            &issuer_key(),
            &presenter_key(),
            &[Role::Issuer, Role::Presenter],
        )
        .expect("drive");
        let again = Registrar::open(
            RegistrarConfig {
                origin: g.origin.clone(),
                issuer: public_key(&issuer_key()),
            },
            g.clock.clone(),
            RegistrarStore::new(g.dir.path().join("state/registrar.json")),
            Box::new(SocketLink(g.dir.path().join("publish.sock"))),
        )
        .expect("restart");
        let (status, body) = again.handle(
            Route::Status,
            &serde_json::to_vec(&StatusRequest {
                ceremony: outcome.link.ceremony,
            })
            .expect("json"),
        );
        assert_eq!(status, 200);
        let reply: StatusReply = serde_json::from_slice(&body).expect("status");
        assert_eq!(reply.phase, Phase::Committed);
        assert_eq!(reply.publication, Publication::Published);
        // And it cannot be decided a second time: no vote is accepted on it.
        let vote = VoteRequest {
            ceremony: outcome.link.ceremony,
            role: Role::Issuer,
            vote: crate::domain::services::pairing::Vote {
                role: Role::Issuer,
                transcript: reply.transcript.expect("transcript"),
                signature: Hex([0; 64]),
            },
        };
        let (status, _) = again.handle(Route::Vote, &serde_json::to_vec(&vote).expect("json"));
        assert_ne!(status, 200);
    }

    #[test]
    fn the_decision_is_saved_before_the_publisher_is_asked_to_publish() {
        let spy = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let f = fixture_in(tempfile::tempdir().expect("dir"), 1, Some(spy.clone()));
        let api = f.api();
        let outcome = drive(
            &api,
            &api,
            &issuer_key(),
            &presenter_key(),
            &[Role::Issuer, Role::Presenter],
        )
        .expect("drive");
        assert_eq!(outcome.status.publication, Publication::Published);
        let seen = spy.lock().clone();
        assert!(
            !seen.is_empty() && seen.iter().all(|committed| *committed),
            "{seen:?}"
        );
    }

    #[test]
    fn a_registrar_that_shows_the_two_screens_different_histories_yields_different_words() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        api.claim(&link, &presenter_key()).expect("claim");
        let id = link.ceremony;
        api.commit(&id, Role::Issuer, &issuer_key(), &[1; 32])
            .expect("commit");
        api.commit(&id, Role::Presenter, &presenter_key(), &[2; 32])
            .expect("commit");
        api.reveal(&id, Role::Issuer, &[1; 32]).expect("reveal");
        api.reveal(&id, Role::Presenter, &[2; 32]).expect("reveal");
        let honest = api.status(&id).expect("status");
        let words = derive(&id, &honest).expect("derive").words;
        // A different opening, a swapped key, a moved deadline, another origin: each
        // is rejected or yields other words, never the same three.
        let mut forged = honest.clone();
        forged.openings[0] = Some(Hex([9; 32]));
        assert_eq!(derive(&id, &forged), None);
        let mut other_origin = honest.clone();
        other_origin.origin = "https://elsewhere.example".to_owned();
        other_origin.transcript = None;
        assert_ne!(derive(&id, &other_origin).expect("derives").words, words);
        let mut swapped = honest.clone();
        swapped.presenter = Some(public_key(&SigningKey::from_bytes(&[66; 32])));
        assert_eq!(derive(&id, &swapped), None);
        let mut lying = honest;
        lying.transcript = Some(Hex([0; 32]));
        assert_eq!(derive(&id, &lying), None);
    }

    #[test]
    fn a_forged_vote_a_foreign_cancel_and_an_unknown_ceremony_change_nothing() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        let id = link.ceremony;
        // Before the claim there is no presenter: a commit has no phase to land in.
        let early = api
            .commit(&id, Role::Presenter, &presenter_key(), &[2; 32])
            .expect_err("before the claim");
        assert_eq!(refused(early).1, ErrorCode::WrongPhase);
        api.claim(&link, &presenter_key()).expect("claim");
        api.commit(&id, Role::Issuer, &issuer_key(), &[1; 32])
            .expect("commit");
        api.commit(&id, Role::Presenter, &presenter_key(), &[2; 32])
            .expect("commit");
        api.reveal(&id, Role::Issuer, &[1; 32]).expect("reveal");
        api.reveal(&id, Role::Presenter, &[2; 32]).expect("reveal");
        let derived = derive(&id, &api.status(&id).expect("status")).expect("derive");
        // A vote for the right transcript signed by the wrong key never counts.
        let stranger = SigningKey::from_bytes(&[77; 32]);
        let forged = api
            .vote(&id, Role::Presenter, &stranger, &derived.transcript)
            .expect_err("forged");
        assert_eq!(refused(forged).1, ErrorCode::BadProof);
        // A vote for another transcript (even with the right key) never counts.
        let wrong = api
            .vote(&id, Role::Presenter, &presenter_key(), &[9; 32])
            .expect_err("wrong transcript");
        assert_eq!(refused(wrong).1, ErrorCode::BadProof);
        // A cancel signed by a key that is neither participant ends nothing.
        let foreign = api
            .cancel(&id, Role::Presenter, &stranger)
            .expect_err("foreign cancel");
        assert_eq!(refused(foreign).1, ErrorCode::BadProof);
        let status = api.status(&id).expect("status");
        assert_eq!(status.voted, [false, false]);
        assert_eq!(status.phase, Phase::Comparing);
        assert_eq!(f.roster(), EMPTY);
        // An unknown ceremony is a 404, not an oracle for anything else.
        let missing = api.status(&Hex([0xee; 16])).expect_err("unknown");
        assert_eq!(refused(missing), (404, ErrorCode::Unknown));
    }

    #[test]
    fn a_registrar_listener_with_a_certificate_for_another_name_is_refused_by_the_requester() {
        let f = fixture(1);
        // Another listener signed by the same CA but for 127.0.0.2.
        let wrong = f
            .authority
            .issue(Ipv4Addr::new(127, 0, 0, 2).into())
            .expect("leaf");
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let origin = format!(
            "https://127.0.0.1:{}",
            tcp.local_addr().expect("addr").port()
        );
        let server = serve(
            tcp,
            Some(wrong.server_config().expect("config")),
            f.registrar.clone(),
        )
        .expect("serve");
        let api = PairApi::new(
            Rendezvous::new(
                &origin,
                TlsScope::Local {
                    ca_der: f.authority.der().to_vec(),
                },
                true,
            )
            .expect("origin"),
        );
        assert!(matches!(
            api.mint(&issuer_key()),
            Err(CallError::Transport(_))
        ));
        drop(server);
    }
}
