//! Terminal program status: the foreground session's state, reported to the terminal.
//!
//! A terminal supervisor (herdr) reads OSC 7501 frames from the program's stdout to tell
//! when a session needs its operator without reading the screen. The frame is exactly
//! `ESC ] 7501 ; state=<value> ESC \` (the string terminator, never BEL); the values are
//! the fixed byte literals below. There is no id, text, progress or any other field, so a
//! frame can never carry prompt, error or session content.
//!
//! * **Gate.** Read once, when the rich TUI sets up its terminal ([`gate`]): on when
//!   `RUSTAIN_TERMINAL_STATUS=1`, or when `HC_TERMINAL_ID` is set and not empty and
//!   `RUSTAIN_TERMINAL_STATUS` is not `0`; otherwise off. Only [`super::terminal::setup`] arms
//!   the reporter, and only on a stdout TTY, so non-TTY stdout, `daemon attach --plain`,
//!   `ask` and ACP stdio (which never set the terminal up) can never carry a frame.
//! * **Emission.** [`emit`] writes one complete frame on the terminal's own writer and
//!   flushes it, on a state change only. The loops call it between draws, never from a widget.
//! * **Exit.** [`clear`] writes one `state=clear` frame, only when armed, from the normal
//!   teardown and from the raw (panic / forced-shutdown) restore. A failed write is ignored:
//!   restoration of the terminal never depends on it.
//! * **Projection.** [`Projector`] turns typed facts of the active session into a [`Status`];
//!   the hosts gather the facts ([`wait_of`] reads the operator-facing waits of a [`TuiState`]).

use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::adapters::tui::decision_queue::DecisionKind;
use crate::adapters::tui::state::TuiState;
use crate::domain::models::{StopReason, StreamChunk};

/// Why the session is blocked on its operator (the `kind=` of a `blocked` frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Permission,
    Question,
    Auth,
}

/// What the terminal is told about the root session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Working,
    Blocked(BlockKind),
    Done,
    Error,
}

impl Status {
    /// The complete frame, byte for byte.
    #[must_use]
    pub const fn frame(self) -> &'static [u8] {
        match self {
            Self::Idle => b"\x1b]7501;state=idle\x1b\\",
            Self::Working => b"\x1b]7501;state=working\x1b\\",
            Self::Blocked(BlockKind::Permission) => {
                b"\x1b]7501;state=blocked:kind=permission\x1b\\"
            }
            Self::Blocked(BlockKind::Question) => b"\x1b]7501;state=blocked:kind=question\x1b\\",
            Self::Blocked(BlockKind::Auth) => b"\x1b]7501;state=blocked:kind=auth\x1b\\",
            Self::Done => b"\x1b]7501;state=done\x1b\\",
            Self::Error => b"\x1b]7501;state=error\x1b\\",
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::Idle => 1,
            Self::Working => 2,
            Self::Blocked(BlockKind::Permission) => 3,
            Self::Blocked(BlockKind::Question) => 4,
            Self::Blocked(BlockKind::Auth) => 5,
            Self::Done => 6,
            Self::Error => 7,
        }
    }
}

/// The frame that removes the root record when the program leaves the terminal.
pub const CLEAR_FRAME: &[u8] = b"\x1b]7501;state=clear\x1b\\";

/// The opt-in gate (D-132), as a pure function of the two raw environment values.
///
/// `RUSTAIN_TERMINAL_STATUS=1` (exactly) enables. Otherwise a non-empty `HC_TERMINAL_ID`
/// (rustain runs inside herdr) enables unless `RUSTAIN_TERMINAL_STATUS=0` (exactly).
/// Nothing is trimmed or normalised: ` 1 ` is not `1`, a blank but non-empty ID is an ID.
#[must_use]
pub fn gate(hc_terminal_id: Option<&str>, override_value: Option<&str>) -> bool {
    match override_value {
        Some("1") => true,
        Some("0") => false,
        _ => hc_terminal_id.is_some_and(|id| !id.is_empty()),
    }
}

/// The gate as the process environment states it, read once.
static GATE_FROM_ENV: LazyLock<bool> = LazyLock::new(|| {
    use crate::infrastructure::utils::env_var_raw;
    gate(
        env_var_raw("HC_TERMINAL_ID").as_deref(),
        env_var_raw("RUSTAIN_TERMINAL_STATUS").as_deref(),
    )
});

/// Reporting is live: the gate was on and the rich terminal is set up on a TTY.
/// Written only while the stdout lock is held (see [`emit`] and [`clear`]).
static ARMED: AtomicBool = AtomicBool::new(false);
/// The code of the last frame written; 0 = none since arming (or since the last clear).
/// Written only while the stdout lock is held.
static LAST: AtomicU8 = AtomicU8::new(0);

/// Arm the reporter when the gate is on and stdout is a terminal. Called by
/// [`super::terminal::setup`] once the terminal is set up, so a failed setup never arms.
pub(crate) fn arm_if_enabled() {
    if *GATE_FROM_ENV && std::io::stdout().is_terminal() {
        let _out = std::io::stdout().lock();
        LAST.store(0, Ordering::Release);
        ARMED.store(true, Ordering::Release);
    }
}

/// Whether reporting is live. Hosts check this before gathering facts, so the gate-off
/// path costs one atomic load.
#[must_use]
pub fn armed() -> bool {
    ARMED.load(Ordering::Acquire)
}

/// The armed check, the dedup and the write+flush of one frame, as one critical section: the
/// caller holds the stdout lock, which every writer of a frame (and of a clear) takes first.
fn emit_under(out: &mut impl Write, armed: &AtomicBool, last: &AtomicU8, status: Status) {
    if armed.load(Ordering::Acquire) && last.swap(status.code(), Ordering::AcqRel) != status.code()
    {
        let _ = out.write_all(status.frame());
        let _ = out.flush();
    }
}

/// Disarm and write the clear, as one critical section under the stdout lock: a state emitted
/// after it finds the reporter disarmed and writes nothing.
fn clear_under(out: &mut impl Write, armed: &AtomicBool, last: &AtomicU8) {
    if armed.swap(false, Ordering::AcqRel) {
        last.store(0, Ordering::Release);
        let _ = out.write_all(CLEAR_FRAME);
        let _ = out.flush();
    }
}

/// Report `status` if it differs from the last frame written. Writes one complete frame on
/// the terminal's writer and flushes it; call between draws only.
pub fn emit(status: Status) {
    if armed() {
        emit_under(&mut std::io::stdout().lock(), &ARMED, &LAST, status);
    }
}

/// Write the one `state=clear` frame, if (and only if) reporting is armed. Disarms, so a
/// second teardown path writes nothing. The stdout lock is reentrant, so this is safe from the
/// panic hook and from `restore_terminal_raw`, which already holds it; it takes no other lock.
pub fn clear() {
    if armed() {
        clear_under(&mut std::io::stdout().lock(), &ARMED, &LAST);
    }
}

/// How a settled turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Error,
}

impl Outcome {
    const fn status(self) -> Status {
        match self {
            Self::Done => Status::Done,
            Self::Error => Status::Error,
        }
    }
}

/// Folds one session's provider chunks into the unacknowledged outcome of its last turn.
/// A tool continuation (`ToolUse`) is not a completed turn; a user interruption leaves no
/// outcome; a turn that carried an `Error` chunk ends as an error whatever follows.
#[derive(Clone, Debug, Default)]
pub struct OutcomeTracker {
    failed: bool,
    settled: Option<Outcome>,
    seq: u64,
    /// A terminal chunk closed the last turn: the next chunk that is not a trailing usage
    /// report starts a new turn (the boundary a client attached to a daemon can observe).
    closed: bool,
}

impl OutcomeTracker {
    /// New work starts: the previous turn's outcome and failure are gone.
    pub fn begin_turn(&mut self) {
        self.failed = false;
        self.settled = None;
        self.closed = false;
    }

    fn settle(&mut self, outcome: Outcome) {
        self.settled = Some(outcome);
        self.seq += 1;
    }

    /// The provider stopped the turn before it produced an answer (a failed open).
    pub fn open_failed(&mut self) {
        self.failed = true;
        self.settle(Outcome::Error);
    }

    /// The turn was retired by the host (interrupt, replacement): a failed turn is an error,
    /// anything else is an ordinary interruption with no outcome.
    pub fn retired(&mut self) {
        if self.failed && self.settled.is_none() {
            self.settle(Outcome::Error);
        }
    }

    /// Fold one provider chunk of this session's own turn.
    pub fn observe(&mut self, chunk: &StreamChunk) {
        if self.closed
            && !matches!(
                chunk,
                StreamChunk::TurnComplete { .. } | StreamChunk::Usage { .. }
            )
        {
            self.begin_turn();
        }
        match chunk {
            StreamChunk::Error { .. } => self.failed = true,
            StreamChunk::TurnComplete {
                stop_reason,
                explicit_terminal,
            } => match stop_reason.clone().when_explicit(*explicit_terminal) {
                StopReason::EndTurn | StopReason::MaxTokens => {
                    self.closed = true;
                    // The failure is consumed at settlement: it belongs to this turn only.
                    let failed = std::mem::take(&mut self.failed);
                    self.settle(if failed {
                        Outcome::Error
                    } else {
                        Outcome::Done
                    });
                }
                StopReason::Cancelled => {
                    self.closed = true;
                    if std::mem::take(&mut self.failed) {
                        self.settle(Outcome::Error);
                    } else {
                        self.settled = None;
                    }
                }
                StopReason::ToolUse => {}
            },
            _ => {}
        }
    }

    /// The unacknowledged outcome and its generation (changes with every new outcome).
    #[must_use]
    pub fn outcome(&self) -> Option<(Outcome, u64)> {
        self.settled.map(|outcome| (outcome, self.seq))
    }
}

/// The typed facts of the active session, gathered by its host between draws.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts<'a> {
    /// The conversation the facts describe: acknowledgments belong to it, not to the tab
    /// that happens to be active.
    pub conversation: &'a str,
    /// A live unresolved request waits for the operator (auth first, then the oldest
    /// live permission or question), even when its prompt was set aside.
    pub wait: Option<BlockKind>,
    /// This session's own turn is running (a tool continuation keeps it running).
    pub live: bool,
    /// The unacknowledged outcome of its last turn.
    pub outcome: Option<(Outcome, u64)>,
    /// A fingerprint of the composer text; read only while an outcome is pending.
    pub composer: u64,
    /// The host knows the session's state even with no event yet (the local TUI always does;
    /// an attached client learns it from the first fact its projection supplies).
    pub known: bool,
}

/// The facts-to-status rule, with the memory it needs: whether any state was ever known and
/// which outcome the operator has already acknowledged by editing the composer.
#[derive(Clone, Debug, Default)]
pub struct Projector {
    seen: bool,
    /// The conversation of the previous sample: a composer change across a switch of the
    /// active conversation is the shared buffer changing hands, not an edit.
    last: String,
    /// One acknowledgment per conversation, kept across tab switches (an idle tab's visit
    /// touches only its own entry).
    acks: HashMap<String, Ack>,
}

/// The outcome generation being shown, the composer it was first shown over, and whether the
/// operator has since edited it (which stays acknowledged even if the text is restored).
#[derive(Clone, Copy, Debug)]
struct Ack {
    seq: u64,
    composer: u64,
    edited: bool,
}

impl Projector {
    /// The status the terminal should show, or `None` while no state is known yet (nothing is
    /// invented for a client that has seen no fact).
    pub fn project(&mut self, facts: &Facts) -> Option<Status> {
        let switched = self.last != facts.conversation;
        if switched {
            self.last = facts.conversation.to_owned();
        }
        self.seen |= facts.known || facts.live || facts.wait.is_some() || facts.outcome.is_some();
        if !self.seen {
            return None;
        }
        if let Some(kind) = facts.wait {
            return Some(Status::Blocked(kind));
        }
        if facts.live {
            return Some(Status::Working);
        }
        let Some((outcome, seq)) = facts.outcome else {
            self.acks.remove(facts.conversation);
            return Some(Status::Idle);
        };
        let fresh = Ack {
            seq,
            composer: facts.composer,
            edited: false,
        };
        let ack = match self.acks.get_mut(facts.conversation) {
            Some(ack) if ack.seq == seq => ack,
            Some(ack) => {
                *ack = fresh;
                ack
            }
            None => self
                .acks
                .entry(facts.conversation.to_owned())
                .or_insert(fresh),
        };
        if switched {
            // The shared composer carries whatever the other tab holds: rebase, never acknowledge.
            ack.composer = facts.composer;
        }
        ack.edited |= ack.composer != facts.composer;
        Some(if ack.edited {
            Status::Idle
        } else {
            outcome.status()
        })
    }
}

/// A fingerprint of the composer text (deterministic within a process).
#[must_use]
pub fn composer_fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The operator-facing wait of the active session: a sign-in action the operator can act
/// on first, then the oldest live permission or question of this conversation. Set-aside
/// (deferred) prompts still count; stale ones do not.
#[must_use]
pub fn wait_of(state: &TuiState, conversation_id: &str) -> Option<BlockKind> {
    if state.login.running.as_ref().is_some_and(|running| {
        !running.cancel.is_cancelled() && (running.field.is_some() || !running.sections.is_empty())
    }) {
        return Some(BlockKind::Auth);
    }
    state
        .decisions
        .items()
        .filter(|item| {
            !item.is_stale()
                && item
                    .conversation_id
                    .as_deref()
                    .is_none_or(|id| id == conversation_id)
        })
        .find_map(|item| match item.kind {
            DecisionKind::Permission => Some(BlockKind::Permission),
            DecisionKind::Question => Some(BlockKind::Question),
            _ => None,
        })
}

static PROJECTOR: LazyLock<parking_lot::Mutex<Projector>> =
    LazyLock::new(|| parking_lot::Mutex::new(Projector::default()));

/// Project `facts` and report the result. The one entry the hosts call between draws.
pub fn observe(facts: &Facts) {
    let status = PROJECTOR.lock().project(facts);
    if let Some(status) = status {
        emit(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::StopReason;

    fn complete(stop_reason: StopReason) -> StreamChunk {
        StreamChunk::TurnComplete {
            stop_reason,
            explicit_terminal: true,
        }
    }

    fn facts(live: bool, outcome: Option<(Outcome, u64)>, composer: u64) -> Facts<'static> {
        Facts {
            live,
            outcome,
            composer,
            known: true,
            ..Facts::default()
        }
    }

    /// The pinned wire bytes of the capture (osc-7501-27-3-capture-2026-12-17): one frame per
    /// state, ESC ] 7501 ; state=<value> ESC \, nothing else.
    #[test]
    fn frames_are_the_captured_bytes() {
        assert_eq!(
            Status::Idle.frame(),
            &[
                0x1b, 0x5d, 0x37, 0x35, 0x30, 0x31, 0x3b, 0x73, 0x74, 0x61, 0x74, 0x65, 0x3d, 0x69,
                0x64, 0x6c, 0x65, 0x1b, 0x5c
            ]
        );
        assert_eq!(
            Status::Working.frame(),
            &[
                0x1b, 0x5d, 0x37, 0x35, 0x30, 0x31, 0x3b, 0x73, 0x74, 0x61, 0x74, 0x65, 0x3d, 0x77,
                0x6f, 0x72, 0x6b, 0x69, 0x6e, 0x67, 0x1b, 0x5c
            ]
        );
        assert_eq!(
            Status::Blocked(BlockKind::Permission).frame(),
            &[
                0x1b, 0x5d, 0x37, 0x35, 0x30, 0x31, 0x3b, 0x73, 0x74, 0x61, 0x74, 0x65, 0x3d, 0x62,
                0x6c, 0x6f, 0x63, 0x6b, 0x65, 0x64, 0x3a, 0x6b, 0x69, 0x6e, 0x64, 0x3d, 0x70, 0x65,
                0x72, 0x6d, 0x69, 0x73, 0x73, 0x69, 0x6f, 0x6e, 0x1b, 0x5c
            ]
        );
        for (status, value) in [
            (
                Status::Blocked(BlockKind::Question),
                "blocked:kind=question",
            ),
            (Status::Blocked(BlockKind::Auth), "blocked:kind=auth"),
            (Status::Done, "done"),
            (Status::Error, "error"),
        ] {
            assert_eq!(
                status.frame(),
                format!("\x1b]7501;state={value}\x1b\\").as_bytes()
            );
        }
        assert_eq!(CLEAR_FRAME, b"\x1b]7501;state=clear\x1b\\");
    }

    #[test]
    fn the_gate_follows_the_decision() {
        assert!(gate(None, Some("1")));
        assert!(gate(Some(""), Some("1")));
        assert!(gate(Some("t-1"), None));
        assert!(gate(Some("t-1"), Some("yes")));
        assert!(!gate(Some("t-1"), Some("0")));
        assert!(!gate(None, None));
        assert!(!gate(None, Some("yes")));
        assert!(!gate(None, Some("0")));
        assert!(!gate(Some(""), None));
        // Exact values only: nothing is trimmed (F6).
        assert!(gate(Some("  "), None), "a blank but non-empty ID is an ID");
        assert!(!gate(None, Some(" 1 ")));
        assert!(!gate(None, Some("1\n")));
        assert!(
            gate(Some("t-1"), Some(" 0 ")),
            "` 0 ` is not 0, so the herdr ID still enables"
        );
        assert!(!gate(Some("t-1"), Some("0")));
    }

    /// F1: the armed check, the dedup and the write are one critical section with the
    /// disarm and the clear, so no state frame can follow a clear, whichever caller ran first.
    #[test]
    fn no_state_frame_can_follow_a_clear() {
        let (armed, last) = (AtomicBool::new(true), AtomicU8::new(0));
        let mut out = Vec::new();
        emit_under(&mut out, &armed, &last, Status::Working);
        clear_under(&mut out, &armed, &last);
        // An emitter that was preempted before the lock and resumes only now:
        emit_under(&mut out, &armed, &last, Status::Idle);
        emit_under(&mut out, &armed, &last, Status::Working);
        // A second teardown path writes no second clear.
        clear_under(&mut out, &armed, &last);
        let mut expected = Status::Working.frame().to_vec();
        expected.extend_from_slice(CLEAR_FRAME);
        assert_eq!(out, expected);

        // The other order: the state wins only when it really came first, and is deduplicated.
        let (armed, last) = (AtomicBool::new(true), AtomicU8::new(0));
        let mut out = Vec::new();
        emit_under(&mut out, &armed, &last, Status::Idle);
        emit_under(&mut out, &armed, &last, Status::Idle);
        clear_under(&mut out, &armed, &last);
        let mut expected = Status::Idle.frame().to_vec();
        expected.extend_from_slice(CLEAR_FRAME);
        assert_eq!(out, expected);

        // Unarmed: nothing at all, a clear included.
        let (armed, last) = (AtomicBool::new(false), AtomicU8::new(0));
        let mut out = Vec::new();
        emit_under(&mut out, &armed, &last, Status::Working);
        clear_under(&mut out, &armed, &last);
        assert!(out.is_empty());
    }

    #[test]
    fn a_tool_continuation_is_not_a_completed_turn() {
        let mut tracker = OutcomeTracker::default();
        tracker.observe(&complete(StopReason::ToolUse));
        assert_eq!(tracker.outcome(), None);
        tracker.observe(&complete(StopReason::EndTurn));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Done));
    }

    #[test]
    fn a_failed_or_interrupted_turn_is_an_error_or_nothing() {
        let mut tracker = OutcomeTracker::default();
        tracker.observe(&StreamChunk::Error {
            content: "x".into(),
        });
        tracker.observe(&complete(StopReason::Cancelled));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));

        tracker.begin_turn();
        assert_eq!(tracker.outcome(), None);
        tracker.observe(&complete(StopReason::Cancelled));
        assert_eq!(tracker.outcome(), None, "an interruption is not an outcome");

        tracker.observe(&StreamChunk::Error {
            content: "x".into(),
        });
        tracker.observe(&complete(StopReason::EndTurn));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));

        tracker.begin_turn();
        tracker.observe(&StreamChunk::Error {
            content: "x".into(),
        });
        tracker.retired();
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));
        tracker.begin_turn();
        tracker.retired();
        assert_eq!(tracker.outcome(), None);
    }

    #[test]
    fn a_wait_outranks_the_turn_and_an_outcome_survives_redraws_until_a_composer_edit() {
        let mut projector = Projector::default();
        assert_eq!(
            projector.project(&facts(false, None, 0)),
            Some(Status::Idle)
        );
        assert_eq!(
            projector.project(&facts(true, None, 0)),
            Some(Status::Working)
        );
        let blocked = Facts {
            wait: Some(BlockKind::Question),
            ..facts(true, None, 0)
        };
        assert_eq!(
            projector.project(&blocked),
            Some(Status::Blocked(BlockKind::Question))
        );
        let done = Some((Outcome::Done, 1));
        for _ in 0..3 {
            assert_eq!(
                projector.project(&facts(false, done, 7)),
                Some(Status::Done)
            );
        }
        assert_eq!(
            projector.project(&facts(false, done, 8)),
            Some(Status::Idle)
        );
        assert_eq!(
            projector.project(&facts(false, done, 7)),
            Some(Status::Idle)
        );
        // New work replaces the outcome directly; the next outcome is shown afresh.
        assert_eq!(
            projector.project(&facts(true, None, 8)),
            Some(Status::Working)
        );
        let failed = Some((Outcome::Error, 2));
        assert_eq!(
            projector.project(&facts(false, failed, 8)),
            Some(Status::Error)
        );
    }

    fn word() -> StreamChunk {
        StreamChunk::Text {
            content: "x".into(),
            parent_tool_use_id: None,
        }
    }

    /// F2: a client that never registers a producer (an attached writer or mirror) resets at
    /// the turn boundary it can see: a failed turn does not poison the next healthy one.
    #[test]
    fn a_failed_turn_does_not_poison_the_next_turn_of_an_attached_client() {
        let mut tracker = OutcomeTracker::default();
        tracker.observe(&word());
        tracker.observe(&StreamChunk::Error {
            content: "x".into(),
        });
        tracker.observe(&complete(StopReason::Cancelled));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));
        // A trailing usage report is not a new turn.
        tracker.observe(&StreamChunk::Usage {
            usage: crate::domain::models::UsageInfo::from_inclusive_counts(1, 1, None, None, None),
            session_id: None,
        });
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));
        // The next turn: healthy reply.
        tracker.observe(&word());
        tracker.observe(&complete(StopReason::EndTurn));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Done));
        // A later ordinary cancel is an interruption, not an error.
        tracker.observe(&word());
        tracker.observe(&complete(StopReason::Cancelled));
        assert_eq!(tracker.outcome(), None);
        // A turn that fails at its very first chunk still fails.
        tracker.observe(&StreamChunk::Error {
            content: "x".into(),
        });
        tracker.observe(&complete(StopReason::EndTurn));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));
    }

    /// F2 (round 2): `Error` then `Cancelled`, and then an interrupt of the very next turn
    /// before it emits any content: the second cancel is an interruption, never an error.
    #[test]
    fn an_interrupt_right_after_a_failure_is_idle_not_error() {
        let mut tracker = OutcomeTracker::default();
        tracker.observe(&StreamChunk::Error {
            content: "x".into(),
        });
        tracker.observe(&complete(StopReason::Cancelled));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Error));
        // The next turn is cancelled before any content: a terminal-only `Cancelled`.
        tracker.observe(&complete(StopReason::Cancelled));
        assert_eq!(tracker.outcome(), None, "an interruption is not an error");
        // The retained failure of the first turn did not leak into a later success either.
        tracker.observe(&word());
        tracker.observe(&complete(StopReason::EndTurn));
        assert_eq!(tracker.outcome().map(|o| o.0), Some(Outcome::Done));
    }

    /// F9: the shared composer carries text typed in tab B; switching back to A is not an edit
    /// of A. Only an edit sampled while A stays active acknowledges A's outcome.
    #[test]
    fn typing_in_another_tab_does_not_acknowledge_this_tabs_outcome() {
        let mut projector = Projector::default();
        let fp = composer_fingerprint;
        let a = |outcome, composer| Facts {
            conversation: "a",
            outcome,
            composer,
            known: true,
            ..Facts::default()
        };
        let b = |composer| Facts {
            conversation: "b",
            composer,
            known: true,
            ..Facts::default()
        };
        let done = Some((Outcome::Done, 1));
        assert_eq!(projector.project(&a(done, fp(""))), Some(Status::Done));
        assert_eq!(projector.project(&b(0)), Some(Status::Idle));
        assert_eq!(projector.project(&b(0)), Some(Status::Idle));
        // The buffer now holds what was typed in B; A's outcome is still unacknowledged.
        assert_eq!(
            projector.project(&a(done, fp("typed in b"))),
            Some(Status::Done)
        );
        assert_eq!(
            projector.project(&a(done, fp("typed in b"))),
            Some(Status::Done)
        );
        // A real edit while A is active acknowledges it, and it stays acknowledged.
        assert_eq!(
            projector.project(&a(done, fp("typed in b!"))),
            Some(Status::Idle)
        );
        assert_eq!(projector.project(&b(0)), Some(Status::Idle));
        assert_eq!(
            projector.project(&a(done, fp("typed in b!"))),
            Some(Status::Idle)
        );
    }

    /// F4: the acknowledgment belongs to the conversation and its outcome, not to the active tab.
    #[test]
    fn acknowledgments_survive_tab_switches_and_idle_visits() {
        let mut projector = Projector::default();
        let at = |conversation: &'static str, outcome, composer| Facts {
            conversation,
            outcome,
            composer,
            known: true,
            ..Facts::default()
        };
        let done = Some((Outcome::Done, 1)); // equal local sequence in both tabs
        assert_eq!(projector.project(&at("a", done, 5)), Some(Status::Done));
        assert_eq!(projector.project(&at("a", done, 6)), Some(Status::Idle));
        // Tab B's own first settled outcome is not inherited-acknowledged from A.
        assert_eq!(projector.project(&at("b", done, 6)), Some(Status::Done));
        // Visiting an idle tab discards nobody else's acknowledgment.
        assert_eq!(projector.project(&at("c", None, 0)), Some(Status::Idle));
        assert_eq!(projector.project(&at("a", done, 6)), Some(Status::Idle));
        assert_eq!(projector.project(&at("b", done, 6)), Some(Status::Done));
        // A new outcome of A is shown afresh.
        assert_eq!(
            projector.project(&at("a", Some((Outcome::Error, 2)), 6)),
            Some(Status::Error)
        );
    }

    #[test]
    fn a_client_that_has_seen_no_fact_reports_nothing() {
        let mut projector = Projector::default();
        let unknown = Facts::default();
        assert_eq!(projector.project(&unknown), None);
        assert_eq!(
            projector.project(&Facts {
                live: true,
                ..unknown
            }),
            Some(Status::Working)
        );
        // Once a state was known, a quiet session is idle.
        assert_eq!(projector.project(&unknown), Some(Status::Idle));
    }
}
