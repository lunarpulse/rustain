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

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use super::server::guest_dialogs::{GuestDialogs, GuestQuestion};
use super::share_compose::{Inner, ShareHost};
use crate::adapters::share::offers::{OfferRefusal, OfferTable, Subject};
use crate::adapters::share::wire::{MAX_ID_BYTES, MAX_OFFER_TEXT_BYTES};
use crate::adapters::share::{
    CountsBody, DecideBody, Decision, LinkId, OfferBody, OfferChoice, OfferKind, PrivateText,
    ShareOp, ShareRefusal, ShareReply, WithdrawBody,
};
use crate::domain::models::{PeerId, RequestId, ToolRisk};
use crate::domain::services::approval_runtime::{
    ApprovalRuntime, ConsumeRefusal, GuestExpect, GuestOutcome, PendingReview, ReviewScope,
};

/// What this host holds of the dialogs it offered.
#[derive(Default)]
pub(super) struct Dialogs {
    offers: OfferTable,
    /// The runtime each offered tool request lives on.
    runtimes: HashMap<String, Weak<ApprovalRuntime>>,
    /// The answer channel of each offered question, by its request id.
    questions: HashMap<String, tokio::sync::oneshot::Sender<String>>,
    /// The runtime last seen, for the counts.
    runtime: Option<Weak<ApprovalRuntime>>,
    /// The counts last sent: ordinary, elevated, consent.
    counts: Option<(u16, u16, u16)>,
}

/// An identifier the wire can carry: non-empty, within its bound, printable.
fn carriable(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_BYTES && id.chars().all(|c| !c.is_control())
}

/// The exact call, as a holder reads it: the tool and its input as JSON. `None` when it
/// cannot be shown whole (over the bound), in which case it is a count and nothing more.
fn call_text(review: &PendingReview) -> Option<String> {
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
    /// Tell the hosts holding these offers that they are over.
    async fn tell_withdrawn(self: &Arc<Self>, request: &str, closed: Vec<(LinkId, String)>) {
        if closed.is_empty() {
            return;
        }
        let frames: Vec<(PeerId, ShareOp)> = {
            let serving = self.serving.lock().await;
            closed
                .into_iter()
                .filter_map(|(link, offer)| {
                    serving.peer_of(&link).map(|peer| {
                        (
                            peer,
                            ShareOp::Withdraw(WithdrawBody {
                                link,
                                request: request.to_owned(),
                                offer,
                            }),
                        )
                    })
                })
                .collect()
        };
        self.send_later(frames);
    }

    /// An ordinary call was raised: offered to each control link with dialogs, privately, if
    /// it is one a guest may decide and can be shown whole; the counts follow either way.
    pub(super) async fn dialog_requested(
        self: &Arc<Self>,
        runtime: &Arc<ApprovalRuntime>,
        id: &RequestId,
    ) {
        self.dialogs.lock().runtime = Some(Arc::downgrade(runtime));
        if carriable(&id.0)
            && let Some(view) = runtime.guest_view(id).await
            && view.eligible
            && let Some(text) = call_text(&view.review)
        {
            let holders = {
                let mut serving = self.serving.lock().await;
                self.prune(&mut serving);
                serving.dialog_holders()
            };
            let mut frames = Vec::new();
            for (peer, link) in holders {
                let offered = {
                    let mut dialogs = self.dialogs.lock();
                    let offered = dialogs.offers.offer(
                        link,
                        &id.0,
                        Subject::Tool {
                            fp: view.fp,
                            risk: view.review.risk,
                        },
                    );
                    if offered.is_some() {
                        dialogs
                            .runtimes
                            .insert(id.0.clone(), Arc::downgrade(runtime));
                    }
                    offered
                };
                if let Some(offer) = offered {
                    frames.push((
                        peer,
                        ShareOp::Offer(OfferBody {
                            link,
                            request: id.0.clone(),
                            offer,
                            kind: OfferKind::Tool,
                            text: PrivateText::new(text.clone()),
                            choices: Vec::new(),
                        }),
                    ));
                }
            }
            self.send_later(frames);
            // Decided between the read and the offer: the offer is over before it began.
            if runtime.guest_view(id).await.is_none() {
                self.close_request(&id.0).await;
            }
        }
        self.publish_counts(runtime).await;
    }

    /// The request is decided or cancelled anywhere: its offers close and the counts follow.
    pub(super) async fn dialog_closed(self: &Arc<Self>, id: &RequestId) {
        self.close_request(&id.0).await;
        let runtime = self.dialogs.lock().runtime.clone();
        if let Some(runtime) = runtime.and_then(|weak| weak.upgrade()) {
            self.publish_counts(&runtime).await;
        }
    }

    async fn close_request(self: &Arc<Self>, request: &str) {
        let closed = {
            let mut dialogs = self.dialogs.lock();
            dialogs.runtimes.remove(request);
            dialogs.questions.remove(request);
            dialogs.offers.withdraw_request(request)
        };
        self.tell_withdrawn(request, closed).await;
    }

    /// A turn asked a question with a finite set of answers: offered, privately, to each
    /// control link with dialogs. With none, or without a finite set, it is dropped: the turn
    /// ends as it always did.
    pub(super) async fn dialog_question(self: &Arc<Self>, question: GuestQuestion) {
        if question.choices.is_empty() {
            return;
        }
        let holders = {
            let mut serving = self.serving.lock().await;
            self.prune(&mut serving);
            serving.dialog_holders()
        };
        let request = question_request(&question.tool_use_id);
        let choices: Vec<OfferChoice> = question
            .choices
            .iter()
            .map(|choice| OfferChoice {
                id: choice.id.clone(),
                label: choice.label.clone(),
            })
            .collect();
        let text = question_text(&question.question);
        // The answer channel is kept before anything is offered: an answer cannot beat it.
        self.dialogs
            .lock()
            .questions
            .insert(request.clone(), question.answer);
        let mut frames = Vec::new();
        for (peer, link) in holders {
            let offered = self.dialogs.lock().offers.offer(
                link,
                &request,
                Subject::Question {
                    choices: choices.clone(),
                },
            );
            if let Some(offer) = offered {
                frames.push((
                    peer,
                    ShareOp::Offer(OfferBody {
                        link,
                        request: request.clone(),
                        offer,
                        kind: OfferKind::Question,
                        text: PrivateText::new(text.clone()),
                        choices: choices.clone(),
                    }),
                ));
            }
        }
        if frames.is_empty() {
            self.dialogs.lock().questions.remove(&request);
            return;
        }
        self.send_later(frames);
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
        {
            let mut dialogs = self.dialogs.lock();
            if dialogs.counts == Some(now) {
                return;
            }
            dialogs.counts = Some(now);
        }
        let holders = {
            let mut serving = self.serving.lock().await;
            self.prune(&mut serving);
            serving.all_holders()
        };
        self.send_later(
            holders
                .into_iter()
                .map(|(peer, link)| (peer, counts_frame(link, now)))
                .collect(),
        );
    }

    /// A holder that just claimed is told what waits now, if anything does.
    pub(super) fn send_counts_to(self: &Arc<Self>, peer: &PeerId, link: LinkId) {
        let counts = self.dialogs.lock().counts;
        if let Some(counts) = counts.filter(|counts| *counts != (0, 0, 0)) {
            self.send_later(vec![(peer.clone(), counts_frame(link, counts))]);
        }
    }

    /// These grants ended: their offers close, every answer on its way to an effect is
    /// fenced, and a question nobody can answer any more is dropped (its turn ends as it
    /// always did). The call itself stays pending for the local writer.
    pub(super) fn dialogs_ended(&self, links: &[LinkId]) {
        let mut dialogs = self.dialogs.lock();
        for link in links {
            for request in dialogs.offers.close_link(link) {
                if !dialogs.offers.is_offered(&request) {
                    dialogs.questions.remove(&request);
                    dialogs.runtimes.remove(&request);
                }
            }
        }
    }

    /// One answer of a holder whose grant the issuer just judged live and able to decide
    /// (its audience, proof, connection, role and options are checked by the caller, under
    /// the issuer's lock).
    pub(super) async fn decide(self: &Arc<Self>, body: DecideBody) -> ShareReply {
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
                let live = || consumed.fence_live();
                let expect = GuestExpect {
                    fp,
                    risk,
                    fence_live: &live,
                };
                match runtime
                    .resolve_guarded(&RequestId(consumed.request.clone()), &expect, outcome)
                    .await
                {
                    Ok(()) => {
                        tracing::info!(
                            link = %body.link.display_id(),
                            "a share link decided a tool call"
                        );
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
                    ShareReply::Accepted
                } else {
                    ShareReply::Refused(ShareRefusal::Stale)
                }
            }
        };
        // Answered or not, the dialog is not this holder's any longer: the others are told.
        if matches!(consumed.subject, Subject::Question { .. }) {
            self.close_request(&consumed.request).await;
        }
        reply
    }
}

fn counts_frame(link: LinkId, (ordinary, elevated, consent): (u16, u16, u16)) -> ShareOp {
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
