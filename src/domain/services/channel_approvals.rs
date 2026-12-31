//! Channel approvals (Story 24.2 / FR192): an allow-listed channel user answers
//! a pending tool approval that was addressed to them.
//!
//! # Authority
//! The [`ApprovalRuntime`] stays the only authority. This broker never decides
//! anything: it turns one authenticated, single-use reply into one
//! `ApprovalRuntime::resolve` call, and only for a request it offered to that
//! exact identity.
//!
//! - **Opt-in.** An empty allow-list disables the broker: nothing is offered,
//!   every reply passes through as ordinary text.
//! - **Addressed and handled.** A challenge binds one pending request to one
//!   `(channel, sender)` recipient, a never-reused numeric handle and a fresh
//!   random code unique among live challenges. A reply `approve|deny HANDLE
//!   CODE` resolves it only when handle, code and sender all match; another
//!   allow-listed user, another channel with the same ID text, or a code minted
//!   for a different request resolves nothing.
//! - **Single use and replay-safe.** A matching attempt consumes the
//!   challenge before the runtime is touched. A decision-shaped message that
//!   is not exactly well formed but contains a live code of that sender
//!   consumes the challenge too, so a live code is never forwarded as a turn.
//!   Challenges expire (indexed expiry), retire when the runtime resolves or
//!   cancels their request, and a request resolved elsewhere first is `Stale`.
//! - **Bounded.** Outstanding challenges are capped globally and per recipient.
//! - **Informed.** The prompt carries the tool, its risk and a bounded,
//!   sanitized target/change summary built from the pending input; an offer
//!   with no usable summary is refused.
//! - **Bounded outcomes.** A channel can only allow once or reject. It cannot
//!   mint `Always*` grants, and it never decides an `Elevated` request or a
//!   sender-consent card: those are refused at offer time, with no opt-in.
//! - **Recorded.** Every effective decision is kept with the channel identity
//!   and logged; the runtime sees [`PermissionResolution::Channel`].
//!
//! Delivery and inbound routing belong to the channel adapters: they send
//! [`ChannelChallenge::prompt`] and hand each admitted inbound message to
//! [`ChannelApprovalBroker::handle_reply`] before treating it as a turn.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rand_core::RngCore;

use crate::domain::models::tool_call::RequestId;
use crate::domain::models::{ApprovalOutcome, ChannelKind, PermissionResolution, ToolRisk};
use crate::domain::services::approval_presentation;
use crate::domain::services::approval_runtime::{
    ApprovalRuntime, ApprovalRuntimeEvent, ReviewScope,
};

/// Characters a code is drawn from: no `0/O`, `1/I/L` look-alikes.
const CODE_ALPHABET: &[u8; 31] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
/// Recognizable prefix of every issued code. Any text carrying a token of this
/// shape is reserved and suppressed whether or not the code is live, so the
/// suppression itself reveals nothing about liveness.
const CODE_PREFIX: &str = "RSC-";
/// Explicit command namespace: ordinary English never starts with `!`.
const VERB_APPROVE: &str = "!approve";
const VERB_DENY: &str = "!deny";
const MAX_RECORDS: usize = 256;
const SUMMARY_MAX_CHARS: usize = 160;
const DEFAULT_TTL: Duration = Duration::from_secs(600);
const DEFAULT_MAX_FAILURES: u32 = 5;
const DEFAULT_MAX_OUTSTANDING: usize = 64;
const DEFAULT_MAX_PER_RECIPIENT: usize = 4;

/// An authenticated channel sender, as the adapter's allow-list sees it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChannelIdentity {
    pub kind: ChannelKind,
    pub sender: String,
}

impl ChannelIdentity {
    pub fn new(kind: ChannelKind, sender: impl Into<String>) -> Self {
        Self {
            kind,
            sender: sender.into(),
        }
    }
}

/// A policy entry the broker refuses to honour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    /// Only remote channels (Telegram, Slack) can carry an approval; the
    /// terminal has its own surface and cron is not a sender.
    NotARemoteChannel,
    /// A blank sender ID.
    EmptySender,
}

/// Who may approve from a channel, and the limits on doing so.
#[derive(Clone, Debug)]
pub struct ChannelApprovalPolicy {
    allow: Vec<ChannelIdentity>,
    ttl: Duration,
    max_failures: u32,
    max_outstanding: usize,
    max_per_recipient: usize,
}

impl ChannelApprovalPolicy {
    /// No identity may approve: the broker is off (the default).
    pub fn disabled() -> Self {
        Self {
            allow: Vec::new(),
            ttl: DEFAULT_TTL,
            max_failures: DEFAULT_MAX_FAILURES,
            max_outstanding: DEFAULT_MAX_OUTSTANDING,
            max_per_recipient: DEFAULT_MAX_PER_RECIPIENT,
        }
    }

    /// Allow exactly these identities. Entries are compared byte for byte.
    pub fn new(allow: Vec<ChannelIdentity>) -> Result<Self, PolicyError> {
        for identity in &allow {
            if !matches!(identity.kind, ChannelKind::Telegram | ChannelKind::Slack) {
                return Err(PolicyError::NotARemoteChannel);
            }
            if identity.sender.trim().is_empty() {
                return Err(PolicyError::EmptySender);
            }
        }
        Ok(Self {
            allow,
            ..Self::disabled()
        })
    }

    /// How long a challenge stays answerable.
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Consecutive unmatched decision attempts after which an identity is
    /// ignored until restart.
    pub fn with_max_failures(mut self, max: u32) -> Self {
        self.max_failures = max;
        self
    }

    /// Caps on live challenges: in total and per recipient.
    pub fn with_caps(mut self, total: usize, per_recipient: usize) -> Self {
        self.max_outstanding = total;
        self.max_per_recipient = per_recipient;
        self
    }

    /// How long a challenge stays answerable.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    fn is_enabled(&self) -> bool {
        !self.allow.is_empty()
    }

    fn permits(&self, who: &ChannelIdentity) -> bool {
        self.allow.contains(who)
    }
}

/// Why no challenge was issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferError {
    Disabled,
    RecipientNotAllowListed,
    /// No pending tool approval with that ID (resolved, cancelled, or a
    /// sender-consent card, which a channel can never answer).
    NotPending,
    /// Only `Safe` and `Standard` requests can be decided from a channel.
    RiskNotChannelApprovable,
    /// A child agent's call, or the launch of one, is the local writer's alone
    /// (Story 26.11): its exact input is private to the writer.
    ChildCall,
    /// The pending input yields no target/change summary: a channel decision
    /// would be blind, so none is offered.
    NoSummary,
    /// The global or per-recipient cap on live challenges is reached.
    TooManyOutstanding,
}

/// The message to deliver to the addressed recipient. It carries a bounded,
/// sanitized summary of the target/change, never the raw input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelChallenge {
    pub request: RequestId,
    pub recipient: ChannelIdentity,
    pub prompt: String,
}

/// An effective channel decision, kept with the identity that made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelDecisionRecord {
    pub request: RequestId,
    pub tool: String,
    pub risk: ToolRisk,
    pub identity: ChannelIdentity,
    pub approved: bool,
    pub at: SystemTime,
}

/// Why a decision-shaped reply resolved nothing. Adapters should answer all of
/// these with one uniform message so a sender learns nothing about which
/// codes exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    NotAllowListed,
    LockedOut,
    /// Decision-shaped but not exactly `approve|deny HANDLE CODE`. If it
    /// carried a live code of this sender, that challenge was retired.
    Malformed,
    /// Unknown, already used, addressed to someone else, or for another channel.
    NoMatchingChallenge,
    Expired,
    /// The request was resolved or cancelled before the reply arrived.
    Stale,
}

/// What the adapter does with an inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyOutcome {
    /// Not a decision (or the broker is off): handle as an ordinary message.
    Passthrough,
    /// A decision-shaped message that resolved nothing; do NOT forward it as a turn.
    Ignored(IgnoreReason),
    /// The runtime accepted this decision.
    Decided(ChannelDecisionRecord),
}

struct Challenge {
    request: RequestId,
    code: [u8; CODE_LEN],
    recipient: ChannelIdentity,
    expires: Instant,
}

#[derive(Default)]
struct State {
    next_handle: u64,
    /// Live challenges by handle (never reused).
    challenges: HashMap<u64, Challenge>,
    by_request: HashMap<RequestId, u64>,
    /// Expiry index: `(expires, handle)` ascending.
    expiry: BTreeSet<(Instant, u64)>,
    failures: HashMap<ChannelIdentity, u32>,
    records: Vec<ChannelDecisionRecord>,
}

impl State {
    fn remove(&mut self, handle: u64) -> Option<Challenge> {
        let challenge = self.challenges.remove(&handle)?;
        self.by_request.remove(&challenge.request);
        self.expiry.remove(&(challenge.expires, handle));
        Some(challenge)
    }

    fn retire_request(&mut self, request: &RequestId) {
        if let Some(handle) = self.by_request.get(request).copied() {
            self.remove(handle);
        }
    }

    /// Drop every challenge expired at `now`; touches only the expired prefix.
    fn prune_expired(&mut self, now: Instant) {
        while let Some(&(expires, handle)) = self.expiry.first() {
            if expires > now {
                break;
            }
            self.remove(handle);
        }
    }
}

/// See the module docs.
pub struct ChannelApprovalBroker {
    runtime: Arc<ApprovalRuntime>,
    policy: ChannelApprovalPolicy,
    state: Mutex<State>,
    /// Stops the retirement worker when the broker goes away.
    stop: tokio_util::sync::CancellationToken,
}

impl Drop for ChannelApprovalBroker {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl ChannelApprovalBroker {
    pub fn new(runtime: Arc<ApprovalRuntime>, policy: ChannelApprovalPolicy) -> Self {
        Self {
            runtime,
            policy,
            state: Mutex::new(State::default()),
            stop: tokio_util::sync::CancellationToken::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How long a challenge stays answerable.
    pub fn ttl(&self) -> Duration {
        self.policy.ttl
    }

    /// Retire the challenge for `request` (delivery failed, or it was resolved).
    pub fn withdraw(&self, request: &RequestId) {
        self.state().retire_request(request);
    }

    /// Live challenges right now (after no implicit pruning).
    pub fn outstanding(&self) -> usize {
        self.state().challenges.len()
    }

    /// Retire every challenge whose request the runtime no longer holds, and
    /// every expired one.
    pub async fn sweep(&self, now: Instant) {
        let requests: Vec<RequestId> = {
            let mut state = self.state();
            state.prune_expired(now);
            state.by_request.keys().cloned().collect()
        };
        for request in requests {
            if self
                .runtime
                .pending_review(&request, ReviewScope::AllTools)
                .await
                .is_none()
            {
                self.state().retire_request(&request);
            }
        }
    }

    /// Retire challenges as the runtime resolves or cancels their requests.
    /// The task holds the broker only weakly and ends when the broker is
    /// dropped, the runtime is dropped, or the returned handle is aborted; it
    /// never keeps either alive. A lagged receiver falls back to a full
    /// [`Self::sweep`].
    pub fn spawn_retirement(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let stop = self.stop.clone();
        let mut events = self.runtime.subscribe();
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                let event = tokio::select! {
                    () = stop.cancelled() => break,
                    event = events.recv() => event,
                };
                let Some(broker) = weak.upgrade() else { break };
                match event {
                    Ok(
                        ApprovalRuntimeEvent::Resolved { id, .. }
                        | ApprovalRuntimeEvent::Cancelled { id, .. },
                    ) => broker.state().retire_request(&id),
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => broker.sweep(Instant::now()).await,
                    Err(RecvError::Closed) => break,
                }
            }
        })
    }

    /// Address pending request `id` to `recipient`. A second offer for the
    /// same request replaces the first: the old handle and code stop working.
    pub async fn offer(
        &self,
        id: &RequestId,
        recipient: &ChannelIdentity,
        now: Instant,
    ) -> Result<ChannelChallenge, OfferError> {
        if !self.policy.is_enabled() {
            return Err(OfferError::Disabled);
        }
        if !self.policy.permits(recipient) {
            return Err(OfferError::RecipientNotAllowListed);
        }
        let review = self
            .runtime
            .pending_review(id, ReviewScope::AllTools)
            .await
            .ok_or(OfferError::NotPending)?;
        // Execution/egress (`Elevated`) and blocked patterns are never decided
        // from a channel; there is no policy switch for it.
        if !matches!(review.risk, ToolRisk::Safe | ToolRisk::Standard) {
            return Err(OfferError::RiskNotChannelApprovable);
        }
        if review.tool == "task"
            || matches!(
                review.source,
                crate::domain::models::ApprovalSource::ForegroundSubagent { .. }
                    | crate::domain::models::ApprovalSource::BackgroundAgent { .. }
            )
        {
            return Err(OfferError::ChildCall);
        }
        let summary = bounded_summary(&review.tool, &review.input).ok_or(OfferError::NoSummary)?;
        self.sweep(now).await;
        let mut state = self.state();
        // Project the counts as if this request's old challenge (if any) were
        // already replaced, and refuse before touching it: a refused offer
        // leaves the old recipient's challenge alive.
        let replaced = state.by_request.get(id).copied();
        let others = state
            .challenges
            .iter()
            .filter(|(handle, _)| Some(**handle) != replaced);
        let (total, per_recipient) = others.fold((0usize, 0usize), |(total, mine), (_, c)| {
            (total + 1, mine + usize::from(c.recipient == *recipient))
        });
        if total >= self.policy.max_outstanding || per_recipient >= self.policy.max_per_recipient {
            return Err(OfferError::TooManyOutstanding);
        }
        state.retire_request(id);
        let code = loop {
            let candidate = mint_code();
            // A live code is never reissued, to anyone.
            if !state.challenges.values().any(|c| c.code == candidate) {
                break candidate;
            }
        };
        state.next_handle += 1;
        let handle = state.next_handle;
        let expires = now + self.policy.ttl;
        state.challenges.insert(
            handle,
            Challenge {
                request: id.clone(),
                code,
                recipient: recipient.clone(),
                expires,
            },
        );
        state.by_request.insert(id.clone(), handle);
        state.expiry.insert((expires, handle));
        let prompt = format!(
            "Rustain needs approval: tool `{}` ({}) — {summary}. Reply `{VERB_APPROVE} {handle} {CODE_PREFIX}{code}` \
             or `{VERB_DENY} {handle} {CODE_PREFIX}{code}` within {} min.",
            display_tool(&review.tool),
            format!("{:?}", review.risk).to_lowercase(),
            self.policy.ttl.as_secs().div_ceil(60),
            code = std::str::from_utf8(&code).unwrap_or_default(),
        );
        Ok(ChannelChallenge {
            request: id.clone(),
            recipient: recipient.clone(),
            prompt,
        })
    }

    /// Route one admitted inbound message from `from`.
    pub async fn handle_reply(
        &self,
        from: &ChannelIdentity,
        text: &str,
        now: Instant,
    ) -> ReplyOutcome {
        if !self.policy.is_enabled() {
            return ReplyOutcome::Passthrough;
        }
        // `text` is the ORIGINAL message as the channel delivered it: never the
        // model-input sanitized form, which strips role markers, truncates and
        // normalizes. Only an exact command can resolve anything.
        let shape = classify_decision(text);
        if !self.policy.permits(from) {
            return if shape == DecisionShape::Ordinary {
                ReplyOutcome::Passthrough
            } else {
                ReplyOutcome::Ignored(IgnoreReason::NotAllowListed)
            };
        }
        let DecisionShape::Command {
            approved,
            handle,
            code,
        } = shape
        else {
            // Not an exact command. Reserved text is consumed whether or not any
            // code in it is live (no liveness oracle); a live code of this sender
            // inside it is also retired, since it has been exposed.
            if shape == DecisionShape::Reserved {
                self.retire_exposed_codes(from, text, now);
                return ReplyOutcome::Ignored(IgnoreReason::Malformed);
            }
            return ReplyOutcome::Passthrough;
        };
        let request = {
            let mut state = self.state();
            // Expired challenges are not outstanding: drop them before deciding
            // what a mismatch is charged against.
            state.prune_expired(now);
            if state.failures.get(from).copied().unwrap_or(0) >= self.policy.max_failures {
                return ReplyOutcome::Ignored(IgnoreReason::LockedOut);
            }
            // Only a mismatch against an outstanding handle this sender owns is
            // charged to the lockout; a stale, retired or someone else's handle
            // gets the same fixed answer without counting.
            let owned = state
                .challenges
                .get(&handle)
                .filter(|c| c.recipient == *from);
            let matched = owned.is_some_and(|c| ct_eq(&c.code, &code));
            if !matched {
                if owned.is_some() {
                    *state.failures.entry(from.clone()).or_default() += 1;
                }
                return ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge);
            }
            // Consume before the runtime is touched: a replay finds nothing.
            let challenge = state.remove(handle).expect("matched above");
            state.failures.remove(from);
            if challenge.expires <= now {
                return ReplyOutcome::Ignored(IgnoreReason::Expired);
            }
            challenge.request
        };
        let Some(review) = self
            .runtime
            .pending_review(&request, ReviewScope::AllTools)
            .await
        else {
            return ReplyOutcome::Ignored(IgnoreReason::Stale);
        };
        let outcome = if approved {
            ApprovalOutcome::Once
        } else {
            ApprovalOutcome::Reject {
                feedback: Some("denied from a channel".into()),
            }
        };
        let name = match from.kind {
            ChannelKind::Telegram => {
                Some(crate::domain::models::work_record::ChannelName::Telegram)
            }
            ChannelKind::Slack => Some(crate::domain::models::work_record::ChannelName::Slack),
            ChannelKind::Terminal | ChannelKind::Cron => None,
        };
        let resolved = match name {
            Some(name) => {
                self.runtime
                    .resolve_from_channel(
                        &request,
                        outcome,
                        crate::domain::models::work_record::sender_ref(name, &from.sender),
                    )
                    .await
            }
            None => {
                self.runtime
                    .resolve(&request, outcome, PermissionResolution::Channel)
                    .await
            }
        };
        if !resolved {
            return ReplyOutcome::Ignored(IgnoreReason::Stale);
        }
        let record = ChannelDecisionRecord {
            request,
            tool: review.tool,
            risk: review.risk,
            identity: from.clone(),
            approved,
            at: SystemTime::now(),
        };
        tracing::info!(
            request = %record.request.0,
            tool = %record.tool,
            channel = ?record.identity.kind,
            sender = %record.identity.sender,
            approved,
            "channel approval decision"
        );
        let mut state = self.state();
        if state.records.len() == MAX_RECORDS {
            state.records.remove(0);
        }
        state.records.push(record.clone());
        ReplyOutcome::Decided(record)
    }

    /// Retire `identity`'s live challenges whose prefixed code appears in `text`.
    /// Used for any message that exposed a code, including one from an origin that
    /// could not be authenticated (forwarded text). Never an authority: it only
    /// removes challenges.
    pub fn retire_exposed_codes(&self, identity: &ChannelIdentity, text: &str, now: Instant) {
        let upper = text.to_ascii_uppercase();
        let mut state = self.state();
        state.prune_expired(now);
        let exposed: Vec<u64> = state
            .challenges
            .iter()
            .filter(|(_, c)| {
                c.recipient == *identity
                    && std::str::from_utf8(&c.code)
                        .is_ok_and(|code| upper.contains(&format!("{CODE_PREFIX}{code}")))
            })
            .map(|(handle, _)| *handle)
            .collect();
        for handle in exposed {
            state.remove(handle);
        }
    }

    /// Decisions made so far (most recent [`MAX_RECORDS`]), oldest first.
    pub fn decisions(&self) -> Vec<ChannelDecisionRecord> {
        self.state().records.clone()
    }
}

fn mint_code() -> [u8; CODE_LEN] {
    let mut code = [0u8; CODE_LEN];
    let mut filled = 0;
    let mut buf = [0u8; 32];
    while filled < CODE_LEN {
        rand_core::OsRng.fill_bytes(&mut buf);
        for byte in buf {
            // Rejection sampling over 31 symbols: no modulo bias.
            let candidate = byte & 31;
            if (candidate as usize) < CODE_ALPHABET.len() && filled < CODE_LEN {
                code[filled] = CODE_ALPHABET[candidate as usize];
                filled += 1;
            }
        }
    }
    code
}

fn ct_eq(a: &[u8; CODE_LEN], b: &[u8; CODE_LEN]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn verb(token: &str) -> Option<bool> {
    if token.eq_ignore_ascii_case(VERB_APPROVE) {
        Some(true)
    } else if token.eq_ignore_ascii_case(VERB_DENY) {
        Some(false)
    } else {
        None
    }
}

/// The 8 code symbols of a prefixed code token (`RSC-XXXXXXXX`, any case).
fn code_symbols(token: &str) -> Option<[u8; CODE_LEN]> {
    let bytes = token.as_bytes();
    if bytes.len() != CODE_PREFIX.len() + CODE_LEN
        || !bytes[..CODE_PREFIX.len()].eq_ignore_ascii_case(CODE_PREFIX.as_bytes())
    {
        return None;
    }
    let mut code = [0u8; CODE_LEN];
    for (slot, b) in code.iter_mut().zip(&bytes[CODE_PREFIX.len()..]) {
        let upper = b.to_ascii_uppercase();
        if !CODE_ALPHABET.contains(&upper) {
            return None;
        }
        *slot = upper;
    }
    Some(code)
}

/// `true` when `text` carries a prefixed-code-shaped token anywhere.
fn contains_code_token(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let n = CODE_PREFIX.len() + CODE_LEN;
    upper.match_indices(CODE_PREFIX).any(|(at, _)| {
        bytes
            .get(at + CODE_PREFIX.len()..at + n)
            .is_some_and(|tail| tail.iter().all(|b| CODE_ALPHABET.contains(b)))
    })
}

/// How a channel message relates to the reserved decision syntax
/// `!approve|!deny HANDLE RSC-CODE` (case-insensitive verb, decimal handle, a
/// prefixed 8-symbol code). Classified on the ORIGINAL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionShape {
    /// Exactly the command and nothing else (surrounding whitespace aside).
    Command {
        approved: bool,
        handle: u64,
        code: [u8; CODE_LEN],
    },
    /// Uses the namespace (`!approve` / `!deny`) without being exactly the
    /// command, or carries a prefixed code token anywhere (quoted, annotated,
    /// role-prefixed, forwarded, live or not). It can never resolve anything and
    /// is never forwarded to the model.
    Reserved,
    /// Anything else, including prose that merely mentions approving.
    Ordinary,
}

/// Classify `text` without any broker state: reserved syntax is reserved even
/// when nothing is pending (or the daemon just restarted), and token-bearing
/// text is reserved independently of whether the code is live.
pub fn classify_decision(text: &str) -> DecisionShape {
    // A command is short; a long message is never one.
    if text.len() <= 256 {
        let tokens: Vec<&str> = text.split_whitespace().collect();
        if let [verb_token, handle_token, code_token] = tokens[..] {
            if let (Some(approved), Some(handle), Some(code)) = (
                verb(verb_token),
                parse_handle(handle_token),
                code_symbols(code_token),
            ) {
                return DecisionShape::Command {
                    approved,
                    handle,
                    code,
                };
            }
        }
    }
    let namespaced = text
        .split_whitespace()
        .next()
        .is_some_and(|first| verb(first).is_some());
    if namespaced || contains_code_token(text) {
        DecisionShape::Reserved
    } else {
        DecisionShape::Ordinary
    }
}

fn parse_handle(token: &str) -> Option<u64> {
    (!token.is_empty() && token.len() <= 18 && token.bytes().all(|b| b.is_ascii_digit()))
        .then(|| token.parse().ok())
        .flatten()
}

/// A tool name safe to put in a chat message: no markup, no control text.
fn display_tool(tool: &str) -> String {
    tool.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.' | ':'))
        .take(64)
        .collect()
}

/// One line naming the target/change, sanitized by the shared approval
/// presentation, stripped of chat markup and mentions, and cut to
/// [`SUMMARY_MAX_CHARS`]. `None` when there is nothing to show.
fn bounded_summary(tool: &str, input: &serde_json::Value) -> Option<String> {
    // A channel decision needs a real target: the tool must have a known
    // primary field (path, command, message) and the input must carry it as a
    // non-blank string. Anything else (for example `apply_patch`, whose target
    // lives inside a patch body) is refused rather than approved blind.
    // Only a field that names the target counts; a body field (`content`,
    // `old_string`, `new_string`) does not.
    let primary = approval_presentation::primary_fields(tool);
    let has_target = input.as_object().is_some_and(|object| {
        primary
            .iter()
            .filter(|name| matches!(**name, "file_path" | "command" | "message"))
            .any(|name| {
                object
                    .get(*name)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            })
    });
    if !has_target {
        return None;
    }
    let raw = approval_presentation::summary(tool, input, true);
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .filter(|c| !matches!(c, '<' | '>' | '&' | '@'))
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    // Validate what will actually be DISPLAYED: the retained slice (after the
    // cut, before the `…` marker) must name something. An empty first line, a
    // markup-only path, or a name that starts only after the cut renders as bare
    // punctuation and is refused.
    let mut out: String = cleaned.chars().take(SUMMARY_MAX_CHARS).collect();
    if !out.chars().any(char::is_alphanumeric) {
        return None;
    }
    if cleaned.chars().count() > SUMMARY_MAX_CHARS {
        out.push('…');
    }
    Some(format!("`{out}`"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::ApprovalScope;
    use crate::domain::models::tool_call::ApprovalSource;
    use crate::domain::ports::{ApprovalPersistencePort, ChannelPort};
    use crate::domain::services::approval_runtime::ResolvedApproval;
    use crate::domain::services::approval_runtime::SessionApprovalSet;
    use tokio::sync::oneshot;

    struct NoPersist;

    #[async_trait::async_trait]
    impl ApprovalPersistencePort for NoPersist {
        async fn load(
            &self,
        ) -> Result<SessionApprovalSet, crate::domain::errors::ApprovalPersistenceError> {
            Ok(SessionApprovalSet::default())
        }
        async fn save(
            &self,
            _scope: ApprovalScope,
        ) -> Result<(), crate::domain::errors::ApprovalPersistenceError> {
            Ok(())
        }
    }

    /// Loopback stand-in for a remote channel: records what it was asked to send.
    #[derive(Default)]
    struct FakeChannel {
        sent: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ChannelPort for FakeChannel {
        async fn notify(&self, text: &str) -> Result<(), crate::domain::errors::TransitionError> {
            self.sent.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    fn alice() -> ChannelIdentity {
        ChannelIdentity::new(ChannelKind::Slack, "U0ALICE01")
    }
    fn bob() -> ChannelIdentity {
        ChannelIdentity::new(ChannelKind::Slack, "U0BOB0001")
    }

    fn mk(policy: ChannelApprovalPolicy) -> (Arc<ApprovalRuntime>, ChannelApprovalBroker) {
        let rt = ApprovalRuntime::new(64, Arc::new(NoPersist));
        (rt.clone(), ChannelApprovalBroker::new(rt, policy))
    }

    fn two_allowed() -> ChannelApprovalPolicy {
        ChannelApprovalPolicy::new(vec![alice(), bob()]).unwrap()
    }

    async fn pend(
        rt: &ApprovalRuntime,
        tool: &str,
        risk: ToolRisk,
    ) -> (RequestId, oneshot::Receiver<ResolvedApproval>) {
        let (id, rx) = rt
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                tool.into(),
                serde_json::json!({"file_path": "/w/a.rs", "content": "never-in-prompt"}),
                risk,
                None,
                None,
            )
            .await;
        (id.expect("slow path"), rx)
    }

    /// What the human on the other end of the loopback does: read the prompt, pull the code.
    fn code_in(prompt: &str) -> String {
        let at = prompt.find("`!approve ").unwrap() + "`!approve ".len();
        let tail = &prompt[at..];
        tail[..tail.find('`').unwrap()].to_owned()
    }

    fn now() -> Instant {
        Instant::now()
    }

    async fn still_pending(rt: &ApprovalRuntime, id: &RequestId) -> bool {
        rt.pending_review(id, ReviewScope::AllTools).await.is_some()
    }

    #[tokio::test]
    async fn approve_over_loopback_resolves_once_and_records_identity() {
        let (rt, broker) = mk(two_allowed());
        let channel = FakeChannel::default();
        let (id, rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let challenge = broker.offer(&id, &alice(), now()).await.unwrap();
        channel.notify(&challenge.prompt).await.unwrap();
        let prompt = channel.sent.lock().unwrap()[0].clone();
        assert!(prompt.contains("`Write`") && prompt.contains("/w/a.rs"));
        assert!(!prompt.contains("never-in-prompt"));

        let reply = format!("!Approve {}", code_in(&prompt).to_lowercase());
        let out = broker.handle_reply(&alice(), &reply, now()).await;
        assert!(matches!(&out, ReplyOutcome::Decided(r) if r.approved && r.identity == alice()));

        let resolved = rx.await.unwrap();
        assert_eq!(resolved.outcome, ApprovalOutcome::Once);
        assert_eq!(resolved.resolution, PermissionResolution::Channel);
        let log = broker.decisions();
        assert_eq!(log.len(), 1);
        assert_eq!(
            (log[0].tool.as_str(), &log[0].identity),
            ("Write", &alice())
        );
    }

    #[tokio::test]
    async fn story24_3_a_channel_decision_carries_the_sender_as_digest_and_length_only() {
        use crate::domain::models::work_record::{ChannelName, sender_ref};
        let (rt, broker) = mk(two_allowed());
        let (id, rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let out = broker
            .handle_reply(&alice(), &format!("!approve {}", code_in(&c.prompt)), now())
            .await;
        assert!(matches!(out, ReplyOutcome::Decided(_)));
        let resolved = rx.await.unwrap();
        assert_eq!(resolved.resolution, PermissionResolution::Channel);
        let channel = resolved.channel.expect("the sender rides the resolution");
        let alice_id = alice();
        let name = match alice_id.kind {
            ChannelKind::Slack => ChannelName::Slack,
            _ => ChannelName::Telegram,
        };
        assert_eq!(channel, sender_ref(name, &alice_id.sender));
        assert!(!format!("{channel:?}").contains(&alice_id.sender));
    }

    #[tokio::test]
    async fn deny_rejects_and_is_recorded() {
        let (rt, broker) = mk(two_allowed());
        let (id, rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &bob(), now()).await.unwrap();
        let out = broker
            .handle_reply(&bob(), &format!("!deny {}", code_in(&c.prompt)), now())
            .await;
        assert!(matches!(&out, ReplyOutcome::Decided(r) if !r.approved));
        assert!(matches!(
            rx.await.unwrap().outcome,
            ApprovalOutcome::Reject { .. }
        ));
    }

    #[tokio::test]
    async fn reply_from_another_allow_listed_user_or_channel_resolves_nothing() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let reply = format!("!approve {}", code_in(&c.prompt));
        // Bob is allow-listed but the challenge was addressed to Alice.
        assert_eq!(
            broker.handle_reply(&bob(), &reply, now()).await,
            ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
        );
        // Same sender text on another channel is a different identity.
        let telegram = ChannelIdentity::new(ChannelKind::Telegram, "U0ALICE01");
        let (_rt2, b2) = broker_with_telegram(&telegram);
        assert_eq!(
            b2.handle_reply(&telegram, &reply, now()).await,
            ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
        );
        assert!(still_pending(&rt, &id).await);
        assert!(matches!(
            broker.handle_reply(&alice(), &reply, now()).await,
            ReplyOutcome::Decided(_)
        ));
    }

    fn broker_with_telegram(t: &ChannelIdentity) -> (Arc<ApprovalRuntime>, ChannelApprovalBroker) {
        mk(ChannelApprovalPolicy::new(vec![t.clone()]).unwrap())
    }

    #[tokio::test]
    async fn non_allow_listed_sender_cannot_resolve_even_with_the_code() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let mallory = ChannelIdentity::new(ChannelKind::Slack, "U0MALLORY");
        let reply = format!("!approve {}", code_in(&c.prompt));
        assert_eq!(
            broker.handle_reply(&mallory, &reply, now()).await,
            ReplyOutcome::Ignored(IgnoreReason::NotAllowListed)
        );
        assert!(still_pending(&rt, &id).await);
        assert!(broker.decisions().is_empty());
        assert_eq!(
            broker.offer(&id, &mallory, now()).await.unwrap_err(),
            OfferError::RecipientNotAllowListed
        );
    }

    #[tokio::test]
    async fn replayed_reply_does_not_resolve_a_later_request() {
        let (rt, broker) = mk(two_allowed());
        let (first, _rx1) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&first, &alice(), now()).await.unwrap();
        let reply = format!("!approve {}", code_in(&c.prompt));
        assert!(matches!(
            broker.handle_reply(&alice(), &reply, now()).await,
            ReplyOutcome::Decided(_)
        ));
        // A second request is pending; the old reply (replayed) must not touch it.
        let (second, _rx2) = pend(&rt, "Write", ToolRisk::Standard).await;
        broker.offer(&second, &alice(), now()).await.unwrap();
        assert_eq!(
            broker.handle_reply(&alice(), &reply, now()).await,
            ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
        );
        assert!(still_pending(&rt, &second).await);
        assert_eq!(broker.decisions().len(), 1);
    }

    #[tokio::test]
    async fn a_code_resolves_only_its_own_request() {
        let (rt, broker) = mk(two_allowed());
        let (a, _ra) = pend(&rt, "Write", ToolRisk::Standard).await;
        let (b, _rb) = pend(&rt, "Edit", ToolRisk::Standard).await;
        let ca = broker.offer(&a, &alice(), now()).await.unwrap();
        broker.offer(&b, &alice(), now()).await.unwrap();
        let out = broker
            .handle_reply(&alice(), &format!("!deny {}", code_in(&ca.prompt)), now())
            .await;
        assert!(matches!(&out, ReplyOutcome::Decided(r) if r.request == a));
        assert!(still_pending(&rt, &b).await);
    }

    #[tokio::test]
    async fn expired_challenge_resolves_nothing() {
        let t0 = now();
        let (rt, broker) = mk(two_allowed().with_ttl(Duration::from_secs(60)));
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), t0).await.unwrap();
        let reply = format!("!approve {}", code_in(&c.prompt));
        assert_eq!(
            broker
                .handle_reply(&alice(), &reply, t0 + Duration::from_secs(61))
                .await,
            // Expired challenges are pruned first, so the answer is the uniform one.
            ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
        );
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn disabled_broker_offers_nothing_and_never_resolves() {
        let (rt, broker) = mk(ChannelApprovalPolicy::disabled());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        assert_eq!(
            broker.offer(&id, &alice(), now()).await.unwrap_err(),
            OfferError::Disabled
        );
        assert_eq!(
            broker
                .handle_reply(&alice(), "!approve 999 RSC-AAAAAAAA", now())
                .await,
            ReplyOutcome::Passthrough
        );
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn elevated_is_never_offered_to_a_channel() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Bash", ToolRisk::Elevated).await;
        assert_eq!(
            broker.offer(&id, &alice(), now()).await.unwrap_err(),
            OfferError::RiskNotChannelApprovable
        );
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn request_resolved_elsewhere_first_is_stale_and_unrecorded() {
        let (rt, broker) = mk(two_allowed());
        let (id, rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        rt.resolve(
            &id,
            ApprovalOutcome::Reject { feedback: None },
            PermissionResolution::Operator,
        )
        .await;
        let out = broker
            .handle_reply(&alice(), &format!("!approve {}", code_in(&c.prompt)), now())
            .await;
        assert_eq!(out, ReplyOutcome::Ignored(IgnoreReason::Stale));
        assert!(broker.decisions().is_empty());
        assert!(matches!(
            rx.await.unwrap().outcome,
            ApprovalOutcome::Reject { .. }
        ));
    }

    #[tokio::test]
    async fn repeated_wrong_codes_lock_the_sender_out_even_for_the_right_code() {
        let (rt, broker) = mk(two_allowed().with_max_failures(3));
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let handle = code_in(&c.prompt).split_once(' ').unwrap().0.to_owned();
        // Wrong codes against the sender's own outstanding handle are charged.
        for _ in 0..3 {
            assert_eq!(
                broker
                    .handle_reply(&alice(), &format!("!approve {handle} RSC-AAAAAAAA"), now())
                    .await,
                ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
            );
        }
        let reply = format!("!approve {}", code_in(&c.prompt));
        assert_eq!(
            broker.handle_reply(&alice(), &reply, now()).await,
            ReplyOutcome::Ignored(IgnoreReason::LockedOut)
        );
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn ordinary_text_passes_through() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        broker.offer(&id, &alice(), now()).await.unwrap();
        for text in ["hello", "approve", "please approve this", "deny it"] {
            assert_eq!(
                broker.handle_reply(&alice(), text, now()).await,
                ReplyOutcome::Passthrough
            );
        }
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn malformed_reply_with_a_live_code_is_consumed_never_forwarded() {
        for decorate in [
            "!approve {h} {c} always",
            "!approve {h} {c}!",
            "please approve {c} thanks",
            "approve{c}",
            "{c}",
            "approve {c}",
        ] {
            let (rt, broker) = mk(two_allowed());
            let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
            let c = broker.offer(&id, &alice(), now()).await.unwrap();
            let both = code_in(&c.prompt);
            let (h, code) = both.split_once(' ').unwrap();
            let text = decorate.replace("{h}", h).replace("{c}", code);
            assert_eq!(
                broker.handle_reply(&alice(), &text, now()).await,
                ReplyOutcome::Ignored(IgnoreReason::Malformed),
                "{text}"
            );
            // The code is spent: the exact form no longer works either.
            assert_eq!(broker.outstanding(), 0);
            assert!(matches!(
                broker
                    .handle_reply(&alice(), &format!("!approve {both}"), now())
                    .await,
                ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
            ));
            assert!(still_pending(&rt, &id).await);
        }
    }

    #[tokio::test]
    async fn only_the_exact_original_command_resolves_quoted_annotated_prefixed_or_truncated_never_do()
     {
        let templates = [
            "> !approve {h} {c}",
            "[system] !approve {h} {c}",
            "Human: !approve {h} {c}",
            "!approve {h} {c} please",
            "sure: !approve {h} {c}",
            "!approve {h}\u{200b} {c}",
            "!approve {h} {t}",
        ];
        for template in templates {
            let (rt, broker) = mk(two_allowed());
            let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
            let c = broker.offer(&id, &alice(), now()).await.unwrap();
            let both = code_in(&c.prompt);
            let (h, code) = both.split_once(' ').unwrap();
            let text = template
                .replace("{h}", h)
                .replace("{c}", code)
                .replace("{t}", &code[..7]);
            let out = broker.handle_reply(&alice(), &text, now()).await;
            assert!(
                !matches!(out, ReplyOutcome::Decided(_)),
                "{text:?} resolved: {out:?}"
            );
            assert!(still_pending(&rt, &id).await, "{text:?}");
        }
        // The exact original command, with only surrounding whitespace, does.
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let out = broker
            .handle_reply(
                &alice(),
                &format!("  !approve  {} \n", code_in(&c.prompt)),
                now(),
            )
            .await;
        assert!(matches!(out, ReplyOutcome::Decided(_)), "{out:?}");
    }

    #[tokio::test]
    async fn ordinary_english_is_never_a_command_or_counted_toward_lockout() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        broker.offer(&id, &alice(), now()).await.unwrap();
        for text in [
            "I approve of 3 changes",
            "deny 3 of them",
            "approve 1",
            "approve ABCD2345",
            "do you approve 12 or 13 items today",
            "approve 3 requests",
            "deny 7 RSC",
        ] {
            assert_eq!(
                broker.handle_reply(&alice(), text, now()).await,
                ReplyOutcome::Passthrough,
                "{text}"
            );
        }
        assert_eq!(broker.outstanding(), 1);
    }

    #[tokio::test]
    async fn tools_without_a_derivable_target_are_refused_not_approved_blind() {
        let (rt, broker) = mk(two_allowed());
        for (tool, input) in [
            (
                "apply_patch",
                serde_json::json!({"patch": "*** Begin Patch"}),
            ),
            ("Write", serde_json::json!({"content": "no path"})),
            ("Edit", serde_json::json!({"file_path": 5})),
            ("mcp__x__do", serde_json::json!({"a": 1})),
        ] {
            let (id, _rx) = rt
                .request(
                    ApprovalSource::ForegroundTurn {
                        conversation_id: "c".into(),
                    },
                    tool.into(),
                    input,
                    ToolRisk::Standard,
                    None,
                    None,
                )
                .await;
            assert_eq!(
                broker
                    .offer(&id.unwrap(), &alice(), now())
                    .await
                    .unwrap_err(),
                OfferError::NoSummary,
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn english_never_counts_toward_lockout_and_codes_are_consumed_independent_of_liveness() {
        let (rt, broker) = mk(two_allowed().with_max_failures(2));
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        // Prose in the old command shape: Ordinary, passes through, no lockout.
        for _ in 0..10 {
            assert_eq!(
                broker
                    .handle_reply(&alice(), "approve 3 requests", now())
                    .await,
                ReplyOutcome::Passthrough
            );
        }
        // A code-shaped token is suppressed whether it is live or not: the two
        // replies are indistinguishable, so there is no liveness oracle.
        let live = code_in(&c.prompt);
        let live_code = live.split_once(' ').unwrap().1;
        let dead_code = "RSC-AAAAAAAA";
        assert_ne!(live_code, dead_code);
        let a = broker
            .handle_reply(&alice(), &format!("note {dead_code} here"), now())
            .await;
        let b = broker
            .handle_reply(&alice(), &format!("note {live_code} here"), now())
            .await;
        assert_eq!(a, b);
        assert_eq!(a, ReplyOutcome::Ignored(IgnoreReason::Malformed));
        // Case does not hide it, and neither does being a different sender.
        assert_eq!(
            broker
                .handle_reply(&bob(), &dead_code.to_lowercase(), now())
                .await,
            ReplyOutcome::Ignored(IgnoreReason::Malformed)
        );
        // The exposed live code was retired; the request itself is untouched.
        assert_eq!(broker.outstanding(), 0);
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn an_unauthentic_origin_exposing_a_live_code_retires_it_without_acting() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let both = code_in(&c.prompt);
        broker.retire_exposed_codes(&alice(), &format!("fwd: {both}"), now());
        assert_eq!(broker.outstanding(), 0);
        assert!(still_pending(&rt, &id).await);
        // Another identity's exposure never retires Alice's challenge.
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        broker.retire_exposed_codes(&bob(), &format!("fwd: {}", code_in(&c.prompt)), now());
        assert_eq!(broker.outstanding(), 1);
    }

    #[tokio::test]
    async fn mismatches_against_an_expired_handle_are_not_charged() {
        let t0 = now();
        let (rt, broker) = mk(two_allowed()
            .with_ttl(Duration::from_secs(60))
            .with_max_failures(2));
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), t0).await.unwrap();
        let handle = code_in(&c.prompt).split_once(' ').unwrap().0.to_owned();
        let later = t0 + Duration::from_secs(61);
        // The challenge has expired: wrong codes against its handle are stale.
        for _ in 0..5 {
            assert_eq!(
                broker
                    .handle_reply(&alice(), &format!("!approve {handle} RSC-AAAAAAAA"), later)
                    .await,
                ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
            );
        }
        // A fresh challenge is still answerable: no lockout accrued.
        let fresh = broker.offer(&id, &alice(), later).await.unwrap();
        let out = broker
            .handle_reply(
                &alice(),
                &format!("!approve {}", code_in(&fresh.prompt)),
                later,
            )
            .await;
        assert!(matches!(out, ReplyOutcome::Decided(_)), "{out:?}");
    }

    #[tokio::test]
    async fn a_name_that_starts_after_the_display_cut_is_refused() {
        let (rt, broker) = mk(two_allowed());
        let path = format!("{}name.rs", "/".repeat(SUMMARY_MAX_CHARS + 5));
        let (id, _rx) = rt
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                "Write".into(),
                serde_json::json!({"file_path": path}),
                ToolRisk::Standard,
                None,
                None,
            )
            .await;
        assert_eq!(
            broker
                .offer(&id.unwrap(), &alice(), now())
                .await
                .unwrap_err(),
            OfferError::NoSummary
        );
    }

    #[tokio::test]
    async fn stale_or_foreign_handles_never_count_toward_lockout() {
        let (rt, broker) = mk(two_allowed().with_max_failures(2));
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let both = code_in(&c.prompt);
        let (h, code) = both.split_once(' ').unwrap();
        // Many exact replies to handles that do not exist (retired/stale): fixed
        // answer, no charge.
        for n in 100..110 {
            assert_eq!(
                broker
                    .handle_reply(&alice(), &format!("!approve {n} {code}"), now())
                    .await,
                ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
            );
        }
        // Bob replying to Alice's handle is not charged to either of them.
        for _ in 0..5 {
            assert_eq!(
                broker
                    .handle_reply(&bob(), &format!("!approve {h} {code}"), now())
                    .await,
                ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
            );
        }
        // Alice still works: she was never locked out.
        let out = broker
            .handle_reply(&alice(), &format!("!approve {h} {code}"), now())
            .await;
        assert!(matches!(out, ReplyOutcome::Decided(_)), "{out:?}");
    }

    #[tokio::test]
    async fn a_target_that_displays_as_nothing_is_refused() {
        let (rt, broker) = mk(two_allowed());
        for path in ["\n/etc/shadow", "<>&@", "\u{200b}", "  \n  "] {
            let (id, _rx) = rt
                .request(
                    ApprovalSource::ForegroundTurn {
                        conversation_id: "c".into(),
                    },
                    "Write".into(),
                    serde_json::json!({"file_path": path}),
                    ToolRisk::Standard,
                    None,
                    None,
                )
                .await;
            assert_eq!(
                broker
                    .offer(&id.unwrap(), &alice(), now())
                    .await
                    .unwrap_err(),
                OfferError::NoSummary,
                "{path:?}"
            );
        }
    }

    #[tokio::test]
    async fn another_senders_text_with_the_code_is_suppressed_but_does_not_retire_it() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let code = code_in(&c.prompt);
        assert_eq!(
            broker
                .handle_reply(&bob(), &format!("lol {code}"), now())
                .await,
            ReplyOutcome::Ignored(IgnoreReason::Malformed)
        );
        assert_eq!(broker.outstanding(), 1);
    }

    #[tokio::test]
    async fn prompt_carries_a_bounded_safe_summary_and_blind_offers_are_refused() {
        let (rt, broker) = mk(two_allowed());
        let nasty = format!("/w/`x`<@U1>&{}", "a".repeat(500));
        let (id, _rx) = rt
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                "Write".into(),
                serde_json::json!({"file_path": nasty}),
                ToolRisk::Standard,
                None,
                None,
            )
            .await;
        let c = broker.offer(&id.unwrap(), &alice(), now()).await.unwrap();
        assert!(c.prompt.chars().count() < 400, "{}", c.prompt);
        assert!(!c.prompt.contains(['<', '>', '&', '@']));
        assert_eq!(c.prompt.matches('`').count(), 8); // tool, summary, two replies
        let (blind, _rx2) = rt
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                "Write".into(),
                serde_json::json!({"file_path": "  "}),
                ToolRisk::Standard,
                None,
                None,
            )
            .await;
        assert_eq!(
            broker
                .offer(&blind.unwrap(), &alice(), now())
                .await
                .unwrap_err(),
            OfferError::NoSummary
        );
    }

    #[tokio::test]
    async fn outstanding_challenges_are_capped_globally_and_per_recipient() {
        let (rt, broker) = mk(two_allowed().with_caps(3, 2));
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(pend(&rt, "Write", ToolRisk::Standard).await.0);
        }
        broker.offer(&ids[0], &alice(), now()).await.unwrap();
        broker.offer(&ids[1], &alice(), now()).await.unwrap();
        assert_eq!(
            broker.offer(&ids[2], &alice(), now()).await.unwrap_err(),
            OfferError::TooManyOutstanding
        );
        broker.offer(&ids[2], &bob(), now()).await.unwrap();
        assert_eq!(
            broker.offer(&ids[3], &bob(), now()).await.unwrap_err(),
            OfferError::TooManyOutstanding
        );
        // Re-offering a held request replaces rather than adds.
        broker.offer(&ids[0], &alice(), now()).await.unwrap();
        assert_eq!(broker.outstanding(), 3);
    }

    #[tokio::test]
    async fn challenges_retire_when_the_runtime_resolves_or_cancels() {
        let (rt, broker) = mk(two_allowed());
        let broker = Arc::new(broker);
        let _task = broker.spawn_retirement();
        let (a, _ra) = pend(&rt, "Write", ToolRisk::Standard).await;
        let (b, _rb) = pend(&rt, "Edit", ToolRisk::Standard).await;
        broker.offer(&a, &alice(), now()).await.unwrap();
        broker.offer(&b, &alice(), now()).await.unwrap();
        rt.resolve(&a, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await;
        rt.cancel_all(crate::domain::services::approval_runtime::CancelReason::SourceAborted)
            .await;
        for _ in 0..50 {
            if broker.outstanding() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(broker.outstanding(), 0);
    }

    #[tokio::test]
    async fn retirement_workers_end_with_their_broker_and_never_pin_it() {
        let rt = ApprovalRuntime::new(64, Arc::new(NoPersist));
        let mut tasks = Vec::new();
        let mut weaks = Vec::new();
        for _ in 0..20 {
            let broker = Arc::new(ChannelApprovalBroker::new(rt.clone(), two_allowed()));
            weaks.push(Arc::downgrade(&broker));
            tasks.push(broker.spawn_retirement());
        }
        // Every broker is gone; the shared runtime lives on and emits nothing.
        assert!(weaks.iter().all(|w| w.upgrade().is_none()));
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("worker ended without a runtime event")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_refused_offer_keeps_the_old_recipients_challenge() {
        let (rt, broker) = mk(two_allowed().with_caps(8, 1));
        let (a, _ra) = pend(&rt, "Write", ToolRisk::Standard).await;
        let (b, _rb) = pend(&rt, "Edit", ToolRisk::Standard).await;
        let held = broker.offer(&a, &alice(), now()).await.unwrap();
        broker.offer(&b, &bob(), now()).await.unwrap();
        // Moving `a` to Bob would exceed Bob's cap: refused, Alice keeps hers.
        assert_eq!(
            broker.offer(&a, &bob(), now()).await.unwrap_err(),
            OfferError::TooManyOutstanding
        );
        assert!(matches!(
            broker
                .handle_reply(
                    &alice(),
                    &format!("!approve {}", code_in(&held.prompt)),
                    now()
                )
                .await,
            ReplyOutcome::Decided(_)
        ));
    }

    #[tokio::test]
    async fn expired_challenges_are_pruned_so_they_stop_counting_against_caps() {
        let t0 = now();
        let (rt, broker) = mk(two_allowed()
            .with_ttl(Duration::from_secs(60))
            .with_caps(1, 1));
        let (a, _ra) = pend(&rt, "Write", ToolRisk::Standard).await;
        let (b, _rb) = pend(&rt, "Edit", ToolRisk::Standard).await;
        broker.offer(&a, &alice(), t0).await.unwrap();
        assert_eq!(
            broker.offer(&b, &alice(), t0).await.unwrap_err(),
            OfferError::TooManyOutstanding
        );
        broker
            .offer(&b, &alice(), t0 + Duration::from_secs(61))
            .await
            .unwrap();
        assert_eq!(broker.outstanding(), 1);
    }

    #[tokio::test]
    async fn a_code_with_the_wrong_handle_resolves_nothing() {
        let (rt, broker) = mk(two_allowed());
        let (a, _ra) = pend(&rt, "Write", ToolRisk::Standard).await;
        let (b, _rb) = pend(&rt, "Edit", ToolRisk::Standard).await;
        let ca = broker.offer(&a, &alice(), now()).await.unwrap();
        let cb = broker.offer(&b, &alice(), now()).await.unwrap();
        let (_, code_a) = code_in(&ca.prompt)
            .split_once(' ')
            .map(|(h, c)| (h.to_owned(), c.to_owned()))
            .unwrap();
        let (hb, _) = code_in(&cb.prompt)
            .split_once(' ')
            .map(|(h, c)| (h.to_owned(), c.to_owned()))
            .unwrap();
        assert_eq!(
            broker
                .handle_reply(&alice(), &format!("!approve {hb} {code_a}"), now())
                .await,
            ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
        );
        assert!(still_pending(&rt, &a).await && still_pending(&rt, &b).await);
    }

    #[tokio::test]
    async fn sender_consent_cards_cannot_be_offered() {
        let (rt, broker) = mk(two_allowed());
        let peer =
            crate::domain::models::peer_identity::PeerId::from_public_key(&[7u8; 32]).unwrap();
        let (id, _rx) = rt
            .request(
                ApprovalSource::RemotePeer {
                    conversation_id: "c".into(),
                    peer_id: peer,
                    principal: None,
                },
                "a2a/sender-consent".into(),
                serde_json::json!({}),
                ToolRisk::Standard,
                None,
                None,
            )
            .await;
        assert_eq!(
            broker
                .offer(&id.expect("pending"), &alice(), now())
                .await
                .unwrap_err(),
            OfferError::NotPending
        );
    }

    #[test]
    fn policy_refuses_non_remote_channels_and_blank_senders() {
        assert_eq!(
            ChannelApprovalPolicy::new(vec![ChannelIdentity::new(ChannelKind::Terminal, "x")])
                .unwrap_err(),
            PolicyError::NotARemoteChannel
        );
        assert_eq!(
            ChannelApprovalPolicy::new(vec![ChannelIdentity::new(ChannelKind::Slack, " ")])
                .unwrap_err(),
            PolicyError::EmptySender
        );
    }

    #[test]
    fn minted_codes_use_the_alphabet_and_differ() {
        let a = mint_code();
        let b = mint_code();
        assert!(a.iter().all(|c| CODE_ALPHABET.contains(c)));
        assert_ne!(a, b);
    }
}
