//! One endpoint's pairing, driven to its end (Story 26.2, ADR-26-2-01 §§3-5).
//!
//! Three front doors run exactly this and nothing else: `rustain pair` on the
//! server, the local TUI, and the daemon on behalf of an attached writer. The
//! session owns the protocol (claim, commitments, openings, the words, the vote,
//! the cancel) and the local half of the decision (the pending grant, the pin and
//! the route), and reports through one value, [`PairView`]. It decides nothing a
//! person should: the vote is sent only when a surface passes [`Command::Yes`], and
//! a surface that never does sends none.
//!
//! # Completion is verified here, not believed
//!
//! The registrar's `publication` field is a claim (RR-262-18). A session finishes a
//! pairing only after it has verified **both** signed votes itself against what it
//! saved when it showed the words ([`approvals`]) and this machine's own *yes*.
//! From then until the evidence exists the peer is **not trusted**: the grant is a
//! durable *probe-only* state outside ordinary admission (`PairJournal::begin_proving`:
//! no pin, no saved route, nothing message admission or the conversation reads). The
//! peer must answer a probe through the agreed relay, and that answer is bound to the
//! saved grant (ceremony, key, relay, generation); only then does
//! `PairJournal::promote` write the paired route and the pin. The session then says
//! the pair is *currently admitted*, with the key, relay and generation that were
//! proved; it never says this ceremony was published.
//!
//! # No presence inferred from status
//!
//! Status is id-only (RR-262-19). Nothing here reads "the other side is there" out
//! of a poll: the other side is known only by its signed commitment, opening and
//! vote.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use tokio::sync::watch;

use crate::adapters::pair_client::{
    Expectation, PairApi, SavedCeremony, approvals, bound_to_this_host, derive, fresh_contribution,
    public_key,
};
use crate::adapters::pair_journal::{JournalError, PairJournal};
use crate::adapters::pair_rendezvous::{CallError, Rendezvous};
use crate::adapters::pair_wire::{ErrorCode, PairLink, StatusReply};
use crate::domain::models::{PairEnding, PairReceipt, PairStage, PairView};
use crate::domain::services::pairing::{
    CeremonyId, Grant, GrantState, LedgerRefusal, PROVING_WINDOW_SECS, Phase, Proof, PublicKey,
    Role,
};

/// How often a session asks the registrar where the ceremony stands.
const POLL: Duration = Duration::from_millis(250);
/// How long consecutive failed requests are tolerated before the session gives up.
const LIVENESS: Duration = Duration::from_secs(30);
/// How long, after both approvals, the session waits for the peer to answer a probe.
const REACH_BUDGET: Duration = Duration::from_secs(45);
/// The pause between two probes of the same wait.
const REACH_PAUSE: Duration = Duration::from_millis(750);

/// A person's act, passed by the surface that owns the decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// *The words match.* Names the one-use token of the comparison it answers
    /// (carried by the view that showed the words): an answer meant for an earlier
    /// comparison, or one that was already used, is dropped and counts for nothing.
    Yes {
        /// The comparison's token.
        decision: u64,
    },
    /// *They differ* (or: leave now). Requests cancellation; claims nothing. Bound to
    /// the comparison it answers exactly like a *yes*: a delayed *no* for an earlier
    /// comparison cancels nothing. Before any words exist there is no comparison and
    /// the token is zero.
    No {
        /// The comparison's token, or zero before the words are shown.
        decision: u64,
    },
}

/// What a session asks of the transport owner: probe the peer of **this** probe-only
/// grant. The owner reads the grant itself; the fields only let it refuse a request
/// that does not match what it stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofRequest {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The peer identity the grant names.
    pub peer: String,
    /// The grant generation.
    pub generation: u64,
}

/// The running transport owner, as a session needs it: blocking, because a session
/// runs on its own thread.
pub trait OwnerPort: Send + Sync + 'static {
    /// One content-free probe of the grant's peer through the grant's relay.
    fn prove(&self, request: &ProofRequest) -> OwnerProof;
    /// End the **proof route** of a peer whose probe-only grant ended or was promoted
    /// (best effort; it also lapses by itself). A proof route is never an ordinary
    /// route, so this never depends on whether the peer is independently pinned.
    fn end_proof(&self, peer: &str);
}

/// The answer to a proof probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerProof {
    /// The granted key answered over the granted relay: what was proved, and the
    /// measured round trip.
    Proved {
        /// The evidence, as the owner reports it for its stored grant.
        proof: Proof,
        /// The round trip in milliseconds.
        rtt_ms: u64,
    },
    /// Not (yet) proved, with the owner's words.
    NotYet(String),
    /// No daemon carries this host's peer transport.
    NoOwner,
}

/// Everything a session needs from its host.
pub struct SessionEnv {
    /// The workspace whose roster the pairing writes.
    pub workspace: PathBuf,
    /// This host's identity key.
    pub key: SigningKey,
    /// The registrar requester for the link's origin and trust scope.
    pub rendezvous: Rendezvous,
    /// The relay URL the peer's route will name.
    pub relay_url: String,
    /// The transport owner.
    pub owner: Arc<dyn OwnerPort>,
}

/// A running session. Dropping it does not end the pairing: a surface that goes
/// away (Esc is *Later*) leaves the ceremony to its deadline.
pub struct Session {
    view: watch::Receiver<PairView>,
    commands: mpsc::Sender<Command>,
    serial: u64,
}

/// Source of session identities: a late timer or a queued act of one session can
/// never be taken for the next one's.
static NEXT_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Session {
    /// This session's identity, unique in the process.
    #[must_use]
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// The current view.
    #[must_use]
    pub fn view(&self) -> PairView {
        self.view.borrow().clone()
    }

    /// A receiver that wakes on every change of the view.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<PairView> {
        self.view.clone()
    }

    /// Pass a person's act to the session. `false` when the session has ended.
    pub fn send(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    /// Present `link`: claim it and run the comparison. Returns at once; the work
    /// is on its own thread.
    #[must_use]
    pub fn present(env: SessionEnv, link: PairLink) -> Self {
        let ceremony = link.ceremony;
        Self::spawn(env, Role::Presenter, ceremony, Some(link), None)
    }

    /// Mint a link as the delegated issuer (blocking), then run the comparison
    /// when someone presents it. The link is returned **once**, here, and is held
    /// by nothing else.
    pub fn issue(env: SessionEnv) -> Result<(Self, PairLink), PairEnding> {
        let api = PairApi::new(env.rendezvous.clone());
        let relay = relay_label(env.rendezvous.origin());
        let link = api
            .mint(&env.key)
            .map_err(|error| ending_for(&error, &relay))?;
        let ceremony = link.ceremony;
        let session = Self::spawn(env, Role::Issuer, ceremony, None, Some(()));
        Ok((session, link))
    }

    fn spawn(
        env: SessionEnv,
        role: Role,
        ceremony: CeremonyId,
        link: Option<PairLink>,
        minted: Option<()>,
    ) -> Self {
        let relay = relay_label(env.rendezvous.origin());
        let link_issuer = link.as_ref().map(|link| link.issuer);
        let first = PairView {
            issuer: role == Role::Issuer,
            relay: relay.clone(),
            peer: None,
            stage: if minted.is_some() {
                PairStage::WaitingForPeer {
                    expires_in_secs: None,
                }
            } else {
                PairStage::Contacting
            },
        };
        let (tx, rx) = watch::channel(first);
        let tx = Arc::new(tx);
        let tx_failed = Arc::clone(&tx);
        let relay_for_failure = relay.clone();
        let (commands, inbox) = mpsc::channel();
        let worker = Worker {
            api: PairApi::new(env.rendezvous.clone()),
            journal: PairJournal::for_workspace(&env.workspace),
            env,
            role,
            ceremony,
            relay,
            view: tx,
            inbox,
            peer: None,
            saved: None,
            words: None,
            alias: None,
            expires_in_secs: None,
            voted: false,
            link_issuer,
            contribution: [0; 32],
            decision: None,
            token: 0,
        };
        let spawned = std::thread::Builder::new()
            .name("rustain-pair".to_owned())
            .spawn(move || worker.run(link));
        if spawned.is_err() {
            // No thread, no pairing: the surface reads this as the final view.
            tx_failed.send_replace(PairView {
                issuer: role == Role::Issuer,
                relay: relay_for_failure,
                peer: None,
                stage: PairStage::Ended(PairEnding::Failed {
                    detail: "This machine could not start the pairing.".to_owned(),
                }),
            });
        }
        Self {
            view: rx,
            commands,
            serial: NEXT_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
}

/// `host[:port]` of an origin, the provenance a screen shows.
#[must_use]
pub fn relay_label(origin: &str) -> String {
    origin
        .strip_prefix("https://")
        .unwrap_or(origin)
        .trim_end_matches('/')
        .to_owned()
}

/// The ending a refused or failed request means before anything was decided.
#[must_use]
pub fn ending_for(error: &CallError, relay: &str) -> PairEnding {
    match error {
        CallError::Refused { reply, .. } => match reply.error {
            ErrorCode::Expired => PairEnding::Expired,
            ErrorCode::AlreadyUsed => PairEnding::AlreadyUsed,
            ErrorCode::BadLink
            | ErrorCode::Unknown
            | ErrorCode::BadRequest
            | ErrorCode::BadProof => PairEnding::Invalid,
            ErrorCode::Ended => PairEnding::PeerDeclined,
            ErrorCode::NotDelegated
            | ErrorCode::RateLimited
            | ErrorCode::Busy
            | ErrorCode::Capacity
            | ErrorCode::Refused => PairEnding::Refused {
                retry_after_secs: reply.retry_after_secs,
            },
            ErrorCode::WrongPhase | ErrorCode::Unconfirmed | ErrorCode::Unavailable => {
                PairEnding::Failed {
                    detail: "The relay cannot take this step right now.".to_owned(),
                }
            }
        },
        CallError::Transport(_)
        | CallError::UnsafeDestination(_)
        | CallError::BadOrigin
        | CallError::Redirect => PairEnding::Unreachable {
            relay: relay.to_owned(),
        },
        CallError::Malformed => PairEnding::Failed {
            detail: "The relay sent an answer this build does not understand.".to_owned(),
        },
    }
}

/// The local label for a peer key: derived, never taken from the other side.
#[must_use]
pub fn alias_for(key: &PublicKey) -> String {
    format!("agent-{}", hex::encode(&key.0[..4]))
}

struct Worker {
    api: PairApi,
    journal: PairJournal,
    env: SessionEnv,
    role: Role,
    ceremony: CeremonyId,
    relay: String,
    view: Arc<watch::Sender<PairView>>,
    inbox: mpsc::Receiver<Command>,
    peer: Option<String>,
    saved: Option<SavedCeremony>,
    words: Option<[&'static str; 3]>,
    alias: Option<String>,
    expires_in_secs: Option<u64>,
    voted: bool,
    /// The issuer the pasted link named (the presenter side).
    link_issuer: Option<PublicKey>,
    /// This endpoint's own contribution to the transcript.
    contribution: [u8; 32],
    /// The one-use token of the comparison now on screen; consumed by the first
    /// matching `Yes`.
    decision: Option<u64>,
    /// The token shown with this comparison's words (kept after it is consumed so
    /// every later view of the same comparison carries the same value).
    token: u64,
}

/// What the comparison loop concluded.
enum Concluded {
    Both,
    Ended(PairEnding),
}

impl Worker {
    fn set(&self, stage: PairStage) {
        self.view.send_replace(PairView {
            issuer: self.role == Role::Issuer,
            relay: self.relay.clone(),
            peer: self.peer.clone(),
            stage,
        });
    }

    fn end(&self, ending: PairEnding) {
        self.set(PairStage::Ended(ending));
    }

    fn run(mut self, link: Option<PairLink>) {
        if let Some(link) = link {
            if let Some(ending) = self.claim(&link) {
                self.end(ending);
                return;
            }
        }
        if let Err(ending) = self.exchange() {
            // Before the words nothing was voted, so no grant can be finished.
            self.discard_pending();
            self.end(ending);
            return;
        }
        match self.compare() {
            Concluded::Both => self.finalize(),
            Concluded::Ended(ending) => {
                // An ended pairing leaves no pending grant that anything could finish.
                self.discard_pending();
                self.end(ending);
            }
        }
    }

    /// Claim the link. `Some(ending)` when it did not take; for an unreachable
    /// relay or a link the registrar refuses, nothing was claimed.
    fn claim(&mut self, link: &PairLink) -> Option<PairEnding> {
        if self.left_before_words() {
            return Some(PairEnding::LinkUnused);
        }
        match self.api.claim(link, &self.env.key) {
            Ok(()) => None,
            Err(error) => Some(ending_for(&error, &self.relay)),
        }
    }

    /// Whether a person left before the words were shown. A `Yes` cannot exist yet.
    fn left_before_words(&self) -> bool {
        let mut left = false;
        while let Ok(command) = self.inbox.try_recv() {
            // Only an answer that names no comparison: before the words there is none,
            // and a *no* for a comparison that exists is not this one.
            left |= cancels(command, 0);
        }
        left
    }

    /// Whether the other side has bound itself to the ceremony (always, for the
    /// presenter: it claimed).
    fn claimed(&self) -> bool {
        self.role == Role::Presenter || self.peer.is_some()
    }

    /// Commitments, openings, and the derivation of the words.
    fn exchange(&mut self) -> Result<(), PairEnding> {
        let id = self.ceremony;
        let Some(contribution) = fresh_contribution() else {
            return Err(PairEnding::Failed {
                detail: "This machine has no source of randomness.".to_owned(),
            });
        };
        self.contribution = contribution;
        let (mut committed, mut revealed) = (false, false);
        let mut quiet_since = Instant::now();
        loop {
            if self.left_before_words() {
                if !self.claimed() {
                    return Err(PairEnding::Stopped);
                }
                return Err(self.cancel_request());
            }
            let status = match self.api.status(&id) {
                Ok(status) => {
                    quiet_since = Instant::now();
                    status
                }
                Err(error) => {
                    if quiet_since.elapsed() > LIVENESS || terminal_call(&error) {
                        return Err(ending_for(&error, &self.relay));
                    }
                    std::thread::sleep(POLL);
                    continue;
                }
            };
            self.note_expiry(&status);
            match status.phase {
                Phase::Aborted(_) => return Err(PairEnding::PeerDeclined),
                Phase::Committed => {
                    return Err(PairEnding::Failed {
                        detail: "The pairing was decided without this side.".to_owned(),
                    });
                }
                Phase::Unclaimed => {
                    self.set(PairStage::WaitingForPeer {
                        expires_in_secs: self.expires_in_secs,
                    });
                    std::thread::sleep(POLL);
                    continue;
                }
                Phase::Claimed | Phase::Comparing => {}
            }
            if self.role == Role::Issuer
                && self.peer.is_none()
                && let Some(presenter) = status.presenter
            {
                self.peer = Some(alias_for(&presenter));
                self.set(PairStage::Contacting);
            }
            if !committed {
                match self
                    .api
                    .commit(&id, self.role, &self.env.key, &contribution)
                {
                    Ok(()) => committed = true,
                    Err(error) if terminal_call(&error) => {
                        return Err(ending_for(&error, &self.relay));
                    }
                    Err(_) => {
                        std::thread::sleep(POLL);
                        continue;
                    }
                }
            }
            if status.commitments.iter().all(Option::is_some) && !revealed {
                match self.api.reveal(&id, self.role, &contribution) {
                    Ok(()) => revealed = true,
                    Err(error) if terminal_call(&error) => {
                        return Err(ending_for(&error, &self.relay));
                    }
                    Err(_) => {}
                }
            }
            if status.openings.iter().all(Option::is_some) {
                return self.show_words(&status);
            }
            std::thread::sleep(POLL);
        }
    }

    /// Derive the words, record the pending grant **before any yes**, and show
    /// them. A registrar that shows the two screens different histories yields two
    /// different word triples; this side derives its own.
    fn show_words(&mut self, status: &StatusReply) -> Result<(), PairEnding> {
        let Some(derived) = derive(&self.ceremony, status) else {
            return Err(PairEnding::Failed {
                detail: "The exchange did not verify (a commitment or opening did not check)."
                    .to_owned(),
            });
        };
        // Before any words are shown or anything is recorded: this must be **this
        // host's** ceremony, whatever identities the registrar chose to present.
        if !bound_to_this_host(
            &Expectation {
                ceremony: &self.ceremony,
                role: self.role,
                key: public_key(&self.env.key),
                link_issuer: self.link_issuer,
                origin: self.env.rendezvous.origin(),
                contribution: &self.contribution,
            },
            status,
        ) {
            return Err(PairEnding::Invalid);
        }
        let remote = match self.role {
            Role::Issuer => status.presenter,
            Role::Presenter => Some(status.issuer),
        };
        let Some(remote) = remote else {
            return Err(PairEnding::Invalid);
        };
        let alias = alias_for(&remote);
        self.peer = Some(alias.clone());
        if let Err(error) = self.journal.begin_pending_routed(
            self.ceremony,
            &alias,
            remote,
            Some(self.env.relay_url.clone()),
        ) {
            return Err(PairEnding::Failed {
                detail: format!("This machine could not record the pairing ({error})."),
            });
        }
        let Ok(Some(grant)) = self.journal.grant(&self.ceremony) else {
            return Err(PairEnding::Failed {
                detail: "This machine could not read back the pairing it recorded.".to_owned(),
            });
        };
        let Some(saved) = SavedCeremony::bind(&self.ceremony, status, &derived, grant.generation)
        else {
            return Err(PairEnding::Invalid);
        };
        self.saved = Some(saved);
        self.words = Some(derived.words);
        self.alias = Some(alias);
        // One fresh, unguessable token per comparison; zero is never issued.
        let mut raw = [0_u8; 8];
        let Some(fresh) = fresh_contribution() else {
            return Err(PairEnding::Failed {
                detail: "This machine has no source of randomness.".to_owned(),
            });
        };
        raw.copy_from_slice(&fresh[..8]);
        self.token = u64::from_le_bytes(raw) | 1;
        self.decision = Some(self.token);
        self.show_comparing();
        Ok(())
    }

    fn show_comparing(&self) {
        let Some(words) = self.words else { return };
        self.set(PairStage::Comparing {
            words: words.map(str::to_owned),
            expires_in_secs: self.expires_in_secs,
            voted: self.voted,
            decision: self.token,
        });
    }

    fn note_expiry(&mut self, status: &StatusReply) {
        if let Some(left) = status.expires_in_secs {
            self.expires_in_secs = Some(left);
        }
    }

    /// Words are on screen: wait for a person, send the vote, and watch for both
    /// approvals. Returns when this side trusts the pair, or the pairing ended.
    fn compare(&mut self) -> Concluded {
        let id = self.ceremony;
        let mut detached = false;
        let mut quiet_since = Instant::now();
        loop {
            match self.inbox.recv_timeout(POLL) {
                Ok(Command::Yes { decision }) if !self.voted && self.decision == Some(decision) => {
                    // One use: a second `Yes` for this comparison finds no token.
                    self.decision = None;
                    if let Some(saved) = &self.saved {
                        let transcript = saved.transcript;
                        match self.api.vote(&id, self.role, &self.env.key, &transcript) {
                            Ok(()) => {}
                            Err(error) if terminal_call(&error) => {
                                return Concluded::Ended(ending_for(&error, &self.relay));
                            }
                            // A request that failed in flight may or may not have
                            // counted; the poll below reads the votes back, and this
                            // side already must not say "nothing was trusted".
                            Err(_) => {}
                        }
                        self.voted = true;
                        self.show_comparing();
                    }
                }
                // A decision for another comparison, or one already used, counts for
                // nothing and is never replayed.
                Ok(Command::Yes { .. }) => {}
                Ok(command) if cancels(command, self.token) => {
                    self.set(PairStage::Cancelling);
                    return Concluded::Ended(self.cancel_request());
                }
                // A *no* for another comparison (or from before the words) is as stale
                // as a stale *yes*: it cancels nothing.
                Ok(Command::No { .. }) => {}
                Err(RecvTimeoutError::Timeout) => {}
                // Every surface is gone. Nobody can decide for this side: a pairing
                // nobody confirmed ends; one already confirmed waits for its answer.
                Err(RecvTimeoutError::Disconnected) => {
                    if !self.voted {
                        let _ = self.cancel_request();
                        return Concluded::Ended(PairEnding::Cancelled);
                    }
                    detached = true;
                }
            }
            if detached {
                std::thread::sleep(POLL);
            }
            let status = match self.api.status(&id) {
                Ok(status) => {
                    quiet_since = Instant::now();
                    status
                }
                Err(error) => {
                    if terminal_call(&error) {
                        return Concluded::Ended(ending_for(&error, &self.relay));
                    }
                    if quiet_since.elapsed() > LIVENESS {
                        return Concluded::Ended(if self.voted {
                            PairEnding::Unknown
                        } else {
                            PairEnding::Failed {
                                detail: "Contact with the relay was lost.".to_owned(),
                            }
                        });
                    }
                    continue;
                }
            };
            self.note_expiry(&status);
            if let Some(saved) = &self.saved
                && settled(self.voted, saved, &status)
            {
                return Concluded::Both;
            }
            if matches!(status.phase, Phase::Aborted(_)) {
                return Concluded::Ended(PairEnding::PeerDeclined);
            }
            self.show_comparing();
        }
    }

    /// Ask the registrar to end the ceremony. The answer is authoritative only
    /// when the registrar gave it: an acknowledged abort is `Cancelled`; "the
    /// decision already has both confirmations" is `CommitWon` (which says nothing
    /// about publication or admission); an answer that proves neither is
    /// reconciled against the ceremony's status and otherwise stays `Unknown`.
    fn cancel_request(&mut self) -> PairEnding {
        match self.api.cancel(&self.ceremony, self.role, &self.env.key) {
            Ok(()) => PairEnding::Cancelled,
            Err(CallError::Refused { reply, .. }) if reply.error == ErrorCode::WrongPhase => {
                PairEnding::CommitWon
            }
            Err(CallError::Refused { reply, .. }) if reply.error == ErrorCode::Expired => {
                PairEnding::Expired
            }
            Err(_) => self.reconcile(),
        }
    }

    /// A cancel that was lost, or that the relay could not match to a record: read
    /// the ceremony back a few times. Only an aborted or a decided phase settles it;
    /// a missing record or silence is `Unknown`, which claims nothing either way.
    fn reconcile(&self) -> PairEnding {
        for attempt in 0..4 {
            if attempt > 0 {
                std::thread::sleep(POLL);
            }
            match self.api.status(&self.ceremony) {
                Ok(status) => match status.phase {
                    Phase::Aborted(_) => return PairEnding::Cancelled,
                    Phase::Committed => return PairEnding::CommitWon,
                    _ => {}
                },
                Err(error) if terminal_call(&error) => break,
                Err(_) => {}
            }
        }
        PairEnding::Unknown
    }

    fn discard_pending(&self) {
        // `CommitWon` and `Unknown` also end this side's grant: the person said no
        // (or never said yes), so this machine pins nothing.
        let _ = self.journal.cancel(&self.ceremony);
    }

    /// Both approvals are verified against what this side saved **and** this
    /// session said yes. The grant is *probe-only* from here until the evidence
    /// exists (see [`conclude`]); only a promoted pairing is "paired".
    fn finalize(&mut self) {
        self.set(PairStage::Finalizing);
        let alias = self.alias.clone().unwrap_or_default();
        let words = self
            .words
            .map(|words| words.map(str::to_owned))
            .unwrap_or_default();
        match conclude(
            &self.journal,
            self.env.owner.as_ref(),
            &self.ceremony,
            REACH_BUDGET,
            REACH_PAUSE,
        ) {
            Conclusion::Paired {
                rtt_ms,
                peer,
                relay,
                generation,
            } => self.set(PairStage::Paired(PairReceipt {
                alias,
                relay: self.relay.clone(),
                rtt_ms,
                words,
                peer_key: peer,
                proved_relay: relay,
                generation,
            })),
            Conclusion::NotSaved(ending) => self.end(ending),
            Conclusion::Withdrawn { detail, unresolved } => {
                self.end(PairEnding::NotReached { detail, unresolved });
            }
        }
    }
}

/// How a finalization ended.
#[derive(Debug, PartialEq, Eq)]
enum Conclusion {
    /// The granted key answered a probe over the granted relay and the grant was
    /// promoted: the pair is currently admitted. Carries what was proved.
    Paired {
        rtt_ms: u64,
        peer: String,
        relay: String,
        generation: u64,
    },
    /// The roster would not take the grant: nothing was made.
    NotSaved(PairEnding),
    /// The grant never reached ordinary trust. `unresolved`: this machine could not
    /// record that it ended (it expires by itself and trusts nothing meanwhile).
    Withdrawn { detail: String, unresolved: bool },
}

/// Make the grant probe-only, require the evidence, then promote. The peer is **not
/// trusted** while the evidence is outstanding: no pin, no saved route, nothing
/// ordinary admission reads. The owner must prove, within `budget`, that the granted
/// key answered over the granted relay (the peer's probe path answers it from its
/// own probe-only grant); the evidence must match the saved grant exactly, and only
/// then does [`PairJournal::promote`] write the route and the pin under the roster
/// lock. A failure before that ends the probe-only grant and nothing else: a pin or
/// route this ceremony did not write is never touched.
fn conclude(
    journal: &PairJournal,
    owner: &dyn OwnerPort,
    ceremony: &CeremonyId,
    budget: Duration,
    pause: Duration,
) -> Conclusion {
    let grant = match journal.begin_proving(ceremony) {
        Ok(Some(grant)) => grant,
        Ok(None) => {
            return Conclusion::NotSaved(PairEnding::Failed {
                detail: "This machine's roster did not accept the peer.".to_owned(),
            });
        }
        Err(error) => {
            return Conclusion::NotSaved(PairEnding::Failed {
                detail: format!("This machine could not save the pairing ({error})."),
            });
        }
    };
    let request = ProofRequest {
        ceremony: *ceremony,
        peer: grant.remote.clone(),
        generation: grant.generation,
    };
    let started = Instant::now();
    let (proof, rtt_ms) = loop {
        let last = match owner.prove(&request) {
            OwnerProof::Proved { proof, rtt_ms } => break (proof, rtt_ms),
            OwnerProof::NoOwner => {
                owner.end_proof(&grant.remote);
                return withdraw(
                    journal,
                    &grant,
                    "No running rustain daemon carries this machine's peer transport, so the \
                     peer could not be probed. Start it (`rustain daemon start`)."
                        .to_owned(),
                    None,
                );
            }
            OwnerProof::NotYet(reason) => reason,
        };
        if started.elapsed() > budget {
            owner.end_proof(&grant.remote);
            return withdraw(journal, &grant, last, None);
        }
        std::thread::sleep(pause);
    };
    // The evidence the owner reports must be for the grant this session saved; the
    // journal checks the stored grant again under the roster lock.
    if proof.ceremony != *ceremony
        || proof.peer != grant.remote
        || proof.generation != grant.generation
    {
        owner.end_proof(&grant.remote);
        return withdraw(
            journal,
            &grant,
            "The probe answer was for another pairing.".to_owned(),
            None,
        );
    }
    let promoted = (&proof, rtt_ms);
    let conclusion = match journal.promote(&proof) {
        Ok(GrantState::Committed) => paired(&proof, rtt_ms),
        Ok(_) => withdraw(
            journal,
            &grant,
            "The pairing was ended (revoked, or this machine's roster now names another key \
             for this peer) before it could be saved."
                .to_owned(),
            Some(promoted),
        ),
        Err(JournalError::Ledger(LedgerRefusal::RouteChanged)) => withdraw(
            journal,
            &grant,
            "The saved route for this peer changed while the pairing was being proven, so this \
             pairing did not overwrite it. Pair again."
                .to_owned(),
            Some(promoted),
        ),
        Err(error) => withdraw(
            journal,
            &grant,
            format!("The proven pairing could not be saved ({error}). It is not paired."),
            Some(promoted),
        ),
    };
    owner.end_proof(&grant.remote);
    conclusion
}

fn paired(proof: &Proof, rtt_ms: u64) -> Conclusion {
    Conclusion::Paired {
        rtt_ms,
        peer: proof.peer.clone(),
        relay: proof.relay.clone(),
        generation: proof.generation,
    }
}

/// End a probe-only grant and say what is and is not true. Only the grant this
/// ceremony recorded is ended: a pin, a route or a later replacement that exists
/// independently is never removed. The result is the **reconciled durable state**: ending a
/// grant runs recovery first, which can finish a proven promotion that was only
/// partly written; then the grant is paired (and says so), not withdrawn. When the end
/// cannot be recorded the surface is told so (an unproven grant lapses on its own).
fn withdraw(
    journal: &PairJournal,
    grant: &Grant,
    why: String,
    promoted: Option<(&Proof, u64)>,
) -> Conclusion {
    let mut detail = why;
    let ended = journal.cancel(&grant.ceremony);
    if let Some((proof, rtt_ms)) = promoted
        && matches!(
            journal.grant(&grant.ceremony),
            Ok(Some(ref now)) if now.state == GrantState::Committed
        )
    {
        return paired(proof, rtt_ms);
    }
    let mut unresolved = false;
    if let Err(error) = ended {
        unresolved = true;
        detail.push_str(&format!(
            " This machine could not record that the pending pairing ended ({error}). A pairing \
             that was never proven grants nothing and lapses by itself within {PROVING_WINDOW_SECS} \
             seconds; check `rustain peer list`, and if {alias} appears run `rustain peer \
             revoke {alias}`.",
            alias = grant.alias,
        ));
    }
    Conclusion::Withdrawn { detail, unresolved }
}

/// Whether `command` is a *no* for the comparison whose token is `token` (zero: none
/// exists yet). A *no* for another comparison, or a stray one, cancels nothing.
///
/// Before any words there is no comparison to name, so that leave carries the shared
/// token zero and is **not** a per-session capability. Why that is acceptable: a host
/// runs one session at a time and a new one starts only after the last is final, so
/// the only stray zero is a delayed leave of an earlier session, and its effect is to
/// cancel a pairing that has not shown its words yet. That fails closed: nothing was
/// voted, nothing is trusted, and the person simply pairs again.
fn cancels(command: Command, token: u64) -> bool {
    command == Command::No { decision: token }
}

/// Consume the comparison's one-use token: true only for the token of the comparison
/// now on screen, and only once. An answer meant for an earlier comparison, a guess,
/// or a repeat finds nothing and authorizes nothing.
fn take_decision(slot: &mut Option<u64>, offered: u64) -> bool {
    if *slot == Some(offered) {
        *slot = None;
        true
    } else {
        false
    }
}

/// Both approvals verified **and** this session's own affirmative decision made.
/// Two valid votes alone never finish a pairing on a machine whose operator did not
/// say yes in this session.
fn settled(voted: bool, saved: &SavedCeremony, status: &StatusReply) -> bool {
    voted && approvals(saved, status) == [true, true]
}

/// A refusal that will not change on retry: stop instead of polling.
fn terminal_call(error: &CallError) -> bool {
    match error {
        CallError::Refused { reply, .. } => !matches!(
            reply.error,
            ErrorCode::Unavailable | ErrorCode::Capacity | ErrorCode::RateLimited
        ),
        CallError::BadOrigin | CallError::UnsafeDestination(_) | CallError::Malformed => true,
        CallError::Redirect => true,
        CallError::Transport(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::Signer as _;

    use super::*;
    use crate::adapters::pair_client::testing::{key, status};
    use crate::domain::services::pairing::{Hex, Vote, vote_message};

    /// Two valid signed votes with no yes from this session never finish a pairing:
    /// a registrar that presented both identities cannot pin anything here.
    #[test]
    fn two_valid_votes_alone_never_finish_without_this_sessions_own_yes() {
        let id = Hex([9; 16]);
        let (issuer, me) = (key(1), key(2));
        let (mut reply, _, _) = status(&id, &issuer, &me);
        let transcript = [5_u8; 32];
        let vote = |role, signer: &SigningKey| Vote {
            role,
            transcript: Hex(transcript),
            signature: Hex(signer.sign(&vote_message(role, &transcript)).to_bytes()),
        };
        reply.votes = [
            Some(vote(Role::Issuer, &issuer)),
            Some(vote(Role::Presenter, &me)),
        ];
        let saved = SavedCeremony {
            ceremony: id,
            origin: reply.origin.clone(),
            deadline: reply.deadline,
            issuer: reply.issuer,
            presenter: reply.presenter.expect("presenter"),
            transcript,
            generation: 1,
        };
        assert_eq!(
            approvals(&saved, &reply),
            [true, true],
            "control: both votes verify"
        );
        assert!(!settled(false, &saved, &reply), "no local yes, no pairing");
        assert!(
            settled(true, &saved, &reply),
            "with the local yes it settles"
        );
    }

    /// B04: a delayed decision from a previous comparison cannot authorize the next;
    /// a token works once.
    #[test]
    fn a_decision_names_its_comparison_and_works_once() {
        let (first, second) = (11_u64, 13_u64);
        // The first comparison's token is spent, or never answered and replaced.
        let mut slot = Some(first);
        assert!(take_decision(&mut slot, first));
        assert!(!take_decision(&mut slot, first), "a repeat is refused");
        // The next comparison issues a new token: the delayed old one is refused.
        slot = Some(second);
        assert!(
            !take_decision(&mut slot, first),
            "a delayed decision is refused"
        );
        assert!(!take_decision(&mut slot, 0), "no token is not a token");
        assert!(
            take_decision(&mut slot, second),
            "the right one still works"
        );
    }

    /// A scripted owner: what each probe answers, and what was asked to be removed.
    struct FakeOwner {
        answers: parking_lot::Mutex<std::collections::VecDeque<OwnerProof>>,
        requests: parking_lot::Mutex<Vec<ProofRequest>>,
        removed: parking_lot::Mutex<Vec<String>>,
        /// Runs on each probe (a test's way to act while the probe is in flight).
        during: Box<dyn Fn() + Send + Sync>,
    }

    impl FakeOwner {
        fn new(answers: Vec<OwnerProof>) -> Self {
            Self {
                answers: parking_lot::Mutex::new(answers.into()),
                requests: parking_lot::Mutex::new(Vec::new()),
                removed: parking_lot::Mutex::new(Vec::new()),
                during: Box::new(|| {}),
            }
        }
    }

    impl OwnerPort for FakeOwner {
        fn prove(&self, request: &ProofRequest) -> OwnerProof {
            self.requests.lock().push(request.clone());
            (self.during)();
            let mut answers = self.answers.lock();
            if answers.len() > 1 {
                answers.pop_front().expect("scripted")
            } else {
                answers.front().cloned().expect("scripted")
            }
        }
        fn end_proof(&self, peer: &str) {
            self.removed.lock().push(peer.to_owned());
        }
    }

    const RELAY: &str = "https://relay.example/";

    fn provisional(dir: &std::path::Path) -> (PairJournal, CeremonyId) {
        let journal = PairJournal::for_workspace(dir);
        let id = Hex([3_u8; 16]);
        let peer = public_key(&key(5));
        journal
            .begin_pending_routed(id, "agent-x", peer, Some(RELAY.to_owned()))
            .expect("pending");
        (journal, id)
    }

    /// What a correct owner proves for the grant `provisional` records.
    fn evidence(journal: &PairJournal, id: &CeremonyId) -> Proof {
        let grant = journal.grant(id).expect("read").expect("grant");
        PairJournal::proof_for(&grant)
    }

    const BUDGET: Duration = Duration::from_millis(30);
    const PAUSE: Duration = Duration::from_millis(5);

    fn pinned_aliases(dir: &std::path::Path) -> Vec<String> {
        match crate::adapters::p2p_config::load_workspace_p2p_config(
            &crate::infrastructure::paths::workspace_p2p_config_path(dir),
        ) {
            crate::domain::models::P2pConfigState::Present(peers) => peers
                .iter()
                .filter(|peer| peer.pinned_identity().is_some())
                .map(|peer| peer.id.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// B02 / RR-262-32: the peer is not admitted while the evidence is outstanding.
    /// The owner is asked to prove while the roster still has no pin; the control (a
    /// proof for the exact grant) promotes, and the receipt data is what was proved.
    #[test]
    fn the_peer_is_admitted_only_after_the_proof_and_the_receipt_is_what_was_proved() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let seen_pins = Arc::new(parking_lot::Mutex::new(None));
        let mut owner = FakeOwner::new(vec![OwnerProof::Proved {
            proof: proof.clone(),
            rtt_ms: 4,
        }]);
        let probe_dir = dir.path().to_path_buf();
        let slot = Arc::clone(&seen_pins);
        owner.during = Box::new(move || {
            *slot.lock() = Some(pinned_aliases(&probe_dir));
        });
        assert_eq!(
            conclude(&journal, &owner, &id, BUDGET, PAUSE),
            Conclusion::Paired {
                rtt_ms: 4,
                peer: proof.peer.clone(),
                relay: proof.relay.clone(),
                generation: proof.generation,
            }
        );
        assert_eq!(
            seen_pins.lock().clone(),
            Some(Vec::new()),
            "while the probe was in flight nothing was pinned"
        );
        assert!(
            journal.is_paired("agent-x"),
            "control: promoted after the proof"
        );
        assert_eq!(pinned_aliases(dir.path()), ["agent-x"]);
        assert_eq!(owner.requests.lock()[0].generation, proof.generation);
    }

    /// B02: a finalization that lacks any evidence never pins, and says so.
    #[test]
    fn a_grant_without_its_evidence_is_never_admitted() {
        for (label, answers) in [
            ("no owner", vec![OwnerProof::NoOwner]),
            ("not yet", vec![OwnerProof::NotYet("not yet".into())]),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let (journal, id) = provisional(dir.path());
            let owner = FakeOwner::new(answers);
            let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
            assert!(
                matches!(
                    outcome,
                    Conclusion::Withdrawn {
                        unresolved: false,
                        ..
                    }
                ),
                "{label}: {outcome:?}"
            );
            assert!(
                pinned_aliases(dir.path()).is_empty() && !journal.is_paired("agent-x"),
                "{label}: the peer was left admitted"
            );
            assert!(!journal.any_paired(), "{label}: nothing is paired");
            assert!(
                !journal.proving_peer(
                    &crate::domain::models::PeerId::parse(
                        &journal.grant(&id).unwrap().unwrap().remote
                    )
                    .unwrap()
                ),
                "{label}: the probe-only grant ended too"
            );
        }
    }

    /// RR-262-34: an answer that is not for this grant's key, relay or generation never
    /// yields "Paired", whatever the owner says about the round trip.
    #[test]
    fn an_answer_for_another_key_relay_or_generation_is_not_a_pairing() {
        let dir = tempfile::tempdir().expect("dir");
        let (probe, id) = provisional(dir.path());
        let right = evidence(&probe, &id);
        let other_peer = crate::domain::models::PeerId::from_public_key(&public_key(&key(8)).0)
            .expect("peer")
            .as_str()
            .to_owned();
        for wrong in [
            Proof {
                peer: other_peer,
                ..right.clone()
            },
            Proof {
                relay: "https://elsewhere.example/".into(),
                ..right.clone()
            },
            Proof {
                generation: right.generation + 1,
                ..right.clone()
            },
            Proof {
                ceremony: Hex([9; 16]),
                ..right.clone()
            },
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let (journal, id) = provisional(dir.path());
            let owner = FakeOwner::new(vec![OwnerProof::Proved {
                proof: wrong.clone(),
                rtt_ms: 1,
            }]);
            let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
            assert!(
                matches!(outcome, Conclusion::Withdrawn { .. }),
                "{wrong:?}: {outcome:?}"
            );
            assert!(
                pinned_aliases(dir.path()).is_empty() && !journal.any_paired(),
                "{wrong:?} produced trust"
            );
        }
    }

    /// RR-262-34: a revoke that lands between the probe and the promotion cannot be
    /// overtaken by the proof: the grant is fenced, the proof is refused, nothing is
    /// pinned.
    #[test]
    fn a_revoke_during_the_probe_leaves_nothing_paired() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let mut owner = FakeOwner::new(vec![OwnerProof::Proved { proof, rtt_ms: 2 }]);
        let racing = PairJournal::for_workspace(dir.path());
        owner.during = Box::new(move || {
            racing.revoke("agent-x").expect("revoke");
        });
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        assert!(
            matches!(outcome, Conclusion::Withdrawn { .. }),
            "{outcome:?}"
        );
        assert!(pinned_aliases(dir.path()).is_empty() && !journal.any_paired());
    }

    /// RR-262-33: a failed proof removes only what this ceremony wrote. A pin the
    /// operator already had for the same key stays, and so does one that replaced it.
    #[test]
    fn a_failed_proof_never_removes_a_pin_it_did_not_write() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let peer = public_key(&key(5));
        let x = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, peer.0);
        let mine = crate::domain::models::PinnedKey::parse("EdDSA", x, None).expect("key");
        crate::adapters::p2p_config::pin_peer_in_workspace_config(
            &crate::infrastructure::paths::workspace_p2p_config_path(dir.path()),
            "agent-x",
            &mine,
        )
        .expect("the operator's own pin");
        let owner = FakeOwner::new(vec![OwnerProof::NotYet("no answer".into())]);
        assert!(matches!(
            conclude(&journal, &owner, &id, BUDGET, PAUSE),
            Conclusion::Withdrawn {
                unresolved: false,
                ..
            }
        ));
        assert_eq!(
            pinned_aliases(dir.path()),
            ["agent-x"],
            "the operator's pin stays"
        );
    }

    /// RR-262-33: when the end of the pending grant cannot be recorded the surface
    /// says so, and the peer is still not trusted with anything.
    #[test]
    fn a_cleanup_that_cannot_be_recorded_is_reported_unresolved() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let mut owner = FakeOwner::new(vec![OwnerProof::NotYet("no answer".into())]);
        let ledger = crate::infrastructure::paths::workspace_p2p_pairing_path(dir.path());
        owner.during = Box::new(move || {
            std::fs::write(&ledger, "{ not json").expect("damage the journal");
        });
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        let Conclusion::Withdrawn { detail, unresolved } = outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            unresolved,
            "cleanup failure is not 'it kept nothing': {detail}"
        );
        assert!(detail.contains("could not record"), "{detail}");
        assert!(
            pinned_aliases(dir.path()).is_empty() && !journal.any_paired(),
            "an unreadable journal admits nobody"
        );
    }

    /// Item 6: ending a grant runs recovery, which can finish a proven promotion that
    /// was only partly written. The reconciled durable state is what is reported: the
    /// pairing is then paired, never "withdrawn" while a pin and route are in place.
    #[test]
    fn a_withdrawal_reports_the_reconciled_durable_state() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let grant = journal.begin_proving(&id).expect("proving").expect("grant");
        let proof = PairJournal::proof_for(&grant);
        // The promotion's intent is recorded and the process died before the pin.
        journal.stage_commit(&id).expect("intent");
        assert!(pinned_aliases(dir.path()).is_empty());
        let outcome = withdraw(&journal, &grant, "later failure".into(), Some((&proof, 9)));
        assert!(
            matches!(outcome, Conclusion::Paired { rtt_ms: 9, .. }),
            "recovery finished the promotion; reporting withdrawn would be false: {outcome:?}"
        );
        assert_eq!(pinned_aliases(dir.path()), ["agent-x"]);
        // Control: a grant nothing proved is withdrawn.
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let grant = journal.begin_proving(&id).expect("proving").expect("grant");
        assert!(matches!(
            withdraw(&journal, &grant, "no answer".into(), None),
            Conclusion::Withdrawn {
                unresolved: false,
                ..
            }
        ));
        assert!(pinned_aliases(dir.path()).is_empty());
    }

    /// RR-262-36: a *no* names the comparison it answers; a delayed one for an earlier
    /// comparison, or a stray zero, is not a cancellation of the next.
    #[test]
    fn a_no_cancels_only_the_comparison_it_names() {
        assert!(
            cancels(Command::No { decision: 13 }, 13),
            "control: its own comparison"
        );
        assert!(
            !cancels(Command::No { decision: 11 }, 13),
            "a delayed no for the first"
        );
        assert!(!cancels(Command::No { decision: 0 }, 13), "a stray zero");
        assert!(
            !cancels(Command::No { decision: 13 }, 0),
            "a no for words not yet shown"
        );
        assert!(
            cancels(Command::No { decision: 0 }, 0),
            "before the words: a leave"
        );
        assert!(
            !cancels(Command::Yes { decision: 13 }, 13),
            "a yes is not a no"
        );
    }
}
