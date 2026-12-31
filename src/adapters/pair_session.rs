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
//! durable *probe-only* state outside ordinary admission (`Pairings::begin_proving`:
//! no pin, no saved route, nothing message admission or the conversation reads). The
//! peer must answer a probe through the agreed relay, and that answer is bound to the
//! saved grant (ceremony, key, relay, generation); only then does
//! `Pairings::promote` write the paired route and the committed marker. The session then says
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
use crate::adapters::pair_rendezvous::{CallError, Rendezvous};
use crate::adapters::pair_wire::{ErrorCode, PairLink, StatusReply};
use crate::adapters::peer_authority::{JournalError, Known, Pairings, Saved};
use crate::domain::models::{
    PairConversation, PairEnding, PairReceipt, PairStage, PairView, PeerId,
};
use crate::domain::services::pairing::{
    AuthorityTuple, CeremonyId, Grant, GrantState, LedgerRefusal, PROVING_WINDOW_SECS, Phase,
    Proof, PublicKey, Role,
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
    /// *The words match, and let my agent and this peer talk*: a *yes* that is also the
    /// operator's explicit conversation opt-in for this peer (a distinct key on the words
    /// card, `t`). Bound to the comparison exactly like a plain *yes*; a plain *yes* never
    /// opts in.
    YesTalk {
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
/// grant. The request is the grant's whole authority tuple; the owner reads the grant
/// itself and refuses a request that is not exactly what it stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofRequest {
    /// The tuple the grant carries (ceremony, generation, alias, peer, agreed relay and
    /// the route revision it proposes).
    pub tuple: AuthorityTuple,
}

/// How the owner answered a handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandOff {
    /// The owner acknowledged exactly this tuple as installed.
    Done,
    /// The owner (or the local IPC before it) refused: nothing was installed for this
    /// tuple.
    Refused(String),
    /// No answer arrived: whether the owner installed the route is **unknown**.
    Unknown(String),
}

/// What the owner says about holding the ordinary route of one tuple.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// The owner holds exactly this tuple's ordinary route.
    Ready,
    /// The owner answered that it does not.
    NotInstalled(String),
    /// The owner could not be asked or did not answer.
    Unknown(String),
}

/// The running transport owner, as a session needs it: blocking, because a session
/// runs on its own thread.
pub trait OwnerPort: Send + Sync + 'static {
    /// Whether this owner can serve a pairing of this build at all, asked **before** any
    /// link is minted, any pairing state is written or any vote is sent. `Err` carries
    /// the reason (an older agent, or none running).
    fn preflight(&self) -> Result<(), String>;
    /// One content-free probe of the grant's peer through the grant's relay.
    fn prove(&self, request: &ProofRequest) -> OwnerProof;
    /// End the **proof lease** of `tuple` for a peer whose probe-only grant ended
    /// without being promoted (best effort; it also lapses by itself at the grant's own
    /// deadline). A proof lease is never an ordinary route, so this never depends on
    /// whether the peer is independently pinned, and a late end for another tuple is a
    /// no-op.
    fn end_proof(&self, tuple: &AuthorityTuple);
    /// The handoff of a **promoted** pairing, one sequenced step in the running owner:
    /// install `tuple`'s ordinary route in the live transport, then end its proof lease.
    /// `Done` only when the owner acknowledges exactly this tuple; a pairing that was
    /// replaced or revoked first is refused, never acknowledged.
    fn hand_off(&self, tuple: &AuthorityTuple) -> HandOff;
    /// Record the operator's conversation consent for the pending grant of `ceremony` with
    /// the peer holding `peer`'s endpoint key, in the daemon's tool-protected directory. The
    /// daemon checks the grant in the journal and judges the directory; nothing is recorded
    /// otherwise.
    fn record_consent(&self, _ceremony: &CeremonyId, _peer: &PublicKey) -> Result<(), String> {
        Err("this owner cannot record a consent".to_owned())
    }
    /// Whether the running daemon will let `peer`'s conversation messages through now, asked
    /// after the pairing stands and carries the operator's consent. `None`: not known (an owner
    /// that cannot be asked).
    fn conversation_verdict(&self, _peer: &PeerId) -> Option<ConversationVerdict> {
        None
    }
    /// Whether the owner holds `tuple`'s ordinary route now: the query that tells a lost
    /// acknowledgement from a refusal.
    fn ready(&self, tuple: &AuthorityTuple) -> Readiness;
}

/// What the running daemon says about letting a consented peer's messages through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConversationVerdict {
    /// Its messages are let through (queued; the agent may send to it).
    On,
    /// Saved and on, with a condition the operator should know (their own rule holds the
    /// peer's messages for them).
    Limited(String),
    /// Not on, and why (the profile turns it off or refuses the peer, the daemon needs a
    /// restart).
    NotOn(String),
}

/// The answer to a proof probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerProof {
    /// The granted key answered over the granted relay: what was proved for this tuple
    /// (a candidate for its route revision, not proof that revision is committed), the
    /// relay observed (stable at send and reply) for the exchange, and the measured round trip.
    Proved {
        /// The tuple the owner proved.
        tuple: AuthorityTuple,
        /// The canonical relay URL observed for the exchange (an observation, not proof of every byte).
        relay: String,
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
        env.owner
            .preflight()
            .map_err(|detail| PairEnding::OwnerIncompatible { detail })?;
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
            journal: Pairings::for_workspace(&env.workspace),
            env,
            role,
            ceremony,
            relay,
            view: tx,
            inbox,
            peer: None,
            remote: None,
            consent: None,
            finished: false,
            consent_note: None,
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
    journal: Pairings,
    env: SessionEnv,
    role: Role,
    ceremony: CeremonyId,
    relay: String,
    view: Arc<watch::Sender<PairView>>,
    inbox: mpsc::Receiver<Command>,
    peer: Option<String>,
    /// The other side's key, once the words are on screen.
    remote: Option<PublicKey>,
    /// What recording the operator's `t` consent on this ceremony's grant came to, once this
    /// side answered with it. The record is the grant's own: it ends with the grant.
    consent: Option<Result<(), String>>,
    /// The pairing was seen to succeed and its consent decision (stand a `t`, end the earlier
    /// records) was made: nothing of this ceremony is left to discard.
    finished: bool,
    /// What the replaced pairing's consent could not be made to do, for the receipt.
    consent_note: Option<String>,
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
        if let Err(detail) = self.env.owner.preflight() {
            // Before the claim, the words, a vote or any pairing state.
            self.end(PairEnding::OwnerIncompatible { detail });
            return;
        }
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
        // A pairing that did not succeed takes out its own candidate and nothing else: an
        // earlier standing record of the same peer is as it was.
        if self.consent.is_some()
            && !self.finished
            && let Some(remote) = self.remote
        {
            crate::adapters::peer_authority::discard_talk_candidate(
                &self.env.workspace,
                &self.ceremony,
                &remote,
            );
        }
    }

    /// The pairing was seen to succeed. Every other record of this peer's key is ended before
    /// the new grant can count for consent, and a `t`'s candidate then becomes the standing
    /// record; when the earlier records cannot be ended the peer is left withdrawn (it asks).
    /// What did not go through is told on the receipt.
    fn finish_consent(&mut self) {
        let Some(remote) = self.remote else { return };
        let talk = matches!(self.consent, Some(Ok(())));
        self.finished = true;
        if let Err(reason) = crate::adapters::peer_authority::finish_talk_consent(
            &self.env.workspace,
            &self.ceremony,
            &remote,
            talk,
        ) {
            if talk {
                self.consent = Some(Err(reason));
            } else {
                self.consent_note = Some(reason);
            }
        }
    }

    /// Record the operator's conversation consent for this ceremony and this peer's exact key,
    /// at this side's own *yes* and before the vote, in the daemon's tool-protected directory.
    /// It counts only while this ceremony's grant is the promoted pairing.
    fn record_consent(&mut self) {
        self.consent = Some(match self.remote {
            Some(remote) => self.env.owner.record_consent(&self.ceremony, &remote),
            None => Err("the peer's key is not known yet".to_owned()),
        });
    }

    /// What the receipt says about conversation, once the pairing stands: only what the
    /// running daemon will actually do.
    fn conversation_receipt(&self) -> Option<PairConversation> {
        if self.consent.is_none()
            && let Some(reason) = &self.consent_note
        {
            return Some(PairConversation::NotSaved {
                reason: reason.clone(),
            });
        }
        Some(match self.consent.as_ref()? {
            Err(reason) => PairConversation::NotSaved {
                reason: reason.clone(),
            },
            Ok(()) => {
                let verdict = self
                    .remote
                    .and_then(|remote| PeerId::from_public_key(&remote.0).ok())
                    .and_then(|peer| self.env.owner.conversation_verdict(&peer));
                match verdict {
                    Some(ConversationVerdict::On) => PairConversation::Allowed,
                    Some(ConversationVerdict::Limited(reason)) => {
                        PairConversation::Limited { reason }
                    }
                    Some(ConversationVerdict::NotOn(reason)) => PairConversation::NotOn { reason },
                    None => PairConversation::Limited {
                        reason: "the running daemon could not be asked whether it will let \
                                 its messages through"
                            .to_owned(),
                    },
                }
            }
        })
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
        self.remote = Some(remote);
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
                Ok(command)
                    if yes_of(command).is_some_and(|(decision, _)| {
                        !self.voted && self.decision == Some(decision)
                    }) =>
                {
                    // One use: a second `Yes` for this comparison finds no token.
                    self.decision = None;
                    if yes_of(command).is_some_and(|(_, talk)| talk) {
                        self.record_consent();
                    }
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
                Ok(Command::Yes { .. } | Command::YesTalk { .. }) => {}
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
        let conclusion = conclude(
            &self.journal,
            self.env.owner.as_ref(),
            &self.ceremony,
            REACH_BUDGET,
            REACH_PAUSE,
        );
        // Promoted and durable (live or not): the pairing succeeded, so its consent decision is
        // made now, before anything is shown.
        if matches!(
            conclusion,
            Conclusion::Paired { .. }
                | Conclusion::SavedNotLive { .. }
                | Conclusion::ReadinessUnknown { .. }
        ) {
            self.finish_consent();
        }
        match conclusion {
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
                conversation: self.conversation_receipt(),
            })),
            Conclusion::NotSaved(ending) => self.end(ending),
            Conclusion::Withdrawn { detail, unresolved } => {
                self.end(PairEnding::NotReached { detail, unresolved });
            }
            Conclusion::NotPromoted { detail, unresolved } => {
                self.end(PairEnding::NotPromoted { detail, unresolved });
            }
            Conclusion::Uncertain { detail } => self.end(PairEnding::Uncertain { detail }),
            Conclusion::SavedNotLive { detail } => self.end(PairEnding::SavedNotLive { detail }),
            Conclusion::ReadinessUnknown { detail } => {
                self.end(PairEnding::ReadinessUnknown { detail });
            }
            Conclusion::Ended { detail } => self.end(PairEnding::Ended { detail }),
        }
    }
}

/// How a finalization ended.
#[derive(Debug, PartialEq, Eq)]
enum Conclusion {
    /// The granted key answered a probe over the granted relay, the grant was promoted,
    /// the owner acknowledged **this tuple's** handoff and a current joined snapshot
    /// agrees: the pair is currently admitted. Carries what was proved.
    Paired {
        rtt_ms: u64,
        peer: String,
        relay: String,
        generation: u64,
    },
    /// The roster would not take the grant: nothing was made.
    NotSaved(PairEnding),
    /// The peer never answered, or its answer was not for this grant: the grant never
    /// reached ordinary trust. `unresolved`: this machine could not record that it
    /// ended (it expires by itself and trusts nothing meanwhile).
    Withdrawn { detail: String, unresolved: bool },
    /// The peer answered and the answer was for this grant, but the promotion did not
    /// happen (a revoke, a roster conflict, a route another writer changed): the
    /// grant ended. `detail` says what stayed on this machine, read from the files.
    NotPromoted { detail: String, unresolved: bool },
    /// The peer answered but what was durably saved is partial, cannot be read back or
    /// could not be confirmed durable: `detail` says what is known and what is not.
    Uncertain { detail: String },
    /// Promoted and durable (confirmed by a barrier-confirmed snapshot), but the running
    /// daemon confirmed it does not hold the ordinary route: the pairing is on file and
    /// the peer is trusted, and it is not live.
    SavedNotLive { detail: String },
    /// Promoted and durable, but whether the running daemon holds the route could not be
    /// established (the acknowledgement was lost and the owner could not be asked).
    ReadinessUnknown { detail: String },
    /// The pairing was saved or acknowledged and then replaced or revoked: `detail` says
    /// what the files hold now, never that the old pairing is trusted.
    Ended { detail: String },
}

/// Make the grant probe-only, require the evidence, then promote. The peer is **not
/// trusted** while the evidence is outstanding: no pin, no saved route, nothing
/// ordinary admission reads. The owner must prove, within `budget`, that the granted
/// key answered over the granted relay (the peer's probe path answers it from its
/// own probe-only grant); the evidence must be for this grant's exact authority tuple
/// (a candidate for the route revision it proposed), and only then does
/// [`Pairings::promote`] write the route and the committed marker under the roster lock
/// (the operator roster is never written). A failure before that ends the probe-only grant
/// and nothing else: a pin or route this ceremony did not write is never touched.
fn conclude(
    journal: &Pairings,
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
    let tuple = grant.tuple();
    let request = ProofRequest {
        tuple: tuple.clone(),
    };
    let started = Instant::now();
    let (relay, rtt_ms) = loop {
        let last = match owner.prove(&request) {
            OwnerProof::Proved {
                tuple: proved,
                relay,
                rtt_ms,
            } => {
                // The evidence is for the tuple this session saved, and is adopted as a
                // candidate for it, never from a later lookup by alias.
                if proved != tuple {
                    owner.end_proof(&tuple);
                    return withdraw(
                        journal,
                        &grant,
                        "The probe answer was for another pairing.".to_owned(),
                    );
                }
                break (relay, rtt_ms);
            }
            OwnerProof::NoOwner => {
                owner.end_proof(&tuple);
                return withdraw(
                    journal,
                    &grant,
                    "No running rustain daemon carries this machine's peer transport, so the \
                     peer could not be probed. Start it (`rustain daemon start`)."
                        .to_owned(),
                );
            }
            OwnerProof::NotYet(reason) => reason,
        };
        if started.elapsed() > budget {
            owner.end_proof(&tuple);
            return withdraw(journal, &grant, last);
        }
        std::thread::sleep(pause);
    };
    let proof = Proof {
        ceremony: tuple.ceremony,
        peer: tuple.peer.clone(),
        relay,
        generation: tuple.generation,
        alias: tuple.alias.clone(),
        route_rev: tuple.route_rev.clone(),
    };
    match journal.promote(&proof) {
        Ok(GrantState::Committed) => handoff(journal, owner, &grant, &proof, rtt_ms),
        Ok(_) | Err(JournalError::Ledger(LedgerRefusal::Terminal | LedgerRefusal::Superseded)) => {
            after_proof(
                journal,
                owner,
                &grant,
                (&proof, rtt_ms),
                "The pairing was ended (revoked, or this machine's roster now names another key \
                 for this peer) before it could be saved."
                    .to_owned(),
            )
        }
        Err(JournalError::Ledger(LedgerRefusal::Expired)) => after_proof(
            journal,
            owner,
            &grant,
            (&proof, rtt_ms),
            "The pairing ran out of time before it could be saved.".to_owned(),
        ),
        // Evidence the stored grant does not match (another relay, another revision):
        // not an answer for this pairing, so nothing was proven.
        Err(JournalError::Ledger(LedgerRefusal::ProofMismatch)) => {
            owner.end_proof(&tuple);
            withdraw(
                journal,
                &grant,
                "The probe answer was not for the relay this pairing agreed.".to_owned(),
            )
        }
        Err(JournalError::Ledger(LedgerRefusal::RouteChanged)) => after_proof(
            journal,
            owner,
            &grant,
            (&proof, rtt_ms),
            "The saved route for this peer changed while the pairing was being proven, so this \
             pairing did not overwrite it. Pair again."
                .to_owned(),
        ),
        Err(error) => after_proof(
            journal,
            owner,
            &grant,
            (&proof, rtt_ms),
            format!("The proven pairing could not be saved ({error})."),
        ),
    }
}

fn paired(proof: &Proof, rtt_ms: u64) -> Conclusion {
    Conclusion::Paired {
        rtt_ms,
        peer: proof.peer.clone(),
        relay: proof.relay.clone(),
        generation: proof.generation,
    }
}

/// The promoted pairing is durable: hand its ordinary route to the running owner and
/// end the proof lease in one sequenced step. "Paired" needs **both** the owner's
/// acknowledgement of exactly this tuple **and** a current joined, barrier-confirmed
/// snapshot afterwards. A refusal or a lost reply is settled from one such snapshot and,
/// where possible, from asking the owner whether it holds exactly this tuple's route:
/// confirmed ready, confirmed saved but not installed, or readiness unknown are three
/// different sentences.
fn handoff(
    journal: &Pairings,
    owner: &dyn OwnerPort,
    grant: &Grant,
    proof: &Proof,
    rtt_ms: u64,
) -> Conclusion {
    let tuple = grant.tuple();
    let acknowledged = match owner.hand_off(&tuple) {
        HandOff::Done => {
            let saved = crate::adapters::peer_authority::saved(journal, grant);
            if saved.unknown.is_none() && saved.joined {
                return paired(proof, rtt_ms);
            }
            None
        }
        HandOff::Refused(reason) => Some(format!(
            "The running daemon refused to install its route ({reason})."
        )),
        HandOff::Unknown(reason) => Some(format!(
            "The running daemon did not answer the handoff ({reason}), so whether it installed \
             the route is not known from that."
        )),
    };
    let cause = acknowledged.unwrap_or_else(|| {
        "The running daemon acknowledged the handoff, but the pairing is no longer joined to its \
         pin and route."
            .to_owned()
    });
    settle_handoff(journal, owner, grant, proof, rtt_ms, &cause)
}

/// What is true after a handoff that did not end in a confirmed pairing, from one
/// barrier-confirmed snapshot and, where the pairing still stands, the owner's own
/// answer about this exact tuple.
fn settle_handoff(
    journal: &Pairings,
    owner: &dyn OwnerPort,
    grant: &Grant,
    proof: &Proof,
    rtt_ms: u64,
    cause: &str,
) -> Conclusion {
    let tuple = grant.tuple();
    let saved = crate::adapters::peer_authority::saved(journal, grant);
    if let Some(why) = &saved.unknown {
        return Conclusion::Uncertain {
            detail: format!(
                "{cause} What this machine saved could not be confirmed ({why}): whether the \
                 pairing is saved, and whether any pin for {alias} admits {peer}, is unknown. \
                 Check `rustain peer list`; starting the daemon again settles a half-saved \
                 pairing.",
                alias = grant.alias,
                peer = grant.remote
            ),
        };
    }
    if !saved.joined {
        // Replaced or revoked: the current pin and route facts, never the old pairing as
        // trusted.
        owner.end_proof(&tuple);
        return Conclusion::Ended {
            detail: format!("{cause} {}", saved_facts(grant, &saved)),
        };
    }
    let readiness = owner.ready(&tuple);
    // The files were read before the owner was asked: a revoke or a replacement between
    // the two observations must not be reported as a pairing, **nor as saved and trusted**
    // beside a refusal or a daemon that could not be asked. Every reply, positive,
    // negative or unknown, is followed by a fresh barrier-confirmed read of the exact tuple,
    // and the words come from that read, never from the earlier one.
    let after = crate::adapters::peer_authority::saved(journal, grant);
    if let Some(why) = &after.unknown {
        return Conclusion::Uncertain {
            detail: format!(
                "{cause} What this machine saved could not be confirmed ({why}) after the \
                 daemon answered: whether the pairing stands is unknown."
            ),
        };
    }
    if !after.joined {
        owner.end_proof(&tuple);
        return Conclusion::Ended {
            detail: format!("{cause} {}", saved_facts(grant, &after)),
        };
    }
    match readiness {
        Readiness::Ready => paired(proof, rtt_ms),
        Readiness::NotInstalled(reason) => Conclusion::SavedNotLive {
            detail: format!(
                "The pairing with {alias} is saved (confirmed from the files) and this machine \
                 trusts it, but the running daemon does not hold its route ({reason}). {cause}",
                alias = grant.alias
            ),
        },
        Readiness::Unknown(reason) => Conclusion::ReadinessUnknown {
            detail: format!(
                "The pairing with {alias} is saved (confirmed from the files) and this machine \
                 trusts it. Whether the running daemon holds its route is unknown: it could not \
                 be asked ({reason}). {cause}",
                alias = grant.alias
            ),
        },
    }
}

/// What the files hold for a grant, in words: the pin, the route and the ledger, as
/// read now. A fact that could not be read is said to be unknown, never absent.
fn saved_facts(grant: &Grant, saved: &Saved) -> String {
    let alias = &grant.alias;
    let pin = match saved.operator_pin {
        Known::Yes => format!(
            "A pin for {alias} naming this peer IS on this machine's operator roster and still \
             admits it (your own pin; a pairing never writes it and ending one never removes it)"
        ),
        Known::No => {
            format!("No operator pin for {alias} naming this peer is on this machine's roster")
        }
        Known::Unknown => format!(
            "Whether an operator pin for {alias} naming this peer is on this machine's roster, \
             and so whether it admits that peer, is unknown (the roster could not be read)"
        ),
    };
    let route = match saved.route {
        Known::Yes => "a paired route for it is on file",
        Known::No => "no paired route for it is on file",
        Known::Unknown => "whether a paired route for it is on file is unknown",
    };
    let ledger = match saved.state {
        Some(GrantState::Committed) => "the pairing is recorded as saved",
        Some(GrantState::Cancelled) => "the pairing is recorded as ended",
        Some(GrantState::Committing) => "the pairing is recorded as half saved",
        Some(GrantState::Proving | GrantState::Pending) => "the pairing is recorded as not saved",
        None => "the pairing record cannot be read",
    };
    format!("{pin}; {route}; {ledger}.")
}

/// Report a failure **after** the peer answered, from what is durably there: end
/// whatever is still live (which runs recovery first, so a promotion that was only
/// partly written is finished, never reported as withdrawn), then read the pin, the
/// route and the ledger back through one barrier-confirmed snapshot. A pairing that
/// recovery finished is handed off and reported as it is; an ended grant says what
/// stayed; anything partial, unreadable or not confirmed durable says it is uncertain
/// and never "nothing was trusted".
fn after_proof(
    journal: &Pairings,
    owner: &dyn OwnerPort,
    grant: &Grant,
    (proof, rtt_ms): (&Proof, u64),
    cause: String,
) -> Conclusion {
    let ended = journal.cancel(&grant.ceremony);
    let saved = crate::adapters::peer_authority::saved(journal, grant);
    if let Some(why) = &saved.unknown {
        return Conclusion::Uncertain {
            detail: format!(
                "{cause} What this machine saved could not be confirmed ({why}): whether the \
                 pairing is saved, and whether any pin for {alias} admits {peer}, is unknown. \
                 Check `rustain peer list`; starting the daemon again finishes or ends a \
                 half-saved pairing.",
                alias = grant.alias,
                peer = grant.remote
            ),
        };
    }
    if saved.joined {
        return handoff(journal, owner, grant, proof, rtt_ms);
    }
    owner.end_proof(&grant.tuple());
    let facts = saved_facts(grant, &saved);
    let alias = &grant.alias;
    match (saved.state, ended) {
        (Some(GrantState::Cancelled), Ok(())) => Conclusion::NotPromoted {
            detail: format!("{cause} {facts}"),
            unresolved: false,
        },
        (Some(GrantState::Cancelled), Err(error)) => Conclusion::NotPromoted {
            detail: format!(
                "{cause} {facts} This machine could not record that the pending pairing ended \
                 ({error}); check `rustain peer list`."
            ),
            unresolved: true,
        },
        _ => Conclusion::Uncertain {
            detail: format!(
                "{cause} {facts} Check `rustain peer list`: if {alias} appears it is trusted now, \
                 and `rustain peer revoke {alias}` removes it. Starting the daemon again \
                 finishes or ends a half-saved pairing."
            ),
        },
    }
}

/// End a probe-only grant the peer never proved and say what is and is not true. Only
/// the grant this ceremony recorded is ended: a pin, a route or a later replacement that
/// exists independently is never removed. When the end cannot be recorded the surface is
/// told so (an unproven grant lapses on its own).
fn withdraw(journal: &Pairings, grant: &Grant, why: String) -> Conclusion {
    let mut detail = why;
    let ended = journal.cancel(&grant.ceremony);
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
/// The comparison a *yes* answers, and whether it carries the conversation opt-in.
fn yes_of(command: Command) -> Option<(u64, bool)> {
    match command {
        Command::Yes { decision } => Some((decision, false)),
        Command::YesTalk { decision } => Some((decision, true)),
        Command::No { .. } => None,
    }
}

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
    use crate::adapters::conversation::consent::ConsentStore;
    use crate::adapters::pair_client::testing::{key, status};
    use crate::adapters::peer_authority::PairJournal;
    use crate::domain::services::pairing::{Hex, Vote, vote_message};

    /// R5-262-07 / R7a: an owner that cannot serve a pairing of this build (an older agent
    /// that answers the version handshake with a refusal) stops **both** entries before any
    /// side effect: the issuer mints no link, the presenter claims none, no pairing state is
    /// written and no vote is sent. (The registrar here is unreachable, so any attempt to
    /// mint or claim would end as "unreachable", never as this refusal.)
    #[test]
    fn an_incompatible_owner_stops_both_entries_before_any_side_effect() {
        let dir = tempfile::tempdir().expect("tempdir");
        let owner = Arc::new(FakeOwner::new(vec![]));
        *owner.preflight.lock() = Err(
            "attach protocol version mismatch: daemon speaks v17, client speaks v18".to_owned(),
        );
        let env = |owner: Arc<FakeOwner>| SessionEnv {
            workspace: dir.path().to_path_buf(),
            key: key(1),
            rendezvous: crate::adapters::pair_rendezvous::Rendezvous::new(
                "https://127.0.0.1:9",
                crate::adapters::pair_tls::TlsScope::Normal,
                true,
            )
            .expect("origin"),
            relay_url: "https://relay.example/".to_owned(),
            owner,
        };
        let refused = |ending: &PairEnding| matches!(ending, PairEnding::OwnerIncompatible { detail } if detail.contains("v17"));
        // The issuer.
        let ending = match Session::issue(env(Arc::clone(&owner))) {
            Err(ending) => ending,
            Ok(_) => panic!("a link was minted for an incompatible owner"),
        };
        assert!(refused(&ending), "{ending:?}");
        // The presenter.
        let link = PairLink {
            origin: "https://127.0.0.1:9".to_owned(),
            issuer: crate::adapters::pair_client::public_key(&key(2)),
            ceremony: Hex([1; 16]),
            secret: Hex([2; 32]),
        };
        let session = Session::present(env(Arc::clone(&owner)), link);
        let deadline = Instant::now() + Duration::from_secs(20);
        let ended = loop {
            if let PairStage::Ended(ending) = session.view().stage {
                break ending;
            }
            assert!(Instant::now() < deadline, "the session never ended");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(refused(&ended), "{ended:?}");
        assert!(
            !PairJournal::for_workspace(dir.path()).exists(),
            "an incompatible owner left pairing state"
        );
        assert!(
            owner.requests.lock().is_empty(),
            "the owner was asked to prove"
        );
        // Control: a compatible owner gets past the preflight (and then fails at the
        // unreachable registrar, which is a different ending).
        *owner.preflight.lock() = Ok(());
        let ending = match Session::issue(env(Arc::clone(&owner))) {
            Err(ending) => ending,
            Ok(_) => panic!("an unreachable registrar minted a link"),
        };
        assert!(!refused(&ending), "{ending:?}");
    }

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

    /// The owner's evidence for `proof`: the tuple it names and the relay the exchange
    /// was observed on.
    fn proved(proof: Proof, rtt_ms: u64) -> OwnerProof {
        OwnerProof::Proved {
            tuple: AuthorityTuple {
                ceremony: proof.ceremony,
                generation: proof.generation,
                alias: proof.alias,
                peer: proof.peer,
                relay: proof.relay.clone(),
                route_rev: proof.route_rev,
            },
            relay: proof.relay,
            rtt_ms,
        }
    }

    /// A scripted owner: what each probe answers, and what was asked to be removed.
    struct FakeOwner {
        answers: parking_lot::Mutex<std::collections::VecDeque<OwnerProof>>,
        requests: parking_lot::Mutex<Vec<ProofRequest>>,
        removed: parking_lot::Mutex<Vec<String>>,
        /// Each handoff asked for, and what the owner answers.
        handoffs: parking_lot::Mutex<Vec<AuthorityTuple>>,
        handoff: parking_lot::Mutex<HandOff>,
        /// What the owner says when asked whether it holds the route.
        readiness: parking_lot::Mutex<Readiness>,
        /// What the owner says to the preflight compatibility check.
        preflight: parking_lot::Mutex<Result<(), String>>,
        /// What the owner says about letting the peer's conversation through (`None`: it
        /// cannot be asked).
        verdict: Option<ConversationVerdict>,
        /// What recording a consent answers (`None`: this owner cannot).
        consent: Option<Result<(), String>>,
        /// Runs on each probe (a test's way to act while the probe is in flight).
        during: Box<dyn Fn() + Send + Sync>,
        /// Runs when the handoff is asked for, before the owner answers.
        before_handoff: Box<dyn Fn() + Send + Sync>,
        /// Runs when readiness is asked for, before the owner answers.
        during_ready: Box<dyn Fn() + Send + Sync>,
    }

    impl FakeOwner {
        fn new(answers: Vec<OwnerProof>) -> Self {
            Self {
                answers: parking_lot::Mutex::new(answers.into()),
                requests: parking_lot::Mutex::new(Vec::new()),
                removed: parking_lot::Mutex::new(Vec::new()),
                handoffs: parking_lot::Mutex::new(Vec::new()),
                handoff: parking_lot::Mutex::new(HandOff::Done),
                preflight: parking_lot::Mutex::new(Ok(())),
                verdict: None,
                consent: None,
                readiness: parking_lot::Mutex::new(Readiness::Ready),
                during: Box::new(|| {}),
                before_handoff: Box::new(|| {}),
                during_ready: Box::new(|| {}),
            }
        }
    }

    impl OwnerPort for FakeOwner {
        fn preflight(&self) -> Result<(), String> {
            self.preflight.lock().clone()
        }

        fn prove(&self, request: &ProofRequest) -> OwnerProof {
            self.requests.lock().push(request.clone());
            (self.during)();
            let mut answers = self.answers.lock();
            let answer = if answers.len() > 1 {
                answers.pop_front().expect("scripted")
            } else {
                answers.front().cloned().expect("scripted")
            };
            // The owner proves for what it is asked: a scripted answer for this ceremony
            // that names no route revision (the script was written before the grant
            // proposed one) carries the revision the request names.
            match answer {
                OwnerProof::Proved {
                    mut tuple,
                    relay,
                    rtt_ms,
                } if tuple.ceremony == request.tuple.ceremony && tuple.route_rev.is_empty() => {
                    tuple.route_rev = request.tuple.route_rev.clone();
                    OwnerProof::Proved {
                        tuple,
                        relay,
                        rtt_ms,
                    }
                }
                other => other,
            }
        }
        fn end_proof(&self, tuple: &AuthorityTuple) {
            self.removed.lock().push(tuple.peer.clone());
        }
        fn hand_off(&self, tuple: &AuthorityTuple) -> HandOff {
            self.handoffs.lock().push(tuple.clone());
            (self.before_handoff)();
            self.handoff.lock().clone()
        }
        fn conversation_verdict(&self, _peer: &PeerId) -> Option<ConversationVerdict> {
            self.verdict.clone()
        }
        fn record_consent(&self, _ceremony: &CeremonyId, _peer: &PublicKey) -> Result<(), String> {
            self.consent
                .clone()
                .unwrap_or_else(|| Err("this owner cannot record a consent".to_owned()))
        }
        fn ready(&self, _tuple: &AuthorityTuple) -> Readiness {
            (self.during_ready)();
            self.readiness.lock().clone()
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
        match crate::adapters::peer_authority::raw::p2p_config::load_workspace_p2p_config(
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
        let mut owner = FakeOwner::new(vec![proved(proof.clone(), 4)]);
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
        assert!(
            pinned_aliases(dir.path()).is_empty(),
            "a pairing never writes the operator roster"
        );
        assert_eq!(owner.requests.lock()[0].tuple.generation, proof.generation);
        assert_eq!(
            owner
                .handoffs
                .lock()
                .iter()
                .map(|t| (t.ceremony, t.alias.clone()))
                .collect::<Vec<_>>(),
            [(id, "agent-x".to_owned())],
            "the ordinary route was handed to the running owner before the pairing was reported"
        );
    }

    /// R3-262-01: "paired" is reported only once the running owner has installed the
    /// ordinary route. When it cannot, the pairing is saved and trusted and is reported
    /// as exactly that (never as ready, never as "nothing was trusted").
    #[test]
    fn a_pairing_is_not_ready_before_the_running_owner_has_its_route() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let owner = FakeOwner::new(vec![proved(proof, 3)]);
        *owner.handoff.lock() = HandOff::Refused("the daemon is stopping".to_owned());
        *owner.readiness.lock() = Readiness::NotInstalled("the daemon is stopping".to_owned());
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        let Conclusion::SavedNotLive { detail } = &outcome else {
            panic!("a route that was never installed was reported ready: {outcome:?}");
        };
        assert!(detail.contains("the daemon is stopping"), "{detail}");
        assert!(
            journal.is_paired("agent-x") && pinned_aliases(dir.path()).is_empty(),
            "the pairing itself is durable, in the journal and not in the roster"
        );
        let statement = PairEnding::SavedNotLive {
            detail: detail.clone(),
        }
        .statement("agent-x");
        assert!(
            statement.contains("not ready") && !statement.contains("Nothing was trusted"),
            "{statement}"
        );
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
            let owner = FakeOwner::new(vec![proved(wrong.clone(), 1)]);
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
        let mut owner = FakeOwner::new(vec![proved(proof, 2)]);
        let racing = PairJournal::for_workspace(dir.path());
        owner.during = Box::new(move || {
            racing.revoke("agent-x").expect("revoke");
        });
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        // The peer did answer, so this is not "never answered": it is a proven pairing
        // that was ended before it could be saved.
        let Conclusion::NotPromoted { detail, unresolved } = outcome else {
            panic!("{outcome:?}");
        };
        assert!(!unresolved, "{detail}");
        assert!(
            detail.contains("No operator pin for agent-x") && detail.contains("recorded as ended"),
            "the detail is read from the files: {detail}"
        );
        assert!(pinned_aliases(dir.path()).is_empty() && !journal.any_paired());
        assert!(owner.handoffs.lock().is_empty(), "nothing was handed off");
    }

    /// R3-262-05: a promotion that wrote the route and then could not record its marker
    /// (the ledger write fails from then on) is reported from what is actually on disk: the
    /// route is there, no pin is (a pairing never writes one), the ledger says half saved,
    /// and nothing is authority until the marker. Never "nothing was trusted", never
    /// "paired".
    #[test]
    fn a_route_that_landed_before_its_marker_failed_is_reported_as_uncertain_never_paired() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let mut owner = FakeOwner::new(vec![proved(proof, 5)]);
        let racing = journal.clone();
        // The promotion's intent (the next write) is recorded; the write that marks it
        // done, and every one after it, fails with nothing written.
        owner.during = Box::new(move || racing.fail_saves(1, false));
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        let Conclusion::Uncertain { detail } = &outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            detail.contains("No operator pin for agent-x naming this peer")
                && detail.contains("a paired route for it is on file")
                && detail.contains("half saved")
                && detail.contains("rustain peer revoke agent-x"),
            "{detail}"
        );
        assert!(
            pinned_aliases(dir.path()).is_empty(),
            "no pin is ever written"
        );
        assert!(
            !journal.is_paired("agent-x"),
            "and the ledger never said so"
        );
        let statement = PairEnding::Uncertain {
            detail: detail.clone(),
        }
        .statement("agent-x");
        assert!(
            !statement.contains("Nothing was trusted") && !statement.contains("kept nothing"),
            "{statement}"
        );
        assert!(
            owner.handoffs.lock().is_empty(),
            "not ready, so not handed off"
        );
        // Control: once writes work again the next recovery finishes it.
        journal.heal_saves();
        journal.recover().expect("recovery");
        assert!(journal.is_paired("agent-x"));
    }

    /// R3-262-05: a write that reached the disk and still reported an error (the
    /// directory sync after the rename) is recognized from the files as the saved
    /// pairing it is: reported paired after the handoff, not withdrawn.
    #[test]
    fn a_marker_that_landed_despite_its_error_is_recognized_as_saved() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let mut owner = FakeOwner::new(vec![proved(proof, 6)]);
        let racing = journal.clone();
        owner.during = Box::new(move || racing.fail_saves(1, true));
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        assert!(
            matches!(outcome, Conclusion::Paired { rtt_ms: 6, .. }),
            "{outcome:?}"
        );
        assert_eq!(owner.handoffs.lock().len(), 1);
        journal.heal_saves();
        assert!(journal.is_paired("agent-x"));
    }

    /// R3-262-05: a route another writer changed while the pairing was proven ends the
    /// grant, and the report says what is on file: the independent route stands, no pin
    /// was written, nothing is trusted by this pairing.
    #[test]
    fn a_route_that_changed_is_reported_with_what_stays() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let mut owner = FakeOwner::new(vec![proved(proof, 2)]);
        let (reach, config) = (
            crate::infrastructure::paths::workspace_p2p_reach_path(dir.path()),
            crate::infrastructure::paths::workspace_p2p_config_path(dir.path()),
        );
        let peer =
            crate::domain::models::PeerId::from_public_key(&public_key(&key(5)).0).expect("peer");
        owner.during = Box::new(move || {
            // The operator's own pin and a refreshed address for the same peer.
            let x = base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                public_key(&key(5)).0,
            );
            let pinned = crate::domain::models::PinnedKey::parse("EdDSA", x, None).expect("key");
            crate::adapters::peer_authority::raw::p2p_config::pin_peer_in_workspace_config(
                &config, "agent-x", &pinned,
            )
            .expect("pin");
            let newer = crate::adapters::iroh::relay_only_address(
                &public_key(&key(5)).0,
                "https://refreshed.example/",
            )
            .expect("address");
            crate::adapters::peer_authority::raw::p2p_reach::record_peer_reach(
                &reach, &config, "agent-x", &peer, &newer, 2,
            )
            .expect("refresh");
        });
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        let Conclusion::NotPromoted { detail, .. } = &outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            detail.contains("route for this peer changed")
                && detail.contains(
                    "A pin for agent-x naming this peer IS on this machine's operator roster"
                )
                && detail.contains("no paired route for it is on file"),
            "{detail}"
        );
        assert!(!journal.is_paired("agent-x"));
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
        crate::adapters::peer_authority::raw::p2p_config::pin_peer_in_workspace_config(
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
    /// pairing is then paired, never "withdrawn" while its marker and route are in place.
    #[test]
    fn a_withdrawal_reports_the_reconciled_durable_state() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let grant = journal.begin_proving(&id).expect("proving").expect("grant");
        let proof = PairJournal::proof_for(&grant);
        // The promotion's intent is recorded and the process died before the pin.
        journal.stage_commit(&id).expect("intent");
        assert!(pinned_aliases(dir.path()).is_empty());
        let owner = FakeOwner::new(vec![OwnerProof::NoOwner]);
        let outcome = after_proof(
            &journal,
            &owner,
            &grant,
            (&proof, 9),
            "later failure".into(),
        );
        assert!(
            matches!(outcome, Conclusion::Paired { rtt_ms: 9, .. }),
            "recovery finished the promotion; reporting withdrawn would be false: {outcome:?}"
        );
        assert!(journal.is_paired("agent-x") && pinned_aliases(dir.path()).is_empty());
        assert_eq!(owner.handoffs.lock().len(), 1, "and it was handed off");
        // Control: a grant nothing proved is withdrawn.
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let grant = journal.begin_proving(&id).expect("proving").expect("grant");
        assert!(matches!(
            withdraw(&journal, &grant, "no answer".into()),
            Conclusion::Withdrawn {
                unresolved: false,
                ..
            }
        ));
        assert!(pinned_aliases(dir.path()).is_empty());
    }

    /// R3-262-05: "recorded as saved" is not "paired". A promoted grant whose route is no
    /// longer on file (removed by hand while the failure was being handled) is not reported
    /// paired, is not handed off, and the report says what is on file.
    #[test]
    fn a_promoted_grant_that_lost_its_route_is_not_reported_paired() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let grant = journal.begin_proving(&id).expect("proving").expect("grant");
        let proof = PairJournal::proof_for(&grant);
        assert_eq!(
            journal.promote(&proof).expect("promoted"),
            GrantState::Committed
        );
        let peer =
            crate::domain::models::PeerId::from_public_key(&public_key(&key(5)).0).expect("peer");
        crate::adapters::peer_authority::raw::p2p_reach::clear_paired_reach(
            &crate::infrastructure::paths::workspace_p2p_reach_path(dir.path()),
            &crate::infrastructure::paths::workspace_p2p_config_path(dir.path()),
            &["agent-x".to_owned()],
            Some(&peer),
        )
        .expect("the saved route is removed by hand");
        let owner = FakeOwner::new(vec![OwnerProof::NoOwner]);
        let outcome = after_proof(
            &journal,
            &owner,
            &grant,
            (&proof, 4),
            "later failure".into(),
        );
        let Conclusion::Uncertain { detail } = &outcome else {
            panic!("a pairing with no route behind it was reported paired: {outcome:?}");
        };
        assert!(
            detail.contains("no paired route for it is on file")
                && detail.contains("recorded as saved"),
            "{detail}"
        );
        assert!(owner.handoffs.lock().is_empty(), "nothing was handed off");
    }

    /// R3-262-01 / R6: the handoff's outcome is exact. A reply that never arrived is
    /// **unknown** and is settled by asking the owner about this very tuple: confirmed
    /// ready is paired, confirmed not installed is saved-not-live, an unanswered question is
    /// readiness unknown. A refusal is a refusal. The sentences differ from one another.
    #[test]
    fn a_lost_acknowledgement_is_unknown_and_distinguished_from_a_refusal() {
        let cases = [
            (
                HandOff::Unknown("the connection closed".into()),
                Readiness::Ready,
                "paired",
            ),
            (
                HandOff::Unknown("the connection closed".into()),
                Readiness::NotInstalled("no route held".into()),
                "saved-not-live",
            ),
            (
                HandOff::Unknown("the connection closed".into()),
                Readiness::Unknown("the daemon did not answer".into()),
                "readiness-unknown",
            ),
            (
                HandOff::Refused("the daemon is stopping".into()),
                Readiness::NotInstalled("the daemon is stopping".into()),
                "saved-not-live",
            ),
        ];
        let mut texts = Vec::new();
        for (answer, readiness, expected) in cases {
            let dir = tempfile::tempdir().expect("dir");
            let (journal, id) = provisional(dir.path());
            let proof = evidence(&journal, &id);
            let owner = FakeOwner::new(vec![proved(proof, 3)]);
            *owner.handoff.lock() = answer.clone();
            *owner.readiness.lock() = readiness;
            let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
            let (kind, detail) = match &outcome {
                Conclusion::Paired { .. } => ("paired", String::new()),
                Conclusion::SavedNotLive { detail } => ("saved-not-live", detail.clone()),
                Conclusion::ReadinessUnknown { detail } => ("readiness-unknown", detail.clone()),
                other => panic!("{answer:?}: {other:?}"),
            };
            assert_eq!(kind, expected, "{answer:?}: {outcome:?}");
            assert!(
                journal.is_paired("agent-x") && pinned_aliases(dir.path()).is_empty(),
                "in every case the pairing itself is saved and joined, with no roster pin"
            );
            texts.push(detail);
        }
        // A lost reply says the reply was lost; a refusal says it was refused.
        assert!(
            texts[1].contains("did not answer the handoff"),
            "{}",
            texts[1]
        );
        assert!(texts[3].contains("refused to install"), "{}", texts[3]);
        assert!(
            texts[2].contains("unknown") && !texts[2].contains("does not hold"),
            "{}",
            texts[2]
        );
    }

    /// R3-262-01: a refusal because the pairing was revoked (or replaced) first is
    /// settled from one snapshot and describes what the files hold **now**; the old
    /// pairing is never reported saved, trusted, ready or paired, and its lease ends.
    #[test]
    fn a_handoff_refused_after_a_revoke_describes_the_current_facts_not_the_old_pairing() {
        for acknowledged in [false, true] {
            let dir = tempfile::tempdir().expect("dir");
            let (journal, id) = provisional(dir.path());
            let proof = evidence(&journal, &id);
            let mut owner = FakeOwner::new(vec![proved(proof, 3)]);
            // The revoke lands after the promotion and before the handoff is judged.
            let racing = PairJournal::for_workspace(dir.path());
            owner.before_handoff = Box::new(move || {
                racing.revoke("agent-x").expect("revoke");
            });
            *owner.handoff.lock() = if acknowledged {
                // Even an owner that acknowledged cannot make a revoked pairing paired.
                HandOff::Done
            } else {
                HandOff::Refused("that pairing is no longer current".into())
            };
            let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
            let Conclusion::Ended { detail } = &outcome else {
                panic!("acknowledged {acknowledged}: {outcome:?}");
            };
            assert!(
                detail.contains("No operator pin for agent-x")
                    && detail.contains("recorded as ended"),
                "{detail}"
            );
            assert!(!journal.is_paired("agent-x") && pinned_aliases(dir.path()).is_empty());
            assert_eq!(
                owner.removed.lock().len(),
                1,
                "the ended pairing's lease was not ended"
            );
            let statement = PairEnding::Ended {
                detail: detail.clone(),
            }
            .statement("agent-x");
            assert!(
                statement.contains("no longer stands") && !statement.contains("is trusted"),
                "{statement}"
            );
        }
    }

    /// R5-262-04: a revoke that lands **between** the saved-facts read and the owner's
    /// "ready" answer (after a lost acknowledgement) is never reported as a pairing: the
    /// exact tuple is revalidated at the final boundary. Control: nothing changed.
    #[test]
    fn a_revoke_between_the_facts_and_the_ready_answer_is_not_reported_paired() {
        for revoke in [false, true] {
            let dir = tempfile::tempdir().expect("dir");
            let (journal, id) = provisional(dir.path());
            let proof = evidence(&journal, &id);
            let mut owner = FakeOwner::new(vec![proved(proof, 3)]);
            let racing = PairJournal::for_workspace(dir.path());
            if revoke {
                owner.during_ready = Box::new(move || {
                    racing.revoke("agent-x").expect("revoke");
                });
            }
            *owner.handoff.lock() = HandOff::Unknown("the connection closed".into());
            *owner.readiness.lock() = Readiness::Ready;
            let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
            if revoke {
                assert!(matches!(outcome, Conclusion::Ended { .. }), "{outcome:?}");
                assert!(!journal.is_paired("agent-x"));
            } else {
                assert!(
                    matches!(outcome, Conclusion::Paired { .. }),
                    "control: {outcome:?}"
                );
            }
        }
    }

    /// R6-262-05: a refusal or an unanswered readiness question is not followed by words
    /// from the earlier read either: a revoke between the facts and the reply is
    /// reported from the files as they are then, never as "saved and trusted".
    #[test]
    fn a_revoke_during_a_negative_or_unknown_readiness_reply_is_not_reported_saved_and_trusted() {
        for reply in [
            Readiness::NotInstalled("not held".into()),
            Readiness::Unknown("no answer".into()),
        ] {
            for revoke in [true, false] {
                let dir = tempfile::tempdir().expect("dir");
                let (journal, id) = provisional(dir.path());
                let proof = evidence(&journal, &id);
                let mut owner = FakeOwner::new(vec![proved(proof, 3)]);
                let racing = PairJournal::for_workspace(dir.path());
                if revoke {
                    owner.during_ready = Box::new(move || {
                        racing.revoke("agent-x").expect("revoke");
                    });
                }
                *owner.handoff.lock() = HandOff::Unknown("the connection closed".into());
                *owner.readiness.lock() = reply.clone();
                let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
                if revoke {
                    assert!(
                        matches!(outcome, Conclusion::Ended { .. }),
                        "{reply:?}: {outcome:?}"
                    );
                } else {
                    assert!(
                        matches!(
                            outcome,
                            Conclusion::SavedNotLive { .. } | Conclusion::ReadinessUnknown { .. }
                        ),
                        "control {reply:?}: {outcome:?}"
                    );
                }
            }
        }
    }

    /// R2 / R6: a roster that cannot be read after the handoff is **unknown**: neither
    /// "trusted" nor "no pin".
    #[test]
    fn a_roster_that_cannot_be_read_after_the_handoff_is_unknown_never_absent() {
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let proof = evidence(&journal, &id);
        let mut owner = FakeOwner::new(vec![proved(proof, 3)]);
        let config = crate::infrastructure::paths::workspace_p2p_config_path(dir.path());
        owner.before_handoff = Box::new(move || {
            std::fs::write(&config, "{ not json").expect("damage the roster");
        });
        *owner.handoff.lock() = HandOff::Unknown("the connection closed".into());
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        let (Conclusion::Ended { detail } | Conclusion::Uncertain { detail }) = &outcome else {
            panic!("{outcome:?}");
        };
        assert!(
            detail.contains("is unknown") && !detail.contains("No operator pin for agent-x"),
            "an unreadable roster was reported as absence: {detail}"
        );
    }

    /// R3-262-05 / R2 at the session: the marker's directory sync fails after its rename.
    /// The ledger reads `Committed`, and still nothing may be reported saved, paired or
    /// handed off; the outcome says what is unknown.
    #[test]
    fn a_failed_directory_sync_after_the_marker_is_uncertain_and_never_paired() {
        use crate::adapters::peer_authority::raw::p2p_config::dir_sync_fault;
        // How many directory syncs the work after the probe makes on a twin that succeeds.
        let twin = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(twin.path());
        let rustain = twin.path().join(".rustain");
        let mut owner = FakeOwner::new(vec![proved(evidence(&journal, &id), 3)]);
        let started = Arc::new(parking_lot::Mutex::new(0_usize));
        let slot = Arc::clone(&started);
        let counted = rustain.clone();
        owner.during = Box::new(move || *slot.lock() = dir_sync_fault::attempts(&counted));
        assert!(matches!(
            conclude(&journal, &owner, &id, BUDGET, PAUSE),
            Conclusion::Paired { .. }
        ));
        let total = dir_sync_fault::attempts(&rustain) - *started.lock();
        // After the probe: barrier and intent, barrier, route, marker, the barrier that
        // reads the result back, and the snapshot the handoff is judged on.
        assert_eq!(total, 7, "the sequence of syncs changed: {total}");

        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let rustain = dir.path().join(".rustain");
        let mut owner = FakeOwner::new(vec![proved(evidence(&journal, &id), 3)]);
        let armed = rustain.clone();
        // The marker's sync is the fifth after the probe: four succeed, then every sync
        // fails until it is healed.
        owner.during = Box::new(move || dir_sync_fault::inject_after(&armed, 4, None));
        let outcome = conclude(&journal, &owner, &id, BUDGET, PAUSE);
        let Conclusion::Uncertain { detail } = &outcome else {
            panic!("an undurable marker was reported as {outcome:?}");
        };
        assert!(
            detail.contains("could not be confirmed")
                && detail.contains("is unknown")
                && !detail.contains("is recorded as saved"),
            "{detail}"
        );
        assert!(
            owner.handoffs.lock().is_empty(),
            "handed off on unconfirmed state"
        );
        assert!(!journal.is_paired("agent-x"));
        // Control: the real barrier succeeds, and the same files are the pairing.
        dir_sync_fault::heal(&rustain);
        assert!(journal.is_paired("agent-x"));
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

    /// A worker for the consent steps alone, in `dir`, that has seen `remote`'s words.
    fn consent_worker(dir: &std::path::Path, owner: FakeOwner, remote: PublicKey) -> Worker {
        let rendezvous = Rendezvous::new(
            "https://127.0.0.1:9",
            crate::adapters::pair_tls::TlsScope::Normal,
            true,
        )
        .expect("origin");
        let (view, _) = watch::channel(PairView {
            issuer: true,
            relay: String::new(),
            peer: None,
            stage: PairStage::Contacting,
        });
        Worker {
            api: PairApi::new(rendezvous.clone()),
            journal: Pairings::for_workspace(dir),
            env: SessionEnv {
                workspace: dir.to_path_buf(),
                key: key(1),
                rendezvous,
                relay_url: RELAY.to_owned(),
                owner: Arc::new(owner),
            },
            role: Role::Issuer,
            ceremony: Hex([3_u8; 16]),
            relay: String::new(),
            view: Arc::new(view),
            inbox: mpsc::channel().1,
            peer: None,
            remote: Some(remote),
            consent: None,
            finished: false,
            consent_note: None,
            saved: None,
            words: None,
            alias: None,
            expires_in_secs: None,
            voted: false,
            link_issuer: None,
            contribution: [0; 32],
            decision: None,
            token: 0,
        }
    }

    fn peer_of(key_: &SigningKey) -> PeerId {
        PeerId::from_public_key(&public_key(key_).0).expect("identity")
    }

    fn consent_of(dir: &std::path::Path, store: &ConsentStore) -> bool {
        crate::adapters::peer_authority::talk_consent(dir, &peer_of(&key(5)), store)
    }

    /// Pair `provisional`'s peer to the end through `owner`.
    fn promote(journal: &PairJournal, id: &CeremonyId) {
        let proof = evidence(journal, id);
        let owner = FakeOwner::new(vec![proved(proof, 4)]);
        assert!(matches!(
            conclude(journal, &owner, id, BUDGET, PAUSE),
            Conclusion::Paired { .. }
        ));
    }

    /// 26.7 AC6: consent is a record in the tool-protected conversation directory, keyed by the
    /// workspace, the ceremony and the exact endpoint key. It counts only while the journal
    /// holds the promoted grant of that same ceremony and key; the journal alone grants nothing.
    #[test]
    fn consent_counts_only_with_its_record_and_the_matching_promoted_grant() {
        let root = tempfile::tempdir().expect("root");
        let store = ConsentStore::at(root.path());
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let peer_key = public_key(&key(5));

        // Pending: a record exists, no grant is authority yet.
        store
            .record_standing(dir.path(), &id, &peer_key)
            .expect("recorded");
        assert!(!consent_of(dir.path(), &store), "pending is not authority");
        promote(&journal, &id);
        assert!(consent_of(dir.path(), &store), "promoted with its record");

        // Another workspace with the same ceremony and key has no record of its own.
        let other = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(other.path());
        promote(&journal, &id);
        assert!(!consent_of(other.path(), &store));

        // Promoted with a plain yes (no record): nothing, whatever the journal says.
        let plain = tempfile::tempdir().expect("dir");
        let plain_store = ConsentStore::at(tempfile::tempdir().expect("root").path());
        let (journal, id) = provisional(plain.path());
        promote(&journal, &id);
        assert!(!consent_of(plain.path(), &plain_store));
    }

    /// A ceremony copied onto another peer's key does not match the key the record was made
    /// for, and a revoke or a re-pair ends the consent with the grant, sweep or no sweep.
    #[test]
    fn a_copied_ceremony_a_revoke_and_a_plain_re_pair_each_leave_no_consent() {
        let root = tempfile::tempdir().expect("root");
        let store = ConsentStore::at(root.path());

        // The record was made for key 5's ceremony; the journal names the same ceremony on
        // key 6 (an edited journal).
        let dir = tempfile::tempdir().expect("dir");
        store
            .record_standing(dir.path(), &Hex([3_u8; 16]), &public_key(&key(6)))
            .expect("a record for another peer's key");
        let (journal, id) = provisional(dir.path());
        promote(&journal, &id);
        assert!(
            !consent_of(dir.path(), &store),
            "the key the record was made for differs"
        );

        // Revoked after the pairing stood: no consent without any cleanup, and the sweep
        // then takes the record out.
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        store
            .record_standing(dir.path(), &id, &public_key(&key(5)))
            .expect("recorded");
        promote(&journal, &id);
        assert!(consent_of(dir.path(), &store));
        Pairings::for_workspace(dir.path())
            .revoke("agent-x")
            .expect("revoked");
        assert!(!consent_of(dir.path(), &store), "ended with the grant");

        // Re-paired with a plain yes over a pairing that had consent: not inherited.
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        store
            .record_standing(dir.path(), &id, &public_key(&key(5)))
            .expect("recorded");
        promote(&journal, &id);
        let second = Hex([4_u8; 16]);
        journal
            .begin_pending_routed(
                second,
                "agent-x",
                public_key(&key(5)),
                Some(RELAY.to_owned()),
            )
            .expect("second pending");
        promote(&journal, &second);
        assert!(
            !consent_of(dir.path(), &store),
            "the new ceremony has no record"
        );
    }

    /// 26.12: `team untrust` withdraws the `t` of the pairing that is authority now, by alias or
    /// peer id; with none standing it changes nothing; a later pairing with `t` is consent again
    /// and a plain `y` re-pair over a withdrawn one inherits nothing.
    #[test]
    fn a_withdrawn_consent_is_none_until_a_later_pairing_gives_it_again() {
        let root = tempfile::tempdir().expect("root");
        let store = ConsentStore::at(root.path());
        let dir = tempfile::tempdir().expect("dir");
        let (journal, id) = provisional(dir.path());
        let peer_key = public_key(&key(5));
        let peer = peer_of(&key(5));
        store
            .record_standing(dir.path(), &id, &peer_key)
            .expect("recorded");
        promote(&journal, &id);

        let listed = crate::adapters::peer_authority::talk_peers(dir.path(), &store);
        assert_eq!(listed, vec![("agent-x".to_owned(), peer.clone())]);
        assert_eq!(
            crate::adapters::peer_authority::paired_peer(dir.path(), "agent-x"),
            Some(peer.clone()),
            "the alias names the pairing"
        );
        assert_eq!(
            crate::adapters::peer_authority::paired_peer(dir.path(), "agent-nobody"),
            None
        );

        assert_eq!(
            crate::adapters::peer_authority::withdraw_talk_consent(dir.path(), &peer, &store),
            Ok(true)
        );
        assert!(
            !crate::adapters::peer_authority::talk_standing(dir.path(), &peer, &store),
            "withdrawn: the card is asked again"
        );
        assert!(
            consent_of(dir.path(), &store),
            "the policy grant of the `t` is as it was"
        );
        assert!(crate::adapters::peer_authority::talk_peers(dir.path(), &store).is_empty());
        assert_eq!(
            crate::adapters::peer_authority::withdraw_talk_consent(dir.path(), &peer, &store),
            Ok(false),
            "nothing stands any more"
        );

        // Revoked, then paired again with `t`: a new ceremony, so the later decision stands.
        Pairings::for_workspace(dir.path())
            .revoke("agent-x")
            .expect("revoked");
        let second = Hex([4_u8; 16]);
        journal
            .begin_pending_routed(
                second,
                "agent-x",
                public_key(&key(5)),
                Some(RELAY.to_owned()),
            )
            .expect("second pending");
        store
            .record_standing(dir.path(), &second, &peer_key)
            .expect("recorded");
        promote(&journal, &second);
        assert!(
            crate::adapters::peer_authority::talk_standing(dir.path(), &peer, &store),
            "the later `t` stands"
        );
        // Another peer's untrust withdraws nothing here.
        let other = peer_of(&key(6));
        assert_eq!(
            crate::adapters::peer_authority::withdraw_talk_consent(dir.path(), &other, &store),
            Ok(false)
        );
        assert!(crate::adapters::peer_authority::talk_standing(
            dir.path(),
            &peer,
            &store
        ));
    }

    /// The consent a worker records, and what the receipt then says: only what the running
    /// daemon will actually do, never "on" from a record alone; a consent the daemon could not
    /// record is said so, and nothing is said for a plain yes.
    #[test]
    fn the_receipt_says_what_the_daemon_will_do_and_nothing_without_the_consent() {
        let dir = tempfile::tempdir().expect("dir");
        let (_journal, _id) = provisional(dir.path());
        for (verdict, expected) in [
            (Some(ConversationVerdict::On), PairConversation::Allowed),
            (
                Some(ConversationVerdict::Limited("your rule holds it".into())),
                PairConversation::Limited {
                    reason: "your rule holds it".into(),
                },
            ),
            (
                Some(ConversationVerdict::NotOn("enabled = false".into())),
                PairConversation::NotOn {
                    reason: "enabled = false".into(),
                },
            ),
        ] {
            let mut owner = FakeOwner::new(Vec::new());
            owner.verdict = verdict.clone();
            owner.consent = Some(Ok(()));
            let mut worker = consent_worker(dir.path(), owner, public_key(&key(5)));
            assert_eq!(
                worker.conversation_receipt(),
                None,
                "a plain yes says nothing"
            );
            worker.record_consent();
            assert_eq!(worker.consent, Some(Ok(())));
            assert_eq!(worker.conversation_receipt(), Some(expected), "{verdict:?}");
        }
        // An owner that cannot be asked is not "on".
        let mut owner = FakeOwner::new(Vec::new());
        owner.consent = Some(Ok(()));
        let mut worker = consent_worker(dir.path(), owner, public_key(&key(5)));
        worker.record_consent();
        assert!(matches!(
            worker.conversation_receipt(),
            Some(PairConversation::Limited { .. })
        ));
        // A consent the daemon refused to record is said so, never "on".
        let mut owner = FakeOwner::new(Vec::new());
        owner.consent = Some(Err("a tool could write that directory".into()));
        owner.verdict = Some(ConversationVerdict::On);
        let mut worker = consent_worker(dir.path(), owner, public_key(&key(5)));
        worker.record_consent();
        assert!(matches!(
            worker.conversation_receipt(),
            Some(PairConversation::NotSaved { .. })
        ));
    }

    /// Only the talk yes carries the consent, and both name their comparison.
    #[test]
    fn only_the_talk_yes_carries_the_consent_and_both_name_their_comparison() {
        assert_eq!(yes_of(Command::Yes { decision: 7 }), Some((7, false)));
        assert_eq!(yes_of(Command::YesTalk { decision: 7 }), Some((7, true)));
        assert_eq!(yes_of(Command::No { decision: 7 }), None);
        assert!(
            !cancels(Command::YesTalk { decision: 7 }, 7),
            "a yes is not a no"
        );
    }
}
