//! The decision port of a try-it run (story 26.7, slice 4c).
//!
//! In a run, a scene's decisions (the pairing words, a permission card, a consent card, a
//! held message) are made by the run's runner, not by a person at the keys, and the pane
//! says so: its status bar shows REPLAY for as long as the pane lives. This module is the
//! only way a runner reaches a decision, and it is built so that it cannot be reached by
//! anyone else.
//!
//! # Who can reach it
//!
//! The port is one socketpair per pane. The launcher keeps one end and gives the child the
//! other on descriptor [`PORT_FD`]. A process adopts it ([`adopt`]) only if it joined a run
//! (the slice-2 CA descriptor, `pair_local::process_scope`), the descriptor is a stream
//! socket whose peer is its own parent and the same account. There is no flag, no
//! environment variable and no file that opens it: a process the launcher did not start has
//! no such descriptor, and a process that has one for another reason is not adopted, nor
//! touched. The same account is one principal; this is a run's own wiring, not a witness
//! between two accounts or two hosts.
//!
//! # What a decision is
//!
//! `current` names what is on offer: its kind, its identity, a digest of exactly what the
//! person would read (the pairing words and their comparison, a card's text), whether the
//! ordinary 500 ms guard has passed, and the answers the card offers. `decide` carries the
//! process's incarnation, the writer lease, and the kind, identity and digest it answers,
//! with the answer. The pane judges it **once, at the moment it consumes it**
//! ([`Judge::judge`]), after the ordinary guard, and then applies it as the key that
//! stands for the answer through the handler a key press uses. A decision that is stale
//! (a card that changed or left), second (the same card answered already), foreign (another
//! card) or too early does nothing, and the reply says which.

use std::collections::HashSet;
use std::io::{BufRead as _, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rand_core::{OsRng, RngCore as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};

use crate::adapters::cli::relay::pair_local;
use crate::adapters::tui::decision_queue::pair::PairRail;
use crate::adapters::tui::decision_queue::{self, DecisionItem, DecisionKind, DecisionSubject};
use crate::adapters::tui::keymap::resolve::rows_of;
use crate::adapters::tui::keymap::table_card::CardCmd;
use crate::adapters::tui::keymap::table_permission::PermissionCmd;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::keymap::{CommandId, Context, Host, Key};
use crate::adapters::tui::notification_log::LogFacts;
use crate::adapters::tui::pair_ui;
use crate::adapters::tui::presentation::Surface;
use crate::adapters::tui::room_door::Ask;
use crate::adapters::tui::state::TuiState;

/// The descriptor number the child's end of the port has. Fixed so that the child needs no
/// argument to find it; the launcher refuses to start a pane if the number is taken.
pub const PORT_FD: RawFd = 63;

/// The longest line either side accepts.
const MAX_LINE: u64 = 4096;

/// How long the launcher waits for one reply.
const REPLY_BOUND: Duration = Duration::from_secs(5);

// ─── the wire ───────────────────────────────────────────────────────────────

/// An answer a card can be given: the key that stands for it is the one a person presses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    /// `y`: the words match, allow once, release the message.
    Yes,
    /// `n`: the words differ, deny, discard.
    No,
    /// `s`: allow for the session.
    Session,
    /// `a`: always allow.
    Always,
}

impl Answer {
    /// The answer in words.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Session => "session",
            Self::Always => "always",
        }
    }
}

/// What is on offer now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// The card's kind: `pair`, `permission`, `consent`, `peer_message`, `rooms_on`,
    /// `room_invite` (anything else is `other` and offers no answer).
    pub kind: String,
    /// The card's own identity.
    pub id: String,
    /// A digest of what the person would read; it changes when the card does.
    pub digest: String,
    /// The ordinary 500 ms guard has passed.
    pub armed: bool,
    /// The answers the card offers now.
    pub answers: Vec<Answer>,
    /// The card's own text field is open and takes the keys: text typed now goes into it
    /// (an invite's limit), and no answer is armed until it is closed.
    #[serde(default)]
    pub typing: bool,
    /// A pairing card's three words and nothing else: the comparison both panes must agree
    /// on before either is answered.
    #[serde(default)]
    pub words: Option<String>,
}

/// What `current` says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortState {
    /// Random per process: a decision made for another process is stale.
    pub incarnation: String,
    /// The writer lease of this attachment: `0` when it only watches.
    pub lease: u64,
    /// The focused card, if one waits.
    pub decision: Option<Decision>,
    /// Cards waiting in the queue, focused or not.
    pub queued: usize,
    /// The operator took the pane's place: no decision will be applied again.
    pub released: bool,
}

/// One request line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Ask what is on offer.
    Current,
    /// Answer the card named by `kind`, `id` and `digest`.
    Decide {
        incarnation: String,
        lease: u64,
        kind: String,
        id: String,
        digest: String,
        answer: Answer,
    },
    /// The operator takes the pane's place: the script never decides here again.
    Release,
}

/// One request line: the caller's own number for it, and the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub n: u64,
    pub request: Request,
}

/// One reply line: the number of the call it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answered {
    pub n: u64,
    pub reply: Reply,
}

/// What came of a `decide` (or a `release`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The answer was applied as the key a person presses.
    Applied,
    /// Nothing waits, or the card changed, or the decision was for another incarnation.
    Stale,
    /// The same card was answered already.
    Second,
    /// Another card than the one named waits.
    Foreign,
    /// The 500 ms guard has not passed.
    Unarmed,
    /// The card does not offer this answer.
    NotOffered,
    /// This attachment only watches.
    NotWriter,
    /// The operator took the pane's place.
    Released,
}

/// One reply line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    State(PortState),
    Outcome(Outcome),
}

// ─── the judgment ───────────────────────────────────────────────────────────

/// What the pane remembers to judge decisions: who it is, whether the operator took over,
/// and which cards were answered.
#[derive(Debug)]
pub struct Judge {
    incarnation: String,
    lease: u64,
    released: bool,
    answered: HashSet<(String, String, String)>,
}

impl Judge {
    /// A new incarnation with writer lease `lease` (`0` for a watcher).
    #[must_use]
    pub fn new(lease: u64) -> Self {
        let mut bytes = [0_u8; 8];
        OsRng.fill_bytes(&mut bytes);
        Self {
            incarnation: hex::encode(bytes),
            lease,
            released: false,
            answered: HashSet::new(),
        }
    }

    /// The state to report.
    #[must_use]
    pub fn state(&self, decision: Option<Decision>, queued: usize) -> PortState {
        PortState {
            incarnation: self.incarnation.clone(),
            lease: self.lease,
            decision,
            queued,
            released: self.released,
        }
    }

    /// The operator takes the pane's place.
    pub fn release(&mut self) {
        self.released = true;
    }

    /// Judge one decision against what is on offer at this very moment. On `Ok` the card
    /// is marked answered, so the same decision can never be applied twice; every refusal
    /// leaves the judge as it was, so a refusal for being too early can be retried.
    ///
    /// # Errors
    /// The [`Outcome`] that says why nothing was done.
    pub fn judge(
        &mut self,
        request: &Request,
        offer: Option<&Decision>,
    ) -> Result<Answer, Outcome> {
        let Request::Decide {
            incarnation,
            lease,
            kind,
            id,
            digest,
            answer,
        } = request
        else {
            return Err(Outcome::Stale);
        };
        if self.released {
            return Err(Outcome::Released);
        }
        if self.lease == 0 {
            return Err(Outcome::NotWriter);
        }
        if *incarnation != self.incarnation || *lease != self.lease {
            return Err(Outcome::Stale);
        }
        let key = (kind.clone(), id.clone(), digest.clone());
        if self.answered.contains(&key) {
            return Err(Outcome::Second);
        }
        let Some(offer) = offer else {
            return Err(Outcome::Stale);
        };
        if offer.kind != *kind || offer.id != *id {
            return Err(Outcome::Foreign);
        }
        if offer.digest != *digest {
            return Err(Outcome::Stale);
        }
        if !offer.answers.contains(answer) {
            return Err(Outcome::NotOffered);
        }
        if !offer.armed {
            return Err(Outcome::Unarmed);
        }
        self.answered.insert(key);
        Ok(*answer)
    }
}

/// A digest of the parts a person reads, each length-prefixed so two different texts can
/// never spell the same digest.
#[must_use]
pub fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// The pairing comparison as a decision: its words and the token of the comparison.
#[must_use]
pub fn pair_decision(
    words: &[String; 3],
    token: u64,
    armed: bool,
    answers: Vec<Answer>,
) -> Decision {
    let words = words.join(" ");
    Decision {
        kind: "pair".to_owned(),
        id: "pair".to_owned(),
        digest: digest(&["pair", &words, &token.to_string()]),
        armed,
        answers,
        typing: false,
        words: Some(words),
    }
}

// ─── the terminal client's side ─────────────────────────────────────────────

/// A request waiting for the host's loop, with the way back to the launcher.
pub struct Pending {
    request: Request,
    reply: oneshot::Sender<Reply>,
}

/// The decision port as the process that was started by a run sees it.
pub struct RunPort {
    requests: mpsc::UnboundedReceiver<Pending>,
    judge: Judge,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RunPort {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Adopt the decision port if, and only if, this process was started by a run: it joined
/// (the run's CA descriptor and directory) and descriptor [`PORT_FD`] is a stream socket of
/// its own parent, the same account. Otherwise nothing is opened and the descriptor, if
/// there is one, is left alone. `writer` says whether this attachment holds the writer
/// slot. Must be called inside the tokio runtime.
#[must_use]
pub fn adopt(writer: bool) -> Option<RunPort> {
    // SAFETY: `getppid` has no preconditions.
    let parent = unsafe { libc::getppid() };
    adopt_fd(
        pair_local::process_scope().is_some(),
        PORT_FD,
        parent,
        writer,
    )
}

fn adopt_fd(joined: bool, fd: RawFd, parent: libc::pid_t, writer: bool) -> Option<RunPort> {
    if !joined || !is_launcher_socket(fd, parent) {
        return None;
    }
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    // SAFETY: `fd` is an open stream socket (checked above) that nothing else in this
    // process owns: it is a fixed number the launcher gave to this process alone.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // No descendant of this process inherits the port.
    // SAFETY: `fcntl` only reads and sets flags of the descriptor `owned` holds.
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return None;
    }
    let stream = UnixStream::from(owned);
    stream.set_nonblocking(true).ok()?;
    let stream = {
        let _entered = runtime.enter();
        tokio::net::UnixStream::from_std(stream).ok()?
    };
    let (sender, requests) = mpsc::unbounded_channel();
    let task = runtime.spawn(serve(stream, sender));
    Some(RunPort {
        requests,
        judge: Judge::new(u64::from(writer)),
        task,
    })
}

/// Whether `fd` is a stream socket whose creator is `parent`, running as this account.
fn is_launcher_socket(fd: RawFd, parent: libc::pid_t) -> bool {
    let mut kind: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `kind` and `length` are valid for the call; a descriptor that is not open
    // or not a socket makes it fail.
    let typed = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            std::ptr::from_mut(&mut kind).cast(),
            &mut length,
        )
    };
    if typed != 0 || kind != libc::SOCK_STREAM {
        return false;
    }
    // SAFETY: an all-zero `ucred` is a valid out-parameter.
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `peer` and `length` are valid for the call.
    let credentials = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut peer).cast(),
            &mut length,
        )
    };
    // SAFETY: `geteuid` has no preconditions.
    credentials == 0 && peer.pid == parent && peer.uid == unsafe { libc::geteuid() }
}

/// Read request lines, hand each to the host, write its reply. Ends with the launcher's
/// end of the socket, a line that is not a request, or a host that stopped answering.
async fn serve(stream: tokio::net::UnixStream, sender: mpsc::UnboundedSender<Pending>) {
    let (read, mut write) = stream.into_split();
    let mut read = tokio::io::BufReader::new(read);
    loop {
        let mut line = String::new();
        let got = (&mut read).take(MAX_LINE).read_line(&mut line).await;
        if !matches!(got, Ok(count) if count > 0) || !line.ends_with('\n') {
            return;
        }
        let Ok(Call { n, request }) = serde_json::from_str::<Call>(line.trim_end()) else {
            return;
        };
        let (reply, answered) = oneshot::channel();
        if sender.send(Pending { request, reply }).is_err() {
            return;
        }
        let Ok(reply) = answered.await else { return };
        let Ok(mut text) = serde_json::to_string(&Answered { n, reply }) else {
            return;
        };
        text.push('\n');
        if write.write_all(text.as_bytes()).await.is_err() {
            return;
        }
    }
}

impl RunPort {
    /// The next request, if one is waiting now.
    pub fn try_next(&mut self) -> Option<Pending> {
        self.requests.try_recv().ok()
    }

    /// The next request; `None` once the launcher's end is gone.
    pub async fn next(&mut self) -> Option<Pending> {
        self.requests.recv().await
    }

    /// Answer `pending` about what is on offer *now*. For a decision this is where it is
    /// judged; the returned answer, if any, is the one to apply at once, before anything
    /// else is read, as the key that stands for it.
    pub fn serve(
        &mut self,
        pending: Pending,
        offer: Option<Decision>,
        queued: usize,
    ) -> Option<Answer> {
        let Pending { request, reply } = pending;
        let (reply_with, answer) = match &request {
            Request::Current => (Reply::State(self.judge.state(offer, queued)), None),
            Request::Release => {
                self.judge.release();
                (Reply::Outcome(Outcome::Released), None)
            }
            Request::Decide { .. } => match self.judge.judge(&request, offer.as_ref()) {
                Ok(answer) => (Reply::Outcome(Outcome::Applied), Some(answer)),
                Err(outcome) => (Reply::Outcome(outcome), None),
            },
        };
        // The launcher may have stopped waiting; the decision, if any, was judged anyway.
        let _ = reply.send(reply_with);
        answer
    }

    /// Whether the operator took the pane's place.
    #[must_use]
    pub fn released(&self) -> bool {
        self.judge.released
    }
}

// ─── the card the terminal client shows ─────────────────────────────────────

fn kind_name(kind: DecisionKind) -> &'static str {
    match kind {
        DecisionKind::Pair => "pair",
        // A guest's decision on the host's tool call is a permission card to the scene: the
        // owner is the actor whose pane shows it, and the digest binds the exact call.
        DecisionKind::Permission | DecisionKind::ServerPermission => "permission",
        DecisionKind::Consent => "consent",
        DecisionKind::PeerMessage => "peer_message",
        DecisionKind::RoomsOn => "rooms_on",
        DecisionKind::RoomInvite => "room_invite",
        DecisionKind::RoomLeave => "room_leave",
        _ => "other",
    }
}

fn answers_of(item: &DecisionItem) -> Vec<Answer> {
    if item.is_stale() {
        return Vec::new();
    }
    let candidates: &[Answer] = match (&item.kind, &item.subject) {
        (DecisionKind::Pair, DecisionSubject::Pair(payload)) => match payload.rail {
            PairRail::Compare => &[Answer::Yes, Answer::No],
            PairRail::Waiting => &[Answer::No],
            _ => &[],
        },
        (DecisionKind::Permission, _) => {
            &[Answer::Yes, Answer::Session, Answer::Always, Answer::No]
        }
        (DecisionKind::Consent, _) => &[Answer::Yes, Answer::Always, Answer::No],
        (DecisionKind::PeerMessage | DecisionKind::ServerPermission, _) => {
            &[Answer::Yes, Answer::No]
        }
        (DecisionKind::RoomsOn, _) => &[Answer::Yes, Answer::No],
        // A creator's leave offers its `y` only once a successor, or none, is chosen.
        (DecisionKind::RoomLeave, DecisionSubject::RoomConfirm(payload)) => match &payload.ask {
            Ask::LeaveForGood(succession) if succession.chosen.is_none() => &[Answer::No],
            _ => &[Answer::Yes, Answer::No],
        },
        // An accept is offered only once nothing blocks it and the operator's own limit is
        // set; a decline is always there until the answer is on its way.
        (DecisionKind::RoomInvite, DecisionSubject::RoomInvite(payload)) => {
            match (payload.accepts(), payload.answerable()) {
                (true, _) => &[Answer::Yes, Answer::No],
                (false, true) => &[Answer::No],
                (false, false) => &[],
            }
        }
        _ => &[],
    };
    // An answer is offered only if the card's own registry has a key for it: what is offered
    // is what a press can do.
    candidates
        .iter()
        .copied()
        .filter(|answer| key_for(item.kind, *answer).is_some())
        .collect()
}

/// The command of the card's registry that `answer` stands for on a card of `kind`.
fn command_of(kind: DecisionKind, answer: Answer) -> Option<CommandId> {
    Some(match (kind, answer) {
        (DecisionKind::Permission, Answer::Yes) => CommandId::Permission(PermissionCmd::AllowOnce),
        (DecisionKind::Permission, Answer::Session) => {
            CommandId::Permission(PermissionCmd::AllowSession)
        }
        (DecisionKind::Permission, Answer::Always) => {
            CommandId::Permission(PermissionCmd::AllowAlways)
        }
        (DecisionKind::Permission, Answer::No) => CommandId::Permission(PermissionCmd::Deny),
        (
            DecisionKind::Consent
            | DecisionKind::Pair
            | DecisionKind::PeerMessage
            | DecisionKind::ServerPermission,
            Answer::Yes,
        ) => CommandId::Card(CardCmd::Yes),
        (DecisionKind::Consent, Answer::Always) => CommandId::Card(CardCmd::Always),
        (DecisionKind::RoomsOn | DecisionKind::RoomLeave, Answer::Yes) => {
            CommandId::Room(RoomCmd::Confirm)
        }
        (DecisionKind::RoomsOn | DecisionKind::RoomLeave, Answer::No) => {
            CommandId::Room(RoomCmd::Keep)
        }
        (DecisionKind::RoomInvite, Answer::Yes) => CommandId::Room(RoomCmd::Accept),
        (DecisionKind::RoomInvite, Answer::No) => CommandId::Room(RoomCmd::Decline),
        (
            DecisionKind::Consent
            | DecisionKind::Pair
            | DecisionKind::PeerMessage
            | DecisionKind::ServerPermission,
            Answer::No,
        ) => CommandId::Card(CardCmd::No),
        _ => return None,
    })
}

/// The key the card's own registry row gives `answer`, as the client's key handler receives
/// it: a printable key of one press. `None` when the card has no such row.
#[must_use]
pub fn key_for(kind: DecisionKind, answer: Answer) -> Option<crossterm::event::KeyEvent> {
    let command = command_of(kind, answer)?;
    let row = rows_of(kind.context(), Host::Attached)
        .find(|row| row.command == command && row.keys.len() == 1)?;
    match row.keys[0] {
        Key::Char(c) => Some(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(c),
            crossterm::event::KeyModifiers::NONE,
        )),
        _ => None,
    }
}

/// What the terminal client shows now, as a decision, and how many cards wait. This reads
/// the same state a key press acts on: the focused card, the pairing comparison on screen,
/// the ordinary guards.
#[must_use]
pub fn tui_offer(state: &TuiState, facts: &LogFacts) -> (Option<Decision>, usize) {
    let queued = state.decisions.len();
    let Some(item) = decision_queue::current(state, facts) else {
        return (None, queued);
    };
    let answers = answers_of(item);
    // A key reaches the card only if its frame is the one in front and no text field of
    // its own is open, and only after the ordinary 500 ms guard: exactly when a press would
    // decide it.
    let in_front = state
        .modal_stack
        .top()
        .is_some_and(|frame| frame.surface == Surface::Decision);
    let typing = matches!(
        decision_queue::context_of(item),
        Context::DecisionCompose | Context::Question | Context::SkillTrustInspect
    );
    let ready = in_front && !typing && !state.decisions.inert(state);
    let decision = match (&item.kind, pair_ui::comparison_on_screen(state)) {
        (DecisionKind::Pair, Some((token, words))) => {
            pair_decision(words, token, ready && pair_ui::armed(state), answers)
        }
        (kind, _) => {
            let name = kind_name(*kind);
            Decision {
                kind: name.to_owned(),
                id: item.source.clone(),
                digest: digest(&[
                    name,
                    &item.source,
                    &item.summary,
                    &item.detail,
                    &decision_queue::room::consent_fingerprint(&item.subject),
                ]),
                armed: ready && *kind != DecisionKind::Pair,
                answers,
                typing: in_front && typing,
                words: None,
            }
        }
    };
    (Some(decision), queued)
}

/// The key press that stands for `answer` on the card in front now: what the terminal client's
/// own key handler receives. `None` when no card is in front or its registry has no such row.
#[must_use]
pub fn tui_key(
    state: &TuiState,
    facts: &LogFacts,
    answer: Answer,
) -> Option<crossterm::event::KeyEvent> {
    let item = decision_queue::current(state, facts)?;
    key_for(item.kind, answer)
}

// ─── the launcher's side ────────────────────────────────────────────────────

/// The launcher's end of a pane's port.
#[derive(Clone)]
pub struct PortClient {
    inner: Arc<Mutex<Line>>,
}

/// The launcher's end of the socket, and the number of the next call on it.
struct Line {
    stream: UnixStream,
    next: u64,
}

/// What is said when descriptor [`PORT_FD`] is already open in the launcher.
pub const DESCRIPTOR_BUSY: &str = "descriptor 63 is open in this process (a shell redirection such \
    as 63<file does that), and each pane's decision port needs it: close it and run again. \
    Nothing was started.";

/// Whether descriptor [`PORT_FD`] is free in this process: nothing is open on it.
#[must_use]
pub fn descriptor_free() -> bool {
    // SAFETY: `fcntl(F_GETFD)` only reads the flags of a descriptor, or fails if there is none.
    unsafe { libc::fcntl(PORT_FD, libc::F_GETFD) < 0 }
}

/// Make a port: the launcher's end, and the child's end placed on [`PORT_FD`] (close-on-exec
/// until the child's own set-up makes it inheritable).
///
/// # Errors
/// The socket could not be made, or descriptor [`PORT_FD`] is already open in the launcher.
pub fn launcher_pair() -> std::io::Result<(PortClient, OwnedFd)> {
    let (mine, theirs) = UnixStream::pair()?;
    let theirs = OwnedFd::from(theirs);
    // SAFETY: `fcntl` with `F_DUPFD_CLOEXEC` only reads the descriptor `theirs` holds.
    let placed = unsafe { libc::fcntl(theirs.as_raw_fd(), libc::F_DUPFD_CLOEXEC, PORT_FD) };
    if placed < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `placed` is a descriptor `fcntl` just made and nothing else owns.
    let placed = unsafe { OwnedFd::from_raw_fd(placed) };
    if placed.as_raw_fd() != PORT_FD {
        return Err(std::io::Error::other(DESCRIPTOR_BUSY));
    }
    Ok((PortClient::over(mine), placed))
}

impl PortClient {
    fn over(stream: UnixStream) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Line { stream, next: 1 })),
        }
    }

    /// Send one call and read until its own reply. A reply to an earlier call (one that
    /// arrived after its caller gave up) is read and dropped; it is never taken for this one.
    fn call(&self, request: &Request) -> std::io::Result<Reply> {
        let mut line = self.inner.lock();
        let n = line.next;
        line.next += 1;
        let stream = &line.stream;
        stream.set_read_timeout(Some(REPLY_BOUND))?;
        stream.set_write_timeout(Some(REPLY_BOUND))?;
        let mut text = serde_json::to_string(&Call {
            n,
            request: request.clone(),
        })
        .map_err(std::io::Error::other)?;
        text.push('\n');
        (&*stream).write_all(text.as_bytes())?;
        let mut reader = std::io::BufReader::new(stream);
        loop {
            let mut reply = String::new();
            let mut bounded = (&mut reader).take(MAX_LINE);
            bounded.read_line(&mut reply)?;
            if !reply.ends_with('\n') {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
            let answered: Answered =
                serde_json::from_str(reply.trim_end()).map_err(std::io::Error::other)?;
            match answered.n.cmp(&n) {
                std::cmp::Ordering::Equal => return Ok(answered.reply),
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Greater => {
                    return Err(std::io::Error::other("the pane answered a call not made"));
                }
            }
        }
    }

    /// What the pane shows now.
    ///
    /// # Errors
    /// The pane did not answer within five seconds, or is gone.
    pub fn current(&self) -> std::io::Result<PortState> {
        match self.call(&Request::Current)? {
            Reply::State(state) => Ok(state),
            Reply::Outcome(_) => Err(std::io::Error::other(
                "the pane answered a state request with an outcome",
            )),
        }
    }

    /// Answer `decision`, which `state` (taken from [`PortClient::current`]) showed.
    ///
    /// # Errors
    /// The pane did not answer within five seconds, or is gone.
    pub fn decide(
        &self,
        state: &PortState,
        decision: &Decision,
        answer: Answer,
    ) -> std::io::Result<Outcome> {
        self.outcome(&Request::Decide {
            incarnation: state.incarnation.clone(),
            lease: state.lease,
            kind: decision.kind.clone(),
            id: decision.id.clone(),
            digest: decision.digest.clone(),
            answer,
        })
    }

    /// The operator takes the pane's place: the script never decides in it again.
    ///
    /// # Errors
    /// The pane did not answer within five seconds, or is gone.
    pub fn release(&self) -> std::io::Result<Outcome> {
        self.outcome(&Request::Release)
    }

    fn outcome(&self, request: &Request) -> std::io::Result<Outcome> {
        match self.call(request)? {
            Reply::Outcome(outcome) => Ok(outcome),
            Reply::State(_) => Err(std::io::Error::other(
                "the pane answered a decision with a state",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::IntoRawFd as _;

    use super::*;

    fn offer(armed: bool) -> Decision {
        pair_decision(
            &["amber".into(), "fox".into(), "river".into()],
            7,
            armed,
            vec![Answer::Yes, Answer::No],
        )
    }

    fn decide(judge: &Judge, offer: &Decision, answer: Answer) -> Request {
        Request::Decide {
            incarnation: judge.incarnation.clone(),
            lease: judge.lease,
            kind: offer.kind.clone(),
            id: offer.id.clone(),
            digest: offer.digest.clone(),
            answer,
        }
    }

    #[test]
    fn a_decision_for_the_card_on_offer_is_applied_once() {
        let mut judge = Judge::new(1);
        let card = offer(true);
        let request = decide(&judge, &card, Answer::Yes);
        assert_eq!(judge.judge(&request, Some(&card)), Ok(Answer::Yes));
        assert_eq!(judge.judge(&request, Some(&card)), Err(Outcome::Second));
        // The card left: the same decision is still second, not applied to what follows.
        assert_eq!(judge.judge(&request, None), Err(Outcome::Second));
    }

    #[test]
    fn a_stale_decision_does_nothing_and_says_so() {
        let mut judge = Judge::new(1);
        let card = offer(true);
        let mut changed = offer(true);
        changed.digest = digest(&["pair", "other words", "8"]);
        let request = decide(&judge, &card, Answer::Yes);
        assert_eq!(judge.judge(&request, Some(&changed)), Err(Outcome::Stale));
        assert_eq!(judge.judge(&request, None), Err(Outcome::Stale));
        let Request::Decide {
            lease,
            kind,
            id,
            digest,
            answer,
            ..
        } = request.clone()
        else {
            unreachable!()
        };
        let elsewhere = Request::Decide {
            incarnation: "0000000000000000".into(),
            lease,
            kind,
            id,
            digest,
            answer,
        };
        assert_eq!(judge.judge(&elsewhere, Some(&card)), Err(Outcome::Stale));
        // None of the refusals used the card up.
        assert_eq!(judge.judge(&request, Some(&card)), Ok(Answer::Yes));
    }

    #[test]
    fn a_decision_without_the_card_identity_or_digest_never_matches() {
        let mut judge = Judge::new(1);
        let card = offer(true);
        let mut blank = decide(&judge, &card, Answer::Yes);
        if let Request::Decide { id, digest, .. } = &mut blank {
            id.clear();
            digest.clear();
        }
        assert_eq!(judge.judge(&blank, Some(&card)), Err(Outcome::Foreign));
        let mut no_digest = decide(&judge, &card, Answer::Yes);
        if let Request::Decide { digest, .. } = &mut no_digest {
            digest.clear();
        }
        assert_eq!(judge.judge(&no_digest, Some(&card)), Err(Outcome::Stale));
    }

    #[test]
    fn another_card_is_foreign_and_an_answer_it_does_not_offer_is_refused() {
        let mut judge = Judge::new(1);
        let permission = Decision {
            kind: "permission".into(),
            id: "tool-1".into(),
            digest: digest(&["permission", "tool-1"]),
            armed: true,
            answers: vec![Answer::Yes, Answer::No],
            typing: false,
            words: None,
        };
        let pair = offer(true);
        let for_pair = decide(&judge, &pair, Answer::Yes);
        assert_eq!(
            judge.judge(&for_pair, Some(&permission)),
            Err(Outcome::Foreign)
        );
        let session = decide(&judge, &permission, Answer::Session);
        assert_eq!(
            judge.judge(&session, Some(&permission)),
            Err(Outcome::NotOffered)
        );
    }

    #[test]
    fn a_decision_before_the_guard_waits_and_can_be_made_again() {
        let mut judge = Judge::new(1);
        let early = offer(false);
        let request = decide(&judge, &early, Answer::No);
        assert_eq!(judge.judge(&request, Some(&early)), Err(Outcome::Unarmed));
        assert_eq!(judge.judge(&request, Some(&offer(true))), Ok(Answer::No));
    }

    #[test]
    fn a_watcher_and_a_released_pane_decide_nothing() {
        let card = offer(true);
        let mut watcher = Judge::new(0);
        let request = decide(&watcher, &card, Answer::Yes);
        assert_eq!(
            watcher.judge(&request, Some(&card)),
            Err(Outcome::NotWriter)
        );
        let mut taken = Judge::new(1);
        let request = decide(&taken, &card, Answer::Yes);
        taken.release();
        assert_eq!(taken.judge(&request, Some(&card)), Err(Outcome::Released));
    }

    #[test]
    fn the_digest_names_every_part_and_the_comparison() {
        assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
        let words = ["amber".to_owned(), "fox".to_owned(), "river".to_owned()];
        let first = pair_decision(&words, 1, true, vec![]);
        let second = pair_decision(&words, 2, true, vec![]);
        assert_ne!(first.digest, second.digest);
    }

    fn socket_fd() -> (UnixStream, OwnedFd) {
        let (mine, theirs) = UnixStream::pair().expect("socketpair");
        (mine, OwnedFd::from(theirs))
    }

    fn open(fd: RawFd) -> bool {
        // SAFETY: `fcntl(F_GETFD)` only reads flags.
        unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
    }

    #[test]
    fn the_offer_follows_the_card_and_its_guard_as_a_press_would() {
        use crate::adapters::tui::decision_queue::peer_message::{self, PeerMessagePayload};
        use crate::adapters::tui::decision_queue::{INERT_AFTER_PAINT, note_painted, open};
        use crate::adapters::tui::notifications::NotificationStore;
        use crate::domain::clock::MockClock;
        use crate::domain::models::NotificationsConfig;
        use crate::domain::models::conversation_delivery::SessionIncarnation;

        let clock = Arc::new(MockClock::new(std::time::Instant::now()));
        let mut state = TuiState::new(80, 24);
        state.notifications =
            NotificationStore::from_config(&NotificationsConfig::default(), clock.clone());
        let facts = LogFacts {
            active_conversation_id: Some("c1".to_owned()),
            ..LogFacts::default()
        };
        assert_eq!(tui_offer(&state, &facts), (None, 0));
        let payload = PeerMessagePayload {
            peer: "p1".to_owned(),
            alias: "srv".to_owned(),
            message: "m1".to_owned(),
            incarnation: SessionIncarnation::from_bytes([1; 16]),
            generation: 1,
        };
        let key = peer_message::key_of("p1", "m1");
        let _ = peer_message::show(&mut state, "srv sent: hello".to_owned(), payload.clone());
        // Queued but not in front: nothing to decide yet, and the count says one waits.
        assert_eq!(tui_offer(&state, &facts), (None, 1));
        assert!(open(&mut state, &key));
        let (shown, queued) = tui_offer(&state, &facts);
        let shown = shown.expect("the focused card");
        assert_eq!(queued, 1);
        assert_eq!(shown.kind, "peer_message");
        assert_eq!(shown.id, key.source);
        assert_eq!(shown.answers, [Answer::Yes, Answer::No]);
        assert!(!shown.armed, "nothing is armed before the card was painted");
        note_painted(&mut state);
        assert!(!tui_offer(&state, &facts).0.expect("card").armed);
        clock.advance(INERT_AFTER_PAINT);
        let armed = tui_offer(&state, &facts).0.expect("card");
        assert!(armed.armed, "armed exactly when a press would decide");
        assert_eq!(armed.digest, shown.digest);
        // The card is rewritten in place: a decision for the old text is stale.
        let _ = peer_message::show(&mut state, "srv sent: something else".to_owned(), payload);
        let rewritten = tui_offer(&state, &facts).0.expect("card");
        assert_ne!(rewritten.digest, shown.digest);
    }

    #[tokio::test]
    async fn the_port_exists_only_for_a_joined_process_whose_parent_made_it() {
        let own = libc::pid_t::try_from(std::process::id()).expect("pid");
        // Not joined: nothing is adopted and the descriptor is untouched.
        let (_mine, theirs) = socket_fd();
        let raw = theirs.as_raw_fd();
        assert!(adopt_fd(false, raw, own, true).is_none());
        assert!(open(raw), "a refused port leaves the descriptor alone");
        // Joined, but the socket was made by somebody else than the parent.
        assert!(adopt_fd(true, raw, own + 1, true).is_none());
        assert!(open(raw), "a refused port leaves the descriptor alone");
        // Not a socket at all.
        let file = std::fs::File::open("/dev/null").expect("open");
        assert!(adopt_fd(true, file.as_raw_fd(), own, true).is_none());
        assert!(open(file.as_raw_fd()));
        // Joined and the parent's own: adopted, and close-on-exec from then on.
        let port = adopt_fd(true, theirs.into_raw_fd(), own, true);
        assert!(port.is_some());
        drop(port);
    }

    #[tokio::test]
    async fn a_decision_crosses_the_socket_and_is_judged_when_it_is_consumed() {
        let own = libc::pid_t::try_from(std::process::id()).expect("pid");
        let (mine, theirs) = socket_fd();
        let mut port = adopt_fd(true, theirs.into_raw_fd(), own, true).expect("adopted");
        let client = PortClient::over(mine);
        let card = offer(true);
        let shown = card.clone();
        let caller = tokio::task::spawn_blocking(move || {
            let state = client.current().expect("current");
            assert_eq!(state.decision.as_ref(), Some(&shown));
            assert_eq!(state.queued, 1);
            let applied = client.decide(&state, &shown, Answer::Yes).expect("decide");
            let second = client
                .decide(&state, &shown, Answer::Yes)
                .expect("decide again");
            let released = client.release().expect("release");
            (applied, second, released)
        });
        let mut applied_keys = Vec::new();
        for _ in 0..4 {
            let pending = port.next().await.expect("a request");
            if let Some(answer) = port.serve(pending, Some(card.clone()), 1) {
                applied_keys.push(answer.name());
            }
        }
        let (applied, second, released) = caller.await.expect("client");
        assert_eq!(applied, Outcome::Applied);
        assert_eq!(second, Outcome::Second);
        assert_eq!(released, Outcome::Released);
        assert_eq!(applied_keys, ["yes"], "the answer is applied exactly once");
        assert!(port.released());
    }

    fn char_of(key: Option<crossterm::event::KeyEvent>) -> Option<char> {
        match key?.code {
            crossterm::event::KeyCode::Char(c) => Some(c),
            _ => None,
        }
    }

    #[test]
    fn an_answer_is_the_key_of_the_cards_own_registry_row_and_only_if_it_has_one() {
        use DecisionKind::{
            Budget, Consent, Pair, PeerMessage, Permission, RoomInvite, RoomLeave, RoomsOn,
            ServerPermission,
        };
        let pressed = |kind, answer| char_of(key_for(kind, answer));
        assert_eq!(pressed(Permission, Answer::Yes), Some('y'));
        assert_eq!(pressed(Permission, Answer::Session), Some('s'));
        assert_eq!(pressed(Permission, Answer::Always), Some('a'));
        assert_eq!(pressed(Permission, Answer::No), Some('n'));
        assert_eq!(pressed(Consent, Answer::Yes), Some('y'));
        assert_eq!(pressed(Consent, Answer::Always), Some('a'));
        assert_eq!(pressed(Pair, Answer::Yes), Some('y'));
        assert_eq!(pressed(PeerMessage, Answer::No), Some('n'));
        // A guest's card takes allow once and deny, and never the standing answers.
        assert_eq!(pressed(ServerPermission, Answer::Yes), Some('y'));
        assert_eq!(pressed(ServerPermission, Answer::No), Some('n'));
        assert_eq!(pressed(ServerPermission, Answer::Session), None);
        assert_eq!(pressed(ServerPermission, Answer::Always), None);
        // The room's two cards: the switch confirmation and the invite.
        assert_eq!(pressed(RoomsOn, Answer::Yes), Some('y'));
        assert_eq!(pressed(RoomsOn, Answer::No), Some('n'));
        assert_eq!(pressed(RoomInvite, Answer::Yes), Some('y'));
        assert_eq!(pressed(RoomInvite, Answer::No), Some('n'));
        assert_eq!(pressed(RoomInvite, Answer::Always), None);
        assert_eq!(pressed(RoomLeave, Answer::Yes), Some('y'));
        assert_eq!(pressed(RoomLeave, Answer::No), Some('n'));
        // The card has no row for it, so it is not offered and nothing is pressed.
        assert_eq!(pressed(Consent, Answer::Session), None);
        assert_eq!(pressed(Pair, Answer::Always), None);
        assert_eq!(pressed(PeerMessage, Answer::Session), None);
        assert_eq!(
            pressed(Budget, Answer::Yes),
            None,
            "a card that takes no replayed answer"
        );
    }

    #[test]
    fn a_late_reply_is_never_read_as_the_answer_to_the_next_call() {
        let (mine, theirs) = UnixStream::pair().expect("pair");
        let client = PortClient::over(mine);
        let server = std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(&theirs);
            let mut line = String::new();
            // Call 1: its reply is held back until after call 2 was made.
            reader.read_line(&mut line).expect("call 1");
            let first: Call = serde_json::from_str(line.trim_end()).expect("a call");
            line.clear();
            reader.read_line(&mut line).expect("call 2");
            let second: Call = serde_json::from_str(line.trim_end()).expect("a call");
            let say = |n: u64, outcome: Outcome| {
                let mut text = serde_json::to_string(&Answered {
                    n,
                    reply: Reply::Outcome(outcome),
                })
                .expect("json");
                text.push('\n');
                (&theirs).write_all(text.as_bytes()).expect("write");
            };
            say(first.n, Outcome::Stale);
            say(second.n, Outcome::Applied);
            (first.n, second.n)
        });
        // The first caller gives up before its reply comes (a bounded wait in real life); here
        // its socket timeout is shortened by reading nothing: the call is made by hand.
        {
            let mut line = client.inner.lock();
            let n = line.next;
            line.next += 1;
            let mut text = serde_json::to_string(&Call {
                n,
                request: Request::Release,
            })
            .expect("json");
            text.push('\n');
            (&line.stream).write_all(text.as_bytes()).expect("write");
        }
        assert_eq!(client.release().expect("the second call"), Outcome::Applied);
        assert_eq!(server.join().expect("server"), (1, 2));
    }

    #[tokio::test]
    async fn a_line_that_is_not_a_request_ends_the_port() {
        let own = libc::pid_t::try_from(std::process::id()).expect("pid");
        let (mine, theirs) = socket_fd();
        let mut port = adopt_fd(true, theirs.into_raw_fd(), own, true).expect("adopted");
        (&mine).write_all(b"{\"op\":\"decide\"}\n").expect("write");
        assert!(
            port.next().await.is_none(),
            "an invalid line is never a request"
        );
    }
}
