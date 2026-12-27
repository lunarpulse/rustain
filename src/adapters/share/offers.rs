//! The dialogs a guest link has been offered (Story 26.4, slice S4a; the seams of 28.5).
//!
//! An offer is one ordinary pending dialog shown to one holder: an ordinary tool call (its
//! exact text goes to that holder alone) or a question with a finite set of answers. The table
//! holds what the issuer needs to judge the holder's answer later and nothing the holder sent:
//! the request it was made for, what the request was when it was offered (the server-held
//! fingerprint and risk of a call, the offered ids of a question), and the grant's fence.
//!
//! An answer is consumed at most once ([`OfferTable::consume`] removes the offer first), only
//! by the holder it was offered to, and only in the shape its kind allows: allow once or deny
//! a call, one offered id of a question. A grant that ends closes its offers
//! ([`OfferTable::close_link`]); the flag each offer carries is what the effect asks last.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rand_core::{OsRng, RngCore};

use super::link::LinkId;
use super::wire::{Decision, OfferChoice};
use crate::domain::models::ToolRisk;
use crate::domain::models::invocation_fingerprint::InvocationFingerprint;

/// Offers one holder has open at once; a further dialog is a count only.
pub const MAX_OPEN_PER_LINK: usize = 16;

/// What an offer was, when it was made.
#[derive(Clone, Debug)]
pub enum Subject {
    /// An ordinary tool call: the fingerprint and risk the approval runtime held then.
    Tool {
        fp: InvocationFingerprint,
        risk: ToolRisk,
    },
    /// A question and the answers it offered.
    Question { choices: Vec<OfferChoice> },
}

struct Open {
    request: String,
    subject: Subject,
    /// Cleared when the grant ends: the last thing an effect asks.
    fence: Arc<AtomicBool>,
}

/// What a valid answer was made of; the caller applies it.
#[derive(Clone, Debug)]
pub struct Consumed {
    pub request: String,
    pub subject: Subject,
    pub fence: Arc<AtomicBool>,
    pub decision: Decision,
}

impl Consumed {
    /// Whether the grant the answer rode on still stands.
    #[must_use]
    pub fn fence_live(&self) -> bool {
        self.fence.load(Ordering::SeqCst)
    }
}

/// Why an answer consumed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferRefusal {
    /// No such open offer for this holder: decided, withdrawn, never offered, or another
    /// holder's.
    Unknown,
    /// The answer's request is not the one the offer was made for.
    OtherRequest,
    /// The answer is not of the shape the offer's kind takes, or names an id it did not
    /// offer.
    NotOffered,
}

#[derive(Default)]
pub struct OfferTable {
    open: HashMap<(LinkId, String), Open>,
    /// One flag per grant, shared by all its offers and by every answer taken from them, so
    /// that the end of the grant reaches an answer already on its way to its effect.
    fences: HashMap<LinkId, Arc<AtomicBool>>,
}

impl OfferTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer `request` to the holder of `link`. The offer's id, or `None` when this request is
    /// already offered to that link or the link holds [`MAX_OPEN_PER_LINK`].
    pub fn offer(&mut self, link: LinkId, request: &str, subject: Subject) -> Option<String> {
        let (duplicate, held) = self
            .open
            .iter()
            .filter(|((open, _), _)| *open == link)
            .fold((false, 0_usize), |(duplicate, held), (_, offer)| {
                (duplicate || offer.request == request, held + 1)
            });
        if duplicate || held >= MAX_OPEN_PER_LINK {
            return None;
        }
        let mut bytes = [0_u8; 8];
        OsRng.fill_bytes(&mut bytes);
        let id = hex::encode(bytes);
        let fence = Arc::clone(
            self.fences
                .entry(link)
                .or_insert_with(|| Arc::new(AtomicBool::new(true))),
        );
        self.open.insert(
            (link, id.clone()),
            Open {
                request: request.to_owned(),
                subject,
                fence,
            },
        );
        Some(id)
    }

    /// The request is decided or gone anywhere: every offer made for it closes. Returns the
    /// offers closed, to tell their holders.
    pub fn withdraw_request(&mut self, request: &str) -> Vec<(LinkId, String)> {
        let closed: Vec<(LinkId, String)> = self
            .open
            .iter()
            .filter(|(_, offer)| offer.request == request)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &closed {
            self.open.remove(key);
        }
        closed
    }

    /// The grant of `link` ended: its offers close and every answer in flight is fenced.
    /// Returns the requests whose offers to this link closed.
    pub fn close_link(&mut self, link: &LinkId) -> Vec<String> {
        if let Some(fence) = self.fences.remove(link) {
            fence.store(false, Ordering::SeqCst);
        }
        let mut requests = Vec::new();
        self.open.retain(|(open, _), offer| {
            if open == link {
                requests.push(offer.request.clone());
                false
            } else {
                true
            }
        });
        requests
    }

    /// Whether any holder still has an open offer for `request`.
    #[must_use]
    pub fn is_offered(&self, request: &str) -> bool {
        self.open.values().any(|offer| offer.request == request)
    }

    /// How many offers are open in all.
    #[must_use]
    pub fn len(&self) -> usize {
        self.open.len()
    }

    /// Whether no offer is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// The offers `link` holds open, as (offer id, request), in no order.
    #[must_use]
    pub fn open_of(&self, link: &LinkId) -> Vec<(String, String)> {
        self.open
            .iter()
            .filter(|((open, _), _)| open == link)
            .map(|((_, offer), open)| (offer.clone(), open.request.clone()))
            .collect()
    }

    /// Whether `offer` of `link` is still open.
    #[must_use]
    pub fn is_open(&self, link: &LinkId, offer: &str) -> bool {
        self.open.contains_key(&(*link, offer.to_owned()))
    }

    /// Close one offer of `link` that was never shown. `true` when it was open.
    pub fn drop_offer(&mut self, link: &LinkId, offer: &str) -> bool {
        self.open.remove(&(*link, offer.to_owned())).is_some()
    }

    /// How many offers `link` has open.
    #[must_use]
    pub fn open_for(&self, link: &LinkId) -> usize {
        self.open.keys().filter(|(open, _)| open == link).count()
    }

    /// Take the offer `offer` of `link`, once, for an answer naming `request`. A refusal
    /// leaves every offer as it was; success removes this one, so a second answer finds
    /// nothing.
    ///
    /// # Errors
    /// [`OfferRefusal`].
    pub fn consume(
        &mut self,
        link: &LinkId,
        request: &str,
        offer: &str,
        decision: Decision,
    ) -> Result<Consumed, OfferRefusal> {
        let key = (*link, offer.to_owned());
        let open = self.open.get(&key).ok_or(OfferRefusal::Unknown)?;
        if open.request != request {
            return Err(OfferRefusal::OtherRequest);
        }
        let shaped = match (&open.subject, &decision) {
            (Subject::Tool { .. }, Decision::AllowOnce | Decision::Deny) => true,
            (Subject::Question { choices }, Decision::Choose(id)) => {
                choices.iter().any(|choice| &choice.id == id)
            }
            _ => false,
        };
        if !shaped {
            return Err(OfferRefusal::NotOffered);
        }
        let open = self.open.remove(&key).ok_or(OfferRefusal::Unknown)?;
        Ok(Consumed {
            request: open.request,
            subject: open.subject,
            fence: open.fence,
            decision,
        })
    }
}

#[cfg(test)]
#[path = "offers_tests.rs"]
mod tests;
