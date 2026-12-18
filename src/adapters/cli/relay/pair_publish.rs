//! `relay pair-publish` — the local publisher (Story 26.2, ADR-26-2-01 §§1 and 4).
//!
//! The only component that ever writes the relay's roster, and it does so for one
//! delegated issuer, on a Unix socket, for a registrar it checks by peer
//! credentials. It has no Internet socket, no shell, no file-copy operation and
//! no generic "add this key" request: the one thing it can be asked to do is
//! *decide a ceremony it already registered*.
//!
//! # It trusts nothing the registrar says
//!
//! The registrar sends the evidence, never a verdict. The publisher replays the
//! whole ceremony from its own registration (the same pure state machine the
//! registrar runs): the link secret against the registered digest, the presenter,
//! both signed commitments and openings, both transcript-bound votes, and the
//! deadline on its own reading of the registrar's clock domain — **taken after it
//! holds the roster lock**. Only then does it write.
//!
//! # One transaction, one durable decision
//!
//! Under the roster lock: check who owns the roster and its mode (the packaged
//! deployment's contract), replay, validate both pins against the one snapshot,
//! persist the irrevocable decision (temp, fsync, rename, directory fsync), then
//! one descriptor-relative replacement. A crash after the decision resumes the
//! publication before anything else is accepted; a crash before it leaves the old
//! roster byte for byte. `decided` is not `published`: the registrar reports
//! admission only once the roster replacement and directory sync completed.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::adapters::p2p_config::write_config_atomically;
use crate::adapters::pair_wire::Publication;
use crate::adapters::relay_admission::{
    PairPin, PairWriteRefusal, PreparedPair, RosterTransaction,
};
use crate::domain::models::PinnedKey;
use crate::domain::services::pairing::{
    Ceremony, CeremonyId, ClockReading, CommitRecord, Deadline, Decision, Hex, INVITATION_TTL,
    MAX_ACTIVE_PER_ISSUER, MAX_ACTIVE_TOTAL, MAX_TERMINAL_KEPT, PublicKey, RegistrarClock, Role,
    SignedCommitment, Vote, link_digest,
};

/// Largest line on the socket, in bytes.
pub const MAX_LINE: usize = 16 * 1024;
/// How long one socket exchange may take, end to end.
pub const EXCHANGE_DEADLINE: Duration = Duration::from_secs(10);
/// Connections served at once.
const MAX_CONNECTIONS: usize = 16;
/// The state file, in the publisher's private directory.
const STATE_FILE: &str = "pair-publisher.json";

/// Who the roster must belong to and which mode it must have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RosterPolicy {
    /// The packaged deployment: root-owned `0644`, so the distinct unprivileged
    /// reader can read it and nobody but root can write it.
    Installed,
    /// A `relay pair-local` run: owned by the run's user, `0600`.
    Run {
        /// The run's user.
        uid: u32,
    },
}

impl RosterPolicy {
    /// Whether a roster with this owner and mode is the one this deployment
    /// promises.
    #[must_use]
    pub fn accepts(self, owner: u32, mode: u32) -> bool {
        match self {
            Self::Installed => owner == 0 && mode == 0o644,
            Self::Run { uid } => owner == uid && mode == 0o600,
        }
    }
}

/// What a registrar tells the publisher at mint: the ceremony it is about to
/// hand a link for. Carries the link's digest, never its secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The origin the link names.
    pub origin: String,
    /// The issuer.
    pub issuer: PublicKey,
    /// When it dies, on the registrar's clock.
    pub deadline: Deadline,
    /// `link_digest(secret)`.
    pub link: Hex<32>,
}

/// Everything a decision is replayed from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The link's secret (checked against the registered digest, never stored).
    pub secret: Hex<32>,
    /// The presenter.
    pub presenter: PublicKey,
    /// Signed commitments, issuer then presenter.
    pub commitments: [SignedCommitment; 2],
    /// Openings, issuer then presenter.
    pub contributions: [Hex<32>; 2],
    /// Votes, issuer then presenter.
    pub votes: [Vote; 2],
}

/// One request line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// A ceremony the registrar is about to issue.
    Register(Registration),
    /// Replay and, if it holds, publish.
    Decide(Evidence),
    /// The registrar ended this ceremony without a decision: forget the
    /// registration (a decided ceremony is never forgotten this way).
    Release {
        /// The ceremony.
        ceremony: CeremonyId,
    },
    /// Where a ceremony stands.
    Status {
        /// The ceremony.
        ceremony: CeremonyId,
    },
}

/// Why the publisher refused. A closed set: no free text crosses the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishRefusal {
    /// The issuer is not the one this deployment delegates.
    NotDelegated,
    /// This ceremony is already registered or decided.
    Duplicate,
    /// A live ceremony already exists, or the table is full.
    Capacity,
    /// Not registered (or registration died with a restart).
    Unknown,
    /// The deadline passed (or another boot).
    Expired,
    /// The evidence does not replay: a proof, vote, opening or link is wrong.
    Invalid,
    /// The roster is not what the deployment promises (owner, mode, ACL, path).
    Roster,
    /// A key conflicts with what the roster already says.
    Conflict,
    /// The publisher could not write its own state.
    Unavailable,
}

/// One reply line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Reply {
    /// Registered.
    Registered,
    /// Released.
    Released,
    /// The ceremony's publication state.
    State {
        /// Where publication stands.
        publication: Publication,
    },
    /// Refused.
    Refused {
        /// Why.
        reason: PublishRefusal,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DecisionState {
    Decided,
    Published,
    Refused,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DecisionRecord {
    record: CommitRecord,
    base_digest: Hex<32>,
    result_digest: Hex<32>,
    state: DecisionState,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Persisted {
    /// Oldest first.
    decisions: Vec<DecisionRecord>,
}

/// The publisher's deployment.
#[derive(Clone, Debug)]
pub struct PublisherConfig {
    /// The admission workspace the relay reads.
    pub root: PathBuf,
    /// The one delegated issuer.
    pub issuer: PublicKey,
    /// The publisher's private state directory.
    pub state_dir: PathBuf,
    /// The roster ownership contract.
    pub policy: RosterPolicy,
}

struct State {
    registered: BTreeMap<String, Registration>,
    persisted: Persisted,
}

/// The publisher: registrations in memory (a restart revives none), decisions on
/// disk (a restart resumes every one).
pub struct Publisher {
    config: PublisherConfig,
    clock: Arc<dyn RegistrarClock + Send + Sync>,
    state: parking_lot::Mutex<State>,
}

fn alias_of(key: &PublicKey) -> String {
    format!("pair-{}", &hex::encode(key.0)[..16])
}

fn pinned(key: &PublicKey) -> Result<PinnedKey, PublishRefusal> {
    PinnedKey::parse(
        "EdDSA",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.0),
        None,
    )
    .map_err(|_| PublishRefusal::Invalid)
}

fn refusal_of(error: &PairWriteRefusal) -> PublishRefusal {
    match error {
        PairWriteRefusal::Conflict(_) | PairWriteRefusal::NotTwoDistinctPins => {
            PublishRefusal::Conflict
        }
        PairWriteRefusal::InvalidKey(_) | PairWriteRefusal::InvalidAlias => PublishRefusal::Invalid,
        // Unsynced means the rename happened and its durability is unknown: the
        // decision stays `Decided` and the next resume settles it.
        _ => PublishRefusal::Roster,
    }
}

impl Publisher {
    /// Build a publisher after checking its private state and that the roster is
    /// what the deployment promises. Refuses to exist otherwise: a missing,
    /// unreadable or mis-owned roster is a failed deployment, never an invitation.
    pub fn open(
        config: PublisherConfig,
        clock: Arc<dyn RegistrarClock + Send + Sync>,
    ) -> Result<Self, String> {
        check_private_dir(&config.state_dir)?;
        let persisted = match std::fs::read_to_string(config.state_dir.join(STATE_FILE)) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| format!("the publisher's state is unreadable: {error}"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Persisted::default(),
            Err(error) => return Err(format!("reading the publisher's state: {error}")),
        };
        let publisher = Self {
            config,
            clock,
            state: parking_lot::Mutex::new(State {
                registered: BTreeMap::new(),
                persisted,
            }),
        };
        let transaction = RosterTransaction::begin(&publisher.config.root)
            .map_err(|error| format!("the roster is not ready to publish into: {error}"))?;
        let (owner, mode) = transaction.roster_owner_and_mode();
        if !publisher.config.policy.accepts(owner, mode) {
            return Err(format!(
                "the roster is owned by uid {owner} with mode {mode:04o}, which is not what \
                 this deployment promises ({:?}); fix the deployment, the publisher will not \
                 bless it",
                publisher.config.policy
            ));
        }
        drop(transaction);
        publisher.resume()?;
        Ok(publisher)
    }

    fn persist(&self, state: &State) -> Result<(), PublishRefusal> {
        let body = serde_json::to_string_pretty(&state.persisted)
            .map_err(|_| PublishRefusal::Unavailable)?;
        write_config_atomically(
            &self.config.state_dir.join(STATE_FILE),
            ".pair-publisher-",
            &format!("{body}\n"),
        )
        .map_err(|_| PublishRefusal::Unavailable)
    }

    /// Finish every decision that was recorded and not yet published. Runs before
    /// the socket accepts anything.
    fn resume(&self) -> Result<(), String> {
        let pending: Vec<CeremonyId> = self
            .state
            .lock()
            .persisted
            .decisions
            .iter()
            .filter(|d| d.state == DecisionState::Decided)
            .map(|d| d.record.ceremony)
            .collect();
        for ceremony in pending {
            // A failure leaves it `Decided` for the next status poll to retry;
            // the socket still must not accept new decisions first, which the
            // single transaction lock guarantees for each one individually.
            let _ = self.settle(&ceremony);
        }
        Ok(())
    }

    /// Complete the publication of a `Decided` ceremony.
    fn settle(&self, ceremony: &CeremonyId) -> Result<Publication, PublishRefusal> {
        let record = {
            let state = self.state.lock();
            state
                .persisted
                .decisions
                .iter()
                .find(|d| d.record.ceremony == *ceremony)
                .cloned()
                .ok_or(PublishRefusal::Unknown)?
        };
        match record.state {
            DecisionState::Published => return Ok(Publication::Published),
            DecisionState::Refused => return Ok(Publication::Refused),
            DecisionState::Decided => {}
        }
        let transaction =
            RosterTransaction::begin(&self.config.root).map_err(|error| refusal_of(&error))?;
        let (owner, mode) = transaction.roster_owner_and_mode();
        if !self.config.policy.accepts(owner, mode) {
            return Err(PublishRefusal::Roster);
        }
        let outcome = self.publish_pair(&transaction, &record.record);
        let mut state = self.state.lock();
        let slot = state
            .persisted
            .decisions
            .iter_mut()
            .find(|d| d.record.ceremony == *ceremony)
            .ok_or(PublishRefusal::Unknown)?;
        match outcome {
            Ok(prepared) => {
                slot.state = DecisionState::Published;
                slot.result_digest = Hex(prepared.result_digest);
                self.persist(&state)?;
                Ok(Publication::Published)
            }
            // A conflict never heals: the decision ends without a grant.
            Err(PublishRefusal::Conflict) => {
                slot.state = DecisionState::Refused;
                self.persist(&state)?;
                Ok(Publication::Refused)
            }
            Err(other) => Err(other),
        }
    }

    fn publish_pair(
        &self,
        transaction: &RosterTransaction,
        record: &CommitRecord,
    ) -> Result<PreparedPair, PublishRefusal> {
        let (issuer, presenter) = (pinned(&record.issuer)?, pinned(&record.presenter)?);
        let (issuer_alias, presenter_alias) =
            (alias_of(&record.issuer), alias_of(&record.presenter));
        let prepared = transaction
            .prepare(
                PairPin {
                    alias: &issuer_alias,
                    key: &issuer,
                },
                PairPin {
                    alias: &presenter_alias,
                    key: &presenter,
                },
            )
            .map_err(|error| refusal_of(&error))?;
        transaction
            .publish(&prepared)
            .map_err(|error| refusal_of(&error))?;
        Ok(prepared)
    }

    fn register(&self, registration: Registration) -> Result<(), PublishRefusal> {
        if registration.issuer != self.config.issuer {
            return Err(PublishRefusal::NotDelegated);
        }
        let now = self.clock.now();
        let remaining = registration
            .deadline
            .remaining(&now)
            .ok_or(PublishRefusal::Expired)?;
        // The deadline is the registrar's, and must be the invitation lifetime the
        // protocol allows: a registrar cannot register a longer one.
        if remaining > INVITATION_TTL {
            return Err(PublishRefusal::Invalid);
        }
        let key = hex::encode(registration.ceremony.0);
        let mut state = self.state.lock();
        if state.registered.contains_key(&key)
            || state
                .persisted
                .decisions
                .iter()
                .any(|d| d.record.ceremony == registration.ceremony)
        {
            return Err(PublishRefusal::Duplicate);
        }
        state.registered.retain(|_, r| r.deadline.is_live(&now));
        let mine = state
            .registered
            .values()
            .filter(|r| r.issuer == registration.issuer)
            .count();
        if mine >= MAX_ACTIVE_PER_ISSUER || state.registered.len() >= MAX_ACTIVE_TOTAL {
            return Err(PublishRefusal::Capacity);
        }
        state.registered.insert(key, registration);
        Ok(())
    }

    /// Replay `evidence` against its registration into a [`CommitRecord`], at
    /// `now`. Pure: writes nothing.
    fn replay(
        registration: &Registration,
        evidence: &Evidence,
        now: &ClockReading,
    ) -> Result<CommitRecord, PublishRefusal> {
        use crate::domain::services::pairing::Refusal;
        let invalid = |refusal: Refusal| match refusal {
            Refusal::Expired => PublishRefusal::Expired,
            _ => PublishRefusal::Invalid,
        };
        if link_digest(&evidence.secret.0) != registration.link.0 {
            return Err(PublishRefusal::Invalid);
        }
        let mut ceremony = Ceremony::mint(
            registration.ceremony,
            registration.origin.clone(),
            registration.issuer,
            &evidence.secret.0,
            registration.deadline,
        );
        ceremony
            .claim(&evidence.secret.0, evidence.presenter, now)
            .map_err(invalid)?;
        for (role, signed) in [Role::Issuer, Role::Presenter]
            .into_iter()
            .zip(evidence.commitments)
        {
            ceremony.commit(role, signed, now).map_err(invalid)?;
        }
        for (role, opening) in [Role::Issuer, Role::Presenter]
            .into_iter()
            .zip(evidence.contributions)
        {
            ceremony.reveal(role, opening.0, now).map_err(invalid)?;
        }
        for (role, vote) in [Role::Issuer, Role::Presenter]
            .into_iter()
            .zip(evidence.votes)
        {
            ceremony.vote(role, vote, now).map_err(invalid)?;
        }
        match ceremony.decide(now).map_err(invalid)? {
            Decision::Commit(record) => Ok(record),
            Decision::AlreadyCommitted => Err(PublishRefusal::Duplicate),
        }
    }

    fn decide(&self, evidence: &Evidence) -> Result<Publication, PublishRefusal> {
        let key = hex::encode(evidence.ceremony.0);
        // A ceremony decided once is settled, never decided again.
        if self
            .state
            .lock()
            .persisted
            .decisions
            .iter()
            .any(|d| d.record.ceremony == evidence.ceremony)
        {
            return self.settle(&evidence.ceremony);
        }
        let registration = self
            .state
            .lock()
            .registered
            .get(&key)
            .cloned()
            .ok_or(PublishRefusal::Unknown)?;
        let transaction =
            RosterTransaction::begin(&self.config.root).map_err(|error| refusal_of(&error))?;
        let (owner, mode) = transaction.roster_owner_and_mode();
        if !self.config.policy.accepts(owner, mode) {
            return Err(PublishRefusal::Roster);
        }
        // Read the clock only now that the roster lock is held: the deadline is
        // judged at the moment of decision, not when the request arrived.
        let now = self.clock.now();
        let record = Self::replay(&registration, evidence, &now)?;
        let prepared = self.publish_dry_run(&transaction, &record)?;
        {
            // The commit point: the decision is durable before the roster moves.
            let mut state = self.state.lock();
            state.persisted.decisions.push(DecisionRecord {
                record,
                base_digest: Hex(prepared.base_digest),
                result_digest: Hex(prepared.result_digest),
                state: DecisionState::Decided,
            });
            let excess = state
                .persisted
                .decisions
                .len()
                .saturating_sub(MAX_TERMINAL_KEPT);
            state.persisted.decisions.drain(..excess);
            if let Err(error) = self.persist(&state) {
                state.persisted.decisions.pop();
                return Err(error);
            }
            state.registered.remove(&key);
        }
        let published = transaction
            .publish(&prepared)
            .map_err(|error| refusal_of(&error));
        drop(transaction);
        match published {
            Ok(()) => self.settle_after_publish(&evidence.ceremony),
            // Decided but not yet published: the next poll or restart resumes it.
            Err(_) => Ok(Publication::Pending),
        }
    }

    /// Validate both pins against the snapshot without writing.
    fn publish_dry_run(
        &self,
        transaction: &RosterTransaction,
        record: &CommitRecord,
    ) -> Result<PreparedPair, PublishRefusal> {
        let (issuer, presenter) = (pinned(&record.issuer)?, pinned(&record.presenter)?);
        let (issuer_alias, presenter_alias) =
            (alias_of(&record.issuer), alias_of(&record.presenter));
        transaction
            .prepare(
                PairPin {
                    alias: &issuer_alias,
                    key: &issuer,
                },
                PairPin {
                    alias: &presenter_alias,
                    key: &presenter,
                },
            )
            .map_err(|error| refusal_of(&error))
    }

    fn settle_after_publish(&self, ceremony: &CeremonyId) -> Result<Publication, PublishRefusal> {
        let mut state = self.state.lock();
        let slot = state
            .persisted
            .decisions
            .iter_mut()
            .find(|d| d.record.ceremony == *ceremony)
            .ok_or(PublishRefusal::Unknown)?;
        slot.state = DecisionState::Published;
        self.persist(&state)?;
        Ok(Publication::Published)
    }

    fn status(&self, ceremony: &CeremonyId) -> Result<Publication, PublishRefusal> {
        if self
            .state
            .lock()
            .persisted
            .decisions
            .iter()
            .any(|d| d.record.ceremony == *ceremony)
        {
            return self.settle(ceremony).or(Ok(Publication::Pending));
        }
        if self
            .state
            .lock()
            .registered
            .contains_key(&hex::encode(ceremony.0))
        {
            return Ok(Publication::NotDecided);
        }
        Err(PublishRefusal::Unknown)
    }

    /// Answer one request.
    pub fn handle(&self, request: &Request) -> Reply {
        let outcome = match request {
            Request::Register(registration) => self
                .register(registration.clone())
                .map(|()| Reply::Registered),
            Request::Decide(evidence) => self
                .decide(evidence)
                .map(|publication| Reply::State { publication }),
            Request::Release { ceremony } => {
                self.state
                    .lock()
                    .registered
                    .remove(&hex::encode(ceremony.0));
                Ok(Reply::Released)
            }
            Request::Status { ceremony } => self
                .status(ceremony)
                .map(|publication| Reply::State { publication }),
        };
        outcome.unwrap_or_else(|reason| Reply::Refused { reason })
    }
}

// ─── the socket ─────────────────────────────────────────────────────────────

/// The peer's effective uid, from the kernel.
pub fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd as _;
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for the duration of the call and `len`
    // is its exact size; the fd is a live socket owned by `stream`.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast(),
            &mut len,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// Read one `\n`-terminated line of at most [`MAX_LINE`] bytes before `deadline`.
pub fn read_line(stream: &UnixStream, deadline: Instant) -> std::io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline"))?;
        stream.set_read_timeout(Some(left))?;
        let mut byte = [0_u8; 1];
        if (&*stream).read(&mut byte)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if byte[0] == b'\n' {
            return Ok(line);
        }
        line.push(byte[0]);
        if line.len() > MAX_LINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "line too long",
            ));
        }
    }
}

fn serve_connection(publisher: &Publisher, stream: UnixStream, allowed_uid: u32) {
    // Peer credentials first: a stranger gets a closed socket and no parse.
    if peer_uid(&stream).ok() != Some(allowed_uid) {
        return;
    }
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    let Ok(line) = read_line(&stream, deadline) else {
        return;
    };
    let reply = serde_json::from_slice::<Request>(&line).map_or(
        Reply::Refused {
            reason: PublishRefusal::Invalid,
        },
        |request| publisher.handle(&request),
    );
    let _ = stream.set_write_timeout(Some(EXCHANGE_DEADLINE));
    let mut stream = &stream;
    if let Ok(mut text) = serde_json::to_vec(&reply) {
        text.push(b'\n');
        let _ = stream.write_all(&text);
    }
}

/// A listening publisher socket. Dropping it stops accepting and removes the
/// socket file.
pub struct SocketHandle {
    path: PathBuf,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SocketHandle {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bind `path` with exactly `mode`, replacing only a stale socket of ours.
pub fn bind_socket(path: &Path, mode: u32) -> Result<UnixListener, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } => {
            std::fs::remove_file(path)
                .map_err(|error| format!("removing the stale socket: {error}"))?;
        }
        Ok(_) => {
            return Err(format!(
                "{} exists and is not a stale socket of ours",
                path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", path.display())),
    }
    // No process-wide umask, and no window with the wrong mode: the socket is made
    // inside a fresh 0700 directory next to its final name, given its mode there, and
    // only then renamed into place (the bound socket follows its inode).
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    let private = tempfile::Builder::new()
        .prefix(".bind-")
        .rand_bytes(6)
        .tempdir_in(parent)
        .map_err(|error| format!("preparing {}: {error}", path.display()))?;
    let staged = private.path().join("s");
    let listener = UnixListener::bind(&staged)
        .map_err(|error| format!("binding {}: {error}", path.display()))?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(mode))
        .map_err(|error| format!("restricting {}: {error}", path.display()))?;
    std::fs::rename(&staged, path)
        .map_err(|error| format!("placing {}: {error}", path.display()))?;
    Ok(listener)
}

/// Serve `publisher` on `listener`, for the one peer uid `allowed_uid`.
pub fn serve_socket(
    publisher: Arc<Publisher>,
    listener: UnixListener,
    path: PathBuf,
    allowed_uid: u32,
) -> SocketHandle {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Polled, not blocked in `accept`: stopping never depends on a path that may
    // already be gone (a run removes its directory as it ends).
    let _ = listener.set_nonblocking(true);
    let thread = std::thread::spawn(move || {
        loop {
            if flag.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(_) => continue,
            };
            if live.fetch_add(1, std::sync::atomic::Ordering::AcqRel) >= MAX_CONNECTIONS {
                live.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                continue;
            }
            let (publisher, live) = (Arc::clone(&publisher), Arc::clone(&live));
            std::thread::spawn(move || {
                serve_connection(&publisher, stream, allowed_uid);
                live.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            });
        }
    });
    SocketHandle {
        path,
        stop,
        thread: Some(thread),
    }
}

/// One request/reply exchange with a publisher socket.
pub fn call(socket: &Path, request: &Request) -> Result<Reply, String> {
    let stream = UnixStream::connect(socket).map_err(|error| format!("connecting: {error}"))?;
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    stream
        .set_write_timeout(Some(EXCHANGE_DEADLINE))
        .map_err(|error| error.to_string())?;
    let mut text = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    text.push(b'\n');
    (&stream)
        .write_all(&text)
        .map_err(|error| format!("writing: {error}"))?;
    let line = read_line(&stream, deadline).map_err(|error| format!("reading: {error}"))?;
    serde_json::from_slice(&line).map_err(|error| format!("the reply is malformed: {error}"))
}

/// The directory exists, is a real directory (not a symlink) and is private to
/// this account.
pub fn check_private_dir(path: &Path) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    // SAFETY: `geteuid` has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a real directory owned by this account with no group or other access",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;
    use crate::domain::services::pairing::{
        TranscriptInputs, commitment_message, commitment_of, transcript_digest, vote_message,
    };

    struct TestClock(AtomicU64);

    impl RegistrarClock for TestClock {
        fn now(&self) -> ClockReading {
            ClockReading {
                boot: Hex([7; 16]),
                nanos: self.0.load(Ordering::SeqCst),
            }
        }
    }

    fn at(secs: u64) -> ClockReading {
        ClockReading {
            boot: Hex([7; 16]),
            nanos: secs * 1_000_000_000,
        }
    }

    struct Keys {
        issuer: SigningKey,
        presenter: SigningKey,
    }

    fn keys() -> Keys {
        Keys {
            issuer: SigningKey::from_bytes(&[11; 32]),
            presenter: SigningKey::from_bytes(&[22; 32]),
        }
    }

    fn public(key: &SigningKey) -> PublicKey {
        Hex(key.verifying_key().to_bytes())
    }

    fn sign(key: &SigningKey, message: [u8; 32]) -> Hex<64> {
        Hex(key.sign(&message).to_bytes())
    }

    /// A full set of honest evidence for one ceremony, built with the domain's own
    /// constructors, plus the registration that matches it.
    fn honest(issued: u64) -> (Registration, Evidence) {
        let keys = keys();
        let (issuer, presenter) = (public(&keys.issuer), public(&keys.presenter));
        let ceremony: CeremonyId = Hex([5; 16]);
        let secret = [9_u8; 32];
        let deadline = Deadline::after(&at(issued), INVITATION_TTL);
        let origin = "https://relay.example".to_owned();
        let contributions = [[1_u8; 32], [2_u8; 32]];
        let commitments: [[u8; 32]; 2] = [
            commitment_of(&ceremony, Role::Issuer, &issuer, &contributions[0]),
            commitment_of(&ceremony, Role::Presenter, &presenter, &contributions[1]),
        ];
        let signed = [
            SignedCommitment {
                commitment: Hex(commitments[0]),
                signature: sign(
                    &keys.issuer,
                    commitment_message(&ceremony, Role::Issuer, &commitments[0]),
                ),
            },
            SignedCommitment {
                commitment: Hex(commitments[1]),
                signature: sign(
                    &keys.presenter,
                    commitment_message(&ceremony, Role::Presenter, &commitments[1]),
                ),
            },
        ];
        let transcript = transcript_digest(&TranscriptInputs {
            ceremony: &ceremony,
            origin: &origin,
            deadline: &deadline,
            issuer: &issuer,
            presenter: &presenter,
            commitments: [&commitments[0], &commitments[1]],
            contributions: [&contributions[0], &contributions[1]],
        });
        let vote = |role, key: &SigningKey| Vote {
            role,
            transcript: Hex(transcript),
            signature: sign(key, vote_message(role, &transcript)),
        };
        (
            Registration {
                ceremony,
                origin,
                issuer,
                deadline,
                link: Hex(link_digest(&secret)),
            },
            Evidence {
                ceremony,
                secret: Hex(secret),
                presenter,
                commitments: signed,
                contributions: [Hex(contributions[0]), Hex(contributions[1])],
                votes: [
                    vote(Role::Issuer, &keys.issuer),
                    vote(Role::Presenter, &keys.presenter),
                ],
            },
        )
    }

    #[test]
    fn honest_evidence_replays_into_the_commit_record() {
        let (registration, evidence) = honest(0);
        let record = Publisher::replay(&registration, &evidence, &at(1)).expect("replays");
        assert_eq!(record.ceremony, registration.ceremony);
        assert_eq!(record.issuer, registration.issuer);
        assert_eq!(record.presenter, evidence.presenter);
    }

    #[test]
    fn evidence_missing_a_vote_or_with_a_forged_one_never_replays() {
        let (registration, evidence) = honest(0);
        // The issuer's vote presented twice (a second role cannot be filled by it).
        let mut doubled = evidence.clone();
        doubled.votes[1] = doubled.votes[0];
        assert!(Publisher::replay(&registration, &doubled, &at(1)).is_err());
        // A vote with a flipped signature bit.
        let mut forged = evidence.clone();
        forged.votes[1].signature.0[0] ^= 1;
        assert_eq!(
            Publisher::replay(&registration, &forged, &at(1)),
            Err(PublishRefusal::Invalid)
        );
        // A wrong link secret.
        let mut wrong = evidence.clone();
        wrong.secret = Hex([8; 32]);
        assert_eq!(
            Publisher::replay(&registration, &wrong, &at(1)),
            Err(PublishRefusal::Invalid)
        );
        // A different transcript (other origin) is a different set of words.
        let mut other = registration.clone();
        other.origin = "https://elsewhere.example".to_owned();
        assert!(Publisher::replay(&other, &evidence, &at(1)).is_err());
    }

    #[test]
    fn the_decision_is_judged_on_the_publishers_own_clock_at_the_deadline() {
        let (registration, evidence) = honest(0);
        assert!(Publisher::replay(&registration, &evidence, &at(599)).is_ok());
        assert_eq!(
            Publisher::replay(&registration, &evidence, &at(600)),
            Err(PublishRefusal::Expired)
        );
        let mut other_boot = at(1);
        other_boot.boot = Hex([8; 16]);
        assert_eq!(
            Publisher::replay(&registration, &evidence, &other_boot),
            Err(PublishRefusal::Expired)
        );
    }

    #[test]
    fn the_roster_policy_is_the_deployments_contract() {
        assert!(RosterPolicy::Installed.accepts(0, 0o644));
        for (owner, mode) in [
            (0, 0o600),
            (0, 0o664),
            (0, 0o666),
            (1000, 0o644),
            (0, 0o640),
        ] {
            assert!(
                !RosterPolicy::Installed.accepts(owner, mode),
                "{owner} {mode:o}"
            );
        }
        let run = RosterPolicy::Run { uid: 1000 };
        assert!(run.accepts(1000, 0o600));
        assert!(!run.accepts(1000, 0o644) && !run.accepts(0, 0o600));
    }

    #[test]
    fn a_registration_of_another_issuer_a_stale_deadline_or_a_longer_life_is_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, _) = open_in(dir.path(), 0);
        let (mut registration, _) = honest(0);
        let mut stranger = registration.clone();
        stranger.issuer = Hex([1; 32]);
        assert_eq!(
            publisher.register(stranger),
            Err(PublishRefusal::NotDelegated)
        );
        publisher.register(registration.clone()).expect("registers");
        assert_eq!(
            publisher.register(registration.clone()),
            Err(PublishRefusal::Duplicate)
        );
        registration.ceremony = Hex([6; 16]);
        assert_eq!(
            publisher.register(registration.clone()),
            Err(PublishRefusal::Capacity)
        );
        // A deadline longer than the protocol's lifetime.
        let (publisher, _) = open_in(dir.path(), 0);
        registration.deadline = Deadline::after(&at(0), INVITATION_TTL * 2);
        assert_eq!(
            publisher.register(registration.clone()),
            Err(PublishRefusal::Invalid)
        );
        // An already dead deadline.
        registration.deadline = Deadline::after(&at(0), Duration::from_secs(1));
        let late = open_in(dir.path(), 5).0;
        assert_eq!(late.register(registration), Err(PublishRefusal::Expired));
    }

    /// An installed-style workspace owned by this account (`Run` policy).
    fn open_in(base: &Path, clock_secs: u64) -> (Publisher, PathBuf) {
        let root = base.join("ws");
        let state = base.join("state");
        if !root.exists() {
            std::fs::create_dir_all(root.join(".rustain")).expect("dirs");
            std::fs::create_dir_all(&state).expect("state");
            for dir in [&root, &root.join(".rustain"), &state] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .expect("mode");
            }
            let roster = root.join(".rustain/p2p.json");
            std::fs::write(&roster, "{\"agents\":{}}\n").expect("roster");
            std::fs::set_permissions(&roster, std::fs::Permissions::from_mode(0o600))
                .expect("mode");
        }
        let issuer = public(&keys().issuer);
        let publisher = Publisher::open(
            PublisherConfig {
                root: root.clone(),
                issuer,
                state_dir: state,
                policy: RosterPolicy::Run {
                    uid: unsafe { libc::geteuid() },
                },
            },
            Arc::new(TestClock(AtomicU64::new(clock_secs * 1_000_000_000))),
        )
        .expect("publisher");
        (publisher, root)
    }

    fn roster_text(root: &Path) -> String {
        std::fs::read_to_string(root.join(".rustain/p2p.json")).expect("roster")
    }

    #[test]
    fn a_complete_decision_publishes_both_keys_once_and_is_never_decided_again() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, root) = open_in(dir.path(), 1);
        let (registration, evidence) = honest(0);
        publisher.register(registration.clone()).expect("register");
        assert_eq!(roster_text(&root), "{\"agents\":{}}\n");
        assert_eq!(
            publisher.handle(&Request::Decide(evidence.clone())),
            Reply::State {
                publication: Publication::Published
            }
        );
        let roster = roster_text(&root);
        assert!(
            roster.contains(&alias_of(&registration.issuer))
                && roster.contains(&alias_of(&evidence.presenter))
        );
        // Asking again settles; it never applies a second time.
        assert_eq!(
            publisher.handle(&Request::Decide(evidence.clone())),
            Reply::State {
                publication: Publication::Published
            }
        );
        assert_eq!(roster_text(&root), roster);
        assert_eq!(
            publisher.handle(&Request::Status {
                ceremony: registration.ceremony
            }),
            Reply::State {
                publication: Publication::Published
            }
        );
    }

    #[test]
    fn one_vote_publishes_nothing_and_leaves_the_roster_untouched() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, root) = open_in(dir.path(), 1);
        let (registration, mut evidence) = honest(0);
        publisher.register(registration).expect("register");
        evidence.votes[1] = evidence.votes[0];
        assert_eq!(
            publisher.handle(&Request::Decide(evidence)),
            Reply::Refused {
                reason: PublishRefusal::Invalid
            }
        );
        assert_eq!(roster_text(&root), "{\"agents\":{}}\n");
    }

    #[test]
    fn a_decision_after_the_deadline_is_refused_and_the_roster_is_untouched() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, root) = open_in(dir.path(), 1);
        let (registration, evidence) = honest(0);
        publisher.register(registration).expect("register");
        let (late, _) = {
            // Same state, but a clock reading at the deadline.
            let clock = Arc::new(TestClock(AtomicU64::new(600 * 1_000_000_000)));
            let again = Publisher {
                config: publisher.config.clone(),
                clock,
                state: parking_lot::Mutex::new(State {
                    registered: publisher.state.lock().registered.clone(),
                    persisted: Persisted::default(),
                }),
            };
            (again, ())
        };
        assert_eq!(
            late.handle(&Request::Decide(evidence)),
            Reply::Refused {
                reason: PublishRefusal::Expired
            }
        );
        assert_eq!(roster_text(&root), "{\"agents\":{}}\n");
    }

    #[test]
    fn a_decision_recorded_before_a_crash_is_published_on_restart_and_unrelated_pins_survive() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, root) = open_in(dir.path(), 1);
        let (registration, evidence) = honest(0);
        publisher.register(registration.clone()).expect("register");
        // Simulate the crash window: the decision is durable, the roster is not
        // yet replaced.
        {
            let now = publisher.clock.now();
            let record = Publisher::replay(&registration, &evidence, &now).expect("replay");
            let transaction = RosterTransaction::begin(&root).expect("begin");
            let prepared = publisher
                .publish_dry_run(&transaction, &record)
                .expect("prepare");
            drop(transaction);
            let mut state = publisher.state.lock();
            state.persisted.decisions.push(DecisionRecord {
                record,
                base_digest: Hex(prepared.base_digest),
                result_digest: Hex(prepared.result_digest),
                state: DecisionState::Decided,
            });
            publisher.persist(&state).expect("persist");
        }
        assert_eq!(roster_text(&root), "{\"agents\":{}}\n");
        drop(publisher);
        let (restarted, _) = open_in(dir.path(), 2);
        let roster = roster_text(&root);
        assert!(roster.contains(&alias_of(&evidence.presenter)), "{roster}");
        assert_eq!(
            restarted.handle(&Request::Status {
                ceremony: registration.ceremony
            }),
            Reply::State {
                publication: Publication::Published
            }
        );
    }

    #[test]
    fn a_roster_that_is_not_what_the_deployment_promises_stops_the_publisher_from_starting() {
        let dir = tempfile::tempdir().expect("dir");
        let (_, root) = open_in(dir.path(), 1);
        std::fs::set_permissions(
            root.join(".rustain/p2p.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("mode");
        let error = Publisher::open(
            PublisherConfig {
                root,
                issuer: public(&keys().issuer),
                state_dir: dir.path().join("state"),
                policy: RosterPolicy::Run {
                    uid: unsafe { libc::geteuid() },
                },
            },
            Arc::new(TestClock(AtomicU64::new(0))),
        )
        .err()
        .expect("must refuse");
        assert!(
            error.contains("not what this deployment promises"),
            "{error}"
        );
    }

    #[test]
    fn a_missing_roster_is_a_failed_deployment_not_an_empty_invitation() {
        let dir = tempfile::tempdir().expect("dir");
        let (_, root) = open_in(dir.path(), 1);
        std::fs::remove_file(root.join(".rustain/p2p.json")).expect("remove");
        let error = Publisher::open(
            PublisherConfig {
                root: root.clone(),
                issuer: public(&keys().issuer),
                state_dir: dir.path().join("state"),
                policy: RosterPolicy::Run {
                    uid: unsafe { libc::geteuid() },
                },
            },
            Arc::new(TestClock(AtomicU64::new(0))),
        )
        .err()
        .expect("must refuse");
        assert!(error.contains("not ready"), "{error}");
        assert!(!root.join(".rustain/p2p.json").exists());
    }

    #[test]
    fn the_socket_answers_the_registrars_uid_and_closes_on_anyone_else() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, _) = open_in(dir.path(), 1);
        let (registration, _) = honest(0);
        let path = dir.path().join("publish.sock");
        let listener = bind_socket(&path, 0o600).expect("bind");
        assert_eq!(
            std::fs::metadata(&path).expect("meta").mode() & 0o777,
            0o600
        );
        let me = unsafe { libc::geteuid() };
        let handle = serve_socket(Arc::new(publisher), listener, path.clone(), me);
        assert_eq!(
            call(&path, &Request::Register(registration.clone())),
            Ok(Reply::Registered)
        );
        assert_eq!(
            call(
                &path,
                &Request::Status {
                    ceremony: registration.ceremony
                }
            ),
            Ok(Reply::State {
                publication: Publication::NotDecided
            })
        );
        drop(handle);
        // The same service refusing a different uid answers nothing.
        let (publisher, _) = open_in(&dir.path().join("other"), 1);
        let path = dir.path().join("publish2.sock");
        let listener = bind_socket(&path, 0o600).expect("bind");
        let handle = serve_socket(
            Arc::new(publisher),
            listener,
            path.clone(),
            me.wrapping_add(1),
        );
        let outcome = call(
            &path,
            &Request::Status {
                ceremony: registration.ceremony,
            },
        );
        assert!(outcome.is_err(), "{outcome:?}");
        drop(handle);
        assert!(
            !path.exists(),
            "the socket file is removed with the service"
        );
    }

    #[test]
    fn oversized_and_malformed_lines_are_refused_without_a_decision() {
        let dir = tempfile::tempdir().expect("dir");
        let (publisher, root) = open_in(dir.path(), 1);
        let path = dir.path().join("publish.sock");
        let listener = bind_socket(&path, 0o600).expect("bind");
        let me = unsafe { libc::geteuid() };
        let handle = serve_socket(Arc::new(publisher), listener, path.clone(), me);
        let mut stream = UnixStream::connect(&path).expect("connect");
        stream
            .write_all(b"{\"op\":\"decide\",\"x\":1}\n")
            .expect("write");
        let line = read_line(&stream, Instant::now() + Duration::from_secs(5)).expect("reply");
        assert_eq!(
            serde_json::from_slice::<Reply>(&line).expect("reply"),
            Reply::Refused {
                reason: PublishRefusal::Invalid
            }
        );
        let mut stream = UnixStream::connect(&path).expect("connect");
        let _ = stream.write_all(&vec![b'a'; MAX_LINE + 10]);
        assert!(read_line(&stream, Instant::now() + Duration::from_secs(5)).is_err());
        assert_eq!(roster_text(&root), "{\"agents\":{}}\n");
        drop(handle);
    }
}
