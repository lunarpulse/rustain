//! The writer's controls over messaging between the sessions of one account (Story 27.1,
//! slice 3): read this session's ID, its policy for messages from other sessions, the
//! targets its agent may write to and the live sessions; set the policy; allow or withdraw
//! one send target.
//!
//! Present only in a daemon started with `RUSTAIN_LOCAL_SESSIONS=1`: that start binds a
//! [`SessionsDirectory`], and without one every act answers that local sessions are off.
//! The daemon resolves every session a frame names, from the live listing and never from
//! the client's word. A change needs the current, trusted-local, read-write writer, and the
//! lease is asked again immediately before the receiver changes; a read needs a
//! trusted-local attachment, whatever its mode; a Peer-tier client gets nothing.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::conversation::policy::Accept;
use crate::adapters::conversation::receiver::ConversationReceiver;
use crate::adapters::daemon::protocol::{
    AgentSendNote, AllowedTarget, SendCounts, SendNote, SendState, SessionAccept, SessionRow,
    SessionsAction, SessionsOutcome,
};
use crate::adapters::rap::AgentSend;
use crate::domain::models::conversation_delivery::{
    AttemptIntent, DeliveryReceipt, LocalPrincipal, RefusalReason, SessionIncarnation,
};

/// Fewest characters of an ID the writer may give.
pub const MIN_PREFIX_CHARS: usize = 8;
/// Characters of a whole selector.
const SELECTOR_CHARS: usize = 32;
/// Sessions one answer lists at most.
pub const MAX_ROWS: usize = 32;
/// Allowed targets one answer lists at most.
pub const MAX_TARGETS: usize = 64;

const OFF: &str = "Messaging between sessions is off in this daemon. Start the daemon with \
RUSTAIN_LOCAL_SESSIONS=1 to turn it on.";
const PEER_TIER: &str =
    "Messaging between sessions is controlled from this host's own attachment only.";
const NO_CONVERSATION: &str = "This daemon has no conversation to receive messages, so its sessions cannot message each other.";
const READ_ONLY: &str = "Read-only: writer permission lost.";
const NOT_AN_ID: &str =
    "That is not a session ID. Give at least eight characters of an ID that /sessions shows.";
const NO_MATCH: &str = "No live session matches that ID. Run /sessions to list the sessions again.";
const AMBIGUOUS: &str = "That ID matches more than one session. Run /sessions to list them again and give more characters.";
const PARTIAL_LIST: &str = "The list of sessions is incomplete right now, so that ID cannot be matched safely. Run /sessions to list again.";
const ITSELF: &str = "A session cannot write to itself.";
const GONE: &str = "That session is no longer live. Run /sessions to list again.";
const NOT_A_TARGET: &str = "That session is not one of the allowed targets. /sessions shows them.";

/// One live session as a listing shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSession {
    pub selector: String,
    pub busy: bool,
}

/// The live sessions, and whether the list may be missing some.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listed {
    pub sessions: Vec<ListedSession>,
    pub incomplete: bool,
}

/// What the daemon knows of the sessions around it. Bound when local sessions are on.
#[async_trait]
pub trait SessionsDirectory: Send + Sync {
    /// This session's own selector now; `None` while it is not listed.
    fn own(&self) -> Option<String>;
    /// The live sessions of this account, bounded by the lister.
    async fn list(&self) -> Listed;
    /// The scope of the live incarnation `selector` (a whole selector); `None` when its
    /// registration cannot be verified.
    fn scope_of(&self, selector: &str) -> Option<LocalPrincipal>;
}

/// The directory over the session registry: the existing lister and the verified
/// registration of an entry.
#[cfg(target_os = "linux")]
struct RegistryDirectory {
    base: std::path::PathBuf,
    registry: Arc<std::fs::File>,
    own: crate::adapters::local_sessions::OwnSelector,
}

/// The directory a daemon with local sessions on binds: `base` is its registry, `registry`
/// the held root of it, `own` the selector of this session.
#[cfg(target_os = "linux")]
#[must_use]
pub fn registry_directory(
    base: std::path::PathBuf,
    registry: Arc<std::fs::File>,
    own: crate::adapters::local_sessions::OwnSelector,
) -> Arc<dyn SessionsDirectory> {
    Arc::new(RegistryDirectory {
        base,
        registry,
        own,
    })
}

#[cfg(target_os = "linux")]
#[async_trait]
impl SessionsDirectory for RegistryDirectory {
    fn own(&self) -> Option<String> {
        self.own.get()
    }

    async fn list(&self) -> Listed {
        use crate::adapters::local_sessions::lister;
        use crate::adapters::local_sessions::wire::SessionState;
        let own = self.own.get();
        let cancel = tokio_util::sync::CancellationToken::new();
        match lister::list(&self.base, own.as_deref(), &cancel).await {
            Ok(listing) => Listed {
                incomplete: !listing.is_complete(),
                sessions: listing
                    .rows
                    .into_iter()
                    .map(|row| ListedSession {
                        selector: row.selector,
                        busy: row.state == SessionState::Busy,
                    })
                    .collect(),
            },
            Err(_) => Listed {
                sessions: Vec::new(),
                incomplete: true,
            },
        }
    }

    fn scope_of(&self, selector: &str) -> Option<LocalPrincipal> {
        crate::adapters::local_sessions::registry::open_entry(&self.registry, selector)
            .ok()
            .map(|entry| entry.scope)
    }
}

fn refused(reason: &str) -> SessionsOutcome {
    SessionsOutcome::Refused {
        reason: reason.to_owned(),
    }
}

fn accept_of(policy: Accept) -> SessionAccept {
    match policy {
        Accept::Allow => SessionAccept::Allow,
        Accept::Hold => SessionAccept::Hold,
        Accept::Refuse => SessionAccept::Refuse,
    }
}

fn policy_of(accept: SessionAccept) -> Accept {
    match accept {
        SessionAccept::Allow => Accept::Allow,
        SessionAccept::Hold => Accept::Hold,
        SessionAccept::Refuse => Accept::Refuse,
    }
}

fn selector_of(incarnation: SessionIncarnation) -> String {
    hex::encode(incarnation.as_bytes())
}

/// The characters the writer gave, as a lower-case hex prefix of a selector.
fn prefix_of(text: &str) -> Result<String, &'static str> {
    let text = text.trim().to_ascii_lowercase();
    let well_formed = (MIN_PREFIX_CHARS..=SELECTOR_CHARS).contains(&text.len())
        && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    if well_formed {
        Ok(text)
    } else {
        Err(NOT_AN_ID)
    }
}

/// The one selector among `candidates` that `prefix` begins.
fn single<'a>(
    prefix: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Result<&'a str, &'static str> {
    let mut found = candidates.filter(|candidate| candidate.starts_with(prefix));
    match (found.next(), found.next()) {
        (Some(one), None) => Ok(one),
        (None, _) => Err(NO_MATCH),
        (Some(_), Some(_)) => Err(AMBIGUOUS),
    }
}

fn incarnation_of(selector: &str) -> Option<SessionIncarnation> {
    let mut bytes = [0_u8; 16];
    hex::decode_to_slice(selector, &mut bytes).ok()?;
    Some(SessionIncarnation::from_bytes(bytes))
}

impl AttachServer {
    /// Give the writer's session controls a directory of the sessions around it (once).
    /// Without one every act answers that local sessions are off.
    pub fn bind_sessions(&self, directory: Arc<dyn SessionsDirectory>) -> bool {
        self.sessions_directory.set(directory).is_ok()
    }

    /// One act of the session controls, from connection `conn_id`.
    pub(super) async fn sessions_act(
        &self,
        conn_id: u64,
        mode: AttachMode,
        tier: ConnectionTier,
        action: SessionsAction,
    ) -> SessionsOutcome {
        if tier != ConnectionTier::TrustedLocal {
            return refused(PEER_TIER);
        }
        let current_writer = self.last_writer_conn_id.load(Ordering::SeqCst) == conn_id;
        let writer = mode == AttachMode::ReadWrite && current_writer;
        if matches!(action, SessionsAction::AgentSends) {
            return self.agent_sends_answer(writer).await;
        }
        if matches!(action, SessionsAction::Sends) {
            // The writer's notices follow this; nothing to follow means "stop asking".
            let live = writer
                && self.sessions_directory.get().is_some()
                && self.conversation_receiver().is_some();
            return SessionsOutcome::Sends {
                live,
                sends: if live { self.send_notes() } else { Vec::new() },
            };
        }
        let Some(directory) = self.sessions_directory.get() else {
            return refused(OFF);
        };
        let Some((receiver, _)) = self.conversation_receiver() else {
            return refused(NO_CONVERSATION);
        };
        let directory = directory.as_ref();
        // What the sender sees of its own sends: the writer reads each, an observer only
        // counts.
        let notes = self.send_notes();
        let counts = counts_of(&notes);
        let sends = SendsView {
            notes: if writer { notes } else { Vec::new() },
            counts,
        };
        if matches!(action, SessionsAction::Status) {
            return state(&receiver, directory, None, sends).await;
        }
        if !writer {
            return refused(READ_ONLY);
        }
        // Asked again right before the receiver changes: nothing awaits in between.
        let lease = || self.writer_lease_live(conn_id);
        // The listing a change resolved an ID from is the one its answer shows.
        let changed = match action {
            SessionsAction::Status | SessionsAction::Sends | SessionsAction::AgentSends => Ok(None),
            SessionsAction::Policy { accept } => {
                if lease() {
                    receiver.set_session_policy(policy_of(accept));
                    Ok(None)
                } else {
                    Err(READ_ONLY)
                }
            }
            SessionsAction::AllowSend { selector } => {
                match resolve_live(directory, &selector).await {
                    Ok((scope, incarnation, listed)) if lease() => {
                        receiver.allow_target(scope, incarnation);
                        Ok(Some(listed))
                    }
                    Ok(_) => Err(READ_ONLY),
                    Err(reason) => Err(reason),
                }
            }
            SessionsAction::WithdrawSend { selector } => {
                match resolve_target(&receiver, &selector) {
                    Ok((scope, incarnation)) if lease() => {
                        receiver.withdraw_target(&scope, incarnation);
                        Ok(None)
                    }
                    Ok(_) => Err(READ_ONLY),
                    Err(reason) => Err(reason),
                }
            }
        };
        match changed {
            Ok(listed) => state(&receiver, directory, listed, sends).await,
            Err(reason) => refused(reason),
        }
    }
}

/// What the answer shows of this session's own sends.
struct SendsView {
    notes: Vec<SendNote>,
    counts: SendCounts,
}

fn counts_of(notes: &[SendNote]) -> SendCounts {
    let count = |states: &[SendState]| {
        u32::try_from(notes.iter().filter(|n| states.contains(&n.state)).count())
            .unwrap_or(u32::MAX)
    };
    SendCounts {
        total: u32::try_from(notes.len()).unwrap_or(u32::MAX),
        held: count(&[SendState::Held]),
        refused: count(&[SendState::Refused, SendState::Expired, SendState::NotSent]),
        unknown: count(&[SendState::Unknown]),
        answered: count(&[SendState::Answered]),
    }
}

/// The receipt a send is shown by: evidence that came after `unknown` counts.
fn effective_receipt<'a>(
    receipt: &'a Option<DeliveryReceipt>,
    late: &'a Option<DeliveryReceipt>,
) -> Option<&'a DeliveryReceipt> {
    match (receipt, late) {
        (Some(DeliveryReceipt::Unknown(_)), Some(late)) => Some(late),
        (receipt, _) => receipt.as_ref(),
    }
}

/// Where a send stands, from the receipt it is shown by.
fn state_of_receipt(effective: Option<&DeliveryReceipt>) -> SendState {
    match effective {
        None => SendState::Pending,
        Some(DeliveryReceipt::Queued) => SendState::Queued,
        Some(DeliveryReceipt::Admitted) => SendState::Admitted,
        Some(DeliveryReceipt::Held(_)) => SendState::Held,
        Some(DeliveryReceipt::Refused(RefusalReason::Expired)) => SendState::Expired,
        Some(DeliveryReceipt::Refused(_)) => SendState::Refused,
        Some(DeliveryReceipt::NotSent(_)) => SendState::NotSent,
        Some(DeliveryReceipt::Unknown(_)) => SendState::Unknown,
        Some(DeliveryReceipt::Answered(_)) => SendState::Answered,
    }
}

/// The receipt in the shared table's words; an expired one says what that means here.
fn words_of_receipt(effective: Option<&DeliveryReceipt>, state: SendState) -> String {
    match (effective, state) {
        (_, SendState::Expired) => "refused (it waited as long as it could and expired)".to_owned(),
        (None, _) => "no answer yet".to_owned(),
        (Some(receipt), _) => crate::adapters::conversation::words::receipt_words(receipt),
    }
}

/// One of the model's sends to a paired peer as the writer reads it: body-free, with the
/// alias the roster gives the peer now and how long ago it was sent.
fn agent_note_of(send: &AgentSend, alias: String, now_ms: u64) -> AgentSendNote {
    let effective = effective_receipt(&send.receipt, &send.late);
    let state = state_of_receipt(effective);
    AgentSendNote {
        attempt: send.attempt.as_str().to_owned(),
        peer: alias,
        message: send.message.as_str().to_owned(),
        kind: match send.kind {
            AttemptIntent::Text => "a note",
            AttemptIntent::Ask => "a question",
            AttemptIntent::Reply { .. } => "a reply",
        }
        .to_owned(),
        mode: send.mode,
        state,
        words: words_of_receipt(effective, state),
        age_ms: now_ms.saturating_sub(send.created_unix_ms),
    }
}

/// One recent send as the writer reads it: its state from the last receipt (evidence that
/// came after `unknown` counts), in fixed words, and a wake limit named with its scope and
/// window.
#[cfg(target_os = "linux")]
pub(super) fn note_of(send: &crate::adapters::local_sessions::link::RecentSend) -> SendNote {
    use crate::adapters::local_sessions::link::SendKind;
    use crate::domain::models::conversation_delivery::{HeldReason, QuotaScope};
    let effective = effective_receipt(&send.receipt, &send.late);
    let state = state_of_receipt(effective);
    let words = words_of_receipt(effective, state);
    let limit = match effective {
        Some(DeliveryReceipt::Held(HeldReason::WakeLimit {
            scope,
            limit,
            window_secs,
        })) => Some(format!(
            "the wake limit for {} ({limit} per {window_secs} s)",
            match scope {
                QuotaScope::Peer => "messages from this session",
                QuotaScope::Session => "messages from all sessions",
            }
        )),
        _ => None,
    };
    SendNote {
        target: send.target.clone(),
        message: send.message.as_str().to_owned(),
        kind: match send.kind {
            SendKind::Text => "a note",
            SendKind::Ask => "a question",
            SendKind::Reply => "a reply",
        }
        .to_owned(),
        state,
        words,
        limit,
    }
}

impl AttachServer {
    /// The answer to a read of the model's sends to paired peers. Only the current writer
    /// is answered, and only when a paired link is bound; the roster is read off the async
    /// thread, as the thread view does.
    async fn agent_sends_answer(&self, writer: bool) -> SessionsOutcome {
        let off = SessionsOutcome::AgentSends {
            live: false,
            sends: Vec::new(),
        };
        if !writer {
            return off;
        }
        let (Some(sends), Some((receiver, _))) = (self.agent_sends(), self.conversation_receiver())
        else {
            return off;
        };
        let now = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
        let notes = tokio::task::spawn_blocking(move || {
            sends
                .iter()
                .map(|send| {
                    let alias = receiver
                        .alias_of(&send.peer)
                        .unwrap_or_else(|| "(peer)".to_owned());
                    agent_note_of(send, alias, now)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        SessionsOutcome::AgentSends {
            live: true,
            sends: notes,
        }
    }

    /// This session's newest sends to other sessions, body-free; none without a local link.
    fn send_notes(&self) -> Vec<SendNote> {
        #[cfg(target_os = "linux")]
        {
            self.local_link()
                .map(|link| link.recent_sends().iter().map(note_of).collect())
                .unwrap_or_default()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }
}

/// The live session `typed` names, with its scope and incarnation, and the listing it was
/// found in.
async fn resolve_live(
    directory: &dyn SessionsDirectory,
    typed: &str,
) -> Result<(LocalPrincipal, SessionIncarnation, Listed), &'static str> {
    let prefix = prefix_of(typed)?;
    let listed = directory.list().await;
    if listed.incomplete && prefix.len() < SELECTOR_CHARS {
        return Err(PARTIAL_LIST);
    }
    let selector = single(
        &prefix,
        listed.sessions.iter().map(|row| row.selector.as_str()),
    )?;
    if directory.own().as_deref() == Some(selector) {
        return Err(ITSELF);
    }
    let incarnation = incarnation_of(selector).ok_or(GONE)?;
    let scope = directory.scope_of(selector).ok_or(GONE)?;
    Ok((scope, incarnation, listed))
}

/// The allowed target `typed` names. A target that ended is found too: the permission
/// names one incarnation, and nothing else could name it now.
fn resolve_target(
    receiver: &ConversationReceiver,
    typed: &str,
) -> Result<(LocalPrincipal, SessionIncarnation), &'static str> {
    let prefix = prefix_of(typed)?;
    let targets = receiver.allowed_targets();
    let named: Vec<String> = targets
        .iter()
        .map(|(_, incarnation)| selector_of(*incarnation))
        .collect();
    let selector = single(&prefix, named.iter().map(String::as_str)).map_err(|reason| {
        if reason == NO_MATCH {
            NOT_A_TARGET
        } else {
            reason
        }
    })?;
    targets
        .into_iter()
        .find(|(_, incarnation)| selector_of(*incarnation) == selector)
        .ok_or(NOT_A_TARGET)
}

/// The state as it stands now, from `listed` when the caller already has the listing.
async fn state(
    receiver: &ConversationReceiver,
    directory: &dyn SessionsDirectory,
    listed: Option<Listed>,
    sends: SendsView,
) -> SessionsOutcome {
    let listed = match listed {
        Some(listed) => listed,
        None => directory.list().await,
    };
    let own = directory.own();
    let policy = accept_of(receiver.session_policy());
    let mut allowed: Vec<String> = receiver
        .allowed_targets()
        .into_iter()
        .map(|(_, incarnation)| selector_of(incarnation))
        .collect();
    allowed.sort();
    let mut notes = Vec::new();
    if listed.incomplete {
        notes.push("The list of sessions may be missing some that are live.");
    }
    let mut targets: Vec<AllowedTarget> = allowed
        .iter()
        .map(|selector| AllowedTarget {
            live: listed.sessions.iter().any(|row| &row.selector == selector),
            selector: selector.clone(),
        })
        .collect();
    if targets.len() > MAX_TARGETS {
        targets.truncate(MAX_TARGETS);
        notes.push("Only the first 64 allowed targets are shown.");
    }
    let mut sessions: Vec<SessionRow> = listed
        .sessions
        .into_iter()
        .map(|row| SessionRow {
            own: own.as_deref() == Some(row.selector.as_str()),
            allowed: allowed.contains(&row.selector),
            state: if row.busy { "busy" } else { "idle" }.to_owned(),
            selector: row.selector,
        })
        .collect();
    sessions.sort_by(|a, b| b.own.cmp(&a.own).then_with(|| a.selector.cmp(&b.selector)));
    if sessions.len() > MAX_ROWS {
        sessions.truncate(MAX_ROWS);
        notes.push("Only the first 32 sessions are shown.");
    }
    SessionsOutcome::State {
        policy,
        targets,
        sessions,
        own,
        incomplete: (!notes.is_empty()).then(|| notes.join(" ")),
        sends: sends.notes,
        send_counts: sends.counts,
    }
}

#[cfg(test)]
#[path = "sessions_surface_tests.rs"]
mod tests;
