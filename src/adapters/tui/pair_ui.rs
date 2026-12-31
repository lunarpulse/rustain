//! The pairing front door of both TUI hosts (Story 26.2; EXPERIENCE.md CC-5, CC-11,
//! CC-15, CC-16, S-LINK, S-QUEUE · Pair, Pair receipt).
//!
//! Three rules shape it:
//!
//! 1. **The link never enters the composer, the transcript, the history, a
//!    notification or a log.** A pasted text whose any token starts like a pair link
//!    is taken *before* insertion ([`intercept_paste`]), handed once to the host's
//!    [`PairControl`] and held by nothing here: this module never stores the text,
//!    prints it or passes it to a logger, and the card shows it as `********`.
//! 2. **Only the writer decides.** A read-only client consumes the paste with a
//!    refusal and never owns a control; an attached observer learns a single bit
//!    ([`on_notice`]).
//! 3. **A late result never steals focus.** The first card opens on the person's own
//!    paste (or `/pair`); every later update is an in-place, accumulating rewrite
//!    of the same Needs-you item. A finished pairing closes the card and leaves a
//!    non-modal receipt in the notification log with an Info toast.
//!
//! The same code serves the local TUI (the control wraps a session in this process)
//! and the attached writer (the control sends frames to the daemon and the daemon's
//! `PairState` frames arrive through [`on_state`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::adapters::tui::decision_queue::Arrival;
use crate::adapters::tui::decision_queue::pair::{self, PairPayload, PairRail};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::{
    PairEnding, PairStage, PairView, PasteKind, classify_paste, pair_view::countdown,
};

/// First keys count this long after the words appear.
const ARM_DELAY: Duration = Duration::from_millis(500);

/// What a host gives the front door to act through.
pub trait PairControl: Send {
    /// Read `token` and start presenting it. A refusal means nothing was claimed.
    ///
    /// `talk` is the writer's explicit conversation opt-in for this pairing (`/pair talk`):
    /// at that operator's own *yes* the peer is written to their opt-in file. Off unless the
    /// operator asked for it.
    fn open(&mut self, token: &str, talk: bool) -> Result<(), PairEnding>;
    /// The person's answer; `false` when it could not be handed on.
    /// `decision` is the token of the comparison the answer is for (0 when no
    /// comparison is on screen, the only case in which a `no` names none).
    fn vote(&mut self, yes: bool, decision: u64) -> bool;
    /// *The words match, and allow conversation with this peer*: a yes that is also the
    /// writer's explicit opt-in. A host that cannot carry it refuses (a plain yes is never
    /// sent in its place).
    fn vote_talk(&mut self, _decision: u64) -> bool {
        false
    }
    /// A new view since the last call, if one arrived (`Some(None)`: nothing is
    /// pending). Hosts whose updates arrive as frames return `None` always.
    fn poll(&mut self) -> Option<Option<PairView>>;
    /// Hand a pasted guest link to the daemon's reader. `false` when this host has no daemon to
    /// read it with (the standalone TUI); the link was not kept either way.
    fn watch(&mut self, _link: &str) -> bool {
        false
    }
}

/// Pairing state of one TUI host.
#[derive(Default)]
pub struct PairUi {
    control: Option<Box<dyn PairControl>>,
    writer: bool,
    outbox: VecDeque<(bool, u64, bool)>,
    paint: pair::PaintMark,
    comparison: u64,
    view: Option<PairView>,
    began: Option<Instant>,
    view_at: Option<Instant>,
    armed_at: Option<Instant>,
    last_detail: String,
    ended_noted: bool,
    observer_waiting: bool,
    /// `/pair talk` was typed and its frame is open: the next link read opts in.
    talk: bool,
    /// The pairing now under way was started with the opt-in.
    talk_on: bool,
}

impl PairUi {
    /// Whether an observer was told a pairing waits for the writer.
    #[must_use]
    pub fn observer_waiting(&self) -> bool {
        self.observer_waiting
    }
}

/// The cue an observer's status row carries.
#[must_use]
pub fn observer_cue(state: &TuiState) -> Option<&'static str> {
    state
        .pair
        .observer_waiting
        .then_some("1 pairing waiting for the writer")
}

/// Give the host's control to the front door. `writer` is false for a read-only
/// client, which can never open or answer a pairing.
pub fn install(state: &mut TuiState, control: Option<Box<dyn PairControl>>, writer: bool) {
    state.pair.control = control;
    state.pair.writer = writer;
}

/// The standalone TUI's front door: a session in this process, reaching the
/// transport through the daemon's local IPC. A build that cannot pair installs none
/// and says so when a link is pasted.
pub fn install_local(state: &mut TuiState, workspace: &std::path::Path) {
    #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
    install(
        state,
        Some(Box::new(
            crate::infrastructure::runtime::pair_host::LocalControl::new(
                workspace.to_path_buf(),
                tokio::runtime::Handle::current(),
            ),
        )),
        true,
    );
    #[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
    {
        let _ = workspace;
        install(state, None, true);
    }
}

/// Take a pasted pair link out of `text` before anything inserts it. Returns true
/// when the paste was consumed (the caller inserts nothing); false for ordinary
/// text, which the composer takes exactly as it always did.
pub fn intercept_paste(state: &mut TuiState, text: &str) -> bool {
    match classify_paste(text) {
        PasteKind::Ordinary => false,
        PasteKind::WatchLink(link) => {
            watch_link(state, link.expose());
            true
        }
        PasteKind::Pair(token) => {
            read_link(state, token.expose());
            true
        }
    }
}

/// A pasted guest link: taken before insertion like a pair link, and handed once to the
/// daemon's reader, which is the only place it is read. A client that is read-only, or a
/// host with no daemon, says so and keeps nothing.
fn watch_link(state: &mut TuiState, link: &str) {
    if !state.pair.writer {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "Watching needs the writer: this client is read-only. Nothing was sent.",
        );
        return;
    }
    if !state
        .pair
        .control
        .as_mut()
        .is_some_and(|control| control.watch(link))
    {
        notifications::info(
            state,
            NoticeSource::Peer,
            "Watching needs the daemon: attach with rustain daemon attach.",
        );
    }
}

fn read_link(state: &mut TuiState, token: &str) {
    if !state.pair.writer {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "Pairing needs the writer: this client is read-only. Nothing was sent.",
        );
        return;
    }
    if pair::queued(state)
        && state
            .pair
            .view
            .as_ref()
            .is_some_and(|view| !view.is_final())
    {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "A pairing is already in progress. The pasted link was not used.",
        );
        return;
    }
    let now = state.notifications.now();
    // The opt-in is one act for one pairing: typed with `/pair talk`, spent by the link it
    // was typed for, and only while that frame is still the one on screen.
    let talk = std::mem::take(&mut state.pair.talk) && pair::queued(state);
    state.pair.talk_on = talk;
    let outcome = match state.pair.control.as_mut() {
        Some(control) => control.open(token, talk),
        None => Err(PairEnding::Failed {
            detail: "This build cannot pair: it needs Linux and the relay-server and p2p \
                     features."
                .to_owned(),
        }),
    };
    state.pair.ended_noted = false;
    state.pair.armed_at = None;
    state.pair.began = Some(now);
    state.pair.view_at = Some(now);
    match outcome {
        Ok(()) => {
            state.pair.view = Some(PairView {
                issuer: false,
                relay: relay_of(token),
                peer: None,
                stage: PairStage::Contacting,
            });
            update(state, Arrival::Requested);
        }
        Err(ending) => {
            state.pair.view = Some(ended_view(ending));
            update(state, Arrival::Requested);
        }
    }
}

/// The host label of a link's origin, read only from a parseable link; the empty
/// string otherwise. Never the secret.
fn relay_of(token: &str) -> String {
    #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
    {
        crate::infrastructure::runtime::pair_host::PairHost::relay_of(token).unwrap_or_default()
    }
    #[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
    {
        let _ = token;
        String::new()
    }
}

fn ended_view(ending: PairEnding) -> PairView {
    PairView {
        issuer: false,
        relay: String::new(),
        peer: None,
        stage: PairStage::Ended(ending),
    }
}

/// What `/pair talk` asks for: the operator's conversation opt-in for the next link read.
const TALK_ARG: &str = "talk";

/// The card line that says an opt-in is asked for.
const TALK_LINE: &str = "Conversation: ON for this pairing. If you both confirm the words, your \
     agent and this peer may talk;\n`rustain peer revoke` takes it back. Nothing is written until \
     you confirm.";

/// `/pair [talk]`: the same frame, empty, waiting for a paste. `talk` is the operator's
/// explicit conversation opt-in for the pairing that this frame is for.
pub fn open_empty(state: &mut TuiState, args: Option<&str>) {
    let args = args.map(str::trim).filter(|args| !args.is_empty());
    if args.is_some_and(|args| args != TALK_ARG) {
        notifications::info(
            state,
            NoticeSource::Peer,
            "Usage: /pair, or /pair talk to also let your agent and the peer talk once you \
             both confirm the words.",
        );
        return;
    }
    if !state.pair.writer {
        notifications::warning(
            state,
            NoticeSource::Peer,
            "Pairing needs the writer: this client is read-only.",
        );
        return;
    }
    if pair::queued(state) {
        // The frame is already there: bring it back rather than make a second. The opt-in
        // of a pairing that has begun is not changed from here.
        if state.pair.view.is_none() {
            state.pair.talk = args.is_some();
            update(state, Arrival::Requested);
        }
        reopen(state);
        return;
    }
    state.pair.view = None;
    state.pair.began = None;
    state.pair.talk = args.is_some();
    update(state, Arrival::Requested);
}

fn reopen(state: &mut TuiState) {
    pair::reopen(state);
}

/// A state frame (or a local poll): where the pairing stands now. `None`: nothing
/// is pending.
pub fn on_state(state: &mut TuiState, view: Option<PairView>) {
    let now = state.notifications.now();
    match view {
        Some(view) => {
            if state.pair.view.as_ref() != Some(&view) {
                state.pair.view_at = Some(now);
            }
            state.pair.began.get_or_insert(now);
            state.pair.view = Some(view);
            let arrival = if pair::queued(state) {
                Arrival::Accumulate
            } else {
                // A pairing this client did not start (it attached while one was
                // waiting): queued and counted, never opened by surprise.
                Arrival::Accumulate
            };
            update(state, arrival);
        }
        None => {
            if state.pair.view.as_ref().is_some_and(PairView::is_final) {
                // The daemon forgot a finished pairing; the receipt was already shown.
                return;
            }
            if state.pair.view.take().is_some() {
                pair::remove(state);
            }
        }
    }
}

/// The observer's single bit.
pub fn on_notice(state: &mut TuiState, waiting: bool) {
    if state.pair.observer_waiting != waiting {
        state.pair.observer_waiting = waiting;
        state.needs_redraw = true;
    }
}

/// The comparison on screen: its token and its three words. A run's replayed decision
/// names exactly this and nothing else.
#[must_use]
pub fn comparison_on_screen(state: &TuiState) -> Option<(u64, &[String; 3])> {
    match state.pair.view.as_ref().map(|view| &view.stage) {
        Some(PairStage::Comparing {
            decision, words, ..
        }) => Some((*decision, words)),
        _ => None,
    }
}

/// Whether the words have been on screen for the 500 ms [`answer`] waits for.
#[must_use]
pub fn armed(state: &TuiState) -> bool {
    let now = state.notifications.now();
    state.pair.armed_at.is_some_and(|armed| now >= armed)
}

/// The person's answer to the words. Dropped before the words are armed and
/// whenever the frame does not offer it.
pub fn answer(state: &mut TuiState, yes: bool) {
    answer_with(state, yes, false);
}

/// `t` on the words card: *the words match, and let my agent and this peer talk*. Dropped
/// exactly where a `y` is; a plain `y` never carries the opt-in.
pub fn answer_talk(state: &mut TuiState) {
    if matches!(
        pair::payload(state).map(|p| p.rail),
        Some(PairRail::Compare)
    ) {
        answer_with(state, true, true);
    }
}

fn answer_with(state: &mut TuiState, yes: bool, talk: bool) {
    let now = state.notifications.now();
    let Some(payload) = pair::payload(state) else {
        return;
    };
    let rail = payload.rail;
    if state.pair.armed_at.is_none_or(|armed| now < armed) {
        return;
    }
    let allowed = match rail {
        PairRail::Compare => true,
        PairRail::Waiting => !yes,
        _ => false,
    };
    if !allowed {
        return;
    }
    let decision = match state.pair.view.as_ref().map(|view| &view.stage) {
        Some(PairStage::Comparing { decision, .. }) => *decision,
        _ => 0,
    };
    // Both answers name the comparison on screen (zero before there is one): a
    // delayed *no* is as stale as a delayed *yes*.
    state.pair.outbox.push_back((yes, decision, talk));
    // The frame answers at once about what this side did and claims nothing more:
    // `y` waits for the peer, `n` is only a request (CC-15).
    if let Some(PairStage::Comparing { voted, .. }) = state.pair.view.as_mut().map(|v| &mut v.stage)
        && yes
    {
        *voted = true;
    }
    if !yes {
        if let Some(view) = state.pair.view.as_mut() {
            view.stage = PairStage::Cancelling;
        }
    }
    update(state, Arrival::Accumulate);
}

/// `Esc` where it is not *Later*: before the words it cancels; after the end it
/// closes the item.
pub fn escape(state: &mut TuiState) {
    let Some(payload) = pair::payload(state) else {
        return;
    };
    match payload.rail {
        PairRail::Closing => {
            state.pair.view = None;
            state.pair.began = None;
            pair::remove(state);
        }
        PairRail::Link => {
            // A running session ends with the person's leave (the link stays usable
            // when it was never claimed); an empty field simply closes.
            if state
                .pair
                .view
                .as_ref()
                .is_some_and(|view| !view.is_final())
            {
                state.pair.outbox.push_back((false, 0, false));
            } else {
                state.pair.view = None;
                pair::remove(state);
            }
        }
        _ => {}
    }
}

/// Both hosts' tick: send what the person answered, read what the pairing did,
/// and keep the countdown honest.
pub fn tick(state: &mut TuiState) {
    while let Some((yes, decision, talk)) = state.pair.outbox.pop_front() {
        let sent = state.pair.control.as_mut().is_some_and(|control| {
            if talk {
                control.vote_talk(decision)
            } else {
                control.vote(yes, decision)
            }
        });
        if !sent {
            notifications::warning(
                state,
                NoticeSource::Peer,
                "The answer could not be handed to the pairing. Nothing was sent.",
            );
        }
    }
    let polled = state
        .pair
        .control
        .as_mut()
        .and_then(|control| control.poll());
    if let Some(view) = polled {
        on_state(state, view);
        return;
    }
    // The comparison's keys start counting 500 ms after its words were actually
    // drawn, never from the moment the view arrived.
    if state.pair.armed_at.is_none()
        && state.pair.paint.is_marked()
        && matches!(
            state.pair.view.as_ref().map(|view| &view.stage),
            Some(PairStage::Comparing { .. })
        )
    {
        state.pair.armed_at = Some(state.notifications.now() + ARM_DELAY);
        update(state, Arrival::Accumulate);
        return;
    }
    // The countdown and the elapsed seconds move without any event.
    if pair::queued(state)
        && state
            .pair
            .view
            .as_ref()
            .is_some_and(|view| !view.is_final())
    {
        update(state, Arrival::Accumulate);
    }
}

fn elapsed_secs(state: &TuiState, since: Option<Instant>) -> u64 {
    since.map_or(0, |at| {
        state
            .notifications
            .now()
            .saturating_duration_since(at)
            .as_secs()
    })
}

/// Seconds left on the invitation: the registrar's figure at the time the view
/// arrived, less what has passed since.
fn left_secs(state: &TuiState, view: &PairView) -> Option<u64> {
    let told = match &view.stage {
        PairStage::WaitingForPeer { expires_in_secs }
        | PairStage::Comparing {
            expires_in_secs, ..
        } => *expires_in_secs,
        _ => None,
    }?;
    Some(told.saturating_sub(elapsed_secs(state, state.pair.view_at)))
}

const STANDING: &str = "The link works once and expires 10 minutes after it is made.\nIt is kept \
     out of the composer, the transcript and history.\nNothing is trusted until both of you \
     confirm the same three words.";

/// The line the card carries while the pairing in progress was started with `/pair talk`.
fn talk_note(state: &TuiState) -> String {
    if state.pair.talk_on {
        format!("\n{TALK_LINE}")
    } else {
        String::new()
    }
}

/// The card's text, its breadcrumb summary and the keys it offers for `view`.
fn compose(state: &TuiState, view: Option<&PairView>) -> (String, String, PairRail) {
    let waiting_summary = "with a server agent".to_owned();
    let Some(view) = view else {
        return (
            format!(
                "Pair with a server agent\n\n1. On the server, run:  rustain pair\n2. It prints a \
                 one-time link. Paste it here; pairing starts when it is read.\n\nLink:  \
                 (waiting for paste)\n\n{STANDING}{}",
                if state.pair.talk {
                    format!("\n{TALK_LINE}")
                } else {
                    String::new()
                }
            ),
            waiting_summary,
            PairRail::Link,
        );
    };
    let peer = view.peer_label().to_owned();
    let summary = view
        .peer
        .as_ref()
        .map_or(waiting_summary, |peer| format!("with \"{peer}\""));
    let left = left_secs(state, view).map_or_else(String::new, |secs| {
        format!("Link expires in {}.", countdown(secs))
    });
    match &view.stage {
        PairStage::Contacting | PairStage::WaitingForPeer { .. } => {
            let relay = if view.relay.is_empty() {
                "the relay".to_owned()
            } else {
                view.relay.clone()
            };
            (
                format!(
                    "Pair with a server agent\n\nLink:  ********\nContacting {relay}... {}s\n\n{STANDING}{}",
                    elapsed_secs(state, state.pair.began),
                    talk_note(state)
                ),
                summary,
                PairRail::Link,
            )
        }
        PairStage::Comparing { words, voted, .. } => {
            let words_row = words.join("  ");
            let head = format!(
                "Peer name: {peer} (made from its key, not verified)\nReached through: {} (from \
                 the link, not verified)\n\nWords on this screen:\n\n{words_row}\n",
                view.relay
            );
            if state.terminal_height < 20 {
                // A 16-row terminal: the words, who, and the two answers; the long
                // explanation is the 80x24 frame's.
                let tail = if *voted {
                    format!("You confirmed. Waiting for {peer}...  n: cancel")
                } else {
                    "Same words: y (t: and talk).  Different: n.".to_owned()
                };
                return (
                    format!(
                        "Peer: {peer} (unverified)\nVia: {} (from the link)\nWords:\n{words_row}\n{tail}\n{left}",
                        view.relay
                    ),
                    summary,
                    if *voted {
                        PairRail::Waiting
                    } else {
                        PairRail::Compare
                    },
                );
            }
            if *voted {
                (
                    format!(
                        "{head}\nYou confirmed. Waiting for {peer} to confirm...\n\n{left}\nPress \
                         n to cancel with {peer} until it does."
                    ),
                    summary,
                    PairRail::Waiting,
                )
            } else {
                (
                    format!(
                        "{head}\n{peer} shows the same three words if you reached the right \
                         machine.\nCompare them with the server operator in another channel \
                         (call or chat).\nSame words: press y.  Different words: press n to \
                         cancel with {peer}.\nSame words, and let your agent and {peer} talk: \
                         press t instead of y.\n\n{left}  Actions become live 500 ms after first \
                         paint.{}",
                        talk_note(state)
                    ),
                    summary,
                    PairRail::Compare,
                )
            }
        }
        PairStage::Cancelling => (
            format!(
                "You pressed n: the words differ.\n\nCancellation requested.  Waiting for \
                 {peer}...  {}s\n\nNothing is claimed until the outcome is authoritative. This \
                 screen then says which it was: cancelled, already paired, or not known. It \
                 never guesses.\nDo not confirm anything on {peer} in the meantime.",
                elapsed_secs(state, state.pair.view_at)
            ),
            summary,
            PairRail::Cancelling,
        ),
        PairStage::Finalizing => (
            format!(
                "Both of you confirmed.\n\nSaving the pairing and checking reach through the \
                 relay... {}s",
                elapsed_secs(state, state.pair.view_at)
            ),
            summary,
            PairRail::Cancelling,
        ),
        PairStage::Paired(receipt) => (receipt.rows().join("\n"), summary, PairRail::Closing),
        PairStage::Ended(ending) => {
            let mut text = ending.statement(&peer);
            if matches!(ending, PairEnding::Cancelled) {
                text.push_str(
                    "\n\nDifferent words mean someone may sit between you and the server. Ask \
                     the server operator to run  rustain pair  again and try once more, over a \
                     network you trust.",
                );
            }
            (text, summary, PairRail::Closing)
        }
    }
}

/// Rewrite the card (or retire it) from the current view.
fn update(state: &mut TuiState, arrival: Arrival) {
    let view = state.pair.view.clone();
    if let Some(view) = &view {
        match &view.stage {
            PairStage::Paired(receipt) => {
                let receipt = receipt.clone();
                finish_paired(state, &receipt);
                return;
            }
            // A different comparison starts a new, unarmed window: its words are not
            // drawn yet and no answer to an earlier one may be taken for it.
            PairStage::Comparing { decision, .. } if *decision != state.pair.comparison => {
                state.pair.comparison = *decision;
                state.pair.armed_at = None;
                state.pair.paint.reset();
            }
            PairStage::Ended(ending) if !state.pair.ended_noted => {
                state.pair.ended_noted = true;
                let message = ending.statement(view.peer_label());
                notifications::warning(state, NoticeSource::Peer, message);
            }
            _ => {}
        }
    }
    let (detail, summary, rail) = compose(state, view.as_ref());
    // Redraw only when something a person can see changed.
    if detail == state.pair.last_detail && pair::payload(state).is_some_and(|p| p.rail == rail) {
        return;
    }
    state.pair.last_detail.clone_from(&detail);
    let armed_at = state.pair.armed_at;
    let words = match view.as_ref().map(|view| &view.stage) {
        Some(PairStage::Comparing { words, .. }) => Some(words.clone()),
        _ => None,
    };
    pair::show(
        state,
        detail,
        summary,
        PairPayload {
            rail,
            armed_at,
            words,
            painted: state.pair.paint.clone(),
        },
        arrival,
    );
}

fn finish_paired(state: &mut TuiState, receipt: &crate::domain::models::PairReceipt) {
    state.pair.view = None;
    state.pair.began = None;
    state.pair.armed_at = None;
    state.pair.comparison = 0;
    state.pair.paint.reset();
    state.pair.last_detail.clear();
    pair::remove(state);
    // Non-modal: nothing takes focus and the composer is untouched. The full
    // receipt is the log record; the toast is its first line.
    notifications::success(state, NoticeSource::Peer, receipt.rows().join("\n"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::Arc;

    /// A control that records what it was asked and replays scripted views.
    #[derive(Default)]
    struct Script {
        opened: Vec<String>,
        talks: Vec<bool>,
        talk_votes: Vec<u64>,
        votes: Vec<bool>,
        decisions: Vec<u64>,
        views: VecDeque<Option<PairView>>,
        refuse: Option<PairEnding>,
    }

    struct Fake(Arc<Mutex<Script>>);

    /// A control of a host that has a daemon: it keeps the guest links it was given.
    struct Watching(Arc<Mutex<Vec<String>>>);

    impl PairControl for Watching {
        fn open(&mut self, _: &str, _: bool) -> Result<(), PairEnding> {
            Ok(())
        }
        fn vote(&mut self, _: bool, _: u64) -> bool {
            true
        }
        fn poll(&mut self) -> Option<Option<PairView>> {
            None
        }
        fn watch(&mut self, link: &str) -> bool {
            self.0.lock().push(link.to_owned());
            true
        }
    }

    impl PairControl for Fake {
        fn open(&mut self, token: &str, talk: bool) -> Result<(), PairEnding> {
            let mut script = self.0.lock();
            script.opened.push(token.to_owned());
            script.talks.push(talk);
            script.refuse.clone().map_or(Ok(()), Err)
        }
        fn vote(&mut self, yes: bool, decision: u64) -> bool {
            let mut script = self.0.lock();
            script.votes.push(yes);
            script.decisions.push(decision);
            true
        }
        fn vote_talk(&mut self, decision: u64) -> bool {
            self.0.lock().talk_votes.push(decision);
            true
        }
        fn poll(&mut self) -> Option<Option<PairView>> {
            self.0.lock().views.pop_front()
        }
    }

    fn rig(writer: bool) -> (TuiState, Arc<Mutex<Script>>) {
        let mut state = TuiState::new(80, 24);
        let script = Arc::new(Mutex::new(Script::default()));
        install(
            &mut state,
            Some(Box::new(Fake(Arc::clone(&script)))),
            writer,
        );
        (state, script)
    }

    fn comparing(voted: bool) -> PairView {
        PairView {
            issuer: false,
            relay: "relay.example".into(),
            peer: Some("agent-1a2b3c4d".into()),
            stage: PairStage::Comparing {
                words: ["amber".into(), "fox".into(), "river".into()],
                expires_in_secs: Some(521),
                voted,
                decision: 7,
            },
        }
    }

    const LINK: &str = "rustain-pair-v1.aa.bb.cc.dd";

    /// 26.7 AC6: the opt-in is an act typed for one pairing. A paste with no `/pair talk` opens
    /// without it; `/pair talk` opens the next link with it and is spent by that link; anything
    /// else after `/pair` is refused and arms nothing.
    #[test]
    fn the_conversation_opt_in_is_typed_for_one_pairing_and_nothing_else_arms_it() {
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, LINK));
        assert_eq!(script.lock().talks, [false], "a bare paste never opts in");

        let (mut state, script) = rig(true);
        open_empty(&mut state, Some("talk"));
        assert!(
            pair::payload(&state)
                .is_some_and(|_| state.pair.last_detail.contains("Conversation: ON")),
            "the frame says the opt-in is asked for"
        );
        assert!(intercept_paste(&mut state, LINK));
        assert_eq!(script.lock().talks, [true]);
        assert!(state.pair.last_detail.contains("Conversation: ON"));

        // Spent: once the pairing has ended and the frame is gone, the next link is bare.
        state.pair.view = None;
        state.pair.began = None;
        pair::remove(&mut state);
        assert!(intercept_paste(&mut state, LINK));
        assert_eq!(script.lock().talks, [true, false]);

        // An unknown word arms nothing and opens nothing.
        let (mut state, script) = rig(true);
        open_empty(&mut state, Some("always"));
        assert!(!pair::queued(&state));
        assert!(intercept_paste(&mut state, LINK));
        assert_eq!(script.lock().talks, [false]);

        // `/pair talk` and then closing the frame: the paste that comes later is not covered.
        let (mut state, script) = rig(true);
        open_empty(&mut state, Some("talk"));
        pair::remove(&mut state);
        assert!(intercept_paste(&mut state, LINK));
        assert_eq!(script.lock().talks, [false]);
    }

    #[test]
    fn a_pasted_link_is_taken_whole_and_leaves_the_draft_alone() {
        let (mut state, script) = rig(true);
        state.input_buffer = "my draft".to_owned();
        state.cursor_position = 8;
        assert!(intercept_paste(&mut state, LINK));
        assert_eq!(state.input_buffer, "my draft", "the composer is untouched");
        assert_eq!(state.cursor_position, 8);
        assert_eq!(script.lock().opened, vec![LINK.to_owned()]);
        // The item exists and shows the link only as stars.
        let item = state.decisions.item(&pair::key()).expect("pair item");
        assert!(item.detail.contains("********"));
        assert!(!item.detail.contains("rustain-pair-"));
        assert!(!format!("{:?}", item.subject).contains("rustain-pair-"));
    }

    #[test]
    fn ordinary_text_is_not_taken() {
        let (mut state, script) = rig(true);
        assert!(!intercept_paste(&mut state, "paste me into the composer"));
        assert!(script.lock().opened.is_empty());
        assert!(!pair::queued(&state));
    }

    #[test]
    fn an_observer_consumes_the_paste_and_opens_nothing() {
        let (mut state, script) = rig(false);
        assert!(intercept_paste(&mut state, LINK), "never inserted");
        assert!(script.lock().opened.is_empty());
        assert!(!pair::queued(&state));
        assert!(
            state
                .notifications
                .records()
                .any(|record| record.message.contains("read-only")),
            "says why"
        );
    }

    #[test]
    fn a_refused_link_says_so_and_keeps_the_draft() {
        let (mut state, script) = rig(true);
        script.lock().refuse = Some(PairEnding::Version);
        state.input_buffer = "draft".to_owned();
        assert!(intercept_paste(&mut state, LINK));
        let item = state.decisions.item(&pair::key()).expect("item");
        assert!(item.detail.contains("another version"), "{}", item.detail);
        assert_eq!(
            pair::payload(&state).map(|p| p.rail),
            Some(PairRail::Closing)
        );
        assert_eq!(state.input_buffer, "draft");
    }

    #[test]
    fn keys_before_the_words_are_armed_never_answer_them() {
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, LINK));
        script.lock().views.push_back(Some(comparing(false)));
        tick(&mut state);
        assert_eq!(
            pair::payload(&state).map(|p| p.rail),
            Some(PairRail::Compare)
        );
        // The view has arrived but its words have not been drawn: nothing is armed,
        // and a `y` now is dropped.
        assert!(state.pair.armed_at.is_none(), "not armed by arrival");
        answer(&mut state, true);
        tick(&mut state);
        assert!(script.lock().votes.is_empty());
        // The frame draws the words: only then does the 500 ms window start, and a
        // `y` inside it is still dropped.
        pair::payload(&state).expect("payload").painted.mark();
        tick(&mut state);
        let armed = state.pair.armed_at.expect("armed by the paint");
        assert!(armed > state.notifications.now(), "the window is ahead");
        answer(&mut state, true);
        tick(&mut state);
        assert!(script.lock().votes.is_empty(), "inside the window");
        let now = state.notifications.now();
        state.pair.armed_at = Some(now);
        answer(&mut state, true);
        tick(&mut state);
        assert_eq!(script.lock().votes, vec![true]);
        assert_eq!(
            script.lock().decisions,
            vec![7],
            "the answer names its comparison"
        );
        assert_eq!(
            pair::payload(&state).map(|p| p.rail),
            Some(PairRail::Waiting)
        );
        // Waiting offers `n`, never a second `y`.
        answer(&mut state, true);
        tick(&mut state);
        assert_eq!(script.lock().votes, vec![true]);
    }

    /// 26.7 AC6: `t` on the words card is a yes that is also the opt-in, at no extra act: it is
    /// dropped exactly where a `y` is, names its comparison, and a plain `y` never carries it.
    #[test]
    fn the_talk_key_is_a_yes_with_the_opt_in_and_a_plain_yes_carries_none() {
        for talk in [true, false] {
            let (mut state, script) = rig(true);
            assert!(intercept_paste(&mut state, LINK));
            script.lock().views.push_back(Some(comparing(false)));
            tick(&mut state);
            let press = |state: &mut TuiState| {
                if talk {
                    answer_talk(state);
                } else {
                    answer(state, true);
                }
                tick(state);
            };
            press(&mut state);
            assert!(script.lock().votes.is_empty() && script.lock().talk_votes.is_empty());
            pair::payload(&state).expect("payload").painted.mark();
            tick(&mut state);
            press(&mut state);
            assert!(
                script.lock().votes.is_empty() && script.lock().talk_votes.is_empty(),
                "inside the window"
            );
            let now = state.notifications.now();
            state.pair.armed_at = Some(now);
            press(&mut state);
            let seen = script.lock();
            if talk {
                assert_eq!(
                    (seen.talk_votes.clone(), seen.votes.clone()),
                    (vec![7], vec![])
                );
            } else {
                assert_eq!(
                    (seen.talk_votes.clone(), seen.votes.clone()),
                    (vec![], vec![true])
                );
            }
        }
        // Once the yes is given, only `n` remains: a late `t` sends nothing.
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, LINK));
        script.lock().views.push_back(Some(comparing(true)));
        tick(&mut state);
        state.pair.armed_at = Some(state.notifications.now());
        answer_talk(&mut state);
        tick(&mut state);
        assert!(script.lock().talk_votes.is_empty());
    }

    #[test]
    fn n_claims_nothing_until_the_outcome_is_authoritative() {
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, LINK));
        script.lock().views.push_back(Some(comparing(false)));
        tick(&mut state);
        let now = state.notifications.now();
        state.pair.armed_at = Some(now);
        answer(&mut state, false);
        tick(&mut state);
        assert_eq!(script.lock().votes, vec![false]);
        let detail = state
            .decisions
            .item(&pair::key())
            .expect("item")
            .detail
            .clone();
        assert!(detail.contains("Cancellation requested"), "{detail}");
        assert!(!detail.contains("Nothing was trusted"), "{detail}");
    }

    /// EXPERIENCE.md composition 2: the three words sit on a row of their own, centred,
    /// lowercase, two spaces apart, and nothing collapses the layout around them.
    #[test]
    fn the_words_are_centred_two_spaces_apart_and_layout_survives_painting() {
        use crate::adapters::tui::widgets::decision_frame::body_lines_for_test;
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, LINK));
        script.lock().views.push_back(Some(comparing(false)));
        tick(&mut state);
        let item = state.decisions.item(&pair::key()).expect("item").clone();
        for width in [58_usize, 78] {
            let rows: Vec<String> = body_lines_for_test(&item, &state, width)
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect()
                })
                .collect();
            let words = rows
                .iter()
                .find(|row| row.trim() == "amber  fox  river")
                .unwrap_or_else(|| panic!("a row with the words, two spaces apart: {rows:#?}"));
            let lead = words.len() - words.trim_start().len();
            assert!(
                (width - 17) / 2 == lead,
                "centred at width {width}: lead {lead}"
            );
            assert!(
                rows.iter()
                    .any(|row| row.contains("press y.  Different words")),
                "runs of spaces in the copy are layout: {rows:#?}"
            );
        }
    }

    #[test]
    fn a_finished_pairing_leaves_a_receipt_and_no_frame() {
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, LINK));
        let receipt = crate::domain::models::PairReceipt {
            alias: "agent-1a2b3c4d".into(),
            relay: "relay.example".into(),
            rtt_ms: 84,
            words: ["amber".into(), "fox".into(), "river".into()],
            peer_key: "peer-key".into(),
            proved_relay: "https://relay.example/".into(),
            generation: 1,
            conversation: None,
        };
        script.lock().views.push_back(Some(PairView {
            issuer: false,
            relay: "relay.example".into(),
            peer: Some("agent-1a2b3c4d".into()),
            stage: PairStage::Paired(receipt),
        }));
        tick(&mut state);
        assert!(!pair::queued(&state), "the frame closed");
        assert!(
            state
                .notifications
                .records()
                .any(|record| record.message.contains("round trip 84 ms")
                    && record.message.contains("rustain peer revoke")),
            "the receipt names the round trip and where to revoke"
        );
    }

    const WATCH: &str = "rustain://watch/v1.aa.bb.cc";

    #[test]
    fn a_pasted_guest_link_goes_once_to_the_daemons_reader_and_never_to_the_composer() {
        let links = Arc::new(Mutex::new(Vec::new()));
        let mut state = TuiState::new(80, 24);
        install(&mut state, Some(Box::new(Watching(links.clone()))), true);
        state.input_buffer = "my draft".to_owned();
        state.cursor_position = 8;
        assert!(intercept_paste(&mut state, &format!("see {WATCH}, please")));
        assert_eq!(state.input_buffer, "my draft", "the draft survives");
        assert_eq!(state.cursor_position, 8);
        assert_eq!(*links.lock(), vec![WATCH.to_owned()], "only the link, once");
        assert!(
            state
                .notifications
                .records()
                .all(|record| !record.message.contains("aa.bb.cc")),
            "no notice carries it"
        );
    }

    #[test]
    fn a_guest_link_without_a_daemon_or_a_writer_is_refused_with_its_remedy_and_kept_nowhere() {
        // The standalone host: its control cannot watch.
        let (mut state, script) = rig(true);
        assert!(intercept_paste(&mut state, WATCH));
        assert!(script.lock().opened.is_empty(), "not read as a pair link");
        let said = |state: &TuiState, words: &str| {
            state
                .notifications
                .records()
                .any(|record| record.message.contains(words))
        };
        assert!(said(&state, "Watching needs the daemon"));
        assert!(
            state
                .notifications
                .records()
                .all(|record| !record.message.contains("aa.bb.cc"))
        );

        // A read-only attached client holds no control and says so.
        let links = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut state = TuiState::new(80, 24);
        install(&mut state, None, false);
        assert!(intercept_paste(&mut state, WATCH));
        assert!(said(&state, "Watching needs the writer"));
        assert!(links.lock().is_empty());
    }
}
