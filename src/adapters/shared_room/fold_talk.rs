//! The rules of talk (Story 28.2): who may speak, whom a message names, the mediator and what
//! a summary, a close proposal and a `wake` entry need to count.
//!
//! This is the last step of the fold: it judges the entries of a profile with addressing
//! after the creator's feed and the member feeds were. A room of version 1 has none of these
//! entries and none of these rules; for it [`judge`] returns at once.
//!
//! - An `operator` chat is valid for any member. It may name members; naming wakes only an
//!   agent that was online with the author, which is the host's business and not the record's.
//! - An `agent` chat is valid when it answers a valid chat that names its author and is in the
//!   author's causal past (the first `MAX_ANSWERS` answers of one author to one naming), or
//!   when its author is the mediator its causal past knows.
//! - The mediator of an entry is the member of the last valid creator `mediator` entry in that
//!   entry's past, if that member still held a place there, else the creator.
//! - A `summary` and a `close_proposal` are valid from that mediator only. A proposal names a
//!   valid chat in its past; its opener is the author of the root of that chat's reply chain.
//! - A `wake` is valid from a member the valid chat it answers names, and at most
//!   `MAX_WAKES` times for one author and naming.
//!
//! Every question about causal past is answered with one counter per feed of every entry, so
//! the verdict depends on the set and never on the order entries arrived in.

use std::collections::BTreeMap;

use super::super::object::{Actor, EntryHash, WakeClass};
use super::super::profile::{Kind, Profile};
use super::{
    Body, CREATOR_FEED, EntryStatus, Graph, Member, MemberRec, Projection, VoidReason, void,
};
use crate::domain::models::PeerId;

/// Agent answers one author may give to one naming.
pub(super) const MAX_ANSWERS: u8 = 4;
/// Wake entries one author may write about one naming.
pub(super) const MAX_WAKES: u8 = 3;

/// A valid `summary`: the mediator's account of a discussion. It decides nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub entry: EntryHash,
    pub author: PeerId,
    pub actor: Actor,
    pub at_ms: u64,
    pub text: String,
    pub covers: Vec<EntryHash>,
}

/// A valid `close_proposal`: the mediator's proposal to close a discussion. It closes nothing;
/// only `opener` is offered a review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseProposal {
    pub entry: EntryHash,
    pub author: PeerId,
    pub actor: Actor,
    pub at_ms: u64,
    pub discussion: EntryHash,
    pub note: Option<String>,
    /// The author of the root of the discussion's reply chain.
    pub opener: PeerId,
}

/// A valid `wake`: what `author`'s host says became of one naming of its agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wake {
    pub entry: EntryHash,
    pub author: PeerId,
    pub naming: EntryHash,
    pub class: WakeClass,
    pub reason: Option<String>,
}

/// A valid creator `mediator` entry and the membership it chose.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mediation {
    /// The creator `seq` of the entry.
    seq: u64,
    /// Index into the creator's memberships.
    member: usize,
    peer: PeerId,
}

/// What the talk rules found, kept in the projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Talk {
    mediations: Vec<Mediation>,
    pub(super) mediator: PeerId,
    pub(super) summaries: Vec<Summary>,
    pub(super) proposals: Vec<CloseProposal>,
    pub(super) wakes: Vec<Wake>,
}

impl Talk {
    /// The mediator the whole record gives: the member of the last valid `mediator` entry if it
    /// still holds a place, else the creator.
    pub(super) fn settle(&mut self, members: &[Member]) {
        if let Some(last) = self.mediations.last()
            && members
                .get(last.member)
                .is_some_and(|member| member.holds_place)
        {
            self.mediator = last.peer.clone();
        }
    }
}

impl Projection {
    /// The member whose agent is the room's mediator: the member of the last valid `mediator`
    /// entry if it still holds a place, else the creator. Always the creator in version 1.
    #[must_use]
    pub fn mediator(&self) -> &PeerId {
        &self.talk.mediator
    }

    /// Every valid `summary`, in room order.
    #[must_use]
    pub fn summaries(&self) -> &[Summary] {
        &self.talk.summaries
    }

    /// Every valid `close_proposal`, in room order.
    #[must_use]
    pub fn proposals(&self) -> &[CloseProposal] {
        &self.talk.proposals
    }

    /// The valid `wake` entries about `naming`, in room order.
    pub fn wakes_for<'a>(&'a self, naming: &'a EntryHash) -> impl Iterator<Item = &'a Wake> {
        self.talk
            .wakes
            .iter()
            .filter(move |wake| wake.naming == *naming)
    }
}

/// A chat body's parts: text, the members it names, the entry it answers. A version 1 chat
/// names nobody and answers nothing.
pub(super) fn chat_parts(body: &Body) -> Option<(&str, &[PeerId], Option<EntryHash>)> {
    match body {
        Body::Chat(chat) => Some((&chat.text, &[], None)),
        Body::ChatTalk(chat) => Some((&chat.text, &chat.names, chat.reply_to)),
        _ => None,
    }
}

/// The creator `seq` bound of a membership: whether it holds a place after the creator's entry
/// `upto` (removed by an entry at or before it, or left in the past of one).
fn holds_after(graph: &Graph<'_>, record: &MemberRec, upto: u64) -> bool {
    let removed = record
        .removed
        .is_some_and(|removal| graph.nodes[removal].seq <= upto);
    let left = record
        .feed
        .and_then(|feed| graph.leave_reach[feed])
        .is_some_and(|first| first <= upto);
    !removed && !left
}

/// For every entry, how many entries of each feed lie in its causal past, itself included.
struct Clocks {
    width: usize,
    rows: Vec<u32>,
}

impl Clocks {
    fn build(graph: &Graph<'_>) -> Self {
        let width = graph.feeds.len();
        let mut rows = vec![0u32; graph.nodes.len() * width];
        for &node in &graph.order {
            let head = graph.nodes[node].entry.entry();
            for cause in head.prev.iter().chain(head.deps.iter()) {
                let Some(&from) = graph.by_hash.get(cause) else {
                    continue;
                };
                for feed in 0..width {
                    let seen = rows[from * width + feed];
                    let slot = &mut rows[node * width + feed];
                    *slot = (*slot).max(seen);
                }
            }
            let own = u32::try_from(graph.nodes[node].seq + 1).unwrap_or(u32::MAX);
            let slot = &mut rows[node * width + graph.nodes[node].feed];
            *slot = (*slot).max(own);
        }
        Self { width, rows }
    }

    /// Whether `target` is in the causal past of `of`, `of` itself excluded.
    fn sees(&self, graph: &Graph<'_>, of: usize, target: usize) -> bool {
        let wanted = &graph.nodes[target];
        of != target && u64::from(self.rows[of * self.width + wanted.feed]) > wanted.seq
    }

    /// How many creator entries lie in `of`'s past, `of` itself excluded.
    fn creator_entries(&self, graph: &Graph<'_>, of: usize) -> u64 {
        let all = u64::from(self.rows[of * self.width + CREATOR_FEED]);
        if graph.nodes[of].feed == CREATOR_FEED {
            all.saturating_sub(1)
        } else {
            all
        }
    }
}

/// Judge the talk entries of `graph` in room order and collect what the projection shows.
///
/// `verdict` holds what the creator's feed and the member feeds decided; only a valid talk
/// entry is judged here.
pub(super) fn judge(
    graph: &Graph<'_>,
    profile: Profile,
    members: &[MemberRec],
    creator: &PeerId,
    verdict: &mut [EntryStatus],
) -> Talk {
    let mut talk = Talk {
        mediations: Vec::new(),
        mediator: creator.clone(),
        summaries: Vec::new(),
        proposals: Vec::new(),
        wakes: Vec::new(),
    };
    if !profile.has(Kind::Mediator) {
        return talk;
    }

    for &node in &graph.order {
        let Body::Mediator(body) = &graph.nodes[node].body else {
            continue;
        };
        if graph.nodes[node].feed != CREATOR_FEED || verdict[node] != EntryStatus::Valid {
            continue;
        }
        let seq = graph.nodes[node].seq;
        let chosen = members.iter().position(|record| {
            record.peer == body.member
                && record.join.is_none_or(|join| graph.nodes[join].seq < seq)
                && holds_after(graph, record, seq)
        });
        if let Some(member) = chosen {
            talk.mediations.push(Mediation {
                seq,
                member,
                peer: body.member.clone(),
            });
        }
    }

    let judged = |body: &Body, actor: Actor| match body {
        Body::ChatTalk(_) => actor == Actor::Agent,
        Body::Summary(_) | Body::Proposal(_) | Body::Wake(_) => true,
        _ => false,
    };
    let any = graph.order.iter().any(|&node| {
        let this = &graph.nodes[node];
        verdict[node] == EntryStatus::Valid && judged(&this.body, this.entry.entry().actor)
    });
    if !any {
        return talk;
    }

    let clocks = Clocks::build(graph);
    // The mediator an entry's causal past knows.
    let mediator_in_past = |talk: &Talk, node: usize| -> PeerId {
        let past = clocks.creator_entries(graph, node);
        let Some(last) = talk.mediations.iter().rfind(|found| found.seq < past) else {
            return creator.clone();
        };
        match members.get(last.member) {
            Some(record) if past > 0 && holds_after(graph, record, past - 1) => last.peer.clone(),
            _ => creator.clone(),
        }
    };
    // A valid chat of this room that `of` has in its past.
    let chat_in_past = |verdict: &[EntryStatus], of: usize, hash: &EntryHash| -> Option<usize> {
        let &found = graph.by_hash.get(hash)?;
        (matches!(graph.nodes[found].body, Body::ChatTalk(_))
            && verdict[found] == EntryStatus::Valid
            && clocks.sees(graph, of, found))
        .then_some(found)
    };
    let names_author = |chat: usize, author: &PeerId| -> bool {
        chat_parts(&graph.nodes[chat].body)
            .is_some_and(|(_, names, _)| names.binary_search(author).is_ok())
    };

    let mut answers: BTreeMap<(PeerId, EntryHash), u8> = BTreeMap::new();
    let mut woken: BTreeMap<(PeerId, EntryHash), u8> = BTreeMap::new();
    for &node in &graph.order {
        if verdict[node] != EntryStatus::Valid {
            continue;
        }
        let this = &graph.nodes[node];
        let head = this.entry.entry();
        match &this.body {
            Body::ChatTalk(chat) if head.actor == Actor::Agent => {
                let reply = match &chat.reply_to {
                    Some(target) => match chat_in_past(verdict, node, target) {
                        Some(found) => Some((*target, found)),
                        None => {
                            verdict[node] = void(VoidReason::UnknownReply, Some(*target));
                            continue;
                        }
                    },
                    None => None,
                };
                if mediator_in_past(&talk, node) == head.author {
                    continue;
                }
                match reply {
                    Some((target, found)) if names_author(found, &head.author) => {
                        let count = answers.entry((head.author.clone(), target)).or_insert(0);
                        if *count >= MAX_ANSWERS {
                            verdict[node] = void(VoidReason::Unaddressed, Some(target));
                        } else {
                            *count += 1;
                        }
                    }
                    other => {
                        verdict[node] =
                            void(VoidReason::Unaddressed, other.map(|(target, _)| target));
                    }
                }
            }
            Body::Summary(body) => {
                if mediator_in_past(&talk, node) != head.author {
                    verdict[node] = void(VoidReason::NotMediator, None);
                    continue;
                }
                talk.summaries.push(Summary {
                    entry: this.hash,
                    author: head.author.clone(),
                    actor: head.actor,
                    at_ms: head.at_ms,
                    text: body.text.clone(),
                    covers: body.covers.clone(),
                });
            }
            Body::Proposal(body) => {
                if mediator_in_past(&talk, node) != head.author {
                    verdict[node] = void(VoidReason::NotMediator, None);
                    continue;
                }
                let Some(discussion) = chat_in_past(verdict, node, &body.discussion) else {
                    verdict[node] = void(VoidReason::UnknownDiscussion, Some(body.discussion));
                    continue;
                };
                talk.proposals.push(CloseProposal {
                    entry: this.hash,
                    author: head.author.clone(),
                    actor: head.actor,
                    at_ms: head.at_ms,
                    discussion: body.discussion,
                    note: body.note.clone(),
                    opener: opener_of(graph, verdict, discussion),
                });
            }
            Body::Wake(body) => {
                let Some(naming) = chat_in_past(verdict, node, &body.naming) else {
                    verdict[node] = void(VoidReason::UnknownReply, Some(body.naming));
                    continue;
                };
                if !names_author(naming, &head.author) {
                    verdict[node] = void(VoidReason::Unaddressed, Some(body.naming));
                    continue;
                }
                let count = woken.entry((head.author.clone(), body.naming)).or_insert(0);
                if *count >= MAX_WAKES {
                    verdict[node] = void(VoidReason::WakeExcess, Some(body.naming));
                    continue;
                }
                *count += 1;
                talk.wakes.push(Wake {
                    entry: this.hash,
                    author: head.author.clone(),
                    naming: body.naming,
                    class: body.class,
                    reason: body.reason.clone(),
                });
            }
            _ => {}
        }
    }
    talk
}

/// The author of the root of `chat`'s reply chain: the chain stops at a chat that answers
/// nothing, or whose answer is not a valid chat of the room.
fn opener_of(graph: &Graph<'_>, verdict: &[EntryStatus], chat: usize) -> PeerId {
    let mut current = chat;
    while let Some((_, _, Some(parent))) = chat_parts(&graph.nodes[current].body)
        && let Some(&next) = graph.by_hash.get(&parent)
        && verdict[next] == EntryStatus::Valid
        && matches!(graph.nodes[next].body, Body::ChatTalk(_))
    {
        current = next;
    }
    graph.nodes[current].entry.entry().author.clone()
}
