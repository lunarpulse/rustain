//! The dialogs a guest link may be offered and decide, on the issuing host (Story 26.4, S4a;
//! the seams of 28.5).
//!
//! Three things come out of the approval runtime and the turn: an ordinary tool call, the
//! count of everything that waits, and a question with a finite set of answers. A control link
//! with the dialogs option is offered the first and the last, privately: the exact call or
//! question goes to that holder alone, as one `Offer` frame. Every link, view or control, is
//! told the counts by kind and nothing else about what waits (Elevated calls and sender consent
//! are counts only, whatever the options).
//!
//! An answer ([`Inner::decide`]) is consumed once, from the holder it was offered to, and is
//! judged again at its effect: for a call by the approval runtime's `resolve_guarded` (still
//! pending, the offered call and risk, ordinary, the grant's fence live), for a question by
//! the offered ids and the fence. What did not happen is never reported as done: a decision
//! that finds the dialog gone, changed or fenced answers `stale`, `not permitted` or `fenced`,
//! and the local writer can still decide.
//!
//! Nothing here exists unless a role with dialogs is on; [`ShareHost`] binds as the daemon's
//! [`GuestDialogs`] and an unbound daemon offers nothing.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use super::server::guest_dialogs::{GuestDialogs, GuestQuestion};
use super::share_compose::{Inner, ShareHost};
use super::share_dialogs_out::Out;
use crate::adapters::share::offers::{OfferRefusal, OfferTable, Subject};
use crate::adapters::share::wire::{MAX_ID_BYTES, MAX_OFFER_TEXT_BYTES};
use crate::adapters::share::{
    CountsBody, DecideBody, Decision, LinkId, OfferBody, OfferChoice, OfferKind, PrivateText,
    ShareOp, ShareRefusal, ShareReply,
};
use crate::domain::models::{PeerId, RequestId, ToolRisk};
use crate::domain::services::approval_runtime::{
    ApprovalRuntime, ConsumeAuthority, ConsumeRefusal, GuestExpect, GuestOutcome, PendingReview,
    ReviewScope,
};

/// How long a kept question waits for an answer before its turn goes on without one.
pub(super) const QUESTION_WAIT: Duration = Duration::from_secs(300);
/// How often a kept question is looked at.
pub(super) const QUESTION_POLL: Duration = Duration::from_secs(5);
/// How long after its reply the holder that answered is told its offer is over.
const DECIDER_WITHDRAW_AFTER: Duration = Duration::from_secs(1);

/// One offer of a question, queued, and the channel that tells whether the holder took it.
pub(super) struct Asked {
    peer: PeerId,
    link: LinkId,
    offer: String,
    answered: tokio::sync::oneshot::Receiver<bool>,
}

/// What an offer shows, kept to offer it again to a holder that resumes.
pub(super) struct Shown {
    kind: OfferKind,
    text: String,
    choices: Vec<OfferChoice>,
}

impl Shown {
    fn offer(&self, link: LinkId, request: &str, offer: String) -> ShareOp {
        ShareOp::Offer(OfferBody {
            link,
            request: request.to_owned(),
            offer,
            kind: self.kind,
            text: PrivateText::new(self.text.clone()),
            choices: self.choices.clone(),
        })
    }
}

/// What this host holds of the dialogs it offered.
#[derive(Default)]
pub(super) struct Dialogs {
    pub(super) offers: OfferTable,
    /// The runtime each offered tool request lives on.
    runtimes: HashMap<String, Weak<ApprovalRuntime>>,
    /// The answer channel of each offered question, by its request id.
    questions: HashMap<String, tokio::sync::oneshot::Sender<String>>,
    /// What each open request showed.
    shown: HashMap<String, Shown>,
    /// The runtime last seen, for the counts.
    runtime: Option<Weak<ApprovalRuntime>>,
    /// The counts last sent: ordinary, elevated, consent.
    pub(super) counts: Option<(u16, u16, u16)>,
    /// The room fallback's routing (Story 28.5): a session whose approvals stay home is offered
    /// to no link, and no link decides it. Unset: every ordinary call is a link's, as before.
    pub(super) routing: Option<Arc<dyn super::server::guest_dialogs::RoomApprovalObserver>>,
    /// The ordered sender of each served link.
    pub(super) outbox: HashMap<LinkId, tokio::sync::mpsc::Sender<Out>>,
    /// Withdrawals a holder could not be sent: (request, offer), by link.
    pub(super) owed: HashMap<LinkId, Vec<(String, String)>>,
}

/// An identifier the wire can carry: non-empty, within its bound, printable.
fn carriable(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_BYTES && id.chars().all(|c| !c.is_control())
}

/// The exact call, as a holder reads it: the tool and its input as JSON. `None` when it
/// cannot be shown whole (over the bound), in which case it is a count and nothing more.
pub(in crate::adapters::daemon) fn call_text(review: &PendingReview) -> Option<String> {
    if review.tool.chars().any(char::is_control) {
        return None;
    }
    let input = serde_json::to_string_pretty(&*review.input).ok()?;
    let text = format!("{}\n{input}", review.tool);
    (text.len() <= MAX_OFFER_TEXT_BYTES).then_some(text)
}

/// The words of a question as the wire carries them: printable (newlines and tabs kept) and
/// within the bound, cut at a character boundary.
fn question_text(question: &str) -> String {
    let mut text: String = question
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if text.len() > MAX_OFFER_TEXT_BYTES {
        let mut end = MAX_OFFER_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    if text.trim().is_empty() {
        "(no question text)".to_owned()
    } else {
        text
    }
}

/// The request id a question is offered under: a digest of the model's call id, never the id.
fn question_request(tool_use_id: &str) -> String {
    let digest = Sha256::digest(tool_use_id.as_bytes());
    format!("q-{}", hex::encode(&digest[..8]))
}

fn saturating(count: usize) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}

impl Inner {
    /// An ordinary call was raised: offered to each control link with dialogs, privately, if
    /// it is one a guest may decide and can be shown whole; the counts follow either way.
    pub(super) async fn dialog_requested(
        self: &Arc<Self>,
        runtime: &Arc<ApprovalRuntime>,
        id: &RequestId,
    ) {
        self.dialogs.lock().runtime = Some(Arc::downgrade(runtime));
        let routing = self.dialogs.lock().routing.clone();
        if carriable(&id.0)
            && let Some(view) = runtime.guest_view(id).await
            && view.eligible
            && !routing
                .as_ref()
                .is_some_and(|room| room.routes_home(view.review.source.conversation_id()))
            && let Some(text) = call_text(&view.review)
        {
            let holders = {
                let mut serving = self.serving.lock().await;
                self.prune(&mut serving);
                serving.dialog_holders()
            };
            {
                let mut dialogs = self.dialogs.lock();
                for (peer, link) in holders {
                    let Some(offer) = dialogs.offers.offer(
                        link,
                        &id.0,
                        Subject::Tool {
                            fp: view.fp,
                            risk: view.review.risk,
                        },
                    ) else {
                        continue;
                    };
                    dialogs
                        .runtimes
                        .insert(id.0.clone(), Arc::downgrade(runtime));
                    let shown = Shown {
                        kind: OfferKind::Tool,
                        text: text.clone(),
                        choices: Vec::new(),
                    };
                    let op = shown.offer(link, &id.0, offer);
                    dialogs.shown.insert(id.0.clone(), shown);
                    dialogs.send(self, &peer, link, Out::Frame { op, taken: None });
                }
            }
            // Decided between the read and the offer: the offer is over before it began.
            if runtime.guest_view(id).await.is_none() {
                self.close_request(&id.0);
            }
        }
        self.publish_counts(runtime).await;
    }

    /// The request is decided or cancelled anywhere: its offers close and the counts follow.
    pub(super) async fn dialog_closed(self: &Arc<Self>, id: &RequestId) {
        self.close_request(&id.0);
        let runtime = self.dialogs.lock().runtime.clone();
        if let Some(runtime) = runtime.and_then(|weak| weak.upgrade()) {
            self.publish_counts(&runtime).await;
        }
    }

    /// Every offer made for `request` closes, in order after the offers themselves.
    pub(super) fn close_request(&self, request: &str) {
        let mut dialogs = self.dialogs.lock();
        dialogs.runtimes.remove(request);
        dialogs.questions.remove(request);
        dialogs.shown.remove(request);
        for (link, offer) in dialogs.offers.withdraw_request(request) {
            dialogs.withdraw(link, request, offer);
        }
    }

    /// A turn asked a question with a finite set of answers: offered, privately, to each
    /// control link with dialogs. The offers are only queued here, so the turn's event pump
    /// never waits on a network; what comes of them is settled in a task of its own (see
    /// [`Inner::settle_question`]). With no holder, or without a finite set, the question is
    /// dropped and the turn ends as it always did.
    pub(super) async fn dialog_question(self: &Arc<Self>, question: GuestQuestion) {
        if question.choices.is_empty() {
            return;
        }
        let holders = {
            let mut serving = self.serving.lock().await;
            self.prune(&mut serving);
            serving.dialog_holders()
        };
        let Some((request, pending)) = self.offer_question(question, holders) else {
            return;
        };
        let inner = Arc::clone(self);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(notice) = inner.settle_question(request, pending).await {
                    inner.tell_operator(notice).await;
                }
            });
        }
    }

    /// Queue the question's offers to `holders`. `None` when it was offered to nobody (its
    /// channel is then dropped).
    pub(super) fn offer_question(
        self: &Arc<Self>,
        question: GuestQuestion,
        holders: Vec<(PeerId, LinkId)>,
    ) -> Option<(String, Vec<Asked>)> {
        let request = question_request(&question.tool_use_id);
        let shown = Shown {
            kind: OfferKind::Question,
            text: question_text(&question.question),
            choices: question
                .choices
                .iter()
                .map(|choice| OfferChoice {
                    id: choice.id.clone(),
                    label: choice.label.clone(),
                })
                .collect(),
        };
        let mut pending = Vec::new();
        let mut dialogs = self.dialogs.lock();
        // The answer channel is kept before anything is offered: an answer cannot beat it.
        dialogs.questions.insert(request.clone(), question.answer);
        for (peer, link) in holders {
            let Some(offer) = dialogs.offers.offer(
                link,
                &request,
                Subject::Question {
                    choices: shown.choices.clone(),
                },
            ) else {
                continue;
            };
            let (taken, answered) = tokio::sync::oneshot::channel();
            let op = shown.offer(link, &request, offer.clone());
            dialogs.send(
                self,
                &peer,
                link,
                Out::Frame {
                    op,
                    taken: Some(taken),
                },
            );
            pending.push(Asked {
                peer,
                link,
                offer,
                answered,
            });
        }
        if pending.is_empty() {
            dialogs.questions.remove(&request);
            return None;
        }
        dialogs.shown.insert(request.clone(), shown);
        Some((request, pending))
    }

    /// Wait for the holders' replies to a question's offers. A question no holder took is
    /// dropped (its turn ends as it did before dialogs existed); one that was taken is kept,
    /// watched, and the notice for the operator is returned if it is still kept.
    pub(super) async fn settle_question(
        self: &Arc<Self>,
        request: String,
        pending: Vec<Asked>,
    ) -> Option<String> {
        let mut hosts = Vec::new();
        for asked in pending {
            if asked.answered.await == Ok(true) {
                hosts.push(asked.peer);
            } else {
                // Never shown: the offer is dropped, and its holder told if it can be.
                let mut dialogs = self.dialogs.lock();
                if dialogs.offers.drop_offer(&asked.link, &asked.offer) {
                    dialogs.withdraw(asked.link, &request, asked.offer);
                }
            }
        }
        if hosts.is_empty() {
            self.close_request(&request);
            return None;
        }
        self.watch_question(request.clone());
        let mut names = Vec::new();
        for peer in &hosts {
            names.push(self.host_name(peer).await);
        }
        // Answered, dropped or closed meanwhile: there is nothing to say any more.
        if !self.dialogs.lock().questions.contains_key(&request) {
            return None;
        }
        Some(format!(
            "The agent's question waits for {}. Stop the turn to drop it.",
            names.join(", ")
        ))
    }

    /// End a kept question when its turn went away or [`QUESTION_WAIT`] has passed: dropping
    /// its channel ends the turn's wait as a question never offered did.
    fn watch_question(self: &Arc<Self>, request: String) {
        let inner = Arc::downgrade(self);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let started = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(QUESTION_POLL).await;
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let over = match inner.dialogs.lock().questions.get(&request) {
                    None => return,
                    Some(answer) => answer.is_closed() || started.elapsed() >= QUESTION_WAIT,
                };
                if over {
                    inner.close_request(&request);
                    return;
                }
            }
        });
    }

    /// The name this host calls a paired host.
    async fn host_name(self: &Arc<Self>, peer: &PeerId) -> String {
        let who = peer.clone();
        self.with(vec![peer.clone()], move |_, _, rows| {
            (
                rows.iter()
                    .find(|row| row.peer == who)
                    .map_or_else(|| who.to_string(), |row| row.alias.clone()),
                Vec::new(),
            )
        })
        .await
        .unwrap_or_else(|| peer.to_string())
    }

    /// The counts of what waits, by kind, to every link served, when they changed.
    async fn publish_counts(self: &Arc<Self>, runtime: &Arc<ApprovalRuntime>) {
        let tools = runtime.pending_tool_requests(ReviewScope::AllTools).await;
        let ordinary = tools
            .iter()
            .filter(|tool| matches!(tool.risk, ToolRisk::Safe | ToolRisk::Standard))
            .count();
        let elevated = tools.len() - ordinary;
        let consent = runtime.pending_sender_consent().await.len();
        let now = (
            saturating(ordinary),
            saturating(elevated),
            saturating(consent),
        );
        let holders = {
            let mut serving = self.serving.lock().await;
            self.prune(&mut serving);
            serving.all_holders()
        };
        let mut dialogs = self.dialogs.lock();
        if dialogs.counts == Some(now) {
            return;
        }
        dialogs.counts = Some(now);
        for (peer, link) in holders {
            dialogs.send(self, &peer, link, Out::Counts);
        }
    }

    /// A holder that just claimed or resumed is told what waits now, if anything does.
    pub(super) fn send_counts_to(self: &Arc<Self>, peer: &PeerId, link: LinkId) {
        let mut dialogs = self.dialogs.lock();
        if dialogs.counts.is_some_and(|counts| counts != (0, 0, 0)) {
            dialogs.send(self, peer, link, Out::Counts);
        }
    }

    /// A holder that resumed hears again what it may have missed: the withdrawals it was owed,
    /// then every offer still open for it, then the counts.
    pub(super) fn resend_dialogs(self: &Arc<Self>, peer: &PeerId, link: LinkId) {
        {
            let mut dialogs = self.dialogs.lock();
            for (request, offer) in dialogs.owed.remove(&link).unwrap_or_default() {
                dialogs.withdraw(link, &request, offer);
            }
            for (offer, request) in dialogs.offers.open_of(&link) {
                let Some(shown) = dialogs.shown.get(&request) else {
                    continue;
                };
                let op = shown.offer(link, &request, offer);
                dialogs.send(self, peer, link, Out::Frame { op, taken: None });
            }
        }
        self.resend_counts(peer, link);
    }

    /// A holder that resumed is told the counts whatever they are: a reader that missed the end
    /// of the last call must be told zero. (A claim says nothing when nothing waits.)
    pub(super) fn resend_counts(self: &Arc<Self>, peer: &PeerId, link: LinkId) {
        let mut dialogs = self.dialogs.lock();
        if dialogs.counts.is_some() {
            dialogs.send(self, peer, link, Out::Counts);
        }
    }

    /// These grants ended: their offers close, every answer on its way to an effect is
    /// fenced, and a question nobody can answer any more is dropped (its turn ends as it
    /// always did). The call itself stays pending for the local writer.
    pub(super) fn dialogs_ended(&self, links: &[LinkId]) {
        let mut dialogs = self.dialogs.lock();
        for link in links {
            dialogs.outbox.remove(link);
            dialogs.owed.remove(link);
            for request in dialogs.offers.close_link(link) {
                if !dialogs.offers.is_offered(&request) {
                    dialogs.questions.remove(&request);
                    dialogs.runtimes.remove(&request);
                    dialogs.shown.remove(&request);
                }
            }
        }
    }

    /// What is held for the dialogs of grants: open offers, kept questions, remembered texts.
    #[cfg(test)]
    pub(super) fn dialogs_held(&self) -> (usize, usize, usize) {
        let dialogs = self.dialogs.lock();
        (
            dialogs.offers.len(),
            dialogs.questions.len(),
            dialogs.shown.len(),
        )
    }

    /// One answer of a holder whose grant the issuer just judged live and able to decide
    /// (its audience, proof, connection, role and options are checked by the caller, under
    /// the issuer's lock). `host` is what this host calls the holder, for the notice and log.
    pub(super) async fn decide(self: &Arc<Self>, body: DecideBody, host: &str) -> ShareReply {
        let consumed = {
            let mut dialogs = self.dialogs.lock();
            dialogs.offers.consume(
                &body.link,
                &body.request,
                &body.offer,
                body.decision.clone(),
            )
        };
        let consumed = match consumed {
            Ok(consumed) => consumed,
            Err(OfferRefusal::Unknown | OfferRefusal::OtherRequest) => {
                return ShareReply::Refused(ShareRefusal::Stale);
            }
            Err(OfferRefusal::NotOffered) => {
                return ShareReply::Refused(ShareRefusal::NotPermitted);
            }
        };
        // The decider hears the offer is over, a moment after its reply, whatever became of
        // the reply on the way: a card whose answer was lost does not stay open for ever.
        self.withdraw_for_decider(body.link, &consumed.request, &body.offer);
        let reply = match consumed.subject.clone() {
            Subject::Tool { fp, risk } => {
                let runtime = self
                    .dialogs
                    .lock()
                    .runtimes
                    .get(&consumed.request)
                    .and_then(Weak::upgrade);
                let outcome = match &consumed.decision {
                    Decision::AllowOnce => GuestOutcome::AllowOnce,
                    Decision::Deny => GuestOutcome::Deny,
                    Decision::Choose(_) => return ShareReply::Refused(ShareRefusal::NotPermitted),
                };
                let Some(runtime) = runtime else {
                    return ShareReply::Refused(ShareRefusal::Stale);
                };
                let request = RequestId(consumed.request.clone());
                let tool = runtime
                    .guest_view(&request)
                    .await
                    .map(|view| view.review.tool);
                let live = || consumed.fence_live();
                let expect = GuestExpect {
                    fp,
                    risk,
                    fence_live: &live,
                };
                // A session bound to a room whose approvals stay home is no link's to decide,
                // whatever offer an earlier grant holds: judged again at the consume.
                let routing = self.dialogs.lock().routing.clone();
                let home = move |conversation: &str| {
                    routing
                        .as_ref()
                        .is_some_and(|room| room.routes_home(conversation))
                };
                let authority = ConsumeAuthority::ControlLink { routed_home: &home };
                match runtime
                    .resolve_guarded_as(&request, &authority, &expect, outcome)
                    .await
                {
                    Ok(()) => {
                        let tool = tool.unwrap_or_default();
                        let tool: String = tool.chars().take(64).collect();
                        let (word, note) = match consumed.decision {
                            Decision::AllowOnce => {
                                ("allowed", format!("{host}'s link allowed {tool} once."))
                            }
                            _ => ("denied", format!("{host}'s link denied {tool}.")),
                        };
                        tracing::info!(host, outcome = word, tool = %tool, "a share link decided a tool call");
                        self.tell_operator(note).await;
                        ShareReply::Accepted
                    }
                    Err(ConsumeRefusal::Gone | ConsumeRefusal::Changed) => {
                        ShareReply::Refused(ShareRefusal::Stale)
                    }
                    Err(ConsumeRefusal::NotEligible) => {
                        ShareReply::Refused(ShareRefusal::NotPermitted)
                    }
                    Err(ConsumeRefusal::Fenced) => ShareReply::Refused(ShareRefusal::Fenced),
                }
            }
            Subject::Question { choices } => {
                let Decision::Choose(id) = &consumed.decision else {
                    return ShareReply::Refused(ShareRefusal::NotPermitted);
                };
                let label = choices
                    .iter()
                    .find(|choice| &choice.id == id)
                    .map(|choice| choice.label.clone());
                let answer = self.dialogs.lock().questions.remove(&consumed.request);
                if !consumed.fence_live() {
                    ShareReply::Refused(ShareRefusal::Fenced)
                } else if let (Some(label), Some(answer)) = (label, answer)
                    && answer.send(label).is_ok()
                {
                    tracing::info!(
                        host,
                        outcome = "answered",
                        "a share link answered a question"
                    );
                    self.tell_operator(format!("{host}'s link answered the agent's question."))
                        .await;
                    ShareReply::Accepted
                } else {
                    ShareReply::Refused(ShareRefusal::Stale)
                }
            }
        };
        // Answered or not, the dialog is not this holder's any longer: the others are told.
        if matches!(consumed.subject, Subject::Question { .. }) {
            self.close_request(&consumed.request);
        }
        reply
    }

    /// Tell the operator's writers something a link did.
    async fn tell_operator(&self, text: String) {
        if let Some(server) = self.server() {
            server.notify_guest_dialog(text).await;
        }
    }

    fn withdraw_for_decider(self: &Arc<Self>, link: LinkId, request: &str, offer: &str) {
        let inner = Arc::downgrade(self);
        let (request, offer) = (request.to_owned(), offer.to_owned());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                tokio::time::sleep(DECIDER_WITHDRAW_AFTER).await;
                if let Some(inner) = inner.upgrade() {
                    inner.dialogs.lock().withdraw(link, &request, offer);
                }
            });
        }
    }
}

pub(super) fn counts_frame(
    link: LinkId,
    (ordinary, elevated, consent): (u16, u16, u16),
) -> ShareOp {
    ShareOp::Counts(CountsBody {
        link,
        ordinary,
        elevated,
        consent,
    })
}

#[async_trait]
impl GuestDialogs for ShareHost {
    async fn requested(&self, runtime: &Arc<ApprovalRuntime>, id: &RequestId) {
        self.inner.dialog_requested(runtime, id).await;
    }

    async fn closed(&self, id: &RequestId) {
        self.inner.dialog_closed(id).await;
    }

    async fn question(&self, question: GuestQuestion) {
        self.inner.dialog_question(question).await;
    }
}

impl ShareHost {
    /// Bind the room fallback's routing (Story 28.5): a session whose approvals stay home is
    /// offered to no link and decided by none. Unbound, nothing is routed.
    pub(super) fn bind_approval_routing(
        &self,
        routing: Arc<dyn super::server::guest_dialogs::RoomApprovalObserver>,
    ) {
        self.inner.dialogs.lock().routing = Some(routing);
    }
}
