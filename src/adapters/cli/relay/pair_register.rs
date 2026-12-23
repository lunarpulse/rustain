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
use crate::adapters::pair_rendezvous::Handler;
use crate::adapters::pair_wire::{
    CancelRequest, ClaimRequest, CommitRequest, ErrorCode, ErrorReply, MintChallengeReply,
    MintReply, MintRequest, Publication, RevealRequest, Route, StatusReply, StatusRequest,
    VoteRequest,
};
use crate::adapters::peer_authority::RegistrarStore;
use crate::domain::services::pairing::{
    Ceremony, CeremonyId, ClockReading, Decision, Hex, MintRefusal, Phase, PublicKey, Refusal,
    RegistrarClock, Registry, Role, cancel_message, claim_message, commitment_message,
    commitment_of, link_digest, mint_message, verify, vote_message,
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

    /// Abandon every claimed ceremony nobody has touched for [`LOST_SESSION`]. The
    /// ceremonies it ended are returned so the caller can free their publisher
    /// slots **after** it drops the state lock: the publisher is another process
    /// and must never be waited on while this registrar's state is held.
    fn sweep(&self, state: &mut State) -> Vec<CeremonyId> {
        let stale: Vec<String> = state
            .activity
            .iter()
            .filter(|(_, at)| at.elapsed() >= LOST_SESSION)
            .map(|(id, _)| id.clone())
            .collect();
        let mut ended = Vec::new();
        for id in stale {
            state.activity.remove(&id);
            state.secrets.remove(&id);
            if let Some(id) = id_of(&id) {
                if let Some(ceremony) = state.registry.get_mut(&id) {
                    ceremony.abandon();
                }
                ended.push(id);
            }
        }
        ended
    }

    fn release_all(&self, ended: &[CeremonyId]) {
        for id in ended {
            self.release(id);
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
            // Normal operation keeps the registry (and every table keyed by a
            // ceremony) bounded: ended and expired ceremonies are dropped together
            // with their secrets, activity and publication entries.
            Self::forget_ended(&mut state);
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

    /// Drop every side-table entry whose ceremony the registry no longer holds or
    /// has ended without a decision.
    fn forget_ended(state: &mut State) {
        let State {
            registry,
            secrets,
            activity,
            publication,
            ..
        } = state;
        let live = |id: &str| {
            id_of(id)
                .and_then(|id| registry.peek(&id))
                .is_some_and(|ceremony| !matches!(ceremony.phase(), Phase::Aborted(_)))
        };
        secrets.retain(|id, _| live(id));
        activity.retain(|id, _| live(id));
        publication.retain(|id, _| id_of(id).is_some_and(|id| registry.peek(&id).is_some()));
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
        let (reply, ended) = {
            let mut state = self.state.lock();
            let ended = self.sweep(&mut state);
            // The clock is read here, inside the serialization that binds the
            // presenter, not when the request arrived: a request that waited must
            // not be judged on an old reading.
            let now = self.clock.now();
            // An unknown ceremony answers like a wrong secret: the ID is not an oracle.
            let reply = match state.registry.get_mut(&request.ceremony) {
                None => fail(403, ErrorCode::BadLink),
                Some(ceremony) => {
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
            };
            (reply, ended)
        };
        self.release_all(&ended);
        reply
    }

    /// Run `step` on a claimed ceremony, then decide and publish if both votes
    /// are in. Refreshes the lost-session timer. The clock is read under the state
    /// lock, immediately before the step it judges.
    fn participate(
        &self,
        id: &CeremonyId,
        step: impl FnOnce(&mut Ceremony, &ClockReading) -> Result<(), Refusal>,
    ) -> Reply4 {
        let (outcome, ended) = {
            let mut state = self.state.lock();
            let ended = self.sweep(&mut state);
            let now = self.clock.now();
            (self.participate_locked(&mut state, id, step, &now), ended)
        };
        self.release_all(&ended);
        match outcome {
            Ok(decided) => {
                if decided {
                    self.publish(id);
                }
                ok(&serde_json::json!({}))
            }
            Err(reply) => reply,
        }
    }

    /// `Ok(true)` when this call made the decision (already durable).
    fn participate_locked(
        &self,
        state: &mut State,
        id: &CeremonyId,
        step: impl FnOnce(&mut Ceremony, &ClockReading) -> Result<(), Refusal>,
        now: &ClockReading,
    ) -> Result<bool, Reply4> {
        let Some(ceremony) = state.registry.get_mut(id) else {
            return Err(fail(404, ErrorCode::Unknown));
        };
        step(ceremony, now).map_err(of_refusal)?;
        let both_voted = ceremony.votes().iter().all(Option::is_some);
        let mut before_decision = None;
        let commit = if both_voted && ceremony.phase() == Phase::Comparing {
            before_decision = Some(ceremony.clone());
            match ceremony.decide(now) {
                Ok(Decision::Commit(_)) => true,
                Ok(Decision::AlreadyCommitted) => false,
                Err(refusal) => return Err(of_refusal(refusal)),
            }
        } else {
            false
        };
        if commit {
            // Persist the decision BEFORE it is exposed or the publisher is asked to
            // act. If it cannot be saved the ceremony goes back to `Comparing`: a
            // status poll must never see (or publish) a decision with no durable
            // record behind it, and the voters can retry.
            if self.store.save(&state.registry).is_err() {
                if let (Some(ceremony), Some(before)) =
                    (state.registry.get_mut(id), before_decision)
                {
                    *ceremony = before;
                }
                return Err(fail(503, ErrorCode::Unavailable));
            }
            state
                .publication
                .insert(hex::encode(id.0), Publication::Pending);
        }
        state.activity.insert(hex::encode(id.0), Instant::now());
        Ok(commit)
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
            // Only an authoritative answer settles it. An unreachable or confused
            // publisher is *unknown* (asked again on the next poll), never a refusal:
            // an already published pair must not be reported refused by an outage.
            None => match self.link.call(&Request::Status { ceremony: *id }) {
                Ok(Reply::State {
                    publication: Publication::Published,
                }) => Publication::Published,
                Ok(Reply::State {
                    publication: Publication::Refused,
                })
                | Ok(Reply::Refused {
                    reason: PublishRefusal::Unknown,
                }) => Publication::Refused,
                _ => Publication::Pending,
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
            let (committed, ended) = {
                let mut state = self.state.lock();
                let mut ended = self.sweep(&mut state);
                // The absolute deadline is checked before a phase is reported: a
                // ceremony past it is over, whoever is still polling.
                let now = self.clock.now();
                if let Some(ceremony) = state.registry.get_mut(&request.ceremony)
                    && matches!(ceremony.phase(), Phase::Claimed | Phase::Comparing)
                    && !ceremony.deadline().is_live(&now)
                {
                    ceremony.abandon();
                    let id = hex::encode(request.ceremony.0);
                    state.secrets.remove(&id);
                    state.activity.remove(&id);
                    ended.push(request.ceremony);
                }
                let Some(ceremony) = state.registry.peek(&request.ceremony) else {
                    drop(state);
                    self.release_all(&ended);
                    return fail(404, ErrorCode::Unknown);
                };
                // A poll is a sign the pair is still there: it keeps a claimed
                // ceremony alive (until its absolute deadline), so two people
                // comparing words are not abandoned for not having sent a request.
                if matches!(ceremony.phase(), Phase::Claimed | Phase::Comparing) {
                    state
                        .activity
                        .insert(hex::encode(request.ceremony.0), Instant::now());
                }
                let committed = state
                    .registry
                    .peek(&request.ceremony)
                    .is_some_and(|ceremony| ceremony.phase() == Phase::Committed);
                (committed, ended)
            };
            self.release_all(&ended);
            committed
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
        // Said in the registrar's own clock, so the screens count down what the
        // registrar will enforce; a dead deadline says nothing.
        let expires_in_secs = ceremony
            .deadline()
            .remaining(&self.clock.now())
            .map(|left| left.as_secs());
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
            votes,
            publication,
            expires_in_secs: if request.expiry {
                expires_in_secs
            } else {
                None
            },
        })
    }

    /// End a claimed ceremony on a participant's signed word, and say truthfully
    /// whether that did anything. A decision that was already made stands (and
    /// is answered as too late, never as an abort); a link nobody has claimed is
    /// not touched (it stays usable and its registration stays).
    fn cancel(&self, request: &CancelRequest) -> Reply4 {
        let reply = {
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
            match ceremony.phase() {
                Phase::Committed => return fail(409, ErrorCode::WrongPhase),
                Phase::Unclaimed | Phase::Aborted(_) => return ok(&serde_json::json!({})),
                Phase::Claimed | Phase::Comparing => {}
            }
            ceremony.reject(request.role);
            let id = hex::encode(request.ceremony.0);
            state.secrets.remove(&id);
            state.activity.remove(&id);
            ok(&serde_json::json!({}))
        };
        self.release(&request.ceremony);
        reply
    }
}

fn id_of(text: &str) -> Option<CeremonyId> {
    hex::decode(text).ok()?.try_into().ok().map(Hex)
}

impl Registrar {
    /// Whether a participant-route request is one somebody in a live ceremony could
    /// have made: the ceremony exists and is in progress (or, for a status poll,
    /// merely exists) and, where the route carries a signature, it verifies under
    /// that role's key. Cheap, and it touches no publisher.
    fn from_a_participant(&self, route: Route, body: &[u8]) -> bool {
        let state = self.state.lock();
        let key_of = |ceremony: &Ceremony, role: Role| match role {
            Role::Issuer => Some(*ceremony.issuer()),
            Role::Presenter => ceremony.presenter().copied(),
        };
        let in_progress =
            |ceremony: &Ceremony| matches!(ceremony.phase(), Phase::Claimed | Phase::Comparing);
        match route {
            // A status poll is id-only (no side to authenticate), so it draws on the
            // participants' capacity only for a ceremony that is in progress.
            Route::Status => parse::<StatusRequest>(body).is_ok_and(|request| {
                state
                    .registry
                    .peek(&request.ceremony)
                    .is_some_and(|ceremony| in_progress(ceremony))
            }),
            Route::Commit => parse::<CommitRequest>(body).is_ok_and(|request| {
                state
                    .registry
                    .peek(&request.ceremony)
                    .filter(|ceremony| in_progress(ceremony))
                    .and_then(|ceremony| key_of(ceremony, request.role))
                    .is_some_and(|key| {
                        verify(
                            &key,
                            &commitment_message(
                                &request.ceremony,
                                request.role,
                                &request.commitment.commitment.0,
                            ),
                            &request.commitment.signature,
                        )
                    })
            }),
            // A reveal proves nothing by itself, so it counts only if it opens the
            // commitment already on file for that role under that role's key.
            Route::Reveal => parse::<RevealRequest>(body).is_ok_and(|request| {
                state
                    .registry
                    .peek(&request.ceremony)
                    .filter(|ceremony| in_progress(ceremony))
                    .is_some_and(|ceremony| {
                        match (
                            key_of(ceremony, request.role),
                            ceremony.commitments()[request.role.index()],
                        ) {
                            (Some(key), Some(signed)) => {
                                commitment_of(
                                    &request.ceremony,
                                    request.role,
                                    &key,
                                    &request.contribution.0,
                                ) == signed.commitment.0
                            }
                            _ => false,
                        }
                    })
            }),
            Route::Vote => parse::<VoteRequest>(body).is_ok_and(|request| {
                request.vote.role == request.role
                    && state
                        .registry
                        .peek(&request.ceremony)
                        .filter(|ceremony| in_progress(ceremony))
                        .and_then(|ceremony| key_of(ceremony, request.role))
                        .is_some_and(|key| {
                            verify(
                                &key,
                                &vote_message(request.vote.role, &request.vote.transcript.0),
                                &request.vote.signature,
                            )
                        })
            }),
            Route::Cancel => parse::<CancelRequest>(body).is_ok_and(|request| {
                state
                    .registry
                    .peek(&request.ceremony)
                    .and_then(|ceremony| key_of(ceremony, request.role))
                    .is_some_and(|key| {
                        verify(
                            &key,
                            &cancel_message(&request.ceremony, request.role),
                            &request.signature,
                        )
                    })
            }),
            Route::MintChallenge | Route::Mint | Route::Claim => false,
        }
    }
}

impl Handler for Registrar {
    fn is_participant(&self, route: Route, body: &[u8]) -> bool {
        self.from_a_participant(route, body)
    }

    fn handle(&self, route: Route, body: &[u8]) -> (u16, Vec<u8>) {
        let outcome = (|| -> Result<Reply4, Reply4> {
            Ok(match route {
                Route::MintChallenge => self.mint_challenge(),
                Route::Mint => self.mint(&parse::<MintRequest>(body)?),
                Route::Claim => self.claim(&parse::<ClaimRequest>(body)?),
                Route::Commit => {
                    let request = parse::<CommitRequest>(body)?;
                    self.participate(&request.ceremony, |ceremony, now| {
                        ceremony.commit(request.role, request.commitment, now)
                    })
                }
                Route::Reveal => {
                    let request = parse::<RevealRequest>(body)?;
                    self.participate(&request.ceremony, |ceremony, now| {
                        ceremony.reveal(request.role, request.contribution.0, now)
                    })
                }
                Route::Vote => {
                    let request = parse::<VoteRequest>(body)?;
                    self.participate(&request.ceremony, |ceremony, now| {
                        ceremony.vote(request.role, request.vote, now)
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

    struct Clock {
        nanos: AtomicU64,
        /// Told (once per reading) when set: lets a test see *when* a reading is taken.
        watch: parking_lot::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl Clock {
        fn at(secs: u64) -> Self {
            Self {
                nanos: AtomicU64::new(secs * 1_000_000_000),
                watch: parking_lot::Mutex::new(None),
            }
        }
    }

    impl RegistrarClock for Clock {
        fn now(&self) -> ClockReading {
            if let Some(watch) = self.watch.lock().as_ref() {
                let _ = watch.send(());
            }
            ClockReading {
                boot: Hex([3; 16]),
                nanos: self.nanos.load(Ordering::SeqCst),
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
        let clock = Arc::new(Clock::at(secs));
        let me = unsafe { libc::geteuid() };
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let origin = format!(
            "https://127.0.0.1:{}",
            tcp.local_addr().expect("addr").port()
        );
        let publisher = Arc::new(
            Publisher::open(
                PublisherConfig {
                    root,
                    issuer: public_key(&issuer_key()),
                    state_dir: state.join("publisher"),
                    policy: RosterPolicy::Run { uid: me },
                    origin: origin.clone(),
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
            self.clock
                .nanos
                .store((secs * 1e9) as u64, Ordering::SeqCst);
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
                expiry: false,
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

    // ── review fixes ────────────────────────────────────────────────────────

    fn full_ceremony(f: &Fixture) -> crate::adapters::pair_client::testing::Outcome {
        let api = f.api();
        drive(
            &api,
            &api,
            &issuer_key(),
            &presenter_key(),
            &[Role::Issuer, Role::Presenter],
        )
        .expect("ceremony")
    }

    /// SEC-A07: an endpoint decides from votes it verified, not from the
    /// registrar's say-so.
    #[test]
    fn approvals_are_verified_from_signed_votes_and_not_from_the_registrars_booleans() {
        use crate::adapters::pair_client::{SavedCeremony, approvals};
        let f = fixture(1);
        let outcome = full_ceremony(&f);
        let id = outcome.link.ceremony;
        let status = outcome.status;
        let derived = derive(&id, &status).expect("derive");
        let saved = SavedCeremony::bind(&id, &status, &derived, 1).expect("saved");
        assert_eq!(approvals(&saved, &status), [true, true]);

        // A later status describing other keys (or another origin) is not this
        // ceremony, whatever its votes say.
        let stranger = SigningKey::from_bytes(&[99; 32]);
        let mut rekeyed = status.clone();
        rekeyed.presenter = Some(public_key(&stranger));
        assert_eq!(approvals(&saved, &rekeyed), [false, false]);
        let mut elsewhere_origin = status.clone();
        elsewhere_origin.origin = "https://elsewhere.example".to_owned();
        assert_eq!(approvals(&saved, &elsewhere_origin), [false, false]);

        // The same commitments with invented approvals prove nothing.
        let mut lying = status.clone();
        lying.votes = [None, None];
        lying.voted = [true, true];
        lying.publication = Publication::Published;
        assert_eq!(approvals(&saved, &lying), [false, false]);
        // A vote with a flipped signature, a vote of the other role, or one for another
        // transcript is not an approval.
        let mut forged = status.clone();
        if let Some(vote) = forged.votes[1].as_mut() {
            vote.signature.0[0] ^= 1;
        }
        assert_eq!(approvals(&saved, &forged), [true, false]);
        let mut swapped = status.clone();
        swapped.votes.swap(0, 1);
        assert_eq!(approvals(&saved, &swapped), [false, false]);
        let mut elsewhere = status;
        if let Some(vote) = elsewhere.votes[0].as_mut() {
            vote.transcript = Hex([9; 32]);
        }
        assert!(!approvals(&saved, &elsewhere)[0]);
    }

    /// CE-03: a cancel that arrives after the decision is told so; the pair stays.
    #[test]
    fn a_cancel_after_the_decision_is_not_an_abort_and_changes_nothing() {
        let f = fixture(1);
        let outcome = full_ceremony(&f);
        let id = outcome.link.ceremony;
        let api = f.api();
        let roster = f.roster();
        for (role, key) in [
            (Role::Presenter, presenter_key()),
            (Role::Issuer, issuer_key()),
        ] {
            let late = api.cancel(&id, role, &key).expect_err("too late");
            assert_eq!(refused(late), (409, ErrorCode::WrongPhase));
        }
        assert_eq!(f.roster(), roster);
        let status = api.status(&id).expect("status");
        assert_eq!(status.phase, Phase::Committed);
        assert_eq!(status.publication, Publication::Published);
    }

    /// SEC-A13: cancelling a link nobody has claimed neither ends it nor frees its
    /// registration; it stays usable.
    #[test]
    fn cancelling_an_unclaimed_link_leaves_it_usable_and_registered() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        api.cancel(&link.ceremony, Role::Issuer, &issuer_key())
            .expect("a no-op, honestly answered");
        let socket = SocketLink(f.dir.path().join("publish.sock"));
        assert_eq!(
            socket.call(&Request::Status {
                ceremony: link.ceremony
            }),
            Ok(Reply::State {
                publication: Publication::NotDecided
            }),
            "the publisher registration was released"
        );
        api.claim(&link, &presenter_key()).expect("still claimable");
    }

    /// SEC-A10: a decision that could not be saved is not a decision.
    #[test]
    fn a_decision_that_cannot_be_saved_is_never_exposed_or_published() {
        let f = fixture(1);
        let api = f.api();
        let (issuer, presenter) = (issuer_key(), presenter_key());
        let link = api.mint(&issuer).expect("mint");
        api.claim(&link, &presenter).expect("claim");
        let id = link.ceremony;
        api.commit(&id, Role::Issuer, &issuer, &[1; 32]).expect("c");
        api.commit(&id, Role::Presenter, &presenter, &[2; 32])
            .expect("c");
        api.reveal(&id, Role::Issuer, &[1; 32]).expect("r");
        api.reveal(&id, Role::Presenter, &[2; 32]).expect("r");
        let derived = derive(&id, &api.status(&id).expect("status")).expect("derive");
        api.vote(&id, Role::Issuer, &issuer, &derived.transcript)
            .expect("first yes");
        let state = f.dir.path().join("state");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).expect("lock");
        let failed = api
            .vote(&id, Role::Presenter, &presenter, &derived.transcript)
            .expect_err("the record cannot be saved");
        assert_eq!(refused(failed).0, 503);
        for _ in 0..3 {
            let status = api.status(&id).expect("status");
            assert_eq!(status.phase, Phase::Comparing, "a decision with no record");
            assert_eq!(status.publication, Publication::NotDecided);
        }
        assert_eq!(f.roster(), EMPTY);
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).expect("unlock");
        api.vote(&id, Role::Presenter, &presenter, &derived.transcript)
            .expect("retried yes");
        assert_eq!(
            api.status(&id).expect("status").publication,
            Publication::Published
        );
    }

    struct Flaky {
        inner: SocketLink,
        down: Arc<std::sync::atomic::AtomicBool>,
    }

    impl PublisherLink for Flaky {
        fn call(&self, request: &Request) -> Result<Reply, String> {
            if self.down.load(Ordering::SeqCst) {
                return Err("the publisher is restarting".to_owned());
            }
            self.inner.call(request)
        }
    }

    /// SEC-A11: after a registrar restart (the evidence is gone) a publisher outage
    /// is *unknown*, never a permanent refusal of a pair that was published.
    #[test]
    fn a_publisher_outage_after_a_restart_is_pending_not_refused() {
        let f = fixture(1);
        let outcome = full_ceremony(&f);
        let id = outcome.link.ceremony;
        let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let restarted = Registrar::open(
            RegistrarConfig {
                origin: f.origin.clone(),
                issuer: public_key(&issuer_key()),
            },
            f.clock.clone(),
            RegistrarStore::new(f.dir.path().join("state/registrar.json")),
            Box::new(Flaky {
                inner: SocketLink(f.dir.path().join("publish.sock")),
                down: down.clone(),
            }),
        )
        .expect("restarted");
        let status = |registrar: &Registrar| {
            let body = serde_json::to_vec(&StatusRequest {
                ceremony: id,
                expiry: false,
            })
            .expect("json");
            let (code, reply) = registrar.handle(Route::Status, &body);
            assert_eq!(code, 200);
            serde_json::from_slice::<StatusReply>(&reply)
                .expect("status")
                .publication
        };
        assert_eq!(status(&restarted), Publication::Pending);
        assert_eq!(
            status(&restarted),
            Publication::Pending,
            "asked again, still unknown"
        );
        down.store(false, Ordering::SeqCst);
        assert_eq!(status(&restarted), Publication::Published);
    }

    /// CE-04: a claim that waited for the state is judged on the clock at the moment
    /// it binds, not on a reading taken before it waited.
    #[test]
    fn a_claim_that_waited_is_judged_when_it_binds_not_when_it_arrived() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        let (tx, rx) = std::sync::mpsc::channel();
        let guard = f.registrar.state.lock();
        *f.clock.watch.lock() = Some(tx);
        let claimer = {
            let api = f.api();
            let link = link.clone();
            std::thread::spawn(move || api.claim(&link, &presenter_key()))
        };
        // Old behaviour reads the clock before waiting for the state; the right
        // behaviour reads it only once it holds the state. Either way the reading
        // we are about to move past has now been taken or is not yet due.
        let early = rx.recv_timeout(Duration::from_millis(400)).is_ok();
        f.set_clock(1.0 + 600.0);
        drop(guard);
        let outcome = claimer.join().expect("join");
        *f.clock.watch.lock() = None;
        assert!(!early, "the clock was read before the claim held the state");
        let refusal = outcome.expect_err("past the deadline by the time it binds");
        assert_eq!(refused(refusal), (410, ErrorCode::Expired));
    }

    /// SEC-A08 / CE-07: only requests a ceremony could have produced use the
    /// participants' capacity.
    #[test]
    fn only_requests_from_a_real_participant_count_as_participants() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        api.claim(&link, &presenter_key()).expect("claim");
        let id = link.ceremony;
        let status = serde_json::to_vec(&StatusRequest {
            ceremony: id,
            expiry: false,
        })
        .expect("json");
        let unknown = serde_json::to_vec(&StatusRequest {
            ceremony: Hex([0xee; 16]),
            expiry: false,
        })
        .expect("json");
        assert!(f.registrar.is_participant(Route::Status, &status));
        assert!(!f.registrar.is_participant(Route::Status, &unknown));
        assert!(!f.registrar.is_participant(Route::Vote, b"not json"));
        let forged = serde_json::to_vec(&VoteRequest {
            ceremony: id,
            role: Role::Presenter,
            vote: crate::domain::services::pairing::Vote {
                role: Role::Presenter,
                transcript: Hex([1; 32]),
                signature: Hex([2; 64]),
            },
        })
        .expect("json");
        assert!(!f.registrar.is_participant(Route::Vote, &forged));
        // A reveal counts only if it opens the commitment on file for its role.
        api.commit(&id, Role::Issuer, &issuer_key(), &[1; 32])
            .expect("commit");
        let reveal = |opening: u8| {
            serde_json::to_vec(&RevealRequest {
                ceremony: id,
                role: Role::Issuer,
                contribution: Hex([opening; 32]),
            })
            .expect("json")
        };
        assert!(f.registrar.is_participant(Route::Reveal, &reveal(1)));
        assert!(
            !f.registrar.is_participant(Route::Reveal, &reveal(9)),
            "a reveal that does not open the commitment drew a participant slot"
        );
    }

    /// SEC-A12 round 2: past its absolute deadline a poll no longer reports
    /// `Claimed`/`Comparing`, however many times it is asked.
    #[test]
    fn a_status_past_the_deadline_never_reports_a_live_phase() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        api.claim(&link, &presenter_key()).expect("claim");
        let id = link.ceremony;
        assert_eq!(api.status(&id).expect("status").phase, Phase::Claimed);
        f.set_clock(1.0 + 600.0);
        for _ in 0..3 {
            let status = api.status(&id).expect("status");
            assert!(
                matches!(status.phase, Phase::Aborted(_)),
                "still {:?} past the deadline",
                status.phase
            );
        }
    }

    /// A client that does not ask for the countdown (every older build) gets the
    /// reply shape it always got: its strict reader never meets the extra field.
    #[test]
    fn the_countdown_is_in_the_reply_only_for_a_client_that_asks() {
        let f = fixture(1);
        let api = f.api();
        let link = api.mint(&issuer_key()).expect("mint");
        let id = link.ceremony;
        let plain = serde_json::to_vec(&StatusRequest {
            ceremony: id,
            expiry: false,
        })
        .expect("json");
        assert!(
            !String::from_utf8_lossy(&plain).contains("expiry"),
            "old shape on the wire"
        );
        let (code, body) = f.registrar.handle(Route::Status, &plain);
        assert_eq!(code, 200);
        assert!(!String::from_utf8_lossy(&body).contains("expires_in_secs"));
        let asking = serde_json::to_vec(&StatusRequest {
            ceremony: id,
            expiry: true,
        })
        .expect("json");
        let (_, body) = f.registrar.handle(Route::Status, &asking);
        let reply: StatusReply = serde_json::from_slice(&body).expect("status");
        assert!(reply.expires_in_secs.is_some());
    }
}
