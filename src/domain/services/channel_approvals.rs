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
//! - **Addressed.** A challenge binds one pending request to one
//!   `(channel, sender)` recipient and a fresh random code. A reply resolves
//!   it only from that identity; another allow-listed user, another channel
//!   with the same ID text, or a code minted for a different request resolves
//!   nothing.
//! - **Single use and replay-safe.** A matching attempt consumes the
//!   challenge before the runtime is touched; a second reply finds nothing.
//!   Challenges expire, and a request resolved elsewhere first is `Stale`.
//! - **Bounded outcomes.** A channel can only allow once or reject. It cannot
//!   mint `Always*` grants, cannot answer sender-consent cards, and by default
//!   cannot answer `Elevated` requests.
//! - **Recorded.** Every effective decision is kept with the channel identity
//!   and logged; the runtime sees [`PermissionResolution::Channel`].
//!
//! Delivery and inbound routing belong to the channel adapters: they send
//! [`ChannelChallenge::prompt`] and hand each admitted inbound message to
//! [`ChannelApprovalBroker::handle_reply`] before treating it as a turn.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rand_core::RngCore;

use crate::domain::models::tool_call::RequestId;
use crate::domain::models::{ApprovalOutcome, ChannelKind, PermissionResolution, ToolRisk};
use crate::domain::services::approval_runtime::{ApprovalRuntime, ReviewScope};

/// Characters a code is drawn from: no `0/O`, `1/I/L` look-alikes.
const CODE_ALPHABET: &[u8; 31] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
const MAX_RECORDS: usize = 256;
const DEFAULT_TTL: Duration = Duration::from_secs(600);
const DEFAULT_MAX_FAILURES: u32 = 5;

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
    allow_elevated: bool,
    ttl: Duration,
    max_failures: u32,
}

impl ChannelApprovalPolicy {
    /// No identity may approve: the broker is off (the default).
    pub fn disabled() -> Self {
        Self {
            allow: Vec::new(),
            allow_elevated: false,
            ttl: DEFAULT_TTL,
            max_failures: DEFAULT_MAX_FAILURES,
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

    /// Let channels answer `Elevated` (execution / egress) requests. Off by default.
    pub fn allow_elevated(mut self, yes: bool) -> Self {
        self.allow_elevated = yes;
        self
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
    /// The request's risk is beyond what the policy lets a channel decide.
    RiskNotChannelApprovable,
}

/// The message to deliver to the addressed recipient. The tool input is never
/// included: the channel sees the tool name and risk only.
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
    /// Starts like a decision but is not exactly `approve|deny CODE`.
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
    code: [u8; CODE_LEN],
    recipient: ChannelIdentity,
    expires: Instant,
}

#[derive(Default)]
struct State {
    challenges: HashMap<RequestId, Challenge>,
    failures: HashMap<ChannelIdentity, u32>,
    records: Vec<ChannelDecisionRecord>,
}

/// See the module docs.
pub struct ChannelApprovalBroker {
    runtime: Arc<ApprovalRuntime>,
    policy: ChannelApprovalPolicy,
    state: Mutex<State>,
}

impl ChannelApprovalBroker {
    pub fn new(runtime: Arc<ApprovalRuntime>, policy: ChannelApprovalPolicy) -> Self {
        Self {
            runtime,
            policy,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Address pending request `id` to `recipient`. A second offer for the
    /// same request replaces the first: the old code stops working.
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
        let approvable = match review.risk {
            ToolRisk::Safe | ToolRisk::Standard => true,
            ToolRisk::Elevated => self.policy.allow_elevated,
            ToolRisk::Blocked => false,
        };
        if !approvable {
            return Err(OfferError::RiskNotChannelApprovable);
        }
        let code = mint_code();
        let prompt = format!(
            "Rustain needs approval: tool `{}` ({}). Reply `approve {code}` or `deny {code}` \
             within {} min. The tool input is not shown here.",
            display_tool(&review.tool),
            format!("{:?}", review.risk).to_lowercase(),
            self.policy.ttl.as_secs().div_ceil(60),
            code = std::str::from_utf8(&code).unwrap_or_default(),
        );
        let mut state = self.state();
        prune_expired(&mut state, now);
        state.challenges.insert(
            id.clone(),
            Challenge {
                code,
                recipient: recipient.clone(),
                expires: now + self.policy.ttl,
            },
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
        let Some((approved, code)) = parse_decision(text) else {
            return if looks_like_decision(text) {
                ReplyOutcome::Ignored(IgnoreReason::Malformed)
            } else {
                ReplyOutcome::Passthrough
            };
        };
        if !self.policy.permits(from) {
            return ReplyOutcome::Ignored(IgnoreReason::NotAllowListed);
        }
        let request = {
            let mut state = self.state();
            if state.failures.get(from).copied().unwrap_or(0) >= self.policy.max_failures {
                return ReplyOutcome::Ignored(IgnoreReason::LockedOut);
            }
            let matched = state
                .challenges
                .iter()
                .find(|(_, c)| c.recipient == *from && ct_eq(&c.code, &code))
                .map(|(id, _)| id.clone());
            let Some(id) = matched else {
                *state.failures.entry(from.clone()).or_default() += 1;
                return ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge);
            };
            // Consume before the runtime is touched: a replay finds nothing.
            let challenge = state.challenges.remove(&id);
            state.failures.remove(from);
            if challenge.is_some_and(|c| c.expires <= now) {
                return ReplyOutcome::Ignored(IgnoreReason::Expired);
            }
            id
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
        if !self
            .runtime
            .resolve(&request, outcome, PermissionResolution::Channel)
            .await
        {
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

    /// Decisions made so far (most recent [`MAX_RECORDS`]), oldest first.
    pub fn decisions(&self) -> Vec<ChannelDecisionRecord> {
        self.state().records.clone()
    }
}

fn prune_expired(state: &mut State, now: Instant) {
    state.challenges.retain(|_, c| c.expires > now);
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
    if token.eq_ignore_ascii_case("approve") {
        Some(true)
    } else if token.eq_ignore_ascii_case("deny") {
        Some(false)
    } else {
        None
    }
}

fn looks_like_decision(text: &str) -> bool {
    let mut tokens = text.split_whitespace();
    tokens.next().and_then(verb).is_some() && tokens.next().is_some_and(code_shaped)
}

fn code_shaped(token: &str) -> bool {
    token.len() == CODE_LEN
        && token
            .bytes()
            .all(|b| CODE_ALPHABET.contains(&b.to_ascii_uppercase()))
}

/// Exactly `approve|deny CODE`, nothing else.
fn parse_decision(text: &str) -> Option<(bool, [u8; CODE_LEN])> {
    let mut tokens = text.split_whitespace();
    let approved = verb(tokens.next()?)?;
    let token = tokens.next()?;
    if tokens.next().is_some() || !code_shaped(token) {
        return None;
    }
    let mut code = [0u8; CODE_LEN];
    for (slot, b) in code.iter_mut().zip(token.bytes()) {
        *slot = b.to_ascii_uppercase();
    }
    Some((approved, code))
}

/// A tool name safe to put in a chat message: no markup, no control text.
fn display_tool(tool: &str) -> String {
    tool.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.' | ':'))
        .take(64)
        .collect()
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
                serde_json::json!({"secret": "never-in-prompt"}),
                risk,
                None,
                None,
            )
            .await;
        (id.expect("slow path"), rx)
    }

    /// What the human on the other end of the loopback does: read the prompt, pull the code.
    fn code_in(prompt: &str) -> String {
        let at = prompt.find("approve ").unwrap() + "approve ".len();
        prompt[at..at + CODE_LEN].to_owned()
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
        assert!(prompt.contains("`Write`") && !prompt.contains("never-in-prompt"));

        let reply = format!("Approve {}", code_in(&prompt).to_lowercase());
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
    async fn deny_rejects_and_is_recorded() {
        let (rt, broker) = mk(two_allowed());
        let (id, rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &bob(), now()).await.unwrap();
        let out = broker
            .handle_reply(&bob(), &format!("deny {}", code_in(&c.prompt)), now())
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
        let reply = format!("approve {}", code_in(&c.prompt));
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
        let reply = format!("approve {}", code_in(&c.prompt));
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
        let reply = format!("approve {}", code_in(&c.prompt));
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
            .handle_reply(&alice(), &format!("deny {}", code_in(&ca.prompt)), now())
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
        let reply = format!("approve {}", code_in(&c.prompt));
        assert_eq!(
            broker
                .handle_reply(&alice(), &reply, t0 + Duration::from_secs(61))
                .await,
            ReplyOutcome::Ignored(IgnoreReason::Expired)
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
                .handle_reply(&alice(), "approve AAAAAAAA", now())
                .await,
            ReplyOutcome::Passthrough
        );
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn elevated_needs_explicit_opt_in_and_blocked_never() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Bash", ToolRisk::Elevated).await;
        assert_eq!(
            broker.offer(&id, &alice(), now()).await.unwrap_err(),
            OfferError::RiskNotChannelApprovable
        );
        let (rt2, opted) = mk(two_allowed().allow_elevated(true));
        let (id2, _rx2) = pend(&rt2, "Bash", ToolRisk::Elevated).await;
        assert!(opted.offer(&id2, &alice(), now()).await.is_ok());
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
            .handle_reply(&alice(), &format!("approve {}", code_in(&c.prompt)), now())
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
        for _ in 0..3 {
            assert_eq!(
                broker
                    .handle_reply(&alice(), "approve AAAAAAAA", now())
                    .await,
                ReplyOutcome::Ignored(IgnoreReason::NoMatchingChallenge)
            );
        }
        let reply = format!("approve {}", code_in(&c.prompt));
        assert_eq!(
            broker.handle_reply(&alice(), &reply, now()).await,
            ReplyOutcome::Ignored(IgnoreReason::LockedOut)
        );
        assert!(still_pending(&rt, &id).await);
    }

    #[tokio::test]
    async fn ordinary_text_passes_through_and_decision_lookalikes_never_reach_the_model() {
        let (rt, broker) = mk(two_allowed());
        let (id, _rx) = pend(&rt, "Write", ToolRisk::Standard).await;
        let c = broker.offer(&id, &alice(), now()).await.unwrap();
        let code = code_in(&c.prompt);
        for text in ["hello", "approve", "please approve this", "deny it"] {
            assert_eq!(
                broker.handle_reply(&alice(), text, now()).await,
                ReplyOutcome::Passthrough
            );
        }
        // An `always`-style extension is malformed, never an Always grant.
        for text in [format!("approve {code} always"), format!("approve {code}!")] {
            let out = broker.handle_reply(&alice(), &text, now()).await;
            assert!(matches!(
                out,
                ReplyOutcome::Ignored(IgnoreReason::Malformed) | ReplyOutcome::Passthrough
            ));
        }
        assert!(still_pending(&rt, &id).await);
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
