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
//! saved when it showed the words ([`approvals`]), has made the pin and the route
//! under the roster lock (`PairJournal::commit`), and has seen the peer answer a
//! probe through the route's relay: a fresh relay admission of the pair. It then says the
//! pair is *currently admitted*; it never says this ceremony was published.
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
use crate::adapters::pair_journal::{PairJournal, RevokeOutcome};
use crate::adapters::pair_rendezvous::{CallError, Rendezvous};
use crate::adapters::pair_wire::{ErrorCode, PairLink, StatusReply};
use crate::domain::models::{PairEnding, PairReceipt, PairStage, PairView};
use crate::domain::services::pairing::{CeremonyId, GrantState, Phase, PublicKey, Role};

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
    /// *They differ* (or: leave now). Requests cancellation; claims nothing.
    No,
}

/// The running transport owner, as a session needs it: blocking, because a session
/// runs on its own thread.
pub trait OwnerPort: Send + Sync + 'static {
    /// Turn the saved route into a live one.
    fn stage_route(&self, alias: &str) -> OwnerStep;
    /// One content-free probe through the paired route.
    fn probe(&self, alias: &str) -> OwnerProbe;
    /// Drop the live route and any warm connection of a peer whose provisional
    /// grant was withdrawn (best effort: the pin is already gone).
    fn remove_route(&self, peer: &str);
}

/// The answer to a route request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerStep {
    /// The route is live.
    Done,
    /// No daemon carries this host's peer transport.
    NoOwner,
    /// The owner (or the exchange) refused, with its words.
    Refused(String),
}

/// The answer to a probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerProbe {
    /// A matched answer over the agreed relay.
    Reached { rtt_ms: u64 },
    /// Not (yet) reached, with the owner's words.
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
            left |= command == Command::No;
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
                Ok(Command::No) => {
                    self.set(PairStage::Cancelling);
                    return Concluded::Ended(self.cancel_request());
                }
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
    /// session said yes. The grant is *provisional* from here until the evidence
    /// exists (see [`conclude`]); only a concluded pairing is "paired".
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
            &alias,
            REACH_BUDGET,
            REACH_PAUSE,
        ) {
            Conclusion::Paired { rtt_ms } => self.set(PairStage::Paired(PairReceipt {
                alias,
                relay: self.relay.clone(),
                rtt_ms,
                words,
            })),
            Conclusion::NotSaved(ending) => self.end(ending),
            Conclusion::Withdrawn { detail } => self.end(PairEnding::NotReached { detail }),
        }
    }
}

/// How a finalization ended.
#[derive(Debug, PartialEq, Eq)]
enum Conclusion {
    /// The route is live and the peer answered through the relay: the pair is
    /// currently admitted.
    Paired { rtt_ms: u64 },
    /// The roster would not take the grant: nothing was made.
    NotSaved(PairEnding),
    /// The grant was made provisionally and **withdrawn**: no pin, no route.
    Withdrawn { detail: String },
}

/// Make the grant, then require the evidence before it stays. The pin and the route
/// are made first because the proof needs them (the peer's frames must be admitted
/// for a probe to be answered); from then until the probe is answered the grant is
/// provisional. The owner must stage the route and the peer must answer a probe
/// through the relay within `budget`. Any step that fails withdraws the pin and the
/// route under the roster lock (a revoke, which also fences the grant) and drops the
/// live route, so a pairing that did not finish never stays admitted.
fn conclude(
    journal: &PairJournal,
    owner: &dyn OwnerPort,
    ceremony: &CeremonyId,
    alias: &str,
    budget: Duration,
    pause: Duration,
) -> Conclusion {
    match journal.commit(ceremony) {
        Ok(GrantState::Committed) => {}
        Ok(_) => {
            return Conclusion::NotSaved(PairEnding::Failed {
                detail: "This machine's roster did not accept the peer.".to_owned(),
            });
        }
        Err(error) => {
            return Conclusion::NotSaved(PairEnding::Failed {
                detail: format!("This machine could not save the pairing ({error})."),
            });
        }
    }
    match owner.stage_route(alias) {
        OwnerStep::Done => {}
        OwnerStep::NoOwner => {
            return withdraw(
                journal,
                owner,
                alias,
                "No running rustain daemon carries this machine's peer transport, so no route \
                 could be made. Start it (`rustain daemon start`)."
                    .to_owned(),
            );
        }
        OwnerStep::Refused(reason) => return withdraw(journal, owner, alias, reason),
    }
    let started = Instant::now();
    loop {
        let last = match owner.probe(alias) {
            OwnerProbe::Reached { rtt_ms } => return Conclusion::Paired { rtt_ms },
            OwnerProbe::NoOwner => {
                return withdraw(
                    journal,
                    owner,
                    alias,
                    "The running daemon went away.".to_owned(),
                );
            }
            OwnerProbe::NotYet(reason) => reason,
        };
        if started.elapsed() > budget {
            return withdraw(journal, owner, alias, last);
        }
        std::thread::sleep(pause);
    }
}

/// Withdraw a provisional grant and say what is and is not true.
fn withdraw(journal: &PairJournal, owner: &dyn OwnerPort, alias: &str, why: String) -> Conclusion {
    let mut detail = why;
    match journal.revoke(alias) {
        Ok(RevokeOutcome::Removed { peer, .. }) => {
            if let Some(peer) = peer {
                owner.remove_route(peer.as_str());
            }
        }
        Ok(RevokeOutcome::NothingRecorded) => {}
        Ok(RevokeOutcome::RosterUnreadable(reason)) => detail.push_str(&format!(
            " The saved pairing could not be removed ({reason}): run `rustain peer revoke \
             {alias}`."
        )),
        Err(error) => detail.push_str(&format!(
            " The saved pairing could not be removed ({error}): run `rustain peer revoke \
             {alias}`."
        )),
    }
    Conclusion::Withdrawn { detail }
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

    struct FakeOwner {
        step: OwnerStep,
        probe: OwnerProbe,
        removed: parking_lot::Mutex<Vec<String>>,
    }

    impl OwnerPort for FakeOwner {
        fn stage_route(&self, _: &str) -> OwnerStep {
            self.step.clone()
        }
        fn probe(&self, _: &str) -> OwnerProbe {
            self.probe.clone()
        }
        fn remove_route(&self, peer: &str) {
            self.removed.lock().push(peer.to_owned());
        }
    }

    fn provisional(dir: &std::path::Path) -> (PairJournal, CeremonyId) {
        let journal = PairJournal::for_workspace(dir);
        let id = Hex([3_u8; 16]);
        let peer = public_key(&key(5));
        journal
            .begin_pending_routed(
                id,
                "agent-x",
                peer,
                Some("https://relay.example".to_owned()),
            )
            .expect("pending");
        (journal, id)
    }

    /// B02: a finalization that lacks any evidence leaves no admitted pin; the
    /// control (everything succeeds) keeps it.
    #[test]
    fn a_grant_without_its_evidence_is_withdrawn_and_one_with_it_stays() {
        let budget = Duration::from_millis(30);
        let pause = Duration::from_millis(5);
        let owner = |step, probe| FakeOwner {
            step,
            probe,
            removed: parking_lot::Mutex::new(Vec::new()),
        };
        // Control: owner stages, the peer answers: paired, pin stays.
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let good = owner(OwnerStep::Done, OwnerProbe::Reached { rtt_ms: 4 });
        assert_eq!(
            conclude(&journal, &good, &id, "agent-x", budget, pause),
            Conclusion::Paired { rtt_ms: 4 }
        );
        assert!(journal.paired_route_ready("agent-x"), "control: pinned");
        // Failing evidence, one case each: the pin and the route are gone.
        for (step, probe) in [
            (OwnerStep::NoOwner, OwnerProbe::NoOwner),
            (OwnerStep::Refused("no".into()), OwnerProbe::NoOwner),
            (OwnerStep::Done, OwnerProbe::NotYet("not yet".into())),
            (OwnerStep::Done, OwnerProbe::NoOwner),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let (journal, id) = provisional(dir.path());
            let bad = owner(step.clone(), probe.clone());
            let outcome = conclude(&journal, &bad, &id, "agent-x", budget, pause);
            assert!(
                matches!(outcome, Conclusion::Withdrawn { .. }),
                "{step:?}/{probe:?}: {outcome:?}"
            );
            assert!(
                !journal.paired_route_ready("agent-x") && !journal.is_paired("agent-x"),
                "{step:?}/{probe:?}: the pin was left admitted"
            );
            assert!(!journal.any_paired(), "nothing is paired");
        }
    }
}
