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

use crate::adapters::pair_client::{PairApi, SavedCeremony, approvals, derive, fresh_contribution};
use crate::adapters::pair_journal::PairJournal;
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
    /// *The words match.*
    Yes,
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
}

impl Session {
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
        Self { view: rx, commands }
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
        self.show_comparing();
        Ok(())
    }

    fn show_comparing(&self) {
        let Some(words) = self.words else { return };
        self.set(PairStage::Comparing {
            words: words.map(str::to_owned),
            expires_in_secs: self.expires_in_secs,
            voted: self.voted,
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
                Ok(Command::Yes) if !self.voted => {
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
                Ok(Command::Yes) => {}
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
                && approvals(saved, &status) == [true, true]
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
    /// when the registrar gave it: an acknowledged abort is `Cancelled`; a
    /// decision that was already made is `CommitWon`; no answer is `Unknown`.
    fn cancel_request(&mut self) -> PairEnding {
        match self.api.cancel(&self.ceremony, self.role, &self.env.key) {
            Ok(()) => PairEnding::Cancelled,
            Err(CallError::Refused { reply, .. }) if reply.error == ErrorCode::WrongPhase => {
                PairEnding::CommitWon
            }
            Err(CallError::Refused { reply, .. })
                if matches!(reply.error, ErrorCode::Unknown | ErrorCode::Expired) =>
            {
                PairEnding::Expired
            }
            Err(_) => PairEnding::Unknown,
        }
    }

    fn discard_pending(&self) {
        // `CommitWon` and `Unknown` also end this side's grant: the person said no
        // (or never said yes), so this machine pins nothing.
        let _ = self.journal.cancel(&self.ceremony);
    }

    /// Both approvals are verified against what this side saved. Make the pin and
    /// the route, then see the peer answer through the relay.
    fn finalize(&mut self) {
        self.set(PairStage::Finalizing);
        let alias = self.alias.clone().unwrap_or_default();
        match self.journal.commit(&self.ceremony) {
            Ok(GrantState::Committed) => {}
            Ok(_) => {
                self.end(PairEnding::Failed {
                    detail: "This machine's roster did not accept the peer.".to_owned(),
                });
                return;
            }
            Err(error) => {
                self.end(PairEnding::Failed {
                    detail: format!("This machine could not save the pairing ({error})."),
                });
                return;
            }
        }
        let words = self
            .words
            .map(|words| words.map(str::to_owned))
            .unwrap_or_default();
        match self.env.owner.stage_route(&alias) {
            OwnerStep::Done => {}
            OwnerStep::NoOwner => {
                self.end(PairEnding::NotReached {
                    detail: format!(
                        "No running rustain daemon carries this machine's peer transport, so \
                         nothing could be probed. Start it (`rustain daemon start`), then run \
                         `rustain peer probe {alias}`."
                    ),
                });
                return;
            }
            OwnerStep::Refused(reason) => {
                self.end(PairEnding::NotReached { detail: reason });
                return;
            }
        }
        let started = Instant::now();
        let mut last: String;
        loop {
            match self.env.owner.probe(&alias) {
                OwnerProbe::Reached { rtt_ms } => {
                    self.set(PairStage::Paired(PairReceipt {
                        alias,
                        relay: self.relay.clone(),
                        rtt_ms,
                        words,
                    }));
                    return;
                }
                OwnerProbe::NoOwner => {
                    self.end(PairEnding::NotReached {
                        detail: format!(
                            "The running daemon went away. Start it, then run `rustain peer \
                             probe {alias}`."
                        ),
                    });
                    return;
                }
                OwnerProbe::NotYet(reason) => last = reason,
            }
            if started.elapsed() > REACH_BUDGET {
                self.end(PairEnding::NotReached { detail: last });
                return;
            }
            std::thread::sleep(REACH_PAUSE);
        }
    }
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
