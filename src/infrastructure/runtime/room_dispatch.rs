//! The request boundary of a shared room (Story 28.6, AD-2808): one decision before a provider
//! request leaves this host, and one settlement after it.
//!
//! Two questions are asked at dispatch. *Can this session afford this request?* The own account
//! of the session's membership reserves the worst case of the request on the route that will
//! serve it, durably, or refuses it; the answer is the same for direct work and for work a room
//! set going. *Is this a room-triggered step the room still permits?* A step a naming or a held
//! item set going is refused when the room's budget is reached; work the operator asked for is
//! not. A refusal is shown to the operator; a request that was never admitted has no receipt and
//! sends nothing to the provider. A session in no room, or in a room whose profile does not
//! count spend, passes untouched.
//!
//! The scope is carried by a task-local, set by the code that knows the cause of the work
//! ([`scoped`]) and read at the one place a stream is opened ([`open`]). A task a turn spawns
//! must be handed the scope by value ([`current`]); a task-local does not cross a spawn.
//!
//! The reservation is settled with what the stream measured. A stream that ends without usage,
//! is dropped, or fails to open is charged its whole reservation: unknown usage never frees
//! headroom. Each settlement is followed by a signed cumulative report.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::Stream;
use futures::stream::BoxStream;

use crate::adapters::shared_room::{
    Dimension, EntryHash, RoomAccount, RoomGate, RoomHost, RoomId, RoomReservation, SpendError,
};
use crate::domain::errors::ProviderError;
use crate::domain::models::usage::{TokenUsage, UsageInfo};
use crate::domain::models::{CompletionOptions, Message, StreamChunk, TurnOrigin};
use crate::domain::ports::StreamingProvider;
use crate::infrastructure::runtime::failover::estimated_request_tokens;

/// What set a piece of work going.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomWork {
    /// The operator asked for it. Own limit applies; the room's stop does not.
    Operator,
    /// A naming (the chat entry) woke the agent.
    Named(EntryHash),
    /// The agent continues an item it holds; the entry is the contribution or send-back that
    /// woke it.
    HeldItem(EntryHash),
    /// A turn of any other origin (cron, a channel, a peer): not the operator's own, so
    /// missing provenance is never taken for direct work.
    Unattributed,
}

/// Why no request was sent. Each variant is one fixed sentence; none carries text from a
/// provider, a prompt or a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomStop {
    /// The request does not fit what is left of the own limit.
    OwnLimit(Dimension),
    /// A money limit meets a route without a usable price.
    Unpriced,
    /// The room's budget is reached and the work is not the operator's own.
    RoomStopped,
    /// The account could not be opened or the reservation made durable.
    Unavailable,
    /// An external agent makes its own model calls: none of its spend can be counted, and the
    /// room's budget and this member's limit cannot be kept.
    ExternalAgent,
}

impl RoomStop {
    /// A toast is half a 120-column pane: each sentence fits one, whole (52 cells after the
    /// severity word), so the refusal reads in full where the operator looks.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::OwnLimit(_) => "Your room limit is reached; nothing was sent.",
            Self::Unpriced => "Money limit set, model unpriced; nothing was sent.",
            Self::RoomStopped => "The room budget is reached; nothing was sent.",
            Self::Unavailable => "Room spend could not be checked; nothing was sent.",
            Self::ExternalAgent => "An external agent cannot be metered; not started.",
        }
    }
}

/// One session's gate into its room.
pub struct RoomDispatch {
    host: Arc<RoomHost>,
    session: String,
}

/// An admitted request: its reservation, and what to do once it settles.
#[must_use = "an unsettled grant is charged in full when dropped"]
pub struct RoomGrant {
    reservation: Option<RoomReservation>,
    host: Arc<RoomHost>,
    room: RoomId,
    account: Arc<RoomAccount>,
}

impl RoomDispatch {
    #[must_use]
    pub fn new(host: Arc<RoomHost>, session: String) -> Arc<Self> {
        Arc::new(Self { host, session })
    }

    /// Admit one request of `work` on the serving route (`provider`, `model`): at most
    /// `input_ceiling` prompt tokens and `max_output` completion tokens. `Ok(None)`: the
    /// session is outside any metered room and nothing is reserved. Blocking work (the journal's
    /// `fsync`) runs off the async threads.
    ///
    /// # Errors
    ///
    /// The [`RoomStop`] that says why the request must not be sent. Nothing was reserved.
    pub async fn admit(
        &self,
        work: &RoomWork,
        provider: &str,
        model: &str,
        input_ceiling: u64,
        max_output: u64,
    ) -> Result<Option<RoomGrant>, RoomStop> {
        let host = Arc::clone(&self.host);
        let session = self.session.clone();
        let direct = matches!(work, RoomWork::Operator);
        let (provider, model) = (provider.to_owned(), model.to_owned());
        let (send, receive) = tokio::sync::oneshot::channel();
        // A turn cancelled while this waits drops the future, not the worker: the worker
        // still reserves. What it reserved for nobody is given back, never charged.
        let mut waiting = Waiting(receive);
        drop(tokio::task::spawn_blocking(move || {
            let admitted = (|| {
                let gate = match host.room_gate(&session) {
                    Ok(Some(gate)) => gate,
                    Ok(None) => return Ok(None),
                    Err(_) => return Err(RoomStop::Unavailable),
                };
                let RoomGate {
                    room,
                    account,
                    stopped,
                } = gate;
                // The room's stop is judged under the same look at the record as the
                // reservation: a step the room set going does not start in a room that has
                // stopped.
                if stopped && !direct {
                    return Err(RoomStop::RoomStopped);
                }
                let reservation = account
                    .reserve(&provider, &model, input_ceiling, max_output)
                    .map_err(|error| match error {
                        SpendError::Over { dimension } => RoomStop::OwnLimit(dimension),
                        SpendError::Unpriced => RoomStop::Unpriced,
                        SpendError::Journal | SpendError::Corrupt => RoomStop::Unavailable,
                    })?;
                Ok(Some(RoomGrant {
                    reservation: Some(reservation),
                    host,
                    room,
                    account,
                }))
            })();
            if let Err(Ok(Some(grant))) = send.send(admitted) {
                grant.release();
            }
        }));
        (&mut waiting.0).await.map_err(|_| RoomStop::Unavailable)?
    }

    /// Admit an external agent's launch. Its model calls are made by another program and never
    /// pass this gate, so a metered room (it always has a budget) cannot count them: the launch
    /// is refused. `Ok` for a session outside a metered room. Blocking work runs off the async
    /// threads.
    ///
    /// # Errors
    ///
    /// [`RoomStop::ExternalAgent`], or [`RoomStop::Unavailable`] when the room cannot be read.
    pub async fn admit_external(&self) -> Result<(), RoomStop> {
        let host = Arc::clone(&self.host);
        let session = self.session.clone();
        tokio::task::spawn_blocking(move || match host.room_gate(&session) {
            Ok(Some(_)) => Err(RoomStop::ExternalAgent),
            Ok(None) => Ok(()),
            Err(_) => Err(RoomStop::Unavailable),
        })
        .await
        .map_err(|_| RoomStop::Unavailable)?
    }
}

/// The answer of a worker that may outlive its asker. When the asker goes away, an answer
/// already sent is taken back and its grant given back unspent.
struct Waiting(tokio::sync::oneshot::Receiver<Result<Option<RoomGrant>, RoomStop>>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.close();
        if let Ok(Ok(Some(grant))) = self.0.try_recv() {
            grant.release();
        }
    }
}

impl RoomGrant {
    /// Give the request back: another gate refused it before any endpoint saw it, so nothing
    /// is spent.
    pub fn release(mut self) {
        if let Some(reservation) = self.reservation.take() {
            let _ = reservation.release();
        }
    }

    /// Settle with what the operation measured (`Some`), or in full (`None`), then publish the
    /// new cumulative total. A settlement that cannot be journalled keeps its reservation held.
    pub fn settle(mut self, measured: Option<&TokenUsage>) {
        self.settle_inner(measured);
    }

    fn settle_inner(&mut self, measured: Option<&TokenUsage>) {
        let Some(reservation) = self.reservation.take() else {
            return;
        };
        if reservation.settle(measured).is_err() {
            return;
        }
        let (host, room, account) = (Arc::clone(&self.host), self.room, Arc::clone(&self.account));
        let publish = move || {
            // A room that refuses the report leaves the total unpublished: the next
            // settlement, or the next start, writes it.
            let _ = host.publish_spend(&room, &account);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                drop(runtime.spawn_blocking(publish));
            }
            Err(_) => publish(),
        }
    }
}

impl Drop for RoomGrant {
    fn drop(&mut self) {
        self.settle_inner(None);
    }
}

/// The cause and the gate of the work being done.
#[derive(Clone)]
pub struct RoomScope {
    pub dispatch: Arc<RoomDispatch>,
    pub work: RoomWork,
}

tokio::task_local! {
    static SCOPE: RoomScope;
}

/// Run `work` with `scope` in force: every request it opens is admitted against the room.
/// `None` runs it as it is (an enclosing scope stays).
pub async fn scoped<F: Future>(scope: Option<RoomScope>, work: F) -> F::Output {
    match scope {
        Some(scope) => SCOPE.scope(scope, work).await,
        None => work.await,
    }
}

tokio::task_local! {
    static CAUSE: RoomWork;
}

/// Run `work` knowing what set it going. The code that starts a turn from a room (it has the
/// naming) says so here; the place that spawns the turn reads it with [`scope_for`].
pub async fn with_cause<F: Future>(cause: RoomWork, work: F) -> F::Output {
    CAUSE.scope(cause, work).await
}

/// The scope of a turn that is about to be spawned for conversation `session` with `origin`:
/// the scope already in force, else the bound host's gate with the cause that was declared
/// ([`with_cause`]) or, failing that, the origin's own. `None` while the daemon holds no rooms
/// (`host` is `None`).
#[must_use]
pub fn scope_for(
    host: Option<Arc<RoomHost>>,
    session: &str,
    origin: &TurnOrigin,
) -> Option<RoomScope> {
    if let Some(scope) = current() {
        return Some(scope);
    }
    let host = host?;
    let work = CAUSE.try_with(Clone::clone).unwrap_or(match origin {
        TurnOrigin::Interactive => RoomWork::Operator,
        _ => RoomWork::Unattributed,
    });
    Some(RoomScope {
        dispatch: RoomDispatch::new(host, session.to_owned()),
        work,
    })
}

/// The scope in force here, to hand to a task that is spawned.
#[must_use]
pub fn current() -> Option<RoomScope> {
    SCOPE.try_with(Clone::clone).ok()
}

/// Open a completion on `provider` under the scope in force. Without one this is exactly
/// `provider.stream_completion`. With one the request is admitted first, and what the stream
/// measured settles it when the stream ends; a stream that does not end normally, or never
/// opens, is charged in full.
///
/// # Errors
///
/// The provider's own error, or a body-free [`ProviderError::RoomRefused`] with the sentence of the
/// [`RoomStop`] when the request was not admitted: nothing reached the provider then.
pub async fn open(
    provider: &dyn StreamingProvider,
    messages: Vec<Message>,
    options: CompletionOptions,
) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
    let Some(scope) = current() else {
        return provider.stream_completion(messages, options).await;
    };
    let ceiling = (estimated_request_tokens(&messages, &options) as u64).saturating_mul(3);
    let grant = scope
        .dispatch
        .admit(
            &scope.work,
            &serving_id(provider),
            &options.model,
            ceiling,
            u64::from(options.max_tokens),
        )
        .await
        .map_err(|stop| ProviderError::RoomRefused(stop.words()))?;
    let Some(grant) = grant else {
        return provider.stream_completion(messages, options).await;
    };
    match provider.stream_completion(messages, options).await {
        Ok(inner) => Ok(Box::pin(Settling {
            inner,
            grant: Some(grant),
            usage: Usage::default(),
        })),
        Err(error) => {
            // An admitted operation whose open failed: its usage is unknown, never zero.
            grant.settle(None);
            Err(error)
        }
    }
}

/// The id the request is priced under: the entry that serves it. A router answers for the
/// delegate it would use, never for its own identity (`router`), which no price is keyed by.
#[must_use]
pub fn serving_id(provider: &dyn StreamingProvider) -> String {
    provider
        .delegate(None)
        .map_or_else(|| provider.provider_id(), |served| served.provider_id())
}

/// What a stream proved of its own usage, as a receipt reads it.
#[derive(Default)]
struct Usage {
    current: Option<UsageInfo>,
    prior: Option<UsageInfo>,
    /// An abandoned internal retry spent usage that cannot be attributed.
    unproved: bool,
}

fn sum(a: &UsageInfo, b: &UsageInfo) -> UsageInfo {
    let add = |x: Option<u32>, y: Option<u32>| match (x, y) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or(0).saturating_add(y.unwrap_or(0))),
    };
    UsageInfo {
        input_tokens: a.input_tokens.saturating_add(b.input_tokens),
        output_tokens: a.output_tokens.saturating_add(b.output_tokens),
        cache_creation_input_tokens: add(
            a.cache_creation_input_tokens,
            b.cache_creation_input_tokens,
        ),
        cache_read_input_tokens: add(a.cache_read_input_tokens, b.cache_read_input_tokens),
        reasoning_tokens: add(a.reasoning_tokens, b.reasoning_tokens),
        counters_observed: true,
    }
}

impl Usage {
    fn observe(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::Usage { usage, .. } => self.current = Some(usage.clone()),
            StreamChunk::AccountingUsage { usage } if usage.counters_observed => {
                self.current = Some(usage.clone());
            }
            StreamChunk::AccountingRetry { usage } => match usage {
                Some(previous) if previous.counters_observed => {
                    self.prior = Some(match self.prior.take() {
                        None => previous.clone(),
                        Some(total) => sum(&total, previous),
                    });
                    self.current = None;
                }
                _ => self.unproved = true,
            },
            _ => {}
        }
    }

    /// The measured usage, only when every counter of the operation is proved.
    fn measured(&self) -> Option<TokenUsage> {
        if self.unproved {
            return None;
        }
        let total = match (&self.prior, &self.current) {
            (Some(prior), Some(current)) => sum(prior, current),
            (Some(prior), None) => prior.clone(),
            (None, Some(current)) => current.clone(),
            (None, None) => return None,
        };
        total
            .counters_observed
            .then(|| TokenUsage::from_usage(&total, 0))
    }
}

/// A provider stream that settles its grant when it ends, and charges it in full when it is
/// dropped before that.
struct Settling {
    inner: BoxStream<'static, StreamChunk>,
    grant: Option<RoomGrant>,
    usage: Usage,
}

impl Stream for Settling {
    type Item = StreamChunk;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamChunk>> {
        let this = &mut *self;
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(chunk)) => {
                this.usage.observe(&chunk);
                Poll::Ready(Some(chunk))
            }
            Poll::Ready(None) => {
                if let Some(grant) = this.grant.take() {
                    grant.settle(this.usage.measured().as_ref());
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
#[path = "room_dispatch_tests.rs"]
mod tests;
